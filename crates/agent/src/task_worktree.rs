#[cfg(any(test, feature = "test-support"))]
use std::collections::HashSet;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(not(any(test, feature = "test-support")))]
use std::sync::LazyLock;
use std::time::Duration;

use agent_client_protocol::schema::v2 as acp;
use anyhow::{Context as _, Result};
use fs::Fs;
use futures::FutureExt as _;
use git::repository::{AskPassDelegate, CommitOptions, CreateWorktreeTarget, RepoPath};
use gpui::{App, AsyncApp, BackgroundExecutor, Entity, Task, WeakEntity};
use language_model::LanguageModelToolUseId;
use project::{Project, git_store::Repository, project_settings::ProjectSettings};
use prompt_store::WorktreeContext;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use util::ResultExt;
use util::paths::PathStyle;

use crate::agent_task::{AgentTaskProvider, AgentTaskStatus};
use crate::task_worktree_placement::{
    canonicalize_prefix, resolve_task_worktree_base_lexical, resolve_task_worktree_placement,
    slug_for_path, task_worktree_data_dir, task_worktree_home_dir,
};
use crate::{AgentTaskId, AgentTaskSummary};

#[derive(Debug, thiserror::Error)]
#[error("no git repository found in project")]
pub struct NoGitRepositoryError;

/// The resolved repository context needed to create, release, or sweep task
/// worktrees: the repository entity, its main-checkout anchor, the project's
/// workspace root (its primary visible worktree), path style, the worktree
/// directory setting, and the file system.
pub(crate) type TaskWorktreeContext = (
    Entity<Repository>,
    PathBuf,
    PathBuf,
    PathStyle,
    String,
    Arc<dyn Fs>,
);

/// The resolved task worktree placement base (without the repository slug)
/// and the repository slug for `anchor_path`.
///
/// Mirrors creation, which canonicalizes the resolved base and the anchor
/// before slugging. Deferred re-derivation (removal, sweep, status) shares
/// this helper because it must stay synchronous; without filesystem access
/// here a symlinked prefix yields a different spelling. Callers prefer the
/// path recorded at creation, and wrap their filesystem lookups with
/// [`canonicalize_prefix`] so a non-canonical spelling still reaches the same
/// worktree.
fn placement_base_and_repo_slug(
    workspace_root: &Path,
    anchor_path: &Path,
    worktree_setting: &str,
    path_style: PathStyle,
) -> Result<(PathBuf, String)> {
    let base = resolve_task_worktree_base_lexical(
        workspace_root,
        anchor_path,
        worktree_setting,
        &task_worktree_home_dir(),
        &task_worktree_data_dir(),
        path_style,
    )?;
    let repo_slug = slug_for_path(anchor_path, path_style);
    Ok((base, repo_slug))
}

/// Re-derives a task worktree's per-repository base (`<base>/<repo-slug>`) and
/// full path, canonicalizing the anchor and resolved base through
/// `file_system` so a symlinked prefix matches the path recorded at creation.
pub(crate) async fn canonical_placement(
    file_system: &Arc<dyn Fs>,
    workspace_root: &Path,
    anchor_path: &Path,
    worktree_setting: &str,
    path_style: PathStyle,
    task_id: &AgentTaskId,
) -> Result<(PathBuf, PathBuf)> {
    let repo_base = canonical_repo_base(
        file_system,
        workspace_root,
        anchor_path,
        worktree_setting,
        path_style,
    )
    .await?;
    let path = repo_base.join(format!("agent-task-{}", task_id));
    Ok((repo_base, path))
}

/// Re-derives the canonical per-repository base directory
/// (`<canonical-base>/<repo-slug>`), matching the path used at creation.
pub(crate) async fn canonical_repo_base(
    file_system: &Arc<dyn Fs>,
    workspace_root: &Path,
    anchor_path: &Path,
    worktree_setting: &str,
    path_style: PathStyle,
) -> Result<PathBuf> {
    let canonical_anchor = canonicalize_prefix(file_system, anchor_path).await;
    let canonical_workspace = canonicalize_prefix(file_system, workspace_root).await;
    let lexical_base = resolve_task_worktree_base_lexical(
        &canonical_workspace,
        &canonical_anchor,
        worktree_setting,
        &task_worktree_home_dir(),
        &task_worktree_data_dir(),
        path_style,
    )?;
    let canonical_base = canonicalize_prefix(file_system, &lexical_base).await;
    let repo_slug = slug_for_path(&canonical_anchor, path_style);
    Ok(canonical_base.join(repo_slug))
}

pub(crate) fn system_git_binary() -> Option<PathBuf> {
    static CACHED_GIT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHED_GIT.get_or_init(|| which::which("git").ok()).clone()
}

/// Lexically normalizes `path` under `path_style`, preserving case. Used for
/// repository identity comparisons, which must not depend on separator style.
fn identity_path(path: &Path, path_style: PathStyle) -> PathBuf {
    path_style.normalize_lexically(path)
}

/// Compares two paths for repository identity. Windows paths compare
/// case-insensitively because the file system is not case-sensitive there.
fn identity_paths_match(a: &Path, b: &Path, path_style: PathStyle) -> bool {
    let a = identity_path(a, path_style);
    let b = identity_path(b, path_style);
    if path_style.is_windows() {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    } else {
        a == b
    }
}

/// True when `path` is `prefix` or lies below it, comparing case-insensitively
/// on Windows.
fn identity_path_starts_with(path: &Path, prefix: &Path, path_style: PathStyle) -> bool {
    let path = identity_path(path, path_style);
    let prefix = identity_path(prefix, path_style);
    if path_style.is_windows() {
        let path = PathBuf::from(path.to_string_lossy().to_lowercase());
        let prefix = PathBuf::from(prefix.to_string_lossy().to_lowercase());
        path_style.starts_with(&path, &prefix)
    } else {
        path_style.starts_with(&path, &prefix)
    }
}

/// Returns the canonical root of the Git repository a snapshot describes: the
/// main checkout for a linked worktree, otherwise its own work directory. Two
/// `Repository` entities that represent the same Git repository share this
/// root even though each registered worktree owns a distinct entity.
fn repository_root_path(
    main_worktree_abs_path: Option<&Path>,
    work_directory_abs_path: &Path,
    path_style: PathStyle,
) -> PathBuf {
    identity_path(
        main_worktree_abs_path.unwrap_or(work_directory_abs_path),
        path_style,
    )
}

/// Returns the canonical root of the Git repository that `repository`
/// represents. Prefer this over `Entity` equality when comparing repositories:
/// every registered worktree owns a distinct `Repository` entity.
fn canonical_repository_root(repository: &Entity<Repository>, cx: &App) -> PathBuf {
    let snapshot = repository.read(cx).snapshot();
    repository_root_path(
        snapshot.main_worktree_abs_path(),
        snapshot.work_directory_abs_path.as_ref(),
        snapshot.path_style,
    )
}

/// Resolves the repository that owns `path`. A repository matches when `path`
/// starts with its work directory; the deepest match wins, so nested
/// repositories resolve to the innermost one. A repository opened through a
/// linked worktree also matches its main-checkout anchor, so a repo hint naming
/// the main checkout still resolves when only a linked worktree is open.
/// Returns `None` when no repository contains the path.
pub(crate) fn repository_for_path(
    project: &Project,
    path: &Path,
    cx: &App,
) -> Option<Entity<Repository>> {
    project
        .repositories(cx)
        .values()
        .filter_map(|repository| {
            let snapshot = repository.read(cx).snapshot();
            let path_style = snapshot.path_style;
            let work_directory = snapshot.work_directory_abs_path.as_ref();
            if identity_path_starts_with(path, work_directory, path_style) {
                return Some((
                    identity_path(work_directory, path_style).components().count(),
                    repository.clone(),
                ));
            }
            let anchor = snapshot.linked_worktree_anchor_path();
            (anchor != work_directory
                && identity_path_starts_with(path, anchor, path_style))
                .then(|| {
                    (
                        identity_path(anchor, path_style).components().count(),
                        repository.clone(),
                    )
                })
        })
        .max_by_key(|(depth, _)| *depth)
        .map(|(_, repository)| repository)
}

/// Resolves the repository that owns a task worktree at `path`. Linked
/// worktrees live in the repository's worktrees directory rather than inside
/// its checkout, so this falls back to matching each repository's worktrees
/// base directory.
pub(crate) fn repository_for_worktree_path(
    project: &Project,
    path: &Path,
    cx: &App,
) -> Option<Entity<Repository>> {
    if let Some(repository) = repository_for_path(project, path, cx) {
        return Some(repository);
    }
    let workspace_root = project
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf());
    project.repositories(cx).values().find_map(|repository| {
        let snapshot = repository.read(cx).snapshot();
        let anchor_path = snapshot.linked_worktree_anchor_path();
        let worktree_setting =
            ProjectSettings::worktree_directory_for_repo(project, anchor_path, cx);
        let ws = workspace_root.as_deref().unwrap_or(anchor_path);
        // Repository matching runs synchronously inside `App` contexts, so it
        // has no filesystem access to canonicalize a symlinked anchor or base.
        // Matching uses the lexical spelling; a recorded creation path under a
        // symlinked prefix is still found through `repository_for_path` (which
        // matches the repository's own work directory) or by the caller's
        // canonicalized lookup.
        let (base, repo_slug) =
            placement_base_and_repo_slug(ws, anchor_path, &worktree_setting, snapshot.path_style)
                .ok()?;
        let repo_base = base.join(repo_slug);
        identity_path_starts_with(path, &repo_base, snapshot.path_style)
            .then(|| repository.clone())
    })
}

/// Strips every leading `agent-goal/` segment from a stored branch name or goal id.
///
/// Goal branches are composed as `agent-goal/{goal_id}`. Stripping a single
/// prefix and then re-composing compounds it (`agent-goal/agent-goal/GOAL-1`),
/// so always normalize before composing a branch name.
pub fn normalize_goal_id(raw: &str) -> String {
    let mut id = raw;
    while let Some(rest) = id.strip_prefix("agent-goal/") {
        id = rest;
    }
    id.to_string()
}

/// Resolves the repository a task worktree should be linked to, plus the data
/// needed to compute its path.
///
/// With `repo_hint`, only the repository containing that path matches; an
/// unmatched hint is an error so worktrees never land in the wrong repository.
/// Without a hint: prefer the repository backing the project's primary
/// worktree, then any non-linked (main) repository, then any repository at all.
pub(crate) fn task_worktree_context(
    project: &Project,
    repo_hint: Option<&Path>,
    cx: &App,
) -> Result<TaskWorktreeContext> {
    let repository = match repo_hint {
        Some(hint) => Some(repository_for_path(project, hint, cx).ok_or_else(|| {
            anyhow::anyhow!(
                "no git repository contains the requested path {}",
                hint.display()
            )
        })?),
        None => None,
    };
    worktree_context_for_repository(project, repository, cx)
}

/// Derives the managed worktree base for `anchor_path` so removals prune
/// empty ancestor directories under the project-local or global
/// `git.worktree_directory` (or the data-dir default). On derivation failure
/// logs and returns `None`.
///
/// Contexts may resolve their base lexically here (rather than canonicalizing
/// the symlinked prefix) because this synchronous helper runs without
/// filesystem access; a repository reached through a symlink prefix may derive
/// a base with a different spelling, which only affects empty-ancestor pruning.
/// The actual removal path is the recorded creation path (or its canonical
/// form), so pruning never gates removal.
fn derive_managed_worktree_base(
    project: &Project,
    anchor_path: &Path,
    cx: &App,
) -> Option<PathBuf> {
    let worktree_setting = ProjectSettings::worktree_directory_for_repo(project, anchor_path, cx);
    let path_style = project.path_style(cx);
    let workspace_root = project
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .unwrap_or_else(|| anchor_path.to_path_buf());
    match placement_base_and_repo_slug(
        &workspace_root,
        anchor_path,
        &worktree_setting,
        path_style,
    ) {
        Ok((base, repo_slug)) => Some(base.join(repo_slug)),
        Err(error) => {
            log::warn!(
                "failed to derive managed worktree base for {}: {error:#}",
                anchor_path.display()
            );
            None
        }
    }
}

fn worktree_context_for_repository(
    project: &Project,
    repository: Option<Entity<Repository>>,
    cx: &App,
) -> Result<TaskWorktreeContext> {
    let file_system = project.fs().clone();
    let repositories: Vec<Entity<Repository>> =
        project.repositories(cx).values().cloned().collect();

    let repository = repository
        .or_else(|| {
            project.visible_worktrees(cx).next().and_then(|worktree| {
                let primary_root = worktree.read(cx).abs_path();
                repositories
                    .iter()
                    .find(|repository| {
                        let work_directory = repository.read(cx).snapshot().work_directory_abs_path;
                        primary_root.starts_with(work_directory.as_ref())
                    })
                    .cloned()
            })
        })
        .or_else(|| {
            repositories
                .iter()
                .find(|repository| !repository.read(cx).snapshot().is_linked_worktree())
                .cloned()
        })
        .or_else(|| repositories.first().cloned())
        .ok_or_else(|| anyhow::anyhow!(NoGitRepositoryError))?;

    let snapshot = repository.read(cx).snapshot();
    // Anchor the worktrees directory at the main checkout, mirroring
    // `Repository::path_for_new_linked_worktree`, so the base directory does
    // not depend on which linked worktree happens to be open.
    let anchor_path = snapshot.linked_worktree_anchor_path().to_path_buf();
    let path_style = snapshot.path_style;
    let worktree_setting =
        ProjectSettings::worktree_directory_for_repo(project, &anchor_path, cx);
    let workspace_root = project
        .visible_worktrees(cx)
        .next()
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .unwrap_or_else(|| anchor_path.clone());

    Ok((
        repository,
        anchor_path,
        workspace_root,
        path_style,
        worktree_setting,
        file_system,
    ))
}

/// Like [`task_worktree_context`], but derives the repository from the
/// worktree path recorded in the registry for `task_id`. Callers act on
/// registry-recorded paths, so the recorded path — not the project shape —
/// decides which repository the worktree belongs to. Tasks without a recorded
/// path, or with a path outside every repository, fall back to the default
/// selection.
pub(crate) fn task_worktree_context_for_task(
    project: &Project,
    task_id: &AgentTaskId,
    cx: &App,
) -> Result<TaskWorktreeContext> {
    let repository = task_worktree_path_for_id(task_id)
        .and_then(|path| repository_for_worktree_path(project, &path, cx));
    worktree_context_for_repository(project, repository, cx)
}

/// Like [`task_worktree_context_for_task`], but for a goal: resolves the
/// repository from the worktree paths recorded for the goal's tasks. Goals
/// have no worktree of their own, so the first recorded task worktree decides.
pub(crate) fn goal_worktree_context(
    project: &Project,
    goal_id: &str,
    cx: &App,
) -> Result<TaskWorktreeContext> {
    let repository = goal_anchor_repository(project, goal_id, cx);
    worktree_context_for_repository(project, repository, cx)
}

/// Resolves the repository a goal is already anchored to from the anchor
/// pinned for it, falling back to the task worktrees recorded for it. Returns
/// `None` before the goal's first task has a worktree, so the first spawn
/// establishes the anchor.
pub(crate) fn goal_anchor_repository(
    project: &Project,
    goal_id: &str,
    cx: &App,
) -> Option<Entity<Repository>> {
    let normalized_goal_id = normalize_goal_id(goal_id);
    let pinned: Option<(PathStyle, PathBuf)> = {
        let reg = REGISTRY.read();
        reg.goal_repo_anchors.get(&normalized_goal_id).cloned()
    };
    if let Some((path_style, root)) = pinned {
        return find_open_repository_by_root(project, &root, path_style, cx);
    }
    let recorded_paths: Vec<PathBuf> = {
        let reg = REGISTRY.read();
        recorded_goal_worktree_paths(&reg, &normalized_goal_id)
    };
    recorded_paths
        .iter()
        .find_map(|path| repository_for_worktree_path(project, path, cx))
}

/// Paths of the task worktrees recorded for the goal in the registry.
fn recorded_goal_worktree_paths(
    reg: &TaskWorktreeRegistry,
    normalized_goal_id: &str,
) -> Vec<PathBuf> {
    let goal_branch = format!("agent-goal/{}", normalized_goal_id);
    reg.entries
        .values()
        .filter(|entry| {
            entry.goal_branch.as_deref() == Some(&goal_branch)
                || entry.goal_branch.as_deref() == Some(normalized_goal_id)
        })
        .map(|entry| entry.worktree_path.clone())
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

/// Resolves the repository an open project contains for a canonical root.
fn find_open_repository_by_root(
    project: &Project,
    root: &Path,
    path_style: PathStyle,
    cx: &App,
) -> Option<Entity<Repository>> {
    project
        .repositories(cx)
        .values()
        .find(|repository| {
            identity_paths_match(&canonical_repository_root(repository, cx), root, path_style)
        })
        .cloned()
}

/// Ensures every task under one goal anchors to the same repository.
///
/// `repo` is the effective repository resolved for the spawn. When the goal
/// already has an established repository, a different explicit `repo` is
/// rejected, and an unset `repo` adopts the established one. The first task of
/// a goal establishes the anchor.
pub(crate) fn anchor_repo_to_goal(
    project: &Project,
    goal_id: &str,
    repo: Option<PathBuf>,
    cx: &App,
) -> Result<Option<PathBuf>> {
    let normalized_goal_id = normalize_goal_id(goal_id);

    // Pin-or-compare atomically under the registry write lock. The lock spans
    // the recorded-entry lookup too, so no other spawn can pin a different
    // anchor between the lookup and the insertion. Parallel goal spawns
    // therefore share one anchor instead of racing the window between
    // worktree creation and its registration.
    let mut reg = REGISTRY.write();
    if let Some((path_style, established_root)) = reg
        .goal_repo_anchors
        .get(&normalized_goal_id)
        .cloned()
    {
        return compare_anchor(
            &normalized_goal_id,
            repo,
            path_style,
            &established_root,
            project,
            cx,
        );
    }

    let recorded_paths = recorded_goal_worktree_paths(&reg, &normalized_goal_id);
    if let Some((path_style, established_root)) = recorded_paths
        .iter()
        .find_map(|path| repository_for_worktree_path(project, path, cx))
        .map(|repository| {
            let path_style = repository.read(cx).snapshot().path_style;
            (path_style, canonical_repository_root(&repository, cx))
        })
    {
        // Pin the legacy recorded anchor (first writer wins), then compare.
        reg.goal_repo_anchors
            .entry(normalized_goal_id.clone())
            .or_insert_with(|| (path_style, established_root.clone()));
        return compare_anchor(
            &normalized_goal_id,
            repo,
            path_style,
            &established_root,
            project,
            cx,
        );
    }

    // No anchor yet: this is the first writer. Pin the candidate's canonical
    // root so later spawns compare against it instead of the registration race.
    if let Some(candidate) = repo
        .as_deref()
        .and_then(|repo| repository_for_path(project, repo, cx))
    {
        let path_style = candidate.read(cx).snapshot().path_style;
        let candidate_root = canonical_repository_root(&candidate, cx);
        reg.goal_repo_anchors
            .entry(normalized_goal_id)
            .or_insert((path_style, candidate_root));
    }
    Ok(repo)
}

fn compare_anchor(
    normalized_goal_id: &str,
    repo: Option<PathBuf>,
    path_style: PathStyle,
    established_root: &Path,
    project: &Project,
    cx: &App,
) -> Result<Option<PathBuf>> {
    match repo {
        Some(repo) => {
            // Both roots are canonicalized the same way (`canonical_repository_root`)
            // before `identity_paths_match`, so a symlink or `..` in the caller's
            // spelling never produces a false divergence.
            let established_root =
                canonical_repository_root_for_path(established_root, path_style);
            let candidate_matches =
                repository_for_path(project, &repo, cx).is_some_and(|candidate| {
                    identity_paths_match(
                        &canonical_repository_root(&candidate, cx),
                        &established_root,
                        path_style,
                    )
                });
            if candidate_matches {
                Ok(Some(repo))
            } else {
                anyhow::bail!(
                    "repo '{}' is not the repository already established for goal '{}'; tasks in one goal must share a repository",
                    repo.display(),
                    normalized_goal_id
                )
            }
        }
        None => Ok(Some(established_root.to_path_buf())),
    }
}

/// Applies the same canonicalization `canonical_repository_root` uses to a
/// stored root path so both sides of a comparison use one spelling.
fn canonical_repository_root_for_path(root: &Path, path_style: PathStyle) -> PathBuf {
    identity_path(root, path_style)
}

#[cfg(test)]
pub(crate) fn task_worktree_path(
    workspace_root: &Path,
    anchor_path: &PathBuf,
    worktree_setting: &str,
    path_style: PathStyle,
    task_id: &AgentTaskId,
) -> Result<PathBuf> {
    let (base, repo_slug) =
        placement_base_and_repo_slug(workspace_root, anchor_path, worktree_setting, path_style)?;
    Ok(base
        .join(repo_slug)
        .join(format!("agent-task-{}", task_id)))
}

pub async fn resolve_ref_to_sha(
    git_repo: &Arc<dyn git::repository::GitRepository>,
    ref_name: &str,
) -> Result<Option<String>> {
    let revs = vec![
        ref_name.to_string(),
        format!("refs/heads/{ref_name}"),
        format!("refs/remotes/{ref_name}"),
    ];
    let shas = git_repo.revparse_batch(revs).await?;
    if let Some(sha) = shas.into_iter().flatten().next() {
        return Ok(Some(sha));
    }

    if let Ok(branches) = git_repo.branches().await {
        for branch in branches.branches {
            let matches = branch.ref_name.as_ref() == ref_name
                || branch
                    .ref_name
                    .strip_prefix("refs/heads/")
                    .unwrap_or(&branch.ref_name)
                    == ref_name;
            if matches {
                if let Some(commit) = branch.most_recent_commit {
                    return Ok(Some(commit.sha.to_string()));
                }
                return Ok(None);
            }
        }
    }

    Ok(None)
}

pub fn ensure_goal_branch(
    project: Entity<Project>,
    goal_id: &str,
    repo_hint: Option<PathBuf>,
    cx: &mut App,
) -> Task<Result<String>> {
    let goal_id = normalize_goal_id(goal_id);
    cx.spawn(async move |cx| {
        let (repository, anchor_path, _, _, _, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(task_worktree_context(project, repo_hint.as_deref(), cx))
            })??;
        let dot_git = anchor_path.join(".git");
        let git_binary = system_git_binary();
        let git_repo = file_system
            .open_repo(&dot_git, git_binary.as_deref())
            .with_context(|| format!("opening repo at {}", dot_git.display()))?;

        let goal_branch = format!("agent-goal/{}", goal_id);
        let goal_ref = format!("refs/heads/{}", goal_branch);

        if let Ok(Some(sha)) = resolve_ref_to_sha(&git_repo, &goal_branch).await {
            record_goal_tip_sha(&goal_id, sha);
            return Ok(goal_branch);
        }

        // Branch doesn't exist: create ref from current HEAD of main repository
        let head_sha = match resolve_ref_to_sha(&git_repo, "HEAD").await? {
            Some(sha) => sha,
            None => git_repo
                .head_sha()
                .await
                .unwrap_or_else(|| "HEAD".to_string()),
        };

        let update_task = repository.update(cx, |repository, _| {
            repository.update_ref(goal_ref.clone(), head_sha.clone())
        });
        update_task.await??;
        record_goal_tip_sha(&goal_id, head_sha.clone());

        #[cfg(any(test, feature = "test-support"))]
        if file_system.is_fake() {
            file_system
                .as_fake()
                .with_git_state(&dot_git, true, |state| {
                    state.branches.insert(goal_branch.clone());
                    state.refs.insert(goal_ref.clone(), head_sha.clone());
                    state.refs.insert(goal_branch.clone(), head_sha.clone());
                })
                .ok();
        }

        log::info!("Created goal branch {goal_branch} at {head_sha}");
        Ok(goal_branch)
    })
}

#[cfg(any(test, feature = "test-support"))]
pub fn ensure_task_worktree(
    project: Entity<Project>,
    task: &AgentTaskSummary,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    ensure_task_worktree_with_policy(project, task, None, None, None, None, cx)
}

pub fn ensure_task_worktree_interactive(
    project: Entity<Project>,
    task: &AgentTaskSummary,
    goal_id: Option<String>,
    base_branch: Option<String>,
    on_branch: Option<String>,
    repo_hint: Option<PathBuf>,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    ensure_task_worktree_with_options(
        project,
        task,
        goal_id,
        base_branch,
        on_branch,
        repo_hint,
        true,
        cx,
    )
}

pub fn ensure_task_worktree_with_policy(
    project: Entity<Project>,
    task: &AgentTaskSummary,
    goal_id: Option<String>,
    base_branch: Option<String>,
    on_branch: Option<String>,
    repo_hint: Option<PathBuf>,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    ensure_task_worktree_with_options(
        project,
        task,
        goal_id,
        base_branch,
        on_branch,
        repo_hint,
        false,
        cx,
    )
}

/// Returns the sha that a checkout target is contracted to be at, when known.
///
/// `TaskRefArtifact.head_sha` is published from the commit details of the task
/// branch, so an `agent-task/{id}` checkout must land exactly on that sha.
fn contracted_checkout_sha(branch: &str) -> Option<String> {
    let task_id = branch.strip_prefix("agent-task/")?;
    if task_id.is_empty() {
        return None;
    }
    task_ref_artifact(&AgentTaskId::from(task_id))
        .filter(|artifact| artifact.branch == branch)
        .and_then(|artifact| artifact.head_sha)
}

/// Ensures the task worktree exists in the repository containing `repo_hint`
/// (usually the main checkout of the target repository). Without a hint the
/// repository is inferred from the project shape.
pub fn ensure_task_worktree_with_options(
    project: Entity<Project>,
    task: &AgentTaskSummary,
    goal_id: Option<String>,
    base_branch: Option<String>,
    on_branch: Option<String>,
    repo_hint: Option<PathBuf>,
    allow_overflow: bool,
    cx: &mut App,
) -> Task<Result<PathBuf>> {
    let task_id = task.id.clone();
    let task_title = task.title.clone();
    let goal_id = goal_id.or_else(|| task.goal_id.clone());
    let write_scopes = task.write_scopes.clone();
    cx.spawn(async move |cx| {
        record_task_title(&task_id, &task_title);
        if on_branch.is_some() && base_branch.is_some() {
            anyhow::bail!("on_branch and base_branch are mutually exclusive");
        }
        if on_branch.as_deref() == Some("goal") && goal_id.is_none() {
            anyhow::bail!("on_branch 'goal' requires goal_id");
        }

        let (repository, anchor_path, workspace_root, path_style, worktree_setting, file_system) =
            project
                .update(cx, |project, cx| {
                    anyhow::Ok(task_worktree_context(project, repo_hint.as_deref(), cx))
                })??;

        let dot_git = anchor_path.join(".git");
        let git_binary = system_git_binary();
        let git_repo = file_system
            .open_repo(&dot_git, git_binary.as_deref())
            .with_context(|| format!("opening repo at {}", dot_git.display()))?;

        let goal_anchor_path = Some(anchor_path.clone());
        let (target_checkout_branch, base_ref, base_sha_for_worktree, goal_branch) =
            if let Some(ref on_b) = on_branch {
                let branch_name = if on_b == "goal" {
                    let g_id = goal_id
                        .as_deref()
                        .ok_or_else(|| anyhow::anyhow!("on_branch 'goal' requires goal_id"))?;
                    let ensure_task = project.update(cx, |_, cx| {
                        ensure_goal_branch(project.clone(), g_id, goal_anchor_path.clone(), cx)
                    });
                    ensure_task.await?
                } else {
                    on_b.clone()
                };

                let sha = resolve_ref_to_sha(&git_repo, &branch_name).await?;
                let sha = sha.ok_or_else(|| anyhow::anyhow!("branch not found: {branch_name}"))?;

                let g_branch = if branch_name.starts_with("agent-goal/") {
                    Some(format!("agent-goal/{}", normalize_goal_id(&branch_name)))
                } else {
                    goal_id
                        .as_deref()
                        .map(|g| format!("agent-goal/{}", normalize_goal_id(g)))
                };

                (Some(branch_name), None, Some(sha), g_branch)
            } else {
                // Base selection priority: explicit base_branch > goal-tip > HEAD main
                let (b_ref, b_sha, g_branch) = if let Some(ref base) = base_branch {
                    if base.starts_with("agent-goal/") {
                        let extracted_goal_id = normalize_goal_id(base);
                        let ensure_task = project.update(cx, |_, cx| {
                            ensure_goal_branch(
                                project.clone(),
                                &extracted_goal_id,
                                goal_anchor_path.clone(),
                                cx,
                            )
                        });
                        ensure_task.await?;
                    }
                    let sha = resolve_ref_to_sha(&git_repo, base).await?;
                    let base_sha =
                        sha.ok_or_else(|| anyhow::anyhow!("branch not found: {base}"))?;
                    let g_branch = goal_id
                        .as_deref()
                        .map(|g| format!("agent-goal/{}", normalize_goal_id(g)))
                        .or_else(|| {
                            if base.starts_with("agent-goal/") {
                                Some(format!("agent-goal/{}", normalize_goal_id(base)))
                            } else {
                                None
                            }
                        });
                    (Some(base.clone()), Some(base_sha), g_branch)
                } else if let Some(ref g_id) = goal_id {
                    let ensure_task = project.update(cx, |_, cx| {
                        ensure_goal_branch(project.clone(), g_id, goal_anchor_path.clone(), cx)
                    });
                    let g_branch = ensure_task.await?;
                    let sha = resolve_ref_to_sha(&git_repo, &g_branch)
                        .await?
                        .unwrap_or_else(|| "HEAD".to_string());
                    (Some(g_branch.clone()), Some(sha), Some(g_branch))
                } else {
                    (None, None, None)
                };
                (None, b_ref, b_sha, g_branch)
            };

        let branch_to_claim = target_checkout_branch
            .clone()
            .unwrap_or_else(|| format!("agent-task/{}", task_id));

        claim_branch_or_error(&branch_to_claim, &task_id, target_checkout_branch.clone())?;

        struct ClaimBranchGuard {
            task_id: AgentTaskId,
            defused: bool,
        }

        impl Drop for ClaimBranchGuard {
            fn drop(&mut self) {
                if !self.defused {
                    unregister_subagent_session(&self.task_id);
                    let mut reg = REGISTRY.write();
                    reg.active_guards.remove(&self.task_id);
                    reg.entries.remove(&self.task_id);
                }
            }
        }

        let mut claim_guard = ClaimBranchGuard {
            task_id: task_id.clone(),
            defused: false,
        };

        let pool_key = ProjectPoolKey::new(&anchor_path, &file_system);
        {
            let mut reg = REGISTRY.write();
            if let Some(entry) = reg.entries.get_mut(&task_id) {
                entry.pool_key = Some(pool_key.clone());
            }
        }

        let stale_tasks = stale_worktree_tasks_for_branch(&branch_to_claim, &task_id);
        for (stale_task_id, stale_path, safety, commit_error) in stale_tasks {
            match safety {
                WorktreeReleaseSafety::CommitError => {
                    let err = commit_error.as_deref().unwrap_or("unknown error");
                    anyhow::bail!(
                        "cannot release worktree for task {stale_task_id} holding branch {branch_to_claim} due to unrecovered commit error: {err}; inspect or resolve that worktree manually"
                    );
                }
                WorktreeReleaseSafety::ActiveSession => {
                    anyhow::bail!(
                        "cannot release worktree for task {stale_task_id} holding branch {branch_to_claim}: active subagent session running"
                    );
                }
                WorktreeReleaseSafety::Retained => {
                    let reason = task_worktree_retention_reason(&stale_task_id)
                        .unwrap_or_else(|| "retained".to_string());
                    anyhow::bail!(
                        "cannot release worktree for task {stale_task_id} holding branch {branch_to_claim}: worktree is retained ({reason})"
                    );
                }
                WorktreeReleaseSafety::MergeConflict | WorktreeReleaseSafety::Safe => {
                    // Allowed per design B7: merge conflicts are safe to take over at claim-time.
                }
            }

            let log_reason = format!("holding branch {branch_to_claim}");
            release_stale_task_worktree(
                &project,
                &repository,
                &file_system,
                &anchor_path,
                &stale_task_id,
                &stale_path,
                &log_reason,
                false,
                cx,
            )
            .await?;
        }

        let anchor_home = task_worktree_home_dir();
        let (base_dir, worktree_path) = resolve_task_worktree_placement(
            &file_system,
            &workspace_root,
            &anchor_path,
            &worktree_setting,
            &anchor_home,
            &task_worktree_data_dir(),
            path_style,
            task_id.as_str(),
        )
        .await?;

        let path_exists = file_system.is_dir(&worktree_path).await;
        let mut slot_guard = None;
        if !path_exists {
            let guard = acquire_task_worktree_slot(
                &project,
                &repository,
                &file_system,
                &anchor_path,
                &base_dir,
                &task_id,
                allow_overflow,
                cx,
            )
            .await?;
            slot_guard = Some(guard);

            let create_res = if let Some(ref branch_name) = target_checkout_branch {
                let branch_name = branch_name.clone();
                let create_task = repository.update(cx, |repository, _| {
                    repository.create_worktree(
                        CreateWorktreeTarget::ExistingBranch { branch_name },
                        worktree_path.clone(),
                    )
                });
                create_task.await?
            } else {
                let branch_name = format!("agent-task/{}", task_id);
                let exists = resolve_ref_to_sha(&git_repo, &branch_name)
                    .await?
                    .is_some();
                let target = if exists {
                    CreateWorktreeTarget::ExistingBranch {
                        branch_name: branch_name.clone(),
                    }
                } else {
                    CreateWorktreeTarget::NewBranch {
                        branch_name: branch_name.clone(),
                        base_sha: base_sha_for_worktree.clone(),
                    }
                };
                let create_task = repository.update(cx, |repository, _| {
                    repository.create_worktree(target, worktree_path.clone())
                });

                let mut res = create_task.await?;
                if let Err(error) = res {
                    let error_message = error.to_string();
                    if error_message.contains("already exists") {
                        let retry_task = repository.update(cx, |repository, _| {
                            repository.create_worktree(
                                CreateWorktreeTarget::ExistingBranch { branch_name },
                                worktree_path.clone(),
                            )
                        });
                        res = retry_task.await?;
                    } else {
                        res = Err(error);
                    }
                }
                res
            };

            if let Err(error) = create_res {
                unregister_task_worktree(&task_id);
                return Err(error);
            }
        }

        // A worktree checked out on a branch must start exactly at the sha that
        // branch was contracted at. Resolve the branch again after checkout:
        // another task's reset or rebase can move the ref between the earlier
        // resolution and the checkout, which would otherwise let a reviewer
        // silently review code without the changes under review.
        if let Some(ref branch_name) = target_checkout_branch {
            if let Some(expected_sha) = contracted_checkout_sha(branch_name) {
                let actual_sha = resolve_ref_to_sha(&git_repo, branch_name).await?;
                if actual_sha.as_deref() != Some(expected_sha.as_str()) {
                    if !path_exists {
                        let remove_task = repository.update(cx, |repository, _| {
                            repository.remove_worktree_with_managed_base(
                                worktree_path.clone(),
                                true,
                                Some(base_dir.clone()),
                            )
                        });
                        remove_task.await.log_err();
                    }
                    unregister_task_worktree(&task_id);
                    log::error!(
                        "Refusing to start task {task_id}: worktree base != contracted sha for {branch_name} (expected {expected_sha}, found {})",
                        actual_sha.as_deref().unwrap_or("<missing>")
                    );
                    anyhow::bail!(
                        "worktree base != contracted sha for {branch_name}: expected {expected_sha}, found {}",
                        actual_sha.as_deref().unwrap_or("<missing>")
                    );
                }
            }
        }

        let find_task = project.update(cx, |project, cx| {
            project.find_or_create_worktree(&worktree_path, false, cx)
        });
        let (worktree_entity, _relative_path) = match find_task.await {
            Ok(res) => res,
            Err(e) => {
                if !path_exists {
                    let remove_task = repository.update(cx, |repository, _| {
                        repository.remove_worktree_with_managed_base(
                            worktree_path.clone(),
                            true,
                            Some(base_dir.clone()),
                        )
                    });
                    remove_task.await.log_err();
                }
                unregister_task_worktree(&task_id);
                return Err(e);
            }
        };

        // `find_or_create_worktree` returns an existing open worktree whenever
        // that worktree contains `worktree_path`, with a non-empty relative
        // path. Registering that entity would silently bind the task to the
        // containing worktree, breaking the subagent prompt root, path
        // resolution, and grep scoping. Fail closed on any root mismatch.
        let containing_root = cx.update(|cx| worktree_entity.read(cx).abs_path().to_path_buf());
        if !identity_paths_match(&containing_root, &worktree_path, path_style) {
            if !path_exists {
                let remove_task = repository.update(cx, |repository, _| {
                    repository.remove_worktree_with_managed_base(
                        worktree_path.clone(),
                        true,
                        Some(base_dir.clone()),
                    )
                });
                remove_task.await.log_err();
            }
            unregister_task_worktree(&task_id);
            anyhow::bail!(
                "git worktree collision: task worktree '{}' is inside the open worktree '{}'; \
                 no open worktree may contain the task worktree directory. Open the project at the \
                 repository roots (multi-root project layout) or relocate git.worktree_directory \
                 so task worktrees are created outside every open worktree. \
                 git.worktree_directory accepts absolute and relative paths in user or project \
                 .zed/settings.json; when unset, task worktrees are created under the application \
                 data directory",
                worktree_path.display(),
                containing_root.display()
            );
        }

        let worktree_id = cx.update(|cx| worktree_entity.read(cx).id());
        let suppressed = is_task_lsp_suppressed(&task_id);
        cx.update(|cx| {
            project.update(cx, |project, cx| {
                project.set_worktree_language_servers_suppressed(worktree_id, suppressed, cx);
            });
        });

        let project_id = project.entity_id();
        {
            let mut map = PROJECT_TASK_WORKTREES.write();
            map.entry(project_id)
                .or_default()
                .insert(task_id.clone(), worktree_entity);
        }

        cx.update(|cx| {
            let pool_key = pool_key.clone();
            cx.observe_release(&project, move |_, _cx| {
                let removed_tasks: Vec<AgentTaskId> = {
                    let mut map = PROJECT_TASK_WORKTREES.write();
                    map.remove(&project_id)
                        .map(|tasks| tasks.into_keys().collect())
                        .unwrap_or_default()
                };
                let mut reg = REGISTRY.write();
                for removed_task_id in &removed_tasks {
                    reg.entries.remove(removed_task_id);
                    #[cfg(any(test, feature = "test-support"))]
                    reg.task_files.remove(removed_task_id);
                }
                reg.entries
                    .retain(|_, state| state.pool_key.as_ref() != Some(&pool_key));
                IN_FLIGHT_CREATIONS.lock().remove(&pool_key);
                TASK_WORKTREE_WAITING_CREATIONS.lock().remove(&pool_key);
                NOTIFIED_WAITERS.lock().remove(&pool_key);
            })
            .detach();
        });

        finish_slot_and_register_policy(
            slot_guard,
            &task_id,
            worktree_path.clone(),
            goal_branch.clone(),
            base_ref,
            base_sha_for_worktree.clone(),
            target_checkout_branch.clone(),
            Some(pool_key),
            Some(write_scopes),
        );
        claim_guard.defused = true;

        #[cfg(any(test, feature = "test-support"))]
        if file_system.is_fake() {
            let mut initial_files = HashMap::new();
            if let Some(ref target_branch) = target_checkout_branch {
                if target_branch.starts_with("agent-goal/") {
                    let g_id = normalize_goal_id(target_branch);
                    initial_files = get_goal_files(&g_id);
                } else if let Some(stripped) = target_branch.strip_prefix("agent-task/") {
                    let tid = AgentTaskId::from(stripped);
                    initial_files = get_task_recorded_files(&tid);
                    if initial_files.is_empty() {
                        if let Some(other_path) = task_worktree_path_for_id(&tid) {
                            if let Ok(items) =
                                fs::read_dir_items(file_system.as_ref(), &other_path).await
                            {
                                for (item_path, is_dir) in items {
                                    if !is_dir {
                                        if let Ok(rel) = item_path.strip_prefix(&other_path) {
                                            if !rel.starts_with(".git") {
                                                if let Ok(bytes) =
                                                    file_system.load_bytes(&item_path).await
                                                {
                                                    initial_files.insert(rel.to_path_buf(), bytes);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                let recorded = get_task_recorded_files(&task_id);
                if !recorded.is_empty() {
                    initial_files = recorded;
                } else if let Some(ref g_branch) = goal_branch {
                    let g_id = normalize_goal_id(g_branch);
                    initial_files = get_goal_files(&g_id);
                }
            }

            for (rel_path, content) in &initial_files {
                let dest = worktree_path.join(rel_path);
                if let Some(parent) = dest.parent() {
                    file_system.create_dir(parent).await.log_err();
                }
                file_system.write(&dest, content).await.log_err();
            }

            if !initial_files.is_empty() {
                let worktree_dot_git = worktree_path.join(".git");
                file_system
                    .as_fake()
                    .with_git_state(&worktree_dot_git, true, |state| {
                        for (rel_path, content) in &initial_files {
                            if let Ok(rel) = util::rel_path::RelPath::new(rel_path, path_style) {
                                let repo_path = RepoPath::from_rel_path(&rel);
                                state
                                    .head_contents
                                    .insert(repo_path.clone(), content.clone());
                                state.index_contents.insert(repo_path, content.clone());
                            }
                        }
                    })
                    .log_err();
            }
        }

        Ok(worktree_path)
    })
}

#[derive(Clone, Debug, PartialEq)]
pub struct DependentTask {
    pub id: AgentTaskId,
    pub depends_on: Vec<AgentTaskId>,
    pub status: AgentTaskStatus,
}

fn is_ready_or_in_progress(status: &AgentTaskStatus) -> bool {
    match status {
        AgentTaskStatus::Ready | AgentTaskStatus::Running => true,
        AgentTaskStatus::Other(custom) => {
            let s = custom.as_ref();
            s == "ready" || s == "running" || s == "in_progress"
        }
        _ => false,
    }
}

#[derive(Default)]
struct TaskWorktreeRegistry {
    entries: HashMap<AgentTaskId, TaskWorktreeState>,
    active_guards: HashMap<AgentTaskId, HashMap<SubagentSessionGuardId, SubagentSessionOwner>>,
    holders: HashMap<AgentTaskId, BTreeSet<String>>,
    dependent_tasks: Vec<DependentTask>,
    retention_timeout: Option<Duration>,
    goal_history: HashMap<String, Vec<GoalMergeEntry>>,
    /// Canonical repository root each goal is anchored to, pinned under the
    /// registry write lock before any task worktree is created. First writer
    /// wins; `(path_style, root)` mirrors `canonical_repository_root`.
    goal_repo_anchors: HashMap<String, (PathStyle, PathBuf)>,
    #[cfg(any(test, feature = "test-support"))]
    goal_files: HashMap<String, HashMap<PathBuf, Vec<u8>>>,
    #[cfg(any(test, feature = "test-support"))]
    task_files: HashMap<AgentTaskId, HashMap<PathBuf, Vec<u8>>>,
    goal_tip_shas: HashMap<String, String>,
    task_ref_artifacts: HashMap<AgentTaskId, TaskRefArtifact>,
    goal_graduations: HashMap<String, GoalGraduationSummary>,
    task_titles: HashMap<AgentTaskId, String>,
    task_sessions: HashMap<AgentTaskId, String>,
}

#[derive(Clone, Debug)]
struct GoalMergeEntry {
    #[allow(dead_code)]
    commit_sha: String,
    task_id: AgentTaskId,
    #[allow(dead_code)]
    changed_files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ProjectPoolKey {
    anchor_path: PathBuf,
    fs_ptr: usize,
}

impl ProjectPoolKey {
    fn new(anchor_path: &Path, file_system: &Arc<dyn Fs>) -> Self {
        Self {
            anchor_path: anchor_path.to_path_buf(),
            fs_ptr: Arc::as_ptr(file_system) as *const () as usize,
        }
    }
}

#[derive(Default)]
struct TaskWorktreeState {
    worktree_path: PathBuf,
    commit_error: Option<String>,
    cleanup_error: Option<String>,
    is_terminal: bool,
    terminal_at: Option<std::time::Instant>,
    goal_branch: Option<String>,
    base_ref: Option<String>,
    base_sha: Option<String>,
    merge_conflict: Option<Vec<String>>,
    changed_files: Vec<String>,
    isolation_details: Option<SubagentIsolationDetails>,
    checkout_target: Option<String>,
    last_session_ended_at: Option<std::time::Instant>,
    pool_key: Option<ProjectPoolKey>,
    slot_notified: bool,
    is_cleaning: bool,
    pub session_id: Option<String>,
    pub write_scopes: Vec<String>,
}

impl TaskWorktreeState {
    fn checked_out_branch(&self, task_id: &AgentTaskId) -> String {
        self.checkout_target
            .clone()
            .unwrap_or_else(|| format!("agent-task/{}", task_id))
    }
}

/// Indicates whether and under what conditions a task worktree may be safely released or evicted.
///
/// Semantics:
/// - `CommitError`: NEVER release or evict; manual inspection is required.
/// - `ActiveSession`: NEVER release or evict while any subagent session is active.
/// - `Retained`: NEVER release or evict while active holders, dependent tasks, or retention window exist.
/// - `MergeConflict`: Claim-time branch takeover is ALLOWED (per design В7: conflict
///   state is re-derivable, commits are safe), but startup sweep and LRU pool eviction
///   MUST skip it (retained for inspection).
/// - `Safe`: Fully safe to release, take over, or evict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeReleaseSafety {
    Safe,
    ActiveSession,
    CommitError,
    MergeConflict,
    Retained,
}

impl WorktreeReleaseSafety {
    pub fn is_eviction_safe(&self) -> bool {
        matches!(self, Self::Safe)
    }

    pub fn is_claim_takeover_safe(&self) -> bool {
        matches!(self, Self::Safe | Self::MergeConflict)
    }

    pub fn is_retained(&self) -> bool {
        matches!(self, Self::Retained)
    }
}

fn is_non_empty_error(err: &str) -> bool {
    let trimmed = err.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "commit failed:" || trimmed == "staging failed:" {
        return false;
    }
    true
}

fn worktree_release_safety_for_state(
    task_id: &AgentTaskId,
    state: &TaskWorktreeState,
    active_sessions: usize,
    reg: &TaskWorktreeRegistry,
) -> WorktreeReleaseSafety {
    if active_sessions > 0 || state.is_cleaning {
        WorktreeReleaseSafety::ActiveSession
    } else if reg.retention_reason(task_id).is_some() {
        WorktreeReleaseSafety::Retained
    } else if state
        .commit_error
        .as_deref()
        .map_or(false, is_non_empty_error)
    {
        WorktreeReleaseSafety::CommitError
    } else if state.merge_conflict.is_some() {
        WorktreeReleaseSafety::MergeConflict
    } else {
        WorktreeReleaseSafety::Safe
    }
}

impl TaskWorktreeRegistry {
    pub fn live_active_sessions_count(&self, task_id: &AgentTaskId) -> usize {
        let Some(guards) = self.active_guards.get(task_id) else {
            return 0;
        };
        guards
            .values()
            .filter(|owner| is_owner_alive(owner))
            .count()
    }

    pub fn has_active_session(&self, task_id: &AgentTaskId) -> bool {
        self.live_active_sessions_count(task_id) > 0
    }
}

pub fn worktree_release_safety(task_id: &AgentTaskId) -> WorktreeReleaseSafety {
    let reg = REGISTRY.read();
    let active_sessions = reg.live_active_sessions_count(task_id);
    reg.entries.get(task_id).map_or(
        if active_sessions > 0 {
            WorktreeReleaseSafety::ActiveSession
        } else if reg.retention_reason(task_id).is_some() {
            WorktreeReleaseSafety::Retained
        } else {
            WorktreeReleaseSafety::Safe
        },
        |state| worktree_release_safety_for_state(task_id, state, active_sessions, &reg),
    )
}

#[cfg(any(test, feature = "test-support"))]
struct TestThreadLocal<T: 'static>(fn() -> &'static T);

#[cfg(any(test, feature = "test-support"))]
impl<T: 'static> std::ops::Deref for TestThreadLocal<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        (self.0)()
    }
}

#[cfg(any(test, feature = "test-support"))]
macro_rules! task_worktree_static {
    ($name:ident: $ty:ty = $init:expr) => {
        static $name: TestThreadLocal<$ty> = TestThreadLocal(|| {
            thread_local! {
                static INSTANCE: &'static $ty = Box::leak(Box::new($init));
            }
            INSTANCE.with(|instance| *instance)
        });
    };
}

#[cfg(not(any(test, feature = "test-support")))]
macro_rules! task_worktree_static {
    ($name:ident: $ty:ty = $init:expr) => {
        static $name: LazyLock<$ty> = LazyLock::new(|| $init);
    };
}

task_worktree_static!(
    REGISTRY: parking_lot::RwLock<TaskWorktreeRegistry> =
        parking_lot::RwLock::new(TaskWorktreeRegistry::default())
);

task_worktree_static!(
    PROJECT_TASK_WORKTREES: parking_lot::RwLock<
        HashMap<gpui::EntityId, HashMap<AgentTaskId, Entity<project::Worktree>>>,
    > = parking_lot::RwLock::new(HashMap::default())
);

task_worktree_static!(
    TASK_WORKTREE_CONTEXTS: parking_lot::RwLock<HashMap<PathBuf, WorktreeContext>> =
        parking_lot::RwLock::new(HashMap::default())
);

pub fn cached_task_worktree_context(path: &Path) -> Option<WorktreeContext> {
    TASK_WORKTREE_CONTEXTS.read().get(path).cloned()
}

pub fn cache_task_worktree_context(path: PathBuf, context: WorktreeContext) {
    TASK_WORKTREE_CONTEXTS.write().insert(path, context);
}

pub fn task_worktree_entity_for_id(
    project_id: gpui::EntityId,
    task_id: &AgentTaskId,
) -> Option<Entity<project::Worktree>> {
    PROJECT_TASK_WORKTREES
        .read()
        .get(&project_id)
        .and_then(|tasks| tasks.get(task_id).cloned())
}

pub fn task_worktree_entity_for_path(
    project_id: gpui::EntityId,
    path: &Path,
    cx: &App,
) -> Option<Entity<project::Worktree>> {
    let map = PROJECT_TASK_WORKTREES.read();
    let tasks = map.get(&project_id)?;
    tasks
        .values()
        .find(|wt| {
            let abs = wt.read(cx).abs_path();
            abs.as_ref() == path
                || util::paths::normalize_lexically(abs.as_ref())
                    .ok()
                    .as_deref()
                    == util::paths::normalize_lexically(path).ok().as_deref()
        })
        .cloned()
}

task_worktree_static!(
    TASK_LSP_SUPPRESSION: parking_lot::RwLock<HashMap<AgentTaskId, bool>> =
        parking_lot::RwLock::new(HashMap::default())
);

task_worktree_static!(
    TASK_PROVIDER: parking_lot::RwLock<Option<Arc<dyn AgentTaskProvider>>> =
        parking_lot::RwLock::new(None)
);

pub fn register_task_provider(provider: Arc<dyn AgentTaskProvider>) {
    *TASK_PROVIDER.write() = Some(provider);
}

pub fn unregister_task_provider() {
    *TASK_PROVIDER.write() = None;
}

pub fn task_provider() -> Option<Arc<dyn AgentTaskProvider>> {
    TASK_PROVIDER.read().clone()
}

pub fn set_task_worktree_retention_timeout(timeout: Option<Duration>) {
    let mut reg = REGISTRY.write();
    reg.retention_timeout = timeout;
}

pub fn task_worktree_retention_timeout() -> Duration {
    let reg = REGISTRY.read();
    reg.retention_timeout.unwrap_or(Duration::from_secs(
        agent_settings::DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS,
    ))
}

impl TaskWorktreeRegistry {
    pub fn retention_reason(&self, task_id: &AgentTaskId) -> Option<String> {
        if let Some(holders) = self.holders.get(task_id) {
            if let Some(first_holder) = holders.iter().next() {
                return Some(format!("holder:{first_holder}"));
            }
        }

        if task_provider().is_some() {
            for dep in &self.dependent_tasks {
                if dep.depends_on.contains(task_id) && is_ready_or_in_progress(&dep.status) {
                    return Some(format!("dependent:{}", dep.id));
                }
            }
        }

        if let Some(entry) = self.entries.get(task_id) {
            if entry.is_terminal {
                if let Some(terminal_at) = entry.terminal_at {
                    let timeout = self.retention_timeout.unwrap_or(Duration::from_secs(
                        agent_settings::DEFAULT_TASK_WORKTREE_RETENTION_TIMEOUT_SECONDS,
                    ));
                    if timeout > Duration::ZERO && terminal_at.elapsed() < timeout {
                        return Some("retention-window".to_string());
                    }
                }
            }
        }

        None
    }
}

pub fn register_worktree_holder(host: &AgentTaskId, holder_session_id: impl Into<String>) {
    let mut reg = REGISTRY.write();
    reg.holders
        .entry(host.clone())
        .or_default()
        .insert(holder_session_id.into());
}

pub fn unregister_worktree_holder(host: &AgentTaskId, holder_session_id: &str) {
    let mut reg = REGISTRY.write();
    if let Some(holders) = reg.holders.get_mut(host) {
        holders.remove(holder_session_id);
        if holders.is_empty() {
            reg.holders.remove(host);
        }
    }
}

pub fn worktree_holders(host: &AgentTaskId) -> Vec<String> {
    let reg = REGISTRY.read();
    reg.holders
        .get(host)
        .map(|holders| holders.iter().cloned().collect())
        .unwrap_or_default()
}

pub fn register_task_dependency(
    dependent: impl Into<AgentTaskId>,
    depends_on: impl Into<AgentTaskId>,
    status: AgentTaskStatus,
) {
    let mut reg = REGISTRY.write();
    let dep_id = dependent.into();
    let host_id = depends_on.into();
    if let Some(existing) = reg.dependent_tasks.iter_mut().find(|t| t.id == dep_id) {
        if !existing.depends_on.contains(&host_id) {
            existing.depends_on.push(host_id);
        }
        existing.status = status;
    } else {
        reg.dependent_tasks.push(DependentTask {
            id: dep_id,
            depends_on: vec![host_id],
            status,
        });
    }
}

pub fn unregister_task_dependency(dependent: &AgentTaskId, depends_on: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.dependent_tasks.iter_mut().find(|t| t.id == *dependent) {
        entry.depends_on.retain(|id| id != depends_on);
    }
    reg.dependent_tasks.retain(|t| !t.depends_on.is_empty());
}

pub fn set_dependent_task_status(dependent: &AgentTaskId, status: AgentTaskStatus) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.dependent_tasks.iter_mut().find(|t| t.id == *dependent) {
        entry.status = status;
    }
}

pub fn clear_dependent_tasks() {
    let mut reg = REGISTRY.write();
    reg.dependent_tasks.clear();
}

pub fn task_worktree_retention_reason(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.retention_reason(task_id)
}

pub fn set_task_lsp_suppressed(task_id: &AgentTaskId, suppressed: bool) {
    let mut map = TASK_LSP_SUPPRESSION.write();
    if suppressed {
        map.insert(task_id.clone(), true);
    } else {
        map.remove(task_id);
    }
}

pub fn is_task_lsp_suppressed(task_id: &AgentTaskId) -> bool {
    TASK_LSP_SUPPRESSION
        .read()
        .get(task_id)
        .copied()
        .unwrap_or(false)
}

pub fn clear_task_lsp_suppressed(task_id: &AgentTaskId) {
    TASK_LSP_SUPPRESSION.write().remove(task_id);
}

task_worktree_static!(
    GOAL_MERGE_LOCKS: parking_lot::Mutex<HashMap<String, Arc<futures::lock::Mutex<()>>>> =
        parking_lot::Mutex::new(HashMap::default())
);

pub(crate) fn get_goal_merge_lock(goal_id: &str) -> Arc<futures::lock::Mutex<()>> {
    let mut locks = GOAL_MERGE_LOCKS.lock();
    locks.entry(goal_id.to_string()).or_default().clone()
}

#[cfg(any(test, feature = "test-support"))]
pub fn reset_registry_for_tests() {
    let mut reg = REGISTRY.write();
    *reg = TaskWorktreeRegistry::default();
    let mut locks = GOAL_MERGE_LOCKS.lock();
    locks.clear();
    let mut project_worktrees = PROJECT_TASK_WORKTREES.write();
    project_worktrees.clear();
    let mut contexts = TASK_WORKTREE_CONTEXTS.write();
    contexts.clear();
    let mut in_flight = IN_FLIGHT_CREATIONS.lock();
    in_flight.clear();
    let mut waiters = TASK_WORKTREE_WAITING_CREATIONS.lock();
    waiters.clear();
    let mut lsp_suppression = TASK_LSP_SUPPRESSION.write();
    lsp_suppression.clear();
    let mut notified = NOTIFIED_WAITERS.lock();
    notified.clear();
    unregister_task_provider();
}

task_worktree_static!(
    TASK_WORKTREE_WAITING_CREATIONS: parking_lot::Mutex<
        HashMap<ProjectPoolKey, VecDeque<futures::channel::oneshot::Sender<()>>>,
    > = parking_lot::Mutex::new(HashMap::default())
);

task_worktree_static!(
    IN_FLIGHT_CREATIONS: parking_lot::Mutex<HashMap<ProjectPoolKey, usize>> =
        parking_lot::Mutex::new(HashMap::default())
);

task_worktree_static!(
    NOTIFIED_WAITERS: parking_lot::Mutex<HashMap<ProjectPoolKey, usize>> =
        parking_lot::Mutex::new(HashMap::default())
);

fn notify_task_worktree_slot_available_for_pool(pool_key: &ProjectPoolKey) {
    let mut all_waiters = TASK_WORKTREE_WAITING_CREATIONS.lock();
    if let Some(waiters) = all_waiters.get_mut(pool_key) {
        while let Some(sender) = waiters.pop_front() {
            if sender.send(()).is_ok() {
                let mut notified = NOTIFIED_WAITERS.lock();
                *notified.entry(pool_key.clone()).or_insert(0) += 1;
                break;
            }
        }
        if waiters.is_empty() {
            all_waiters.remove(pool_key);
        }
    }
}

pub fn notify_task_worktree_slot_available() {
    let mut all_waiters = TASK_WORKTREE_WAITING_CREATIONS.lock();
    let mut empty_keys = Vec::new();
    for (pool_key, waiters) in all_waiters.iter_mut() {
        while let Some(sender) = waiters.pop_front() {
            if sender.send(()).is_ok() {
                let mut notified = NOTIFIED_WAITERS.lock();
                *notified.entry(pool_key.clone()).or_insert(0) += 1;
                break;
            }
        }
        if waiters.is_empty() {
            empty_keys.push(pool_key.clone());
        }
    }
    for key in empty_keys {
        all_waiters.remove(&key);
    }
}

#[derive(Debug)]
pub struct TaskWorktreeSlotGuard {
    pool_key: ProjectPoolKey,
    active: bool,
}

impl TaskWorktreeSlotGuard {
    fn new(pool_key: ProjectPoolKey) -> Self {
        Self {
            pool_key,
            active: true,
        }
    }

    pub fn finish(mut self) {
        if self.active {
            self.active = false;
            let mut in_flight = IN_FLIGHT_CREATIONS.lock();
            if let Some(count) = in_flight.get_mut(&self.pool_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    in_flight.remove(&self.pool_key);
                }
            }
        }
    }
}

impl Drop for TaskWorktreeSlotGuard {
    fn drop(&mut self) {
        if self.active {
            self.active = false;
            let mut in_flight = IN_FLIGHT_CREATIONS.lock();
            if let Some(count) = in_flight.get_mut(&self.pool_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    in_flight.remove(&self.pool_key);
                }
            }
            drop(in_flight);
            notify_task_worktree_slot_available_for_pool(&self.pool_key);
        }
    }
}

struct NotifiedWaiterGuard {
    pool_key: ProjectPoolKey,
    active: bool,
}

impl NotifiedWaiterGuard {
    fn new(pool_key: ProjectPoolKey) -> Self {
        Self {
            pool_key,
            active: true,
        }
    }

    fn defuse(&mut self) {
        if self.active {
            self.active = false;
            let mut notified = NOTIFIED_WAITERS.lock();
            if let Some(count) = notified.get_mut(&self.pool_key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    notified.remove(&self.pool_key);
                }
            }
        }
    }
}

impl Drop for NotifiedWaiterGuard {
    fn drop(&mut self) {
        self.defuse();
    }
}

const MAX_REMOVAL_ATTEMPTS: usize = 5;
const INITIAL_REMOVAL_BACKOFF: Duration = Duration::from_millis(50);
const MAX_REMOVAL_BACKOFF: Duration = Duration::from_millis(800);
const DEFAULT_SLOT_TIMEOUT: Duration = Duration::from_secs(45);

fn is_sharing_violation(error: &anyhow::Error) -> bool {
    for cause in error.chain() {
        if let Some(io_error) = cause.downcast_ref::<std::io::Error>() {
            if io_error.raw_os_error() == Some(32) {
                return true;
            }
        }
    }
    let message = format!("{error:#}").to_lowercase();
    message.contains("sharing violation")
}

fn removal_backoff_duration(attempt: usize) -> Duration {
    let mut backoff = INITIAL_REMOVAL_BACKOFF;
    for _ in 0..attempt {
        backoff = (backoff * 2).min(MAX_REMOVAL_BACKOFF);
    }
    backoff
}

async fn remove_worktree_from_git_and_fs(
    repository: &Entity<Repository>,
    file_system: &Arc<dyn Fs>,
    worktree_path: &Path,
    anchor_path: &Path,
    managed_base: Option<PathBuf>,
    force: bool,
    description: &str,
    cx: &mut AsyncApp,
) -> Result<()> {
    let mut git_remove_result = Ok(());
    for attempt in 0..MAX_REMOVAL_ATTEMPTS {
        let managed_base = managed_base.clone();
        let remove_task = repository.update(cx, |repository, _| {
            repository.remove_worktree_with_managed_base(
                worktree_path.to_path_buf(),
                force,
                managed_base,
            )
        });
        let result = match remove_task.await {
            Ok(inner_result) => inner_result,
            Err(canceled) => Err(anyhow::anyhow!("remove_worktree task canceled: {canceled}")),
        };

        match result {
            Ok(()) => {
                git_remove_result = Ok(());
                break;
            }
            Err(error) => {
                let is_sharing = is_sharing_violation(&error);
                git_remove_result = Err(error);
                if attempt + 1 < MAX_REMOVAL_ATTEMPTS && is_sharing {
                    let backoff = removal_backoff_duration(attempt);
                    cx.background_executor().timer(backoff).await;
                } else {
                    break;
                }
            }
        }
    }

    let directory_still_exists = file_system.is_dir(worktree_path).await;
    if let Err(git_error) = git_remove_result {
        log::warn!(
            "git remove_worktree for {description} at {} failed: {git_error:#}; attempting fallback filesystem removal",
            worktree_path.display()
        );
        if directory_still_exists {
            for attempt in 0..MAX_REMOVAL_ATTEMPTS {
                let remove_result = file_system
                    .remove_dir(
                        worktree_path,
                        fs::RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await;
                match remove_result {
                    Ok(()) => break,
                    Err(file_system_error) => {
                        let is_sharing = is_sharing_violation(&file_system_error);
                        if attempt + 1 < MAX_REMOVAL_ATTEMPTS && is_sharing {
                            let backoff = removal_backoff_duration(attempt);
                            cx.background_executor().timer(backoff).await;
                        } else {
                            return Err(file_system_error).with_context(|| {
                                format!(
                                    "failed to remove {description} directory at {}: git remove failed ({:#}) and filesystem removal failed",
                                    worktree_path.display(),
                                    git_error
                                )
                            });
                        }
                    }
                }
            }
            prune_git_worktrees(anchor_path).await;
        }
    } else if directory_still_exists {
        for attempt in 0..MAX_REMOVAL_ATTEMPTS {
            let remove_result = file_system
                .remove_dir(
                    worktree_path,
                    fs::RemoveOptions {
                        recursive: true,
                        ignore_if_not_exists: true,
                    },
                )
                .await;
            match remove_result {
                Ok(()) => break,
                Err(file_system_error) => {
                    let is_sharing = is_sharing_violation(&file_system_error);
                    if attempt + 1 < MAX_REMOVAL_ATTEMPTS && is_sharing {
                        let backoff = removal_backoff_duration(attempt);
                        cx.background_executor().timer(backoff).await;
                    } else {
                        return Err(file_system_error).with_context(|| {
                            format!(
                                "failed to remove {description} directory at {}",
                                worktree_path.display()
                            )
                        });
                    }
                }
            }
        }
        prune_git_worktrees(anchor_path).await;
    }

    Ok(())
}

/// Resets `is_cleaning` for a task's registry entry on drop. Cleanup futures
/// can be dropped mid-release (for example when the caller's step timeout
/// fires); without this guard a leaked `is_cleaning` permanently blocks any
/// future cleanup attempt for that worktree.
struct CleaningResetGuard<'a>(&'a AgentTaskId);

impl Drop for CleaningResetGuard<'_> {
    fn drop(&mut self) {
        let mut reg = REGISTRY.write();
        if let Some(entry) = reg.entries.get_mut(self.0) {
            entry.is_cleaning = false;
        }
    }
}

async fn release_stale_task_worktree(
    project: &Entity<Project>,
    repository: &Entity<Repository>,
    file_system: &Arc<dyn Fs>,
    anchor_path: &Path,
    stale_task_id: &AgentTaskId,
    stale_path: &Path,
    reason: &str,
    already_marked_cleaning: bool,
    cx: &mut AsyncApp,
) -> Result<()> {
    if !already_marked_cleaning {
        if let Some(retention_reason) = task_worktree_retention_reason(stale_task_id) {
            anyhow::bail!(
                "cannot release worktree for task {stale_task_id} {reason}: worktree is retained ({retention_reason})"
            );
        }
        let mut reg = REGISTRY.write();
        if let Some(entry) = reg.entries.get_mut(stale_task_id) {
            if entry.is_cleaning {
                anyhow::bail!("task worktree for {stale_task_id} is already being cleaned up");
            }
            entry.is_cleaning = true;
        }
    }
    let _cleaning_reset = CleaningResetGuard(stale_task_id);

    let perform_release = async {
        if !stale_path.as_os_str().is_empty() {
            if file_system.is_dir(stale_path).await {
                let dot_git = stale_path.join(".git");
                let has_git =
                    file_system.is_file(&dot_git).await || file_system.is_dir(&dot_git).await;
                if has_git {
                    let salvage_details = commit_task_worktree(
                        file_system.clone(),
                        stale_path.to_path_buf(),
                        stale_task_id.to_string(),
                        false,
                        cx,
                    )
                    .await;

                    match salvage_details {
                        Ok(details) => {
                            if let Some(err) = details.commit_error {
                                anyhow::bail!(
                                    "failed to salvage uncommitted changes from stale worktree for task {stale_task_id} {reason}: {err}; inspect or resolve that worktree manually"
                                );
                            }
                        }
                        Err(err) => {
                            anyhow::bail!(
                                "failed to salvage uncommitted changes from stale worktree for task {stale_task_id} {reason}: {err}; inspect or resolve that worktree manually"
                            );
                        }
                    }
                }
            }

            let stale_worktree_id = project.read_with(cx, |project, cx| {
                project
                    .worktrees(cx)
                    .find(|w| {
                        let w_abs = w.read(cx).abs_path();
                        w_abs.as_ref() == stale_path
                            || util::paths::normalize_lexically(w_abs.as_ref())
                                .ok()
                                .as_deref()
                                == util::paths::normalize_lexically(stale_path).ok().as_deref()
                    })
                    .map(|w| w.read(cx).id())
            });
            {
                let mut project_worktrees = PROJECT_TASK_WORKTREES.write();
                for map in project_worktrees.values_mut() {
                    map.remove(stale_task_id);
                }
            }
            if let Some(id) = stale_worktree_id {
                let wait = project.update(cx, |project, cx| {
                    let wait = project.wait_for_worktree_release(id, cx);
                    project.remove_worktree(id, cx);
                    wait
                });
                wait.await.log_err();
            }

            if file_system.is_dir(stale_path).await {
                let managed_base = project.read_with(cx, |project, cx| {
                    derive_managed_worktree_base(project, anchor_path, cx)
                });
                remove_worktree_from_git_and_fs(
                    repository,
                    file_system,
                    stale_path,
                    anchor_path,
                    managed_base,
                    true,
                    "stale worktree",
                    cx,
                )
                .await?;

                if !file_system.is_fake() {
                    prune_git_worktrees(anchor_path).await;
                }
            }
        }

        unregister_task_worktree(stale_task_id);
        log::info!("Released stale worktree of task {stale_task_id} {reason}");
        Ok(())
    };

    // `is_cleaning` is reset by `CleaningResetGuard` on every exit path,
    // including cancellation of this future mid-release.
    perform_release.await
}

/// Sweeps guards whose owning thread is still alive but has no running turn.
///
/// A turn whose driving future is dropped mid-flight can leave its id in the
/// global running-turns registry. `is_owner_alive` then reports a live session
/// forever, so the task's pool slot can never be released or evicted. When the
/// thread entity still upgrades but reports no running turn, its guards are
/// stale and can be swept.
fn sweep_guards_for_idle_threads(cx: &mut AsyncApp, current_task_id: &AgentTaskId) {
    // Collect candidates under the registry lock, then probe threads outside it,
    // because reading an entity touches the app.
    let candidates: Vec<(acp::SessionId, WeakEntity<crate::Thread>)> = {
        let reg = REGISTRY.read();
        reg.active_guards
            .iter()
            // Never sweep the current task's own guards: its turn may not have
            // started yet even though the session is live.
            .filter(|(task_id, _)| *task_id != current_task_id)
            .flat_map(|(_, guards)| guards.values())
            .filter(|owner| is_owner_alive(owner))
            .filter_map(|owner| {
                let thread = owner.thread.clone()?;
                Some((owner.thread_id.clone(), thread))
            })
            .collect()
    };

    let mut stale_threads = collections::HashSet::default();
    for (thread_id, thread) in candidates {
        // Treat an unreadable thread as running: `is_owner_alive` would already
        // report it dead, so sweeping here would be redundant.
        let turn_running = thread
            .read_with(cx, |thread, _| thread.is_turn_running())
            .unwrap_or(true);
        if !turn_running {
            stale_threads.insert(thread_id);
        }
    }

    for thread_id in stale_threads {
        log::info!("Sweeping stale session guards for idle thread {thread_id}");
        sweep_guards_for_thread(&thread_id);
    }
}

async fn acquire_task_worktree_slot(
    project: &Entity<Project>,
    repository: &Entity<Repository>,
    file_system: &Arc<dyn Fs>,
    anchor_path: &Path,
    base_dir: &Path,
    current_task_id: &AgentTaskId,
    allow_overflow: bool,
    cx: &mut AsyncApp,
) -> Result<TaskWorktreeSlotGuard> {
    let pool_key = ProjectPoolKey::new(anchor_path, file_system);
    let mut is_retry = false;
    let mut notified_guard: Option<NotifiedWaiterGuard> = None;

    loop {
        // Heal guards left behind by turn futures dropped mid-flight before
        // measuring pool occupancy, otherwise leaked sessions pin slots forever.
        sweep_guards_for_idle_threads(cx, current_task_id);

        let (limit, cleanup_enabled) = project.read_with(cx, |project, cx| {
            let settings = agent_settings::AgentSettings::get_for_project(project, cx);
            if REGISTRY.read().retention_timeout.is_none() {
                set_task_worktree_retention_timeout(Some(
                    settings.task_worktree_retention_timeout_seconds,
                ));
            }
            (settings.task_worktree_limit, settings.cleanup)
        });

        let mut snapshotted_ids = collections::HashSet::default();
        let entries: Vec<(
            AgentTaskId,
            PathBuf,
            WorktreeReleaseSafety,
            Option<std::time::Instant>,
        )> = {
            let reg = REGISTRY.read();
            reg.entries
                .iter()
                .filter(|(_, state)| {
                    state.pool_key.as_ref() == Some(&pool_key)
                        && (state.worktree_path.as_os_str().is_empty()
                            || state.worktree_path.starts_with(&base_dir))
                })
                .map(|(id, state)| {
                    snapshotted_ids.insert(id.clone());
                    let active = reg.live_active_sessions_count(id);
                    let safety = worktree_release_safety_for_state(id, state, active, &reg);
                    (
                        id.clone(),
                        state.worktree_path.clone(),
                        safety,
                        state.last_session_ended_at,
                    )
                })
                .collect()
        };

        let mut confirmed_existing_ids = collections::HashSet::default();
        let mut candidates = Vec::new();
        for (id, path, safety, last_session_ended_at) in &entries {
            if id == current_task_id {
                continue;
            }
            if !path.as_os_str().is_empty() && file_system.is_dir(path).await {
                confirmed_existing_ids.insert(id.clone());
                if cleanup_enabled && safety.is_eviction_safe() {
                    candidates.push((id.clone(), path.clone(), *last_session_ended_at));
                }
            }
        }

        let holder_info: Vec<(AgentTaskId, &'static str)> = entries
            .iter()
            .filter(|(id, _, _, _)| id != current_task_id && confirmed_existing_ids.contains(id))
            .map(|(id, _, safety, _)| {
                let reason = match safety {
                    WorktreeReleaseSafety::ActiveSession => "active session",
                    WorktreeReleaseSafety::CommitError => "commit error",
                    WorktreeReleaseSafety::MergeConflict => "merge conflict",
                    WorktreeReleaseSafety::Retained => "retained",
                    WorktreeReleaseSafety::Safe => "other",
                };
                (id.clone(), reason)
            })
            .collect();

        // Re-validate existing worktrees and in-flight count under lock to prevent over-limit races.
        let slot_allocated = {
            let reg = REGISTRY.read();
            let mut in_flight_map = IN_FLIGHT_CREATIONS.lock();
            let confirmed_count = confirmed_existing_ids
                .iter()
                .filter(|id| reg.entries.contains_key(*id))
                .count();
            let newly_registered = reg
                .entries
                .iter()
                .filter(|(id, state)| {
                    !snapshotted_ids.contains(id)
                        && state.pool_key.as_ref() == Some(&pool_key)
                        && !state.worktree_path.as_os_str().is_empty()
                })
                .count();
            let in_flight = in_flight_map.get(&pool_key).copied().unwrap_or(0);
            if confirmed_count + newly_registered + in_flight < limit {
                *in_flight_map.entry(pool_key.clone()).or_insert(0) += 1;
                true
            } else {
                false
            }
        };

        if slot_allocated {
            drop(notified_guard);
            return Ok(TaskWorktreeSlotGuard::new(pool_key));
        }

        candidates.sort_by(|a, b| match (a.2, b.2) {
            (Some(time_a), Some(time_b)) => time_a.cmp(&time_b),
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        });

        let mut evicted = false;
        for (candidate_id, candidate_path, _) in candidates {
            log::info!("LRU eviction attempting release of worktree for task {candidate_id}");
            let evict_result = release_stale_task_worktree(
                project,
                repository,
                file_system,
                anchor_path,
                &candidate_id,
                &candidate_path,
                "due to LRU pool limit",
                false,
                cx,
            )
            .await;

            match evict_result {
                Ok(()) => {
                    confirmed_existing_ids.remove(&candidate_id);
                    let allocated_after_evict = {
                        let reg = REGISTRY.read();
                        let mut in_flight_map = IN_FLIGHT_CREATIONS.lock();
                        let confirmed_count = confirmed_existing_ids
                            .iter()
                            .filter(|id| reg.entries.contains_key(*id))
                            .count();
                        let newly_registered = reg
                            .entries
                            .iter()
                            .filter(|(id, state)| {
                                !snapshotted_ids.contains(id)
                                    && state.pool_key.as_ref() == Some(&pool_key)
                                    && !state.worktree_path.as_os_str().is_empty()
                            })
                            .count();
                        let in_flight = in_flight_map.get(&pool_key).copied().unwrap_or(0);
                        if confirmed_count + newly_registered + in_flight < limit {
                            *in_flight_map.entry(pool_key.clone()).or_insert(0) += 1;
                            true
                        } else {
                            false
                        }
                    };
                    if allocated_after_evict {
                        evicted = true;
                        break;
                    }
                }
                Err(err) => {
                    log::warn!(
                        "LRU eviction: failed to salvage/release worktree for task {candidate_id}: {err:#}; skipping"
                    );
                }
            }
        }

        if evicted {
            drop(notified_guard);
            return Ok(TaskWorktreeSlotGuard::new(pool_key));
        }

        if allow_overflow {
            drop(notified_guard);
            {
                let mut in_flight_map = IN_FLIGHT_CREATIONS.lock();
                *in_flight_map.entry(pool_key.clone()).or_insert(0) += 1;
            }
            return Ok(TaskWorktreeSlotGuard::new(pool_key));
        }

        drop(notified_guard.take());

        let (sender, receiver) = futures::channel::oneshot::channel();
        {
            let mut all_waiters = TASK_WORKTREE_WAITING_CREATIONS.lock();
            let waiters = all_waiters.entry(pool_key.clone()).or_default();
            if is_retry {
                waiters.push_front(sender);
            } else {
                waiters.push_back(sender);
            }
        }
        is_retry = true;

        let mut receiver = receiver.fuse();
        let mut timer = cx.background_executor().timer(DEFAULT_SLOT_TIMEOUT).fuse();

        let slot_available = futures::select! {
            _ = receiver => true,
            _ = timer => false,
        };

        if !slot_available {
            {
                let mut all_waiters = TASK_WORKTREE_WAITING_CREATIONS.lock();
                if let Some(waiters) = all_waiters.get_mut(&pool_key) {
                    waiters.retain(|sender| !sender.is_canceled());
                    if waiters.is_empty() {
                        all_waiters.remove(&pool_key);
                    }
                }
            }

            unregister_subagent_session(current_task_id);
            {
                let mut reg = REGISTRY.write();
                reg.active_guards.remove(current_task_id);
                reg.entries.remove(current_task_id);
            }

            let mut holder_descriptions: Vec<String> = holder_info
                .iter()
                .map(|(id, reason)| format!("{id} ({reason})"))
                .collect();
            holder_descriptions.sort();
            let holders_summary = if holder_descriptions.is_empty() {
                "none".to_string()
            } else {
                holder_descriptions.join(", ")
            };

            anyhow::bail!(
                "timed out waiting for task worktree slot after 45s (pool limit: {limit}, holders: [{holders_summary}]); consider increasing `task_worktree_limit` setting"
            );
        }

        notified_guard = Some(NotifiedWaiterGuard::new(pool_key.clone()));
    }
}

pub fn register_task_worktree(task_id: &AgentTaskId, worktree_path: PathBuf) {
    register_task_worktree_policy(task_id, worktree_path, None, None, None, None);
}

fn finish_slot_and_register_policy(
    guard: Option<TaskWorktreeSlotGuard>,
    task_id: &AgentTaskId,
    worktree_path: PathBuf,
    goal_branch: Option<String>,
    base_ref: Option<String>,
    base_sha: Option<String>,
    checkout_target: Option<String>,
    pool_key: Option<ProjectPoolKey>,
    write_scopes: Option<Vec<String>>,
) {
    let mut reg = REGISTRY.write();
    let mut in_flight = IN_FLIGHT_CREATIONS.lock();

    if let Some(mut guard) = guard {
        guard.active = false;
        if let Some(count) = in_flight.get_mut(&guard.pool_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                in_flight.remove(&guard.pool_key);
            }
        }
    }

    let has_active = reg.has_active_session(task_id);
    let initial_ended_at = if has_active {
        None
    } else {
        Some(std::time::Instant::now())
    };
    let session_from_map = reg.task_sessions.get(task_id).cloned();
    let entry = reg.entries.entry(task_id.clone()).or_default();
    let preserved_pool_key = pool_key.or_else(|| {
        if entry.worktree_path == worktree_path {
            entry.pool_key.clone()
        } else {
            None
        }
    });
    let preserved_session_id = entry.session_id.clone().or(session_from_map);
    let preserved_write_scopes = match write_scopes {
        Some(scopes) if !scopes.is_empty() => scopes,
        Some(scopes) => {
            if entry.write_scopes.is_empty() {
                scopes
            } else {
                entry.write_scopes.clone()
            }
        }
        None => entry.write_scopes.clone(),
    };
    *entry = TaskWorktreeState {
        worktree_path,
        commit_error: None,
        cleanup_error: None,
        is_terminal: false,
        terminal_at: None,
        goal_branch,
        base_ref,
        base_sha,
        merge_conflict: None,
        changed_files: Vec::new(),
        isolation_details: None,
        checkout_target,
        last_session_ended_at: initial_ended_at,
        pool_key: preserved_pool_key,
        slot_notified: false,
        is_cleaning: false,
        session_id: preserved_session_id,
        write_scopes: preserved_write_scopes,
    };
}

pub fn register_task_worktree_policy(
    task_id: &AgentTaskId,
    worktree_path: PathBuf,
    goal_branch: Option<String>,
    base_ref: Option<String>,
    base_sha: Option<String>,
    checkout_target: Option<String>,
) {
    register_task_worktree_policy_with_scopes(
        task_id,
        worktree_path,
        goal_branch,
        base_ref,
        base_sha,
        checkout_target,
        None,
    );
}

pub fn register_task_worktree_policy_with_scopes(
    task_id: &AgentTaskId,
    worktree_path: PathBuf,
    goal_branch: Option<String>,
    base_ref: Option<String>,
    base_sha: Option<String>,
    checkout_target: Option<String>,
    write_scopes: Option<Vec<String>>,
) {
    finish_slot_and_register_policy(
        None,
        task_id,
        worktree_path,
        goal_branch,
        base_ref,
        base_sha,
        checkout_target,
        None,
        write_scopes,
    );
}

pub fn claim_branch_or_error(
    branch: &str,
    task_id: &AgentTaskId,
    checkout_target: Option<String>,
) -> Result<()> {
    let mut reg = REGISTRY.write();
    let active_sessions = reg.live_active_sessions_count(task_id);
    if active_sessions > 1 {
        anyhow::bail!(
            "task {task_id} already has an active session; wait for it to finish or resume via session_id later"
        );
    }
    for (other_task_id, entry) in &reg.entries {
        if other_task_id != task_id {
            let occupied = entry.checked_out_branch(other_task_id);
            if occupied == branch {
                let active = reg.live_active_sessions_count(other_task_id);
                let safety = worktree_release_safety_for_state(other_task_id, entry, active, &reg);
                match safety {
                    WorktreeReleaseSafety::ActiveSession => {
                        anyhow::bail!(
                            "branch {branch} is checked out by task {other_task_id}; serialize or use on_branch after it completes"
                        );
                    }
                    WorktreeReleaseSafety::Retained => {
                        let reason = reg
                            .retention_reason(other_task_id)
                            .unwrap_or_else(|| "retained".to_string());
                        anyhow::bail!(
                            "cannot release worktree for task {other_task_id} holding branch {branch}: worktree is retained ({reason})"
                        );
                    }
                    WorktreeReleaseSafety::CommitError => {
                        let err = entry.commit_error.as_deref().unwrap_or("unknown error");
                        anyhow::bail!(
                            "cannot release worktree for task {other_task_id} holding branch {branch} due to unrecovered commit error: {err}; inspect or resolve that worktree manually"
                        );
                    }
                    WorktreeReleaseSafety::MergeConflict | WorktreeReleaseSafety::Safe => {
                        // Allowed per design B7: merge conflicts are safe to take over at claim-time.
                    }
                }
            }
        }
    }
    let initial_ended_at = if active_sessions == 0 {
        Some(std::time::Instant::now())
    } else {
        None
    };
    let session_from_map = reg.task_sessions.get(task_id).cloned();
    let entry = reg.entries.entry(task_id.clone()).or_default();
    let preserved_session_id = entry.session_id.clone().or(session_from_map);
    let preserved_write_scopes = entry.write_scopes.clone();
    *entry = TaskWorktreeState {
        checkout_target,
        is_terminal: false,
        last_session_ended_at: initial_ended_at,
        session_id: preserved_session_id,
        write_scopes: preserved_write_scopes,
        ..Default::default()
    };
    Ok(())
}

fn stale_worktree_tasks_for_branch(
    branch: &str,
    current_task_id: &AgentTaskId,
) -> Vec<(AgentTaskId, PathBuf, WorktreeReleaseSafety, Option<String>)> {
    let reg = REGISTRY.read();
    reg.entries
        .iter()
        .filter(|(other_id, entry)| {
            *other_id != current_task_id && entry.checked_out_branch(other_id) == branch
        })
        .map(|(other_id, entry)| {
            let active = reg.live_active_sessions_count(other_id);
            let safety = worktree_release_safety_for_state(other_id, entry, active, &reg);
            (
                other_id.clone(),
                entry.worktree_path.clone(),
                safety,
                entry.commit_error.clone(),
            )
        })
        .collect()
}

pub fn record_task_title(task_id: &AgentTaskId, title: &str) {
    // Store only the first non-empty trimmed line so commit subjects stay single-line.
    if let Some(first_line) = title.lines().map(str::trim).find(|line| !line.is_empty()) {
        REGISTRY
            .write()
            .task_titles
            .insert(task_id.clone(), first_line.to_string());
    }
}

pub fn task_worktree_title(task_id: &AgentTaskId) -> Option<String> {
    REGISTRY.read().task_titles.get(task_id).cloned()
}

pub fn task_worktree_checkout_target(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.checkout_target.clone())
}

pub fn task_worktree_goal_branch(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries.get(task_id).and_then(|e| e.goal_branch.clone())
}

pub fn task_worktree_base_ref(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries.get(task_id).and_then(|e| e.base_ref.clone())
}

pub fn task_worktree_base_sha(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries.get(task_id).and_then(|e| e.base_sha.clone())
}

pub fn task_worktree_path_for_id(task_id: &AgentTaskId) -> Option<PathBuf> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .map(|e| e.worktree_path.clone())
        .filter(|p| !p.as_os_str().is_empty())
}

pub fn task_worktree_anchor_path(task_worktree: &Path) -> Option<PathBuf> {
    let reg = REGISTRY.read();
    reg.entries.values().find_map(|state| {
        if state.worktree_path == task_worktree {
            state.pool_key.as_ref().map(|key| key.anchor_path.clone())
        } else {
            None
        }
    })
}

pub fn register_task_session(task_id: &AgentTaskId, session_id: String) {
    let mut reg = REGISTRY.write();
    reg.task_sessions
        .insert(task_id.clone(), session_id.clone());
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.session_id = Some(session_id);
    } else {
        reg.entries.insert(
            task_id.clone(),
            TaskWorktreeState {
                session_id: Some(session_id),
                ..Default::default()
            },
        );
    }
}

pub fn task_session_id_for_id(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.session_id.clone())
        .or_else(|| reg.task_sessions.get(task_id).cloned())
}

pub fn task_id_for_session_id(session_id: &str) -> Option<AgentTaskId> {
    let reg = REGISTRY.read();
    for (task_id, entry) in &reg.entries {
        if entry.session_id.as_deref() == Some(session_id) {
            return Some(task_id.clone());
        }
    }
    for (task_id, sess) in &reg.task_sessions {
        if sess == session_id {
            return Some(task_id.clone());
        }
    }
    None
}

pub fn record_task_worktree_changed_files(task_id: &AgentTaskId, files: Vec<String>) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.changed_files = files;
    }
}

pub fn task_worktree_changed_files(task_id: &AgentTaskId) -> Vec<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .map(|e| e.changed_files.clone())
        .unwrap_or_default()
}

pub fn task_worktree_write_scopes(task_id: &AgentTaskId) -> Vec<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .map(|e| e.write_scopes.clone())
        .unwrap_or_default()
}

pub fn record_task_worktree_write_scopes(task_id: &AgentTaskId, scopes: Vec<String>) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.write_scopes = scopes;
    }
}

pub fn record_task_worktree_merge_conflict(task_id: &AgentTaskId, conflict: Vec<String>) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.merge_conflict = Some(conflict);
    } else {
        reg.entries.insert(
            task_id.clone(),
            TaskWorktreeState {
                merge_conflict: Some(conflict),
                ..Default::default()
            },
        );
    }
}

pub fn clear_task_worktree_merge_conflict(task_id: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.merge_conflict = None;
    }
}

pub fn task_worktree_merge_conflict(task_id: &AgentTaskId) -> Option<Vec<String>> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.merge_conflict.clone())
}

pub fn record_task_worktree_isolation_details(
    task_id: &AgentTaskId,
    details: SubagentIsolationDetails,
) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.isolation_details = Some(details);
    }
}

pub fn task_worktree_isolation_details(task_id: &AgentTaskId) -> Option<SubagentIsolationDetails> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.isolation_details.clone())
}

/// Records the task ref artifact for a task branch.
///
/// `TaskRefArtifact.head_sha` is the sha published for `agent-task/{task_id}`,
/// so an `on_branch` checkout of that branch must land exactly on it. The
/// record survives worktree release so a later checkout can be verified.
pub fn record_task_ref_artifact(task_id: &AgentTaskId, artifact: TaskRefArtifact) {
    let mut reg = REGISTRY.write();
    reg.task_ref_artifacts.insert(task_id.clone(), artifact);
}

/// Returns the recorded task ref artifact for a task, when known.
pub fn task_ref_artifact(task_id: &AgentTaskId) -> Option<TaskRefArtifact> {
    let reg = REGISTRY.read();
    reg.task_ref_artifacts.get(task_id).cloned()
}

/// Returns the sha recorded in the task ref artifact for a task, when known.
pub fn task_contracted_sha(task_id: &AgentTaskId) -> Option<String> {
    task_ref_artifact(task_id).and_then(|artifact| artifact.head_sha)
}

#[cfg(any(test, feature = "test-support"))]
pub fn store_goal_files(goal_id: &str, files: HashMap<PathBuf, Vec<u8>>) {
    let mut reg = REGISTRY.write();
    let entry = reg.goal_files.entry(goal_id.to_string()).or_default();
    for (path, content) in files {
        entry.insert(path, content);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn get_goal_files(goal_id: &str) -> HashMap<PathBuf, Vec<u8>> {
    let reg = REGISTRY.read();
    reg.goal_files.get(goal_id).cloned().unwrap_or_default()
}

#[cfg(any(test, feature = "test-support"))]
pub fn record_task_recorded_files(task_id: &AgentTaskId, files: HashMap<PathBuf, Vec<u8>>) {
    let mut reg = REGISTRY.write();
    let entry = reg.task_files.entry(task_id.clone()).or_default();
    for (path, content) in files {
        entry.insert(path, content);
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn get_task_recorded_files(task_id: &AgentTaskId) -> HashMap<PathBuf, Vec<u8>> {
    let reg = REGISTRY.read();
    reg.task_files.get(task_id).cloned().unwrap_or_default()
}

#[cfg(test)]
pub fn get_goal_history_entries(goal_id: &str) -> Vec<(String, AgentTaskId, Vec<String>)> {
    let reg = REGISTRY.read();
    reg.goal_history
        .get(goal_id)
        .map(|entries| {
            entries
                .iter()
                .map(|e| {
                    (
                        e.commit_sha.clone(),
                        e.task_id.clone(),
                        e.changed_files.clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn record_goal_merge_entry(goal_id: &str, entry: GoalMergeEntry) {
    let mut reg = REGISTRY.write();
    reg.goal_history
        .entry(goal_id.to_string())
        .or_default()
        .push(entry);
}

#[cfg(any(test, feature = "test-support"))]
fn get_goal_changed_files_since(goal_id: &str, base_sha: Option<&str>) -> HashSet<String> {
    let reg = REGISTRY.read();
    let mut result = HashSet::new();
    if let Some(history) = reg.goal_history.get(goal_id) {
        let mut include = base_sha.is_none();
        for entry in history {
            if !include {
                if entry.commit_sha == base_sha.unwrap_or_default() {
                    include = true;
                    continue;
                }
            }
            if include {
                for f in &entry.changed_files {
                    result.insert(f.clone());
                }
            }
        }
        if !include {
            for entry in history {
                for f in &entry.changed_files {
                    result.insert(f.clone());
                }
            }
        }
    }
    result
}

pub fn unregister_task_worktree(task_id: &AgentTaskId) {
    clear_task_lsp_suppressed(task_id);
    let mut reg = REGISTRY.write();
    let entry = reg.entries.remove(task_id);
    reg.active_guards.remove(task_id);
    let mut project_worktrees = PROJECT_TASK_WORKTREES.write();
    for map in project_worktrees.values_mut() {
        map.remove(task_id);
    }
    drop(reg);
    drop(project_worktrees);
    {
        let mut contexts = TASK_WORKTREE_CONTEXTS.write();
        contexts.retain(|path, _| !path.to_string_lossy().contains(task_id.as_str()));
    }
    if let Some(pool_key) = entry.and_then(|e| e.pool_key) {
        let already_in_flight = {
            let notified = NOTIFIED_WAITERS.lock();
            notified.get(&pool_key).copied().unwrap_or(0)
        };
        if already_in_flight == 0 {
            notify_task_worktree_slot_available_for_pool(&pool_key);
        }
    } else {
        notify_task_worktree_slot_available();
    }
}

pub fn record_task_worktree_commit_error(task_id: &AgentTaskId, error: String) {
    if !is_non_empty_error(&error) {
        clear_task_worktree_commit_error(task_id);
        return;
    }
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.commit_error = Some(error);
    } else {
        reg.entries.insert(
            task_id.clone(),
            TaskWorktreeState {
                commit_error: Some(error),
                ..Default::default()
            },
        );
    }
}

pub fn clear_task_worktree_commit_error(task_id: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.commit_error = None;
    }
}

pub fn task_worktree_commit_error(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.commit_error.clone())
        .filter(|e| is_non_empty_error(e))
}

pub fn record_task_worktree_cleanup_error(task_id: &AgentTaskId, error: String) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.cleanup_error = Some(error);
    } else {
        reg.entries.insert(
            task_id.clone(),
            TaskWorktreeState {
                cleanup_error: Some(error),
                ..Default::default()
            },
        );
    }
}

pub fn clear_task_worktree_cleanup_error(task_id: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.cleanup_error = None;
    }
}

pub fn task_worktree_cleanup_error(task_id: &AgentTaskId) -> Option<String> {
    let reg = REGISTRY.read();
    reg.entries
        .get(task_id)
        .and_then(|e| e.cleanup_error.clone())
}

pub fn mark_task_terminal(task_id: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    let now = std::time::Instant::now();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.is_terminal = true;
        if entry.terminal_at.is_none() {
            entry.terminal_at = Some(now);
        }
    } else {
        reg.entries.insert(
            task_id.clone(),
            TaskWorktreeState {
                is_terminal: true,
                terminal_at: Some(now),
                ..Default::default()
            },
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_task_terminal_at(task_id: &AgentTaskId, terminal_at: Option<std::time::Instant>) {
    let mut reg = REGISTRY.write();
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.terminal_at = terminal_at;
    }
}

pub fn is_task_terminal(task_id: &AgentTaskId) -> bool {
    let reg = REGISTRY.read();
    reg.entries.get(task_id).map_or(false, |e| e.is_terminal)
}

static NEXT_GUARD_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct SubagentSessionGuardId(usize);

#[derive(Clone, Debug)]
pub struct SubagentSessionOwner {
    pub thread_id: acp::SessionId,
    pub tool_use_id: LanguageModelToolUseId,
    pub thread: Option<WeakEntity<crate::Thread>>,
    #[cfg(any(test, feature = "test-support"))]
    pub is_test_live: bool,
}

pub fn is_owner_alive(owner: &SubagentSessionOwner) -> bool {
    if let Some(ref thread) = owner.thread {
        if thread.upgrade().is_none() {
            return false;
        }
        crate::thread::is_thread_turn_running(&owner.thread_id)
    } else {
        #[cfg(any(test, feature = "test-support"))]
        {
            owner.is_test_live || crate::thread::is_thread_turn_running(&owner.thread_id)
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            crate::thread::is_thread_turn_running(&owner.thread_id)
        }
    }
}

pub struct SubagentSessionGuard {
    task_id: AgentTaskId,
    guard_id: SubagentSessionGuardId,
}

impl SubagentSessionGuard {
    pub fn new(task_id: AgentTaskId, owner: SubagentSessionOwner) -> Self {
        register_subagent_session_guard(&task_id, owner)
    }

    pub fn task_id(&self) -> &AgentTaskId {
        &self.task_id
    }

    pub fn id(&self) -> SubagentSessionGuardId {
        self.guard_id
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new(task_id: AgentTaskId) -> Self {
        let owner = SubagentSessionOwner {
            thread_id: acp::SessionId::new("test-thread"),
            tool_use_id: LanguageModelToolUseId::from("test-tool-use"),
            thread: None,
            is_test_live: true,
        };
        register_subagent_session_guard(&task_id, owner)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn test_new_stale(task_id: AgentTaskId) -> Self {
        let owner = SubagentSessionOwner {
            thread_id: acp::SessionId::new("test-stale-thread"),
            tool_use_id: LanguageModelToolUseId::from("test-stale-tool-use"),
            thread: None,
            is_test_live: false,
        };
        register_subagent_session_guard(&task_id, owner)
    }
}

impl Drop for SubagentSessionGuard {
    fn drop(&mut self) {
        unregister_subagent_session_guard(&self.task_id, self.guard_id);
    }
}

pub fn register_subagent_session_guard(
    task_id: &AgentTaskId,
    owner: SubagentSessionOwner,
) -> SubagentSessionGuard {
    let guard_id =
        SubagentSessionGuardId(NEXT_GUARD_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let mut reg = REGISTRY.write();
    let guards = reg.active_guards.entry(task_id.clone()).or_default();
    guards.insert(guard_id, owner);
    if let Some(entry) = reg.entries.get_mut(task_id) {
        entry.last_session_ended_at = None;
        entry.slot_notified = false;
    }
    SubagentSessionGuard {
        task_id: task_id.clone(),
        guard_id,
    }
}

pub fn unregister_subagent_session_guard(task_id: &AgentTaskId, guard_id: SubagentSessionGuardId) {
    let mut reg = REGISTRY.write();
    let mut session_ended = false;
    let mut pool_key = None;
    let (live_count, is_empty) = if let Some(guards) = reg.active_guards.get_mut(task_id) {
        guards.remove(&guard_id);
        (
            guards.values().filter(|o| is_owner_alive(o)).count(),
            guards.is_empty(),
        )
    } else {
        (0, false)
    };
    if is_empty {
        reg.active_guards.remove(task_id);
    }
    if live_count == 0 {
        if let Some(entry) = reg.entries.get_mut(task_id) {
            entry.last_session_ended_at = Some(std::time::Instant::now());
            session_ended = true;
            pool_key = entry.pool_key.clone();
        }
    }
    drop(reg);

    if session_ended {
        if let Some(pool_key) = pool_key {
            let already_in_flight = {
                let notified = NOTIFIED_WAITERS.lock();
                notified.get(&pool_key).copied().unwrap_or(0)
            };
            if already_in_flight == 0 {
                notify_task_worktree_slot_available_for_pool(&pool_key);
            }
        } else {
            notify_task_worktree_slot_available();
        }
    }
}

pub fn sweep_guards_for_thread(thread_id: &acp::SessionId) {
    let mut reg = REGISTRY.write();
    let mut ended_pools = Vec::new();
    let mut tasks_to_clean = Vec::new();
    let mut ended_tasks = Vec::new();

    for (task_id, guards) in reg.active_guards.iter_mut() {
        let before_live = guards.values().filter(|o| is_owner_alive(o)).count();
        guards.retain(|_, owner| owner.thread_id != *thread_id);
        let after_live = guards.values().filter(|o| is_owner_alive(o)).count();

        if before_live > 0 && after_live == 0 {
            ended_tasks.push(task_id.clone());
        }
        if guards.is_empty() {
            tasks_to_clean.push(task_id.clone());
        }
    }

    for task_id in tasks_to_clean {
        reg.active_guards.remove(&task_id);
    }

    for task_id in ended_tasks {
        if let Some(entry) = reg.entries.get_mut(&task_id) {
            entry.last_session_ended_at = Some(std::time::Instant::now());
            if let Some(ref pk) = entry.pool_key {
                ended_pools.push(pk.clone());
            }
        }
    }

    drop(reg);

    for pool_key in ended_pools {
        let already_in_flight = {
            let notified = NOTIFIED_WAITERS.lock();
            notified.get(&pool_key).copied().unwrap_or(0)
        };
        if already_in_flight == 0 {
            notify_task_worktree_slot_available_for_pool(&pool_key);
        }
    }
}

pub fn sweep_guards_for_tool_use(thread_id: &acp::SessionId, tool_use_id: &LanguageModelToolUseId) {
    let mut reg = REGISTRY.write();
    let mut ended_pools = Vec::new();
    let mut tasks_to_clean = Vec::new();
    let mut ended_tasks = Vec::new();

    for (task_id, guards) in reg.active_guards.iter_mut() {
        let before_live = guards.values().filter(|o| is_owner_alive(o)).count();
        guards.retain(|_, owner| {
            !(owner.thread_id == *thread_id && owner.tool_use_id == *tool_use_id)
        });
        let after_live = guards.values().filter(|o| is_owner_alive(o)).count();

        if before_live > 0 && after_live == 0 {
            ended_tasks.push(task_id.clone());
        }
        if guards.is_empty() {
            tasks_to_clean.push(task_id.clone());
        }
    }

    for task_id in tasks_to_clean {
        reg.active_guards.remove(&task_id);
    }

    for task_id in ended_tasks {
        if let Some(entry) = reg.entries.get_mut(&task_id) {
            entry.last_session_ended_at = Some(std::time::Instant::now());
            if let Some(ref pk) = entry.pool_key {
                ended_pools.push(pk.clone());
            }
        }
    }

    drop(reg);

    for pool_key in ended_pools {
        let already_in_flight = {
            let notified = NOTIFIED_WAITERS.lock();
            notified.get(&pool_key).copied().unwrap_or(0)
        };
        if already_in_flight == 0 {
            notify_task_worktree_slot_available_for_pool(&pool_key);
        }
    }
}

pub fn register_subagent_session(task_id: &AgentTaskId) {
    let owner = SubagentSessionOwner {
        thread_id: acp::SessionId::new("legacy-test-thread"),
        tool_use_id: LanguageModelToolUseId::from("legacy-test-tool-use"),
        thread: None,
        #[cfg(any(test, feature = "test-support"))]
        is_test_live: true,
    };
    register_subagent_session_guard(task_id, owner);
}

pub fn unregister_subagent_session(task_id: &AgentTaskId) {
    let mut reg = REGISTRY.write();
    let mut session_ended = false;
    let mut pool_key = None;
    let (live_count, is_empty) = if let Some(guards) = reg.active_guards.get_mut(task_id) {
        if let Some(&guard_id) = guards.keys().next() {
            guards.remove(&guard_id);
        }
        (
            guards.values().filter(|o| is_owner_alive(o)).count(),
            guards.is_empty(),
        )
    } else {
        (0, false)
    };
    if is_empty {
        reg.active_guards.remove(task_id);
    }
    if live_count == 0 {
        if let Some(entry) = reg.entries.get_mut(task_id) {
            entry.last_session_ended_at = Some(std::time::Instant::now());
            session_ended = true;
            pool_key = entry.pool_key.clone();
        }
    }
    drop(reg);

    if session_ended {
        if let Some(pool_key) = pool_key {
            let already_in_flight = {
                let notified = NOTIFIED_WAITERS.lock();
                notified.get(&pool_key).copied().unwrap_or(0)
            };
            if already_in_flight == 0 {
                notify_task_worktree_slot_available_for_pool(&pool_key);
            }
        } else {
            notify_task_worktree_slot_available();
        }
    }
}

pub fn has_active_subagent_session(task_id: &AgentTaskId) -> bool {
    let reg = REGISTRY.read();
    reg.has_active_session(task_id)
}

#[cfg(any(test, feature = "test-support"))]
pub fn active_guards_count(task_id: &AgentTaskId) -> usize {
    let reg = REGISTRY.read();
    reg.active_guards.get(task_id).map_or(0, |m| m.len())
}

fn remove_task_worktree_internal(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    force: bool,
    cx: &mut App,
) -> Task<Result<()>> {
    let task_id = task_id.clone();
    if !force {
        if let Some(reason) = task_worktree_retention_reason(&task_id) {
            return Task::ready(Err(anyhow::anyhow!(
                "cannot remove worktree for task {task_id}: worktree is retained ({reason})"
            )));
        }
    }
    cx.spawn(async move |cx| {
        let (repository, anchor_path, workspace_root, path_style, worktree_setting, file_system) =
            project
                .update(cx, |project, cx| {
                    anyhow::Ok(task_worktree_context_for_task(project, &task_id, cx))
                })??;
        let (_, rederived_path) = canonical_placement(
            &file_system,
            &workspace_root,
            &anchor_path,
            &worktree_setting,
            path_style,
            &task_id,
        )
        .await?;
        // Prefer the path recorded at creation: it is canonical (creation
        // canonicalized the anchor and base) and survives a symlinked prefix.
        let worktree_path = task_worktree_path_for_id(&task_id).unwrap_or(rederived_path);
        let managed_base = project.read_with(cx, |project, cx| {
            derive_managed_worktree_base(project, &anchor_path, cx)
        });

        let worktree_id = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .find(|w| {
                    let w_abs = w.read(cx).abs_path();
                    w_abs.as_ref() == worktree_path
                        || util::paths::normalize_lexically(w_abs.as_ref())
                            .ok()
                            .as_deref()
                            == util::paths::normalize_lexically(&worktree_path)
                                .ok()
                                .as_deref()
                })
                .map(|w| w.read(cx).id())
        });
        {
            let mut project_worktrees = PROJECT_TASK_WORKTREES.write();
            for map in project_worktrees.values_mut() {
                map.remove(&task_id);
            }
        }
        if let Some(id) = worktree_id {
            let wait = project.update(cx, |project, cx| {
                let wait = project.wait_for_worktree_release(id, cx);
                project.remove_worktree(id, cx);
                wait
            });
            wait.await.log_err();
        }

        let worktree_path = canonicalize_prefix(&file_system, &worktree_path).await;
        if file_system.is_dir(&worktree_path).await {
            remove_worktree_from_git_and_fs(
                &repository,
                &file_system,
                &worktree_path,
                &anchor_path,
                managed_base,
                force,
                "task worktree",
                cx,
            )
            .await?;
        }

        Ok(())
    })
}

pub fn remove_task_worktree(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    cx: &mut App,
) -> Task<Result<()>> {
    if let Some(reason) = task_worktree_retention_reason(task_id) {
        return Task::ready(Err(anyhow::anyhow!(
            "cannot remove worktree for task {task_id}: worktree is retained ({reason})"
        )));
    }
    clear_task_worktree_commit_error(task_id);
    clear_task_worktree_cleanup_error(task_id);
    clear_task_worktree_merge_conflict(task_id);
    let task_id_clone = task_id.clone();
    let task = remove_task_worktree_internal(project, task_id, true, cx);
    cx.spawn(async move |_cx| {
        task.await?;
        unregister_task_worktree(&task_id_clone);
        Ok(())
    })
}

async fn prune_git_worktrees(anchor_path: &std::path::Path) {
    if anchor_path.is_relative() || !anchor_path.exists() {
        return;
    }
    if let Some(git_binary) = system_git_binary() {
        let mut command = util::command::new_command(git_binary);
        command.args(["worktree", "prune"]);
        command.current_dir(anchor_path);
        match command.output().await {
            Ok(output) if !output.status.success() => {
                log::warn!(
                    "git worktree prune failed in {}: {}",
                    anchor_path.display(),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            Err(error) => {
                log::warn!(
                    "failed to execute git worktree prune in {}: {error}",
                    anchor_path.display()
                );
            }
            _ => {}
        }
    }
}

pub fn remove_orphan_worktree(
    project: Entity<Project>,
    task_id: Option<&AgentTaskId>,
    path: std::path::PathBuf,
    cx: &mut App,
) -> Task<Result<()>> {
    let task_id = task_id.cloned();
    cx.spawn(async move |cx| {
        let (repository, anchor_path, _workspace_root, _path_style, _worktree_setting, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(match task_id.as_ref() {
                    Some(task_id) => task_worktree_context_for_task(project, task_id, cx),
                    None => worktree_context_for_repository(
                        project,
                        repository_for_worktree_path(project, &path, cx),
                        cx,
                    ),
                })
            })??;
        if file_system.is_dir(&path).await {
            let managed_base = project.read_with(cx, |project, cx| {
                derive_managed_worktree_base(project, &anchor_path, cx)
            });
            let remove_task = repository.update(cx, |repository, _| {
                repository.remove_worktree_with_managed_base(path.clone(), true, managed_base)
            });
            let git_remove_result = match remove_task.await {
                Ok(inner_result) => inner_result,
                Err(canceled) => Err(anyhow::anyhow!("remove_worktree task canceled: {canceled}")),
            };

            let directory_still_exists = file_system.is_dir(&path).await;
            if let Err(git_error) = git_remove_result {
                log::warn!(
                    "git remove_worktree for orphan at {} failed: {git_error:#}; attempting fallback filesystem removal",
                    path.display()
                );
                if directory_still_exists {
                    file_system
                        .remove_dir(
                            &path,
                            fs::RemoveOptions {
                                recursive: true,
                                ignore_if_not_exists: true,
                            },
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "failed to remove orphan worktree directory at {}: git remove failed ({:#}) and filesystem removal failed",
                                path.display(),
                                git_error
                            )
                        })?;

                    prune_git_worktrees(&anchor_path).await;
                }
            } else if directory_still_exists {
                file_system
                    .remove_dir(
                        &path,
                        fs::RemoveOptions {
                            recursive: true,
                            ignore_if_not_exists: true,
                        },
                    )
                    .await
                    .with_context(|| {
                        format!(
                            "failed to remove orphan worktree directory at {}",
                            path.display()
                        )
                    })?;

                prune_git_worktrees(&anchor_path).await;
            }
        }

        let worktree_id = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .find(|w| {
                    let w_abs = w.read(cx).abs_path();
                    w_abs.as_ref() == path
                        || util::paths::normalize_lexically(w_abs.as_ref())
                            .ok()
                            .as_deref()
                            == util::paths::normalize_lexically(&path).ok().as_deref()
                })
                .map(|w| w.read(cx).id())
        });
        if let Some(id) = worktree_id {
            project.update(cx, |project, cx| {
                project.remove_worktree(id, cx);
            });
        }

        Ok(())
    })
}

pub fn auto_cleanup_task_worktree(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    cx: &mut App,
) -> Task<Result<bool>> {
    let cleanup_enabled = project.read_with(cx, |project, cx| {
        let s = agent_settings::AgentSettings::get_for_project(project, cx);
        s.task_lifecycle_mode != agent_settings::TaskLifecycleMode::Agent && s.cleanup
    });
    if !cleanup_enabled {
        return Task::ready(Ok(false));
    }

    if REGISTRY.read().retention_timeout.is_none() {
        let retention_timeout = project.read_with(cx, |project, cx| {
            agent_settings::AgentSettings::get_for_project(project, cx)
                .task_worktree_retention_timeout_seconds
        });
        set_task_worktree_retention_timeout(Some(retention_timeout));
    }

    if task_worktree_path_for_id(task_id).is_none() {
        return Task::ready(Ok(false));
    }

    if let Some(err) = task_worktree_commit_error(task_id) {
        log::info!("Safeguard: retaining worktree for {task_id} due to commit error: {err}");
        return Task::ready(Ok(false));
    }

    if let Some(conflicts) = task_worktree_merge_conflict(task_id) {
        log::info!(
            "Safeguard: retaining worktree for {task_id} due to merge conflict: {conflicts:?}"
        );
        return Task::ready(Ok(false));
    }

    if has_active_subagent_session(task_id) {
        log::info!("Safeguard: retaining worktree for {task_id} due to active subagent session");
        return Task::ready(Ok(false));
    }

    if let Some(reason) = task_worktree_retention_reason(task_id) {
        log::info!("Safeguard: retaining worktree for {task_id} due to retention reason: {reason}");
        return Task::ready(Ok(false));
    }

    {
        let mut reg = REGISTRY.write();
        if let Some(entry) = reg.entries.get_mut(task_id) {
            if entry.is_cleaning {
                return Task::ready(Ok(false));
            }
            entry.is_cleaning = true;
        }
    }

    let task_id_clone = task_id.clone();
    cx.spawn(async move |cx| {
        let (repository, anchor_path, _workspace_root, _path_style, _worktree_setting, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(task_worktree_context_for_task(project, &task_id_clone, cx))
            })??;
        let worktree_path =
            task_worktree_path_for_id(&task_id_clone).unwrap_or_else(|| PathBuf::new());
        if let Err(e) = release_stale_task_worktree(
            &project,
            &repository,
            &file_system,
            &anchor_path,
            &task_id_clone,
            &worktree_path,
            "auto-cleanup",
            true,
            cx,
        )
        .await
        {
            let err_msg = e.to_string();
            record_task_worktree_cleanup_error(&task_id_clone, err_msg);
            return Err(e);
        }
        log::info!("Auto-cleaned worktree for terminal task {task_id_clone}");
        Ok(true)
    })
}

pub fn startup_sweep(
    project: Entity<Project>,
    tasks: Option<&[AgentTaskSummary]>,
    cx: &mut App,
) -> Task<Result<Vec<AgentTaskId>>> {
    let Some(tasks) = tasks else {
        log::info!("Startup sweep: task status unavailable (TGS not connected), fail-open skip");
        return Task::ready(Ok(Vec::new()));
    };

    let tasks = tasks.to_vec();
    cx.spawn(async move |cx| {
        for task in &tasks {
            record_task_title(&task.id, &task.title);
        }

        // Multi-repository projects keep one anchor per repository. Start with
        // the no-hint anchor (the single-repo behaviour), then add one anchor
        // per repository containing a registry-recorded worktree. Unmatched
        // recorded paths are skipped; the task loop below still resolves them
        // through the registry. Each anchor carries its resolved repository so
        // the sweep never re-resolves the main checkout as a repo hint.
        let mut anchors: Vec<TaskWorktreeContext> = Vec::new();
        project.update(cx, |project, cx| {
            if let Ok(context) = task_worktree_context(project, None, cx) {
                anchors.push(context);
            }
            let recorded_paths: Vec<PathBuf> = {
                let reg = REGISTRY.read();
                reg.entries
                    .values()
                    .map(|entry| entry.worktree_path.clone())
                    .filter(|path| !path.as_os_str().is_empty())
                    .collect()
            };
            for path in recorded_paths {
                if let Some(repository) = repository_for_worktree_path(project, &path, cx) {
                    if let Ok(context) =
                        worktree_context_for_repository(project, Some(repository), cx)
                    {
                        if !anchors.iter().any(|existing| existing.1 == context.1) {
                            anchors.push(context);
                        }
                    }
                }
            }
        });
        if anchors.is_empty() {
            return Err(anyhow::anyhow!(NoGitRepositoryError));
        }

        let mut swept = Vec::new();
        for context in anchors {
            swept.extend(sweep_anchor(&project, context, &tasks, cx).await?);
        }
        Ok(swept)
    })
}

async fn sweep_anchor(
    project: &Entity<Project>,
    (repository, anchor_path, workspace_root, path_style, worktree_setting, file_system):
        TaskWorktreeContext,
    tasks: &[AgentTaskSummary],
    cx: &mut AsyncApp,
) -> Result<Vec<AgentTaskId>> {
    {
        let canonical_repo_base = canonical_repo_base(
            &file_system,
            &workspace_root,
            &anchor_path,
            &worktree_setting,
            path_style,
        )
        .await?;
        if !file_system.is_dir(&canonical_repo_base).await {
            return Ok(Vec::new());
        }

        let mut swept = Vec::new();
        for task in tasks {
            if !task.status.is_terminal() {
                continue;
            }

            let task_id = &task.id;

            let safety = worktree_release_safety(task_id);
            if !safety.is_eviction_safe() {
                log::info!("Startup sweep: skipping {task_id} due to release safety: {safety:?}");
                continue;
            }

            let worktree_path = match task_worktree_path_for_id(task_id) {
                Some(path) => path,
                None => {
                    let (_, path) = canonical_placement(
                        &file_system,
                        &workspace_root,
                        &anchor_path,
                        &worktree_setting,
                        path_style,
                        task_id,
                    )
                    .await?;
                    path
                }
            };
            if file_system.is_dir(&worktree_path).await {
                let remove_task = project.update(cx, |_, cx| {
                    remove_task_worktree_internal(project.clone(), task_id, false, cx)
                });
                if let Err(e) = remove_task.await {
                    log::warn!("Startup sweep: failed to remove {task_id}: {e}");
                } else {
                    unregister_task_worktree(task_id);
                    swept.push(task_id.clone());
                }
            }
        }

        let pool_key = ProjectPoolKey::new(&anchor_path, &file_system);
        let limit = project.read_with(cx, |project, cx| {
            agent_settings::AgentSettings::get_for_project(project, cx).task_worktree_limit
        });

        let mut existing_tasks = Vec::new();
        let mut seen_ids = collections::HashSet::default();

        let reg_entries: Vec<(
            AgentTaskId,
            PathBuf,
            WorktreeReleaseSafety,
            Option<std::time::Instant>,
        )> = {
            let reg = REGISTRY.read();
            reg.entries
                .iter()
                .filter(|(_, state)| state.pool_key.as_ref().map_or(true, |pk| pk == &pool_key))
                .map(|(id, state)| {
                    let active = reg.live_active_sessions_count(id);
                    let safety = worktree_release_safety_for_state(id, state, active, &reg);
                    (
                        id.clone(),
                        state.worktree_path.clone(),
                        safety,
                        state.last_session_ended_at,
                    )
                })
                .collect()
        };

        for (id, path, safety, last_session_ended_at) in reg_entries {
            if !path.as_os_str().is_empty() && file_system.is_dir(&path).await {
                seen_ids.insert(id.clone());
                existing_tasks.push((id, path, safety, last_session_ended_at));
            }
        }

        for task in tasks {
            if seen_ids.contains(&task.id) {
                continue;
            }
            if let Ok((_, worktree_path)) = canonical_placement(
                &file_system,
                &workspace_root,
                &anchor_path,
                &worktree_setting,
                path_style,
                &task.id,
            )
            .await
            {
                if file_system.is_dir(&worktree_path).await {
                    seen_ids.insert(task.id.clone());
                    let safety = worktree_release_safety(&task.id);
                    let last_ended = {
                        let mut reg = REGISTRY.write();
                        let entry = reg.entries.entry(task.id.clone()).or_default();
                        entry.pool_key = Some(pool_key.clone());
                        entry.worktree_path = worktree_path.clone();
                        entry.last_session_ended_at
                    };
                    existing_tasks.push((task.id.clone(), worktree_path, safety, last_ended));
                }
            }
        }

        if existing_tasks.len() > limit {
            let num_to_evict = existing_tasks.len() - limit;
            let mut candidates: Vec<_> = existing_tasks
                .into_iter()
                .filter(|(_, _, safety, _)| safety.is_eviction_safe())
                .collect();

            candidates.sort_by(|a, b| match (a.3, b.3) {
                (Some(time_a), Some(time_b)) => time_a.cmp(&time_b),
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            });

            let mut evicted_count = 0;
            for (candidate_id, candidate_path, _, _) in candidates {
                if evicted_count >= num_to_evict {
                    break;
                }
                log::info!("Startup sweep: LRU evicting stale worktree for task {candidate_id}");
                let evict_res = release_stale_task_worktree(
                    project,
                    &repository,
                    &file_system,
                    &anchor_path,
                    &candidate_id,
                    &candidate_path,
                    "startup sweep LRU eviction",
                    false,
                    cx,
                )
                .await;

                match evict_res {
                    Ok(()) => {
                        swept.push(candidate_id);
                        evicted_count += 1;
                    }
                    Err(err) => {
                        log::warn!(
                            "Startup sweep: failed to LRU evict worktree for task {candidate_id}: {err:#}; skipping"
                        );
                    }
                }
            }
        }

        Ok(swept)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct MergedInto {
    #[serde(rename = "ref")]
    pub target_ref: String,
    pub sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct MergeConflict {
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    NoGoal,
    FastForward { target_ref: String, sha: String },
    Merged { target_ref: String, sha: String },
    Conflict(MergeConflict),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct TaskRefArtifact {
    pub branch: String,
    pub head_sha: Option<String>,
    #[serde(default)]
    pub merged_into: Option<MergedInto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_conflict: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct SubagentIsolationDetails {
    pub mode: String,
    pub branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
    pub head_sha: Option<String>,
    pub changed_files: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_error: Option<String>,
    #[serde(default)]
    pub merged_into: Option<MergedInto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_conflict: Option<Vec<String>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct GoalRefs {
    pub goal_branch: String,
    pub goal_ref: String,
    pub base_branch: String,
    pub base_ref: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct UnmergedConflict {
    pub task_id: String,
    pub branch: String,
    pub conflict_files: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct PrProposal {
    pub title: String,
    pub body: String,
    pub source_branch: String,
    pub target_branch: String,
    pub command: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct GoalGraduationSummary {
    pub goal_id: String,
    pub goal_branch: String,
    pub base_branch: String,
    pub refs: GoalRefs,
    pub tip_sha: Option<String>,
    pub commits_count: usize,
    pub merged_tasks: Vec<String>,
    pub unmerged_conflicts: Vec<UnmergedConflict>,
    pub graduation_blocked: bool,
    pub pr_proposal: PrProposal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
pub struct GoalBranchSummary {
    pub goal_id: String,
    pub branch: String,
    pub tip_sha: Option<String>,
    pub merged_tasks_count: usize,
    pub conflicts: Option<Vec<String>>,
    pub has_conflict: bool,
}

fn is_path_in_write_scopes(path: &RepoPath, scopes: &[String]) -> bool {
    let valid_scopes: Vec<Arc<str>> = scopes
        .iter()
        .map(|scope| scope.trim())
        .filter(|scope| !scope.is_empty())
        .map(Arc::from)
        .collect();

    if valid_scopes.is_empty() {
        return false;
    }

    let Ok(write_scopes) = agent_settings::WriteScopes::new(valid_scopes) else {
        return false;
    };

    if write_scopes.is_match(path) {
        return true;
    }

    for scope in scopes {
        let trimmed_scope = scope.trim().trim_start_matches("./");
        if let Some((_root_name, relative_pattern)) = trimmed_scope.split_once('/') {
            let relative_pattern = relative_pattern.trim_matches('/');
            if !relative_pattern.is_empty() {
                if let Ok(sub_scopes) =
                    agent_settings::WriteScopes::new(vec![Arc::from(relative_pattern)])
                {
                    if sub_scopes.is_match(path) {
                        return true;
                    }
                }
            }
        }
    }

    false
}

/// Placeholder segment substituted for wildcards when turning a write-scope
/// glob into a concrete probe path.
const WRITE_SCOPE_PROBE_SEGMENT: &str = "__preflight_probe__";

fn expand_first_brace_alternative(component: &str) -> String {
    let Some(open) = component.find('{') else {
        return component.to_string();
    };
    let Some(close_offset) = component[open + 1..].find('}') else {
        return component.to_string();
    };
    let close = open + 1 + close_offset;
    let alternatives = &component[open + 1..close];
    let first = alternatives
        .split(',')
        .next()
        .unwrap_or(alternatives)
        .trim();
    format!("{}{}{}", &component[..open], first, &component[close + 1..])
}

fn literalize_scope_component(component: &str) -> String {
    let component = expand_first_brace_alternative(component);
    if !component.contains(['*', '?', '[']) {
        return component;
    }

    let mut literal = String::with_capacity(component.len());
    let mut chars = component.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => literal.push_str(WRITE_SCOPE_PROBE_SEGMENT),
            '?' => literal.push('p'),
            '[' => {
                for ch in chars.by_ref() {
                    if ch == ']' {
                        break;
                    }
                }
                literal.push_str(WRITE_SCOPE_PROBE_SEGMENT);
            }
            _ => literal.push(ch),
        }
    }
    literal
}

/// Builds a concrete path that stands in for a write-scope glob so it can be
/// matched against another scope set. Wildcards become a literal placeholder
/// segment and brace alternations use their first alternative.
fn write_scope_probe_path(scope: &str) -> Option<RepoPath> {
    let trimmed = scope
        .trim()
        .trim_start_matches("./")
        .trim_start_matches('/');
    let mut segments: Vec<String> = Vec::new();
    for segment in trimmed.split('/') {
        let segment = segment.trim();
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == "**" {
            segments.push(WRITE_SCOPE_PROBE_SEGMENT.to_string());
        } else {
            let literal = literalize_scope_component(segment);
            if !literal.is_empty() {
                segments.push(literal);
            }
        }
    }
    if segments.is_empty() {
        return None;
    }
    RepoPath::new(&segments.join("/")).ok()
}

/// True when the paths described by `scope` are writable under
/// `profile_scopes`. The check probes the scope root and one descendant, so it
/// can only report a mismatch; it never widens permissions.
fn write_scope_is_covered(scope: &str, profile_scopes: &[String]) -> bool {
    let Some(probe) = write_scope_probe_path(scope) else {
        return true;
    };
    let patterns: Vec<Arc<str>> = profile_scopes
        .iter()
        .map(|scope| scope.trim())
        .filter(|scope| !scope.is_empty())
        .map(Arc::from)
        .collect();
    let Ok(write_scopes) = agent_settings::WriteScopes::new(patterns) else {
        return false;
    };
    if write_scopes.is_match(&probe) {
        return true;
    }
    // A bare directory scope (for example `src/`) describes everything below
    // it, so also probe one descendant path.
    let descendant = format!(
        "{}/{WRITE_SCOPE_PROBE_SEGMENT}",
        probe.as_unix_str().trim_end_matches('/')
    );
    let Ok(descendant) = RepoPath::new(&descendant) else {
        return false;
    };
    write_scopes.is_match(&descendant)
}

/// Collects the write-scope globs that gate `edit_file` and `write_file` on
/// `profile`. Returns `None` when the profile does not restrict writes for
/// those tools (unrestricted mode, no tool permissions, or no scopes).
pub fn profile_write_scope_patterns(
    profile: &agent_settings::AgentProfileSettings,
) -> Option<Vec<String>> {
    if profile.effective_permission_mode() == agent_settings::AgentPermissionMode::Unrestricted {
        return None;
    }
    let tool_permissions = profile.tool_permissions.as_ref()?;
    let mut patterns: Vec<String> = Vec::new();
    for tool_name in ["edit_file", "write_file"] {
        let Some(rules) = tool_permissions.tools.get(tool_name) else {
            continue;
        };
        let Some(write_scopes) = rules.write_scopes.as_ref() else {
            continue;
        };
        for scope in &write_scopes.scopes {
            let scope = scope.trim();
            if !scope.is_empty() && !patterns.iter().any(|existing| existing == scope) {
                patterns.push(scope.to_string());
            }
        }
    }
    if patterns.is_empty() {
        None
    } else {
        Some(patterns)
    }
}

/// Returns the task write scopes that the profile's `edit_file`/`write_file`
/// scopes do not cover. Detection only: the caller fails fast and never widens
/// the profile scopes.
pub fn uncovered_task_write_scopes(
    task_scopes: &[String],
    profile_scopes: &[String],
) -> Vec<String> {
    if profile_scopes.is_empty() {
        return Vec::new();
    }
    task_scopes
        .iter()
        .filter(|scope| !scope.trim().is_empty())
        .filter(|scope| !write_scope_is_covered(scope, profile_scopes))
        .cloned()
        .collect()
}

pub const GIT_LOCK_RETRY_DELAY: Duration = Duration::from_millis(500);
pub const GIT_LOCK_MAX_RETRIES: usize = 3;

pub fn is_git_lock_contention(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("index.lock")
        || lower.contains(".lock")
        || (lower.contains("unable to create") && lower.contains("lock"))
        || lower.contains("file is locked")
        || lower.contains("being used by another process")
        || lower.contains("could not lock")
        || lower.contains("cannot lock")
        || lower.contains("failed to lock")
        || lower.contains("resource temporarily unavailable")
        || lower.contains("another git process seems to be running")
}

pub async fn retry_on_git_lock_contention<T, F, Fut>(
    executor: &BackgroundExecutor,
    mut op: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut delay = GIT_LOCK_RETRY_DELAY;
    let mut retries_left = GIT_LOCK_MAX_RETRIES;
    loop {
        match op().await {
            Ok(val) => return Ok(val),
            Err(err) => {
                if retries_left == 0 || !is_git_lock_contention(&err.to_string()) {
                    return Err(err);
                }
                retries_left -= 1;
                executor.timer(delay).await;
                delay = delay.saturating_mul(2);
            }
        }
    }
}

pub async fn commit_task_worktree(
    fs: Arc<dyn Fs>,
    task_worktree: PathBuf,
    task_id: String,
    is_error: bool,
    cx: &mut AsyncApp,
) -> Result<SubagentIsolationDetails> {
    let dot_git = task_worktree.join(".git");
    let git_binary = system_git_binary();
    let git_repo = fs
        .open_repo(&dot_git, git_binary.as_deref())
        .with_context(|| format!("opening repo at {}", dot_git.display()))?;

    let task_id_typed = AgentTaskId::from(task_id.clone());
    let checkout_target = task_worktree_checkout_target(&task_id_typed);
    let is_checkout = checkout_target.is_some();
    let branch = checkout_target
        .clone()
        .unwrap_or_else(|| format!("agent-task/{}", task_id));
    let base_branch = if is_checkout {
        None
    } else {
        task_worktree_base_ref(&task_id_typed)
    };
    let mode = if is_checkout { "checkout" } else { "worktree" };

    let prefix = RepoPath::from_rel_path(&util::rel_path::RelPath::empty());

    let status = match retry_on_git_lock_contention(cx.background_executor(), || {
        git_repo.status(std::slice::from_ref(&prefix))
    })
    .await
    {
        Ok(status) => status,
        Err(e) => {
            let head_sha = git_repo.head_sha().await;
            let err_str = e.to_string();
            let commit_error = if is_git_lock_contention(&err_str) {
                format!("git lock contention: {e}")
            } else {
                err_str
            };
            return Ok(SubagentIsolationDetails {
                mode: mode.to_string(),
                branch,
                base_branch,
                head_sha,
                changed_files: 0,
                commit_error: Some(commit_error),
                merged_into: None,
                merge_conflict: None,
            });
        }
    };

    let write_scopes = task_worktree_write_scopes(&task_id_typed);
    let paths: Vec<RepoPath> = status
        .entries
        .iter()
        .filter_map(|(path, _)| {
            let unix_str = path.as_unix_str().replace('\\', "/");
            let clean_path = unix_str.trim_start_matches("./").trim_start_matches('/');
            let is_injected_settings = clean_path == ".zed/settings.json";
            if is_injected_settings && !is_path_in_write_scopes(path, &write_scopes) {
                None
            } else {
                Some(path.clone())
            }
        })
        .collect();

    if paths.is_empty() {
        record_task_worktree_changed_files(&task_id_typed, Vec::new());
        let head_sha = git_repo.head_sha().await;
        // Snapshot existing worktree files if any
        #[cfg(any(test, feature = "test-support"))]
        if let Ok(items) = fs::read_dir_items(fs.as_ref(), &task_worktree).await {
            let mut scanned = HashMap::new();
            for (item_path, is_dir) in items {
                if !is_dir {
                    if let Ok(rel) = item_path.strip_prefix(&task_worktree) {
                        if !rel.starts_with(".git") {
                            if let Ok(bytes) = fs.load_bytes(&item_path).await {
                                scanned.insert(rel.to_path_buf(), bytes);
                            }
                        }
                    }
                }
            }
            if !scanned.is_empty() {
                record_task_recorded_files(&task_id_typed, scanned);
            }
        }
        return Ok(SubagentIsolationDetails {
            mode: mode.to_string(),
            branch,
            base_branch,
            head_sha,
            changed_files: 0,
            commit_error: None,
            merged_into: None,
            merge_conflict: None,
        });
    }

    let changed_files = paths.len();
    let file_strings: Vec<String> = paths.iter().map(|p| p.as_unix_str().to_string()).collect();
    record_task_worktree_changed_files(&task_id_typed, file_strings);

    #[cfg(any(test, feature = "test-support"))]
    {
        let mut files_snapshot = HashMap::new();
        for p in &paths {
            let full_path = task_worktree.join(p.as_std_path());
            if let Ok(bytes) = fs.load_bytes(&full_path).await {
                files_snapshot.insert(p.as_std_path().to_path_buf(), bytes);
            }
        }
        if !files_snapshot.is_empty() {
            record_task_recorded_files(&task_id_typed, files_snapshot.clone());
            if is_checkout && branch.starts_with("agent-goal/") {
                let g_id = normalize_goal_id(&branch);
                store_goal_files(&g_id, files_snapshot);
            }
        }
    }

    let stage_res = retry_on_git_lock_contention(cx.background_executor(), || {
        git_repo.stage_paths(paths.clone(), Arc::new(HashMap::default()))
    })
    .await;
    if let Err(final_err) = stage_res {
        let head_sha = git_repo.head_sha().await;
        let err_trimmed = final_err.to_string();
        let commit_error = if is_non_empty_error(&err_trimmed) {
            Some(format!("staging failed: {final_err}"))
        } else {
            None
        };
        return Ok(SubagentIsolationDetails {
            mode: mode.to_string(),
            branch,
            base_branch,
            head_sha,
            changed_files: 0,
            commit_error,
            merged_into: None,
            merge_conflict: None,
        });
    }

    let commit_message = if is_error {
        format!("WIP: {branch} error checkpoint")
    } else {
        let recorded_title = task_worktree_title(&task_id_typed);
        if let Some(title) = recorded_title {
            title
        } else {
            let mut fetched_title = None;
            if let Some(provider) = task_provider() {
                let task = cx.update(|cx| provider.get_task(&task_id_typed, cx));
                if let Ok(detail) = task.await {
                    let summary_title = detail.summary.title.trim().to_string();
                    if !summary_title.is_empty() {
                        record_task_title(&task_id_typed, &summary_title);
                        fetched_title = task_worktree_title(&task_id_typed);
                    }
                }
            }
            fetched_title.unwrap_or_else(|| format!("{branch}: completed task work"))
        }
    };

    let executor = cx.background_executor().clone();
    let commit_res = retry_on_git_lock_contention(&executor, || {
        let askpass = AskPassDelegate::new(cx, |_, _, _| {});
        git_repo.commit(
            commit_message.clone().into(),
            None,
            CommitOptions::default(),
            askpass,
            Arc::new(HashMap::default()),
        )
    })
    .await;
    if let Err(final_err) = commit_res {
        let head_sha = git_repo.head_sha().await;
        let err_trimmed = final_err.to_string();
        let commit_error = if is_non_empty_error(&err_trimmed) {
            Some(format!("commit failed: {final_err}"))
        } else {
            None
        };
        return Ok(SubagentIsolationDetails {
            mode: mode.to_string(),
            branch,
            base_branch,
            head_sha,
            changed_files: 0,
            commit_error,
            merged_into: None,
            merge_conflict: None,
        });
    }

    let head_sha = git_repo.head_sha().await;
    #[cfg(any(test, feature = "test-support"))]
    let head_sha = if fs.is_fake() {
        head_sha.map(|sha| {
            if sha.starts_with("fake-commit-") {
                format!("{sha}-{task_id}")
            } else {
                sha
            }
        })
    } else {
        head_sha
    };

    #[cfg(any(test, feature = "test-support"))]
    if let Some(ref sha) = head_sha {
        if fs.is_fake() {
            {
                let task_ref = format!("refs/heads/{}", branch);
                fs.as_fake()
                    .with_git_state(&dot_git, true, |state| {
                        state.refs.insert("HEAD".into(), sha.clone());
                        state.refs.insert(task_ref.clone(), sha.clone());
                        state.refs.insert(branch.clone(), sha.clone());
                    })
                    .ok();

                if let Ok(content) = fs.load(&dot_git).await {
                    if let Some(gitdir) = content.trim().strip_prefix("gitdir:") {
                        let worktrees_entry_dir = PathBuf::from(gitdir.trim());
                        let commondir_file = worktrees_entry_dir.join("commondir");
                        if let Ok(commondir_content) = fs.load(&commondir_file).await {
                            let common_dot_git = PathBuf::from(commondir_content.trim());
                            fs.as_fake()
                                .with_git_state(&common_dot_git, true, |state| {
                                    state.refs.insert(task_ref.clone(), sha.clone());
                                    state.refs.insert(branch.clone(), sha.clone());
                                })
                                .ok();
                        }
                    }
                }
            }
        }
    }

    if let Some(ref sha) = head_sha {
        if let Some(branch_task_id) = branch.strip_prefix("agent-task/") {
            if !branch_task_id.is_empty() {
                record_task_ref_artifact(
                    &AgentTaskId::from(branch_task_id),
                    TaskRefArtifact {
                        branch: branch.clone(),
                        head_sha: Some(sha.clone()),
                        merged_into: None,
                        merge_conflict: None,
                    },
                );
            }
        }
        if branch.starts_with("agent-goal/") {
            record_goal_tip_sha(&normalize_goal_id(&branch), sha.clone());
        }
    }

    Ok(SubagentIsolationDetails {
        mode: mode.to_string(),
        branch,
        base_branch,
        head_sha,
        changed_files,
        commit_error: None,
        merged_into: None,
        merge_conflict: None,
    })
}

async fn detect_repo_author(
    git_binary: Option<&std::path::Path>,
    anchor_path: &std::path::Path,
) -> Option<(gpui::SharedString, gpui::SharedString)> {
    let git_binary = git_binary?;
    let run_config = |key: &'static str| {
        let mut command = util::command::new_command(git_binary);
        command.args(["config", key]);
        command.current_dir(anchor_path);
        command
    };

    let name_output = run_config("user.name").output().await.ok()?;
    if !name_output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&name_output.stdout)
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }

    let email_output = run_config("user.email").output().await.ok()?;
    if !email_output.status.success() {
        return None;
    }
    let email = String::from_utf8_lossy(&email_output.stdout)
        .trim()
        .to_string();
    if email.is_empty() {
        return None;
    }

    Some((name.into(), email.into()))
}

/// Returns `Some(true)` when `ancestor` is reachable from `descendant` by
/// walking commit parents, `Some(false)` when it provably is not, and `None`
/// when the commit graph is unavailable (e.g. a synthetic fake repository that
/// did not record the commits). Walks with the `commit_data_reader` so it works
/// identically for real and fake repositories without shelling out.
async fn is_ancestor(
    git_repo: &Arc<dyn git::repository::GitRepository>,
    ancestor: &str,
    descendant: &str,
) -> Result<Option<bool>> {
    if ancestor == descendant {
        return Ok(Some(true));
    }
    let reader = match git_repo.commit_data_reader() {
        Ok(reader) => reader,
        Err(_) => return Ok(None),
    };
    traverse_commit_parents(reader, ancestor, descendant).await
}

/// Returns `Some(true)` when `merge_sha` is a merge commit whose ancestry
/// contains `goal_sha` (over all parents, not just the first), `Some(false)`
/// when it provably does not, and `None` when the commit graph is unavailable.
async fn is_merge_commit_containing(
    git_repo: &Arc<dyn git::repository::GitRepository>,
    merge_sha: &str,
    goal_sha: &str,
) -> Result<Option<bool>> {
    is_ancestor(git_repo, goal_sha, merge_sha).await
}

async fn traverse_commit_parents(
    reader: git::repository::CommitDataReader,
    ancestor: &str,
    descendant: &str,
) -> Result<Option<bool>> {
    let ancestor_oid = match ancestor.parse::<git::Oid>() {
        Ok(oid) => oid,
        Err(_) => return Ok(None),
    };
    let descendant_oid = match descendant.parse::<git::Oid>() {
        Ok(oid) => oid,
        Err(_) => return Ok(None),
    };

    let mut stack = vec![descendant_oid];
    let mut visited = std::collections::HashSet::new();
    let mut provable = true;
    while let Some(oid) = stack.pop() {
        if !visited.insert(oid) {
            continue;
        }
        if oid == ancestor_oid {
            return Ok(Some(true));
        }
        match reader.read(oid).await {
            Ok(commit) => {
                // Push parents in reverse so the LIFO stack visits the first
                // parent first. For a merge commit `[goal, task]` the goal
                // side is therefore explored first, which keeps the guard's
                // walk O(1) in the normal serialized case. The fast-forward
                // check still walks the full task ancestry when the branches
                // diverged; that is an accepted tradeoff.
                for parent in commit.parents.into_iter().rev() {
                    stack.push(parent);
                }
            }
            Err(_) => {
                // Commit graph data is unavailable or the commit is absent;
                // ancestry cannot be proven either way.
                provable = false;
                break;
            }
        }
    }
    if provable { Ok(Some(false)) } else { Ok(None) }
}

pub fn merge_task_branch_into_goal(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    cx: &mut App,
) -> Task<Result<MergeOutcome>> {
    let task_id = task_id.clone();
    cx.spawn(async move |cx| {
        let goal_branch = task_worktree_goal_branch(&task_id);
        let Some(goal_branch) = goal_branch else {
            return Ok(MergeOutcome::NoGoal);
        };

        let goal_id = normalize_goal_id(&goal_branch);

        let goal_lock = get_goal_merge_lock(&goal_id);
        let _guard = goal_lock.lock().await;

        let (repository, anchor_path, _, _, _, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(task_worktree_context_for_task(project, &task_id, cx))
            })??;

        let dot_git = anchor_path.join(".git");
        let git_binary = system_git_binary();
        let git_repo = file_system
            .open_repo(&dot_git, git_binary.as_deref())
            .with_context(|| format!("opening repo at {}", dot_git.display()))?;

        let goal_ref = format!("refs/heads/{}", goal_branch);
        let task_branch = format!("agent-task/{}", task_id);

        let task_sha = resolve_ref_to_sha(&git_repo, &task_branch)
            .await?
            .ok_or_else(|| anyhow::anyhow!("task branch {} not found", task_branch))?;

        let goal_sha = resolve_ref_to_sha(&git_repo, &goal_branch)
            .await?
            .ok_or_else(|| anyhow::anyhow!("goal branch {} not found", goal_branch))?;

        if task_sha == goal_sha {
            return Ok(MergeOutcome::FastForward {
                target_ref: goal_ref,
                sha: task_sha,
            });
        }

        let task_files = task_worktree_changed_files(&task_id);

        // A fast-forward is valid only when the current goal tip is already
        // contained in the task branch history. The recorded worktree base is a
        // heuristic, not proof of ancestry: re-ensuring or resuming a task
        // records the current goal tip as its base even when the existing task
        // branch does not contain it, so trusting the base alone moves the goal
        // ref to the bare task tip and silently drops sibling integration
        // merges. Only advance by fast-forward when ancestry is proven; when it
        // cannot be proven, create a merge commit (which always contains the
        // previous goal tip).
        let goal_is_ancestor_of_task = is_ancestor(&git_repo, &goal_sha, &task_sha).await?;
        let is_fast_forward = goal_is_ancestor_of_task == Some(true);

        if is_fast_forward {
            // Fast-forward case: merge-base == goal-tip.
            // Atomic update_ref without checkout.
            let update_task = repository.update(cx, |repository, _| {
                repository.update_ref(goal_ref.clone(), task_sha.clone())
            });
            update_task.await??;

            #[cfg(any(test, feature = "test-support"))]
            if file_system.is_fake() {
                file_system
                    .as_fake()
                    .with_git_state(&dot_git, true, |state| {
                        state.refs.insert(goal_ref.clone(), task_sha.clone());
                        state.refs.insert(goal_branch.clone(), task_sha.clone());
                    })
                    .log_err();
            }

            #[cfg(any(test, feature = "test-support"))]
            {
                let files = get_task_recorded_files(&task_id);
                if !files.is_empty() {
                    store_goal_files(&goal_id, files);
                }
            }

            record_goal_tip_sha(&goal_id, task_sha.clone());
            record_goal_merge_entry(
                &goal_id,
                GoalMergeEntry {
                    commit_sha: task_sha.clone(),
                    task_id: task_id.clone(),
                    changed_files: task_files.clone(),
                },
            );

            log::info!(
                "Fast-forward merged {} into {} (tip: {})",
                task_branch,
                goal_branch,
                task_sha
            );

            return Ok(MergeOutcome::FastForward {
                target_ref: goal_ref,
                sha: task_sha,
            });
        }

        // Non-fast-forward: another task merged into goal branch earlier.
        #[cfg(any(test, feature = "test-support"))]
        if file_system.is_fake() {
            let base_sha = task_worktree_base_sha(&task_id);
            let goal_changed_files_since_base =
                get_goal_changed_files_since(&goal_id, base_sha.as_deref());
            let mut detected_conflicts: Vec<String> = Vec::new();
            for file in &task_files {
                if goal_changed_files_since_base.contains(file) {
                    detected_conflicts.push(file.clone());
                }
            }

            if !detected_conflicts.is_empty() {
                file_system
                    .as_fake()
                    .with_git_state(&dot_git, true, |state| {
                        state
                            .simulated_merge_conflicts
                            .insert((goal_sha.clone(), task_sha.clone()), detected_conflicts);
                    })
                    .log_err();
            }
        }

        let plumbing_outcome = git_repo
            .merge_tree(goal_sha.clone(), task_sha.clone())
            .await?;

        let merge_sha = match plumbing_outcome {
            git::repository::MergeTreeResult::Conflict { conflicts } => {
                log::warn!(
                    "Merge conflict detected merging {} into {}: {:?}",
                    task_branch,
                    goal_branch,
                    conflicts
                );
                record_task_worktree_merge_conflict(&task_id, conflicts.clone());
                return Ok(MergeOutcome::Conflict(MergeConflict { files: conflicts }));
            }
            git::repository::MergeTreeResult::Clean { tree_sha } => {
                let commit_message = format!("Merge task {} into goal {}", task_id, goal_id);
                let author = detect_repo_author(git_binary.as_deref(), &anchor_path)
                    .await
                    .unwrap_or_else(|| ("Zed Agent".into(), "agent@zed.dev".into()));
                git_repo
                    .commit_tree(
                        tree_sha,
                        vec![goal_sha.clone(), task_sha.clone()],
                        commit_message,
                        Some(author),
                    )
                    .await?
            }
        };

        if is_merge_commit_containing(&git_repo, &merge_sha, &goal_sha).await? == Some(false) {
            anyhow::bail!(
                "refusing to advance goal branch {goal_branch} to {merge_sha}: \
                 merge commit does not contain the previous goal tip {goal_sha}"
            );
        }
        let update_task = repository.update(cx, |repository, _| {
            repository.update_ref(goal_ref.clone(), merge_sha.clone())
        });
        update_task.await??;

        #[cfg(any(test, feature = "test-support"))]
        if file_system.is_fake() {
            file_system
                .as_fake()
                .with_git_state(&dot_git, true, |state| {
                    state.refs.insert(goal_ref.clone(), merge_sha.clone());
                    state.refs.insert(goal_branch.clone(), merge_sha.clone());
                })
                .log_err();
        }

        #[cfg(any(test, feature = "test-support"))]
        {
            let files = get_task_recorded_files(&task_id);
            if !files.is_empty() {
                store_goal_files(&goal_id, files);
            }
        }

        record_goal_tip_sha(&goal_id, merge_sha.clone());
        record_goal_merge_entry(
            &goal_id,
            GoalMergeEntry {
                commit_sha: merge_sha.clone(),
                task_id: task_id.clone(),
                changed_files: task_files.clone(),
            },
        );

        log::info!(
            "Non-FF merged {} into {} with merge commit {} (parents: [{}, {}])",
            task_branch,
            goal_branch,
            merge_sha,
            goal_sha,
            task_sha
        );

        Ok(MergeOutcome::Merged {
            target_ref: goal_ref,
            sha: merge_sha,
        })
    })
}

pub fn publish_task_ref_artifact_to_tgs(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    details: &SubagentIsolationDetails,
    cx: &mut App,
) -> Task<Result<Option<String>>> {
    let artifact = TaskRefArtifact {
        branch: details.branch.clone(),
        head_sha: details.head_sha.clone(),
        merged_into: details.merged_into.clone(),
        merge_conflict: details.merge_conflict.clone(),
    };
    let task_id_str = task_id.to_string();
    let content = match serde_json::to_string(&artifact) {
        Ok(c) => c,
        Err(e) => {
            return Task::ready(Err(anyhow::anyhow!(
                "failed to serialize TaskRefArtifact: {e}"
            )));
        }
    };

    let server_store = project.read(cx).context_server_store();
    let server_id = agent_settings::AgentSettings::get_for_project(project.read(cx), cx)
        .task_graph_server_id
        .clone();
    let server = server_store
        .read(cx)
        .get_running_server(&context_server::ContextServerId(server_id.clone().into()));

    let Some(server) = server else {
        return Task::ready(Err(anyhow::anyhow!(
            "No running task graph server found with ID '{server_id}' to publish TaskRefArtifact for {task_id_str}"
        )));
    };

    cx.spawn(async move |_cx| {
        let Some(client) = server.client() else {
            return Err(anyhow::anyhow!(
                "Task graph server '{server_id}' has no client connected to publish TaskRefArtifact for {task_id_str}"
            ));
        };

        let mut args = serde_json::Map::new();
        args.insert(
            "task_id".to_string(),
            serde_json::Value::String(task_id_str.clone()),
        );
        args.insert(
            "kind".to_string(),
            serde_json::Value::String("task_ref".to_string()),
        );
        args.insert(
            "summary".to_string(),
            serde_json::Value::String(format!("Task ref for {task_id_str}")),
        );
        args.insert("content".to_string(), serde_json::Value::String(content));

        let response = client
            .request::<context_server::types::requests::CallTool>(
                context_server::types::CallToolParams {
                    name: "artifact_publish".into(),
                    arguments: Some(serde_json::Value::Object(args)),
                    meta: None,
                },
            )
            .await;

        match response {
            Ok(resp) => {
                if resp.is_error == Some(true) {
                    let err_msg: String = resp.content.iter().filter_map(|c| c.text()).collect();
                    log::warn!("TGS artifact_publish returned error for {task_id_str}: {err_msg}");
                    Err(anyhow::anyhow!(
                        "TGS artifact_publish returned error for {task_id_str}: {err_msg}"
                    ))
                } else {
                    let text: String = resp.content.iter().filter_map(|c| c.text()).collect();
                    log::info!("Published TaskRefArtifact for {task_id_str}: {text}");
                    Ok(Some(text))
                }
            }
            Err(e) => {
                log::warn!("Failed to publish TaskRefArtifact for {task_id_str}: {e}");
                Err(e)
            }
        }
    })
}

pub fn fallback_isolation_details(
    task_id: &AgentTaskId,
    default_mode: &str,
    commit_error: Option<String>,
    merge_conflict: Option<Vec<String>>,
) -> SubagentIsolationDetails {
    let checkout_target = task_worktree_checkout_target(task_id);
    let is_checkout = checkout_target.is_some();
    let branch = checkout_target.unwrap_or_else(|| format!("agent-task/{task_id}"));
    let base_branch = if is_checkout {
        None
    } else {
        task_worktree_base_ref(task_id)
    };
    SubagentIsolationDetails {
        mode: if is_checkout {
            "checkout".to_string()
        } else {
            default_mode.to_string()
        },
        branch,
        base_branch,
        head_sha: None,
        changed_files: 0,
        commit_error,
        merged_into: None,
        merge_conflict,
    }
}

pub fn commit_and_merge_task_worktree(
    project: Entity<Project>,
    task_id: &AgentTaskId,
    is_error: bool,
    cx: &mut App,
) -> Task<Result<SubagentIsolationDetails>> {
    let task_id = task_id.clone();
    cx.spawn(async move |cx| {
        let (worktree_path, fs) = {
            let path_opt = task_worktree_path_for_id(&task_id);
            let fs = cx.update(|cx| project.read(cx).fs().clone());
            match (path_opt, fs) {
                (Some(p), fs) => (p, fs),
                _ => {
                    return Ok(fallback_isolation_details(
                        &task_id,
                        "none",
                        task_worktree_commit_error(&task_id),
                        task_worktree_merge_conflict(&task_id),
                    ));
                }
            }
        };

        if let Some(err) = task_worktree_commit_error(&task_id) {
            return Ok(fallback_isolation_details(
                &task_id,
                "worktree",
                Some(err),
                None,
            ));
        }

        if !fs.is_dir(&worktree_path).await {
            return Ok(fallback_isolation_details(
                &task_id,
                "none",
                None,
                task_worktree_merge_conflict(&task_id),
            ));
        }

        let mut details = commit_task_worktree(
            fs.clone(),
            worktree_path.clone(),
            task_id.to_string(),
            is_error,
            cx,
        )
        .await?;

        if let Some(ref err) = details.commit_error {
            record_task_worktree_commit_error(&task_id, err.clone());
            return Ok(details);
        } else {
            clear_task_worktree_commit_error(&task_id);
        }

        let checkout_target = task_worktree_checkout_target(&task_id);
        let is_checkout = checkout_target.is_some();

        if !is_error {
            if is_checkout {
                details.merged_into = None;
                details.merge_conflict = None;
                clear_task_worktree_merge_conflict(&task_id);
            } else {
                let executor = cx.background_executor().clone();
                let merge_result = retry_on_git_lock_contention(&executor, || {
                    let task =
                        cx.update(|cx| merge_task_branch_into_goal(project.clone(), &task_id, cx));
                    task
                })
                .await;
                match merge_result {
                    Ok(MergeOutcome::NoGoal) => {
                        details.merged_into = None;
                        details.merge_conflict = None;
                    }
                    Ok(MergeOutcome::FastForward { target_ref, sha })
                    | Ok(MergeOutcome::Merged { target_ref, sha }) => {
                        details.merged_into = Some(MergedInto { target_ref, sha });
                        details.merge_conflict = None;
                        clear_task_worktree_merge_conflict(&task_id);
                    }
                    Ok(MergeOutcome::Conflict(conflict)) => {
                        details.merged_into = None;
                        details.merge_conflict = Some(conflict.files.clone());
                        record_task_worktree_merge_conflict(&task_id, conflict.files);
                    }
                    Err(err) => {
                        let err_str = format!("merge failed: {err:#}");
                        let commit_error = if is_non_empty_error(&err.to_string()) {
                            Some(err_str)
                        } else {
                            None
                        };
                        details.merged_into = None;
                        details.merge_conflict = None;
                        details.commit_error = commit_error.clone();
                        if let Some(err_to_record) = commit_error {
                            record_task_worktree_commit_error(&task_id, err_to_record);
                        } else {
                            clear_task_worktree_commit_error(&task_id);
                        }
                    }
                }
            }
        }

        record_task_worktree_isolation_details(&task_id, details.clone());
        let should_publish = project.read_with(cx, |project, cx| {
            let s = agent_settings::AgentSettings::get_for_project(project, cx);
            s.task_lifecycle_mode != agent_settings::TaskLifecycleMode::Agent
                && s.publish_ref_artifact
        });
        if should_publish {
            let project_clone = project.clone();
            let publish_task = cx.update(|cx| {
                publish_task_ref_artifact_to_tgs(project_clone, &task_id, &details, cx)
            });
            publish_task.await.log_err();
        }

        Ok(details)
    })
}

pub fn record_goal_tip_sha(goal_id: &str, sha: String) {
    let mut reg = REGISTRY.write();
    reg.goal_tip_shas.insert(goal_id.to_string(), sha);
}

pub fn goal_tip_sha(goal_id: &str) -> Option<String> {
    let reg = REGISTRY.read();
    reg.goal_tip_shas.get(goal_id).cloned()
}

pub fn get_goal_graduation_summary(goal_id: &str) -> Option<GoalGraduationSummary> {
    let reg = REGISTRY.read();
    reg.goal_graduations.get(goal_id).cloned()
}

pub fn assert_safe_graduation_ref(ref_or_branch: &str) -> Result<()> {
    let clean = ref_or_branch
        .strip_prefix("refs/heads/")
        .unwrap_or(ref_or_branch);
    if clean == "main" || clean == "master" || clean == "HEAD" || clean.starts_with("refs/remotes/")
    {
        anyhow::bail!(
            "ref '{ref_or_branch}' is protected; direct mutation or deletion of main/master is forbidden"
        );
    }
    if clean.contains("..") {
        anyhow::bail!("ref '{ref_or_branch}' cannot contain path traversals");
    }
    if let Some(rest) = clean.strip_prefix("agent-goal/") {
        if rest.starts_with("agent-goal/") {
            anyhow::bail!("ref '{ref_or_branch}' contains a repeated 'agent-goal/' prefix");
        }
    }
    if !(clean.starts_with("agent-goal/") || clean.starts_with("agent-task/")) {
        anyhow::bail!(
            "ref '{ref_or_branch}' is not a valid agent branch (must start with agent-goal/ or agent-task/)"
        );
    }
    Ok(())
}

pub fn prepare_goal_graduation_summary(
    goal_id: &str,
    base_branch: &str,
) -> Result<GoalGraduationSummary> {
    let goal_id_str = goal_id.to_string();
    let goal_branch = format!("agent-goal/{goal_id_str}");
    assert_safe_graduation_ref(&goal_branch)?;

    let reg = REGISTRY.read();
    let tip_sha = reg.goal_tip_shas.get(&goal_id_str).cloned();

    let history = reg
        .goal_history
        .get(&goal_id_str)
        .cloned()
        .unwrap_or_default();
    let commits_count = history.len();
    let merged_tasks: Vec<String> = history.iter().map(|e| e.task_id.to_string()).collect();

    let mut unmerged_conflicts = Vec::new();
    for (task_id, entry) in &reg.entries {
        let matches_goal = entry.goal_branch.as_deref() == Some(&goal_branch)
            || entry.goal_branch.as_deref() == Some(&goal_id_str);
        if matches_goal {
            if let Some(conflict_files) = &entry.merge_conflict {
                unmerged_conflicts.push(UnmergedConflict {
                    task_id: task_id.to_string(),
                    branch: entry.checked_out_branch(task_id),
                    conflict_files: conflict_files.clone(),
                });
            }
        }
    }

    let graduation_blocked = !unmerged_conflicts.is_empty();

    let title = format!("Graduate goal {goal_id_str}");
    let mut body = String::new();
    body.push_str(&format!(
        "## Summary\n\nGoal `{goal_id_str}` graduation into `{base_branch}`.\n\n"
    ));
    body.push_str(&format!("- Source branch: `{goal_branch}`\n"));
    body.push_str(&format!("- Target branch: `{base_branch}`\n"));
    if let Some(sha) = &tip_sha {
        let short_sha: String = sha.chars().take(7).collect();
        body.push_str(&format!("- Tip SHA: `{short_sha}` ({sha})\n"));
    }
    body.push_str(&format!("- Commits merged: {commits_count}\n"));
    if !merged_tasks.is_empty() {
        body.push_str("- Merged tasks:\n");
        for t in &merged_tasks {
            body.push_str(&format!("  - `{t}`\n"));
        }
    }
    if graduation_blocked {
        body.push_str("\n⚠️ **Graduation is currently blocked by merge conflicts:**\n");
        for c in &unmerged_conflicts {
            body.push_str(&format!(
                "- Task `{}` on `{}`: {}\n",
                c.task_id,
                c.branch,
                c.conflict_files.join(", ")
            ));
        }
    }
    body.push_str("\nRelease Notes:\n\n- N/A\n");

    let pr_cmd = format!(
        "gh pr create --base {} --head {} --title \"{}\" --body \"{}\"",
        base_branch,
        goal_branch,
        title,
        body.replace('\"', "\\\"").replace('\n', "\\n")
    );

    let pr_proposal = PrProposal {
        title,
        body,
        source_branch: goal_branch.clone(),
        target_branch: base_branch.to_string(),
        command: pr_cmd,
    };

    let summary = GoalGraduationSummary {
        goal_id: goal_id_str,
        goal_branch: goal_branch.clone(),
        base_branch: base_branch.to_string(),
        refs: GoalRefs {
            goal_branch: goal_branch.clone(),
            goal_ref: format!("refs/heads/{goal_branch}"),
            base_branch: base_branch.to_string(),
            base_ref: format!("refs/heads/{base_branch}"),
        },
        tip_sha,
        commits_count,
        merged_tasks,
        unmerged_conflicts,
        graduation_blocked,
        pr_proposal,
    };

    Ok(summary)
}

pub fn prepare_goal_graduation(
    project: Entity<Project>,
    goal_id: &str,
    cx: &mut App,
) -> Task<Result<GoalGraduationSummary>> {
    let goal_id = goal_id.to_string();
    let configured_base_branch = project.read_with(cx, |project, cx| {
        agent_settings::AgentSettings::get_for_project(project, cx)
            .goal_graduation_base_branch
            .clone()
    });
    cx.spawn(async move |cx| {
        let (_repository, anchor_path, _, _, _, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(goal_worktree_context(project, &goal_id, cx))
            })??;
        let dot_git = anchor_path.join(".git");
        let git_binary = system_git_binary();
        let git_repo = file_system
            .open_repo(&dot_git, git_binary.as_deref())
            .with_context(|| format!("opening repo at {}", dot_git.display()))?;

        let goal_branch = format!("agent-goal/{}", goal_id);
        assert_safe_graduation_ref(&goal_branch)?;

        // Re-resolve the goal ref at graduation time: the registry tip may be
        // stale if the branch moved after the last merge.
        if let Ok(Some(sha)) = resolve_ref_to_sha(&git_repo, &goal_branch).await {
            record_goal_tip_sha(&goal_id, sha);
        }

        let base_branch = if let Some(base) = configured_base_branch {
            base
        } else if let Ok(Some(default_branch)) = git_repo.default_branch(false).await {
            default_branch.to_string()
        } else {
            "main".to_string()
        };

        let summary = prepare_goal_graduation_summary(&goal_id, &base_branch)?;
        {
            let mut reg = REGISTRY.write();
            reg.goal_graduations
                .insert(goal_id.clone(), summary.clone());
        }

        Ok(summary)
    })
}

/// TGS artifacts are strictly task-scoped: `artifact_publish` validates
/// `task_id` against `^TASK-\d+$` and rejects `GOAL-*` ids with a
/// non-retryable `INVALID_ARGUMENT`. There is no goal-scoped artifact API,
/// so graduation summaries stay local (`REGISTRY.goal_graduations`) and this
/// is a deliberate no-op kept for call-site compatibility.
pub fn publish_goal_ref_artifact_to_tgs(
    _project: Entity<Project>,
    goal_id: &str,
    _summary: &GoalGraduationSummary,
    _cx: &mut App,
) -> Task<Result<Option<String>>> {
    log::info!(
        "Skipping TGS publication of goal graduation summary for {goal_id}: TGS artifacts are task-scoped"
    );
    Task::ready(Ok(None))
}

pub fn prepare_and_publish_goal_graduation(
    project: Entity<Project>,
    goal_id: &str,
    cx: &mut App,
) -> Task<Result<GoalGraduationSummary>> {
    let goal_id = goal_id.to_string();
    let prep_task = prepare_goal_graduation(project.clone(), &goal_id, cx);
    cx.spawn(async move |cx| {
        let summary = prep_task.await?;
        let pub_task =
            cx.update(|cx| publish_goal_ref_artifact_to_tgs(project, &goal_id, &summary, cx));
        pub_task.await.log_err();
        Ok(summary)
    })
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct GoalCleanupResult {
    pub goal_id: String,
    pub deleted_branches: Vec<String>,
    pub failed_branches: Vec<(String, String)>,
    pub skipped_branches: Vec<String>,
    pub cleaned_tasks: Vec<AgentTaskId>,
}

pub fn goal_has_active_tasks(goal_id: &str) -> bool {
    let reg = REGISTRY.read();
    let goal_branch = format!("agent-goal/{}", goal_id);
    for (_task_id, entry) in &reg.entries {
        let matches_goal = entry.goal_branch.as_deref() == Some(&goal_branch)
            || entry.goal_branch.as_deref() == Some(goal_id);
        if matches_goal && !entry.is_terminal {
            return true;
        }
    }
    false
}

/// Remove worktrees whose checked-out branch is one of `branches`, so those
/// branches can be deleted: git refuses to delete a branch that a worktree
/// still uses. Best-effort: failures are logged and branch deletion still
/// runs afterwards. The main worktree is never removed.
async fn unpin_branches_by_removing_worktrees(
    project: &Entity<Project>,
    repository: &Entity<Repository>,
    file_system: &Arc<dyn Fs>,
    anchor_path: &Path,
    branches: &[String],
    cx: &mut AsyncApp,
) {
    if file_system.is_fake() {
        return;
    }
    let Some(git_binary) = system_git_binary() else {
        return;
    };
    let mut command = util::command::new_command(git_binary);
    command.args(["worktree", "list", "--porcelain"]);
    command.current_dir(anchor_path);
    let output = match command.output().await {
        Ok(output) if output.status.success() => output,
        Ok(output) => {
            log::warn!(
                "git worktree list failed ({}); skipping worktree unpin",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            return;
        }
        Err(err) => {
            log::warn!("failed to run git worktree list: {err}");
            return;
        }
    };

    let text = String::from_utf8_lossy(&output.stdout);
    let mut entries: Vec<(PathBuf, String)> = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut branch: Option<String> = None;
    let flush = |path: &mut Option<PathBuf>,
                 branch: &mut Option<String>,
                 entries: &mut Vec<(PathBuf, String)>| {
        if let (Some(path), Some(branch)) = (path.take(), branch.take()) {
            entries.push((path, branch));
        }
    };
    for line in text.lines() {
        if let Some(p) = line.strip_prefix("worktree ") {
            flush(&mut path, &mut branch, &mut entries);
            path = Some(PathBuf::from(p));
        } else if let Some(b) = line.strip_prefix("branch ") {
            branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if line.is_empty() {
            flush(&mut path, &mut branch, &mut entries);
        }
    }
    flush(&mut path, &mut branch, &mut entries);

    for (worktree_path, branch_name) in entries {
        if !branches.contains(&branch_name) {
            continue;
        }
        if worktree_path == anchor_path {
            log::warn!(
                "branch {branch_name} is checked out in the main worktree; leaving it pinned"
            );
            continue;
        }
        log::info!(
            "Removing worktree {} that pins branch {branch_name}",
            worktree_path.display()
        );
        let managed_base = project.read_with(cx, |project, cx| {
            derive_managed_worktree_base(project, anchor_path, cx)
        });
        if let Err(err) = remove_worktree_from_git_and_fs(
            repository,
            file_system,
            &worktree_path,
            anchor_path,
            managed_base,
            true,
            "graduation branch unpin",
            cx,
        )
        .await
        {
            log::warn!(
                "Failed to remove worktree {} pinning branch {branch_name}: {err:#}",
                worktree_path.display()
            );
        }
    }
    prune_git_worktrees(anchor_path).await;
}

pub fn cleanup_graduated_goal(
    project: Entity<Project>,
    goal_id: &str,
    cx: &mut App,
) -> Task<Result<GoalCleanupResult>> {
    let goal_id = goal_id.to_string();
    let (delete_goal_branch, delete_task_branches) = project.read_with(cx, |project, cx| {
        let s = agent_settings::AgentSettings::get_for_project(project, cx);
        (
            s.delete_goal_branches_on_graduation,
            s.delete_task_branches_on_graduation,
        )
    });
    cx.spawn(async move |cx| {
        let (repository, anchor_path, _, _, _, file_system) = project
            .update(cx, |project, cx| {
                anyhow::Ok(goal_worktree_context(project, &goal_id, cx))
            })??;
        let dot_git = anchor_path.join(".git");
        let git_binary = system_git_binary();
        let git_repo = file_system
            .open_repo(&dot_git, git_binary.as_deref())
            .with_context(|| format!("opening repo at {}", dot_git.display()))?;

        let goal_branch = format!("agent-goal/{}", goal_id);
        assert_safe_graduation_ref(&goal_branch)?;

        let mut branches_to_delete = Vec::new();
        let mut skipped_branches = Vec::new();
        if delete_goal_branch {
            branches_to_delete.push(goal_branch.clone());
        } else {
            skipped_branches.push(goal_branch.clone());
        }
        let mut tasks_to_cleanup = Vec::new();

        {
            let reg = REGISTRY.read();
            for (task_id, entry) in &reg.entries {
                let matches_goal = entry.goal_branch.as_deref() == Some(&goal_branch)
                    || entry.goal_branch.as_deref() == Some(&goal_id);
                if matches_goal && !entry.is_terminal {
                    anyhow::bail!(
                        "cannot clean up goal {goal_id}: sibling task {task_id} is still active"
                    );
                }
            }
            if let Some(history) = reg.goal_history.get(&goal_id) {
                for entry in history {
                    tasks_to_cleanup.push(entry.task_id.clone());
                }
            }
            for (task_id, entry) in &reg.entries {
                let matches_goal = entry.goal_branch.as_deref() == Some(&goal_branch)
                    || entry.goal_branch.as_deref() == Some(&goal_id);
                if matches_goal {
                    tasks_to_cleanup.push(task_id.clone());
                }
            }
        }

        tasks_to_cleanup.sort();
        tasks_to_cleanup.dedup();

        for task_id in &tasks_to_cleanup {
            let task_branch = format!("agent-task/{}", task_id);
            assert_safe_graduation_ref(&task_branch)?;
            if delete_task_branches {
                branches_to_delete.push(task_branch);
            } else {
                skipped_branches.push(task_branch);
            }
        }

        branches_to_delete.sort();
        branches_to_delete.dedup();
        skipped_branches.sort();
        skipped_branches.dedup();

        // A branch checked out in a worktree cannot be deleted (git refuses
        // with "used by worktree"), so remove agent worktrees that pin any
        // branch about to be deleted before attempting the deletion itself.
        if !branches_to_delete.is_empty() {
            unpin_branches_by_removing_worktrees(
                &project,
                &repository,
                &file_system,
                &anchor_path,
                &branches_to_delete,
                cx,
            )
            .await;
        }

        let mut deleted_branches = Vec::new();
        let mut failed_branches = Vec::new();

        for branch in branches_to_delete {
            assert_safe_graduation_ref(&branch)?;
            let mut failed = false;
            let git_del_res = git_repo.delete_branch(false, branch.clone(), true).await;
            if let Err(e) = git_del_res {
                log::warn!(
                    "Failed to delete branch {} from git repository: {}",
                    branch,
                    e
                );
                failed_branches.push((branch.clone(), e.to_string()));
                failed = true;
            }

            let del_task =
                repository.update(cx, |r, _| r.delete_branch(false, branch.clone(), true));
            match del_task.await {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    log::warn!(
                        "Failed to delete branch {} from repository entity: {}",
                        branch,
                        e
                    );
                    if !failed {
                        failed_branches.push((branch.clone(), e.to_string()));
                        failed = true;
                    }
                }
                Err(e) => {
                    log::warn!("Failed to wait for branch deletion of {}: {}", branch, e);
                    if !failed {
                        failed_branches.push((branch.clone(), e.to_string()));
                        failed = true;
                    }
                }
            }

            if !failed {
                deleted_branches.push(branch.clone());
            }

            #[cfg(any(test, feature = "test-support"))]
            if file_system.is_fake() {
                file_system
                    .as_fake()
                    .with_git_state(&dot_git, true, |state| {
                        state.branches.remove(&branch);
                        state.refs.remove(&branch);
                        state.refs.remove(&format!("refs/heads/{}", branch));
                    })
                    .log_err();
            }
        }

        {
            let mut reg = REGISTRY.write();
            reg.goal_history.remove(&goal_id);
            #[cfg(any(test, feature = "test-support"))]
            reg.goal_files.remove(&goal_id);
            reg.goal_tip_shas.remove(&goal_id);
            reg.goal_graduations.remove(&goal_id);
            reg.goal_repo_anchors.remove(&goal_id);
            for task_id in &tasks_to_cleanup {
                reg.entries.remove(task_id);
                reg.task_ref_artifacts.remove(task_id);
                #[cfg(any(test, feature = "test-support"))]
                reg.task_files.remove(task_id);
            }
        }

        log::info!("Cleaned up graduated goal {goal_id} and associated task branches");
        Ok(GoalCleanupResult {
            goal_id,
            deleted_branches,
            failed_branches,
            skipped_branches,
            cleaned_tasks: tasks_to_cleanup,
        })
    })
}

pub fn goal_branch_summary_for_task(task_id: &AgentTaskId) -> Option<GoalBranchSummary> {
    let reg = REGISTRY.read();
    let entry = reg.entries.get(task_id);

    let goal_id = entry
        .and_then(|e| e.goal_branch.as_ref())
        .map(|gb| normalize_goal_id(gb))
        .or_else(|| {
            let task_str = task_id.to_string();
            if reg.goal_history.contains_key(&task_str) || reg.goal_tip_shas.contains_key(&task_str)
            {
                Some(task_str)
            } else {
                for (gid, history) in &reg.goal_history {
                    if history.iter().any(|e| &e.task_id == task_id) {
                        return Some(gid.clone());
                    }
                }
                None
            }
        })?;

    let branch = format!("agent-goal/{}", goal_id);
    let tip_sha = reg.goal_tip_shas.get(&goal_id).cloned();
    let merged_tasks_count = reg.goal_history.get(&goal_id).map_or(0, |h| h.len());
    let mut conflicts = None;
    let mut has_conflict = false;

    if let Some(entry) = entry {
        if let Some(ref c) = entry.merge_conflict {
            conflicts = Some(c.clone());
            has_conflict = true;
        }
    }

    if !has_conflict {
        for (_other_id, other_entry) in &reg.entries {
            let matches_goal = other_entry.goal_branch.as_deref() == Some(&branch)
                || other_entry.goal_branch.as_deref() == Some(&goal_id);
            if matches_goal && other_entry.merge_conflict.is_some() {
                has_conflict = true;
                if conflicts.is_none() {
                    conflicts = other_entry.merge_conflict.clone();
                }
                break;
            }
        }
    }

    Some(GoalBranchSummary {
        goal_id,
        branch,
        tip_sha,
        merged_tasks_count,
        conflicts,
        has_conflict,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AgentTaskStatus;
    use crate::{
        AgentTool as _, ReadFileTool, ReadFileToolInput, ToolCallEventStream, ToolInput,
    };
    use acp_thread::ClientUserMessageId;
    use action_log::ActionLog;
    use context_server::{ContextServer, ContextServerCommand, ContextServerId};
    use fs::FakeFs;
    use futures::{StreamExt as _, channel::mpsc};
    use gpui::{AppContext as _, BorrowAppContext, TestAppContext};
    use language_model::{LanguageModelRegistry, LanguageModelToolResultContent};
    use project::project_settings::ProjectSettings;
    use serde_json::json;
    use settings::{Settings as _, SettingsStore};
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        reset_registry_for_tests();
        crate::task_worktree_placement::set_data_dir_override_for_tests(Some(
            crate::task_worktree_placement::default_test_data_dir(),
        ));
        crate::task_worktree_placement::set_home_dir_override_for_tests(Some(
            crate::task_worktree_placement::default_test_home_dir(),
        ));
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            ProjectSettings::register(cx);
            agent_settings::AgentSettings::register(cx);
        });
    }

    fn tool_error_text(content: LanguageModelToolResultContent) -> String {
        match content {
            LanguageModelToolResultContent::Text(text) => text.to_string(),
            other => panic!("expected text error, got: {other:?}"),
        }
    }

    #[gpui::test]
    async fn test_detect_repo_author(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        init_test(cx);
        let temp_dir = tempfile::tempdir().unwrap();
        assert_eq!(detect_repo_author(None, temp_dir.path()).await, None);
    }

    #[test]
    fn test_subagent_session_guard_drop_unregisters() {
        reset_registry_for_tests();
        let task_id = AgentTaskId::from("TASK-GUARD-TEST");
        assert!(!has_active_subagent_session(&task_id));

        {
            let _guard = SubagentSessionGuard::test_new(task_id.clone());
            assert!(has_active_subagent_session(&task_id));
        }

        // Drop of guard must automatically unregister the session
        assert!(!has_active_subagent_session(&task_id));
    }

    #[gpui::test]
    async fn test_ensure_task_worktree_idempotent(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-100"),
            parent_id: None,
            goal_id: None,
            title: "Test worktree task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await;
        assert!(
            path1.is_ok(),
            "ensure_task_worktree failed: {:?}",
            path1.err()
        );
        let path1 = path1.unwrap();
        assert!(path1.to_string_lossy().contains("agent-task-TASK-100"));

        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await;
        assert!(path2.is_ok(), "idempotent call failed: {:?}", path2.err());
        assert_eq!(path1, path2.unwrap());
    }

    #[gpui::test]
    async fn test_two_tasks_get_distinct_worktrees(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let first_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-DIST-1"),
            parent_id: None,
            goal_id: None,
            title: "First task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let second_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-DIST-2"),
            parent_id: None,
            goal_id: None,
            title: "Second task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["docs/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let first_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &first_task, cx))
            .await
            .expect("first worktree should be created");
        let second_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &second_task, cx))
            .await
            .expect("second worktree should be created");

        assert_ne!(first_path, second_path);
        assert!(
            first_path
                .to_string_lossy()
                .contains("agent-task-TASK-DIST-1")
        );
        assert!(
            second_path
                .to_string_lossy()
                .contains("agent-task-TASK-DIST-2")
        );

        // Both directories exist in the project's filesystem and the main
        // worktree root is still present.
        assert!(fs.is_dir(&first_path).await);
        assert!(fs.is_dir(&second_path).await);
        assert!(fs.is_dir("/root".as_ref()).await);
    }

    fn multi_repo_task(id: &str, status: AgentTaskStatus) -> AgentTaskSummary {
        AgentTaskSummary {
            id: AgentTaskId::from(id),
            parent_id: None,
            goal_id: None,
            title: format!("Task {id}"),
            status,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        }
    }

    async fn insert_multi_repo_project(
        fs: &Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> Entity<Project> {
        fs.insert_tree(
            path!("/root/proj"),
            json!({
                "repo_a": { ".git": { "HEAD": "ref: refs/heads/main\n" } },
                "repo_b": { ".git": { "HEAD": "ref: refs/heads/main\n" } },
                "repo_c": { ".git": { "HEAD": "ref: refs/heads/main\n" } },
            }),
        )
        .await;

        for repo in ["repo_a", "repo_b", "repo_c"] {
            let dot_git = PathBuf::from(format!("/root/proj/{repo}/.git"));
            let sha = format!("{repo}-sha");
            fs.with_git_state(&dot_git, true, |state| {
                state.refs.insert("refs/heads/main".into(), sha.clone());
                state.refs.insert("HEAD".into(), sha.clone());
                state.branches.insert("main".into());
            })
            .unwrap();
        }

        // Open the project at the repository roots (multi-root layout). Opening
        // it at the umbrella directory would place `../worktrees` inside that
        // open worktree, which now fails closed as a worktree collision.
        Project::test(
            fs.clone(),
            [
                path!("/root/proj/repo_a").as_ref(),
                path!("/root/proj/repo_b").as_ref(),
                path!("/root/proj/repo_c").as_ref(),
            ],
            cx,
        )
        .await
    }

    fn multi_repo_umbrella_path() -> PathBuf {
        PathBuf::from(path!("/root/proj"))
    }

    /// Returns the per-repository placement base (`<base>/<repo-slug>`) that
    /// `ensure_task_worktree` would place tasks for `anchor_path` under.
    fn task_worktree_placement_base_for_tests(
        project: &Entity<Project>,
        cx: &mut TestAppContext,
        anchor_path: &Path,
        path_style: PathStyle,
    ) -> PathBuf {
        project.read_with(cx, |project, cx| {
            let workspace_root = project
                .visible_worktrees(cx)
                .next()
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .unwrap_or_else(|| anchor_path.to_path_buf());
            let worktree_setting =
                ProjectSettings::worktree_directory_for_repo(project, anchor_path, cx);
            let (base, repo_slug) = placement_base_and_repo_slug(
                &workspace_root,
                anchor_path,
                &worktree_setting,
                path_style,
            )
            .unwrap();
            base.join(repo_slug)
        })
    }

    fn project_root_path(project: &Entity<Project>, cx: &mut TestAppContext) -> PathBuf {
        project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .next()
                .expect("project has a root worktree")
                .read(cx)
                .abs_path()
                .to_path_buf()
        })
    }

    #[gpui::test]
    async fn test_task_worktree_context_repo_hint_resolves_repository(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;

        let root = multi_repo_umbrella_path();
        let mut anchors = Vec::new();
        for repo in ["repo_a", "repo_b", "repo_c"] {
            let hint = root.join(repo);
            let (_, anchor_path, _, _, _, _) = project
                .read_with(cx, |project, cx| {
                    task_worktree_context(project, Some(&hint), cx)
                })
                .unwrap_or_else(|err| panic!("hint {hint:?} must resolve: {err:#}"));
            assert!(
                anchor_path.starts_with(&hint),
                "anchor {anchor_path:?} must be rooted at the hinted repo {hint:?}"
            );
            anchors.push(anchor_path);
        }

        assert_eq!(anchors.len(), 3);
        assert_ne!(anchors[0], anchors[1]);
        assert_ne!(anchors[1], anchors[2]);
        assert_ne!(anchors[0], anchors[2]);

        let missing = root.join("missing");
        let error = match project.read_with(cx, |project, cx| {
            task_worktree_context(project, Some(&missing), cx)
        }) {
            Ok(_) => panic!("an unmatched hint must fail closed"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(&missing.display().to_string()),
            "error must name the hint path {missing:?}, got: {error}"
        );
    }

    #[gpui::test]
    async fn test_repo_hint_isolates_tasks_per_repository(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;

        let root = multi_repo_umbrella_path();
        let task_a = multi_repo_task("TASK-REPO-A", AgentTaskStatus::Ready);
        let task_b = multi_repo_task("TASK-REPO-B", AgentTaskStatus::Ready);

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    None,
                    None,
                    None,
                    Some(root.join("repo_a")),
                    cx,
                )
            })
            .await
            .expect("worktree in repo_a should be created");
        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_b,
                    None,
                    None,
                    None,
                    Some(root.join("repo_b")),
                    cx,
                )
            })
            .await
            .expect("worktree in repo_b should be created");

        let repo_a_base = task_worktree_placement_base_for_tests(
            &project,
            cx,
            &root.join("repo_a"),
            PathStyle::local(),
        );
        let repo_b_base = task_worktree_placement_base_for_tests(
            &project,
            cx,
            &root.join("repo_b"),
            PathStyle::local(),
        );
        assert_eq!(
            path_a.parent(),
            Some(repo_a_base.as_path()),
            "task A worktree {path_a:?} must be grouped under repo_a's slug {repo_a_base:?}"
        );
        assert_eq!(
            path_b.parent(),
            Some(repo_b_base.as_path()),
            "task B worktree {path_b:?} must be grouped under repo_b's slug {repo_b_base:?}"
        );
        assert_ne!(
            repo_a_base.file_name(),
            repo_b_base.file_name(),
            "same-named repos in different subtrees? repo_a/repo_b must get distinct slugs"
        );
        assert!(fs.is_dir(&path_a).await);
        assert!(fs.is_dir(&path_b).await);
    }

    #[gpui::test]
    async fn test_startup_sweep_removes_only_terminal_worktrees_across_repos(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;

        let root = multi_repo_umbrella_path();
        let terminal_a = multi_repo_task("TASK-SWEEP-A", AgentTaskStatus::Completed);
        let terminal_b = multi_repo_task("TASK-SWEEP-B", AgentTaskStatus::Completed);
        let running_c = multi_repo_task("TASK-SWEEP-C", AgentTaskStatus::Running);

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &terminal_a,
                    None,
                    None,
                    None,
                    Some(root.join("repo_a")),
                    cx,
                )
            })
            .await
            .unwrap();
        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &terminal_b,
                    None,
                    None,
                    None,
                    Some(root.join("repo_b")),
                    cx,
                )
            })
            .await
            .unwrap();
        let path_c = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &running_c,
                    None,
                    None,
                    None,
                    Some(root.join("repo_c")),
                    cx,
                )
            })
            .await
            .unwrap();

        mark_task_terminal(&terminal_a.id);
        mark_task_terminal(&terminal_b.id);

        let tasks = vec![terminal_a.clone(), terminal_b.clone(), running_c.clone()];
        let swept = cx
            .update(|cx| startup_sweep(project.clone(), Some(&tasks), cx))
            .await
            .expect("startup_sweep should succeed");

        assert!(swept.contains(&terminal_a.id));
        assert!(swept.contains(&terminal_b.id));
        assert!(!swept.contains(&running_c.id));
        assert!(
            !fs.is_dir(&path_a).await,
            "terminal worktree in repo_a must be removed"
        );
        assert!(
            !fs.is_dir(&path_b).await,
            "terminal worktree in repo_b must be removed"
        );
        assert!(
            fs.is_dir(&path_c).await,
            "non-terminal worktree in repo_c must be kept"
        );
    }

    /// Finding 2: a project opened at a linked worktree anchors its task
    /// worktrees at the main checkout, which no open repository contains. The
    /// startup sweep must use the already-resolved repository instead of
    /// re-resolving the main checkout as a repo hint.
    #[gpui::test]
    async fn test_startup_sweep_succeeds_when_project_opened_at_linked_worktree(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "my-repo": {
                    ".git": {},
                    "file.txt": "content",
                },
            }),
        )
        .await;

        let dot_git = Path::new("/root/my-repo/.git");
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha".into());
            state.refs.insert("HEAD".into(), "main-sha".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let linked_path = PathBuf::from("/root/my-repo/.zed/worktrees/feature");
        fs.add_linked_worktree_for_repo(
            dot_git,
            false,
            git::repository::Worktree {
                path: linked_path.clone(),
                ref_name: Some("refs/heads/feature".into()),
                sha: "feature-sha".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

        let project = Project::test(fs.clone(), [linked_path.as_path()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        // The anchor is the main checkout, outside every open repository.
        let (_, anchor_path, _, _, _, _) = project
            .read_with(cx, |project, cx| task_worktree_context(project, None, cx))
            .expect("context must resolve at a linked worktree");
        assert_eq!(anchor_path, PathBuf::from("/root/my-repo"));

        let terminal = multi_repo_task("TASK-LINKED-SWEEP", AgentTaskStatus::Completed);
        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &terminal,
                    None,
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .expect("creating the task worktree should succeed");
        assert!(fs.is_dir(&worktree_path).await);
        mark_task_terminal(&terminal.id);

        let tasks = vec![terminal.clone()];
        let swept = cx
            .update(|cx| startup_sweep(project.clone(), Some(&tasks), cx))
            .await
            .expect("startup sweep must not abort when opened at a linked worktree");
        assert!(swept.contains(&terminal.id));
        assert!(
            !fs.is_dir(&worktree_path).await,
            "terminal worktree must be removed"
        );
    }

    /// Finding 4: tasks under one goal must share a repository. A spawn whose
    /// explicit repo diverges from the goal's established repository is
    /// rejected fail-closed instead of anchoring graduation to an arbitrary
    /// repository.
    #[gpui::test]
    async fn test_goal_repo_divergence_is_rejected(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;

        let root = multi_repo_umbrella_path();
        let repo_a = root.join("repo_a");
        let repo_b = root.join("repo_b");

        let goal_id = "GOAL-DIVERGE";
        let task_a = multi_repo_task("TASK-GOAL-A", AgentTaskStatus::Ready);
        cx.update(|cx| {
            ensure_task_worktree_with_policy(
                project.clone(),
                &task_a,
                Some(goal_id.to_string()),
                None,
                None,
                Some(repo_a.clone()),
                cx,
            )
        })
        .await
        .expect("the first goal task should anchor repo_a");

        // An unset repo adopts the established repository.
        let adopted = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, None, cx)
            })
            .expect("adopting the established repository should succeed");
        assert_eq!(adopted.as_deref(), Some(repo_a.as_path()));

        // The same repository is accepted.
        let same = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, Some(repo_a.clone()), cx)
            })
            .expect("the established repository should be accepted");
        assert_eq!(same.as_deref(), Some(repo_a.as_path()));

        // A diverging repository is rejected fail-closed.
        let error = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, Some(repo_b.clone()), cx)
            })
            .expect_err("a diverging repository must be rejected");
        assert!(
            error.to_string().contains("must share a repository"),
            "unexpected error: {error}"
        );
    }

    /// Parallel goal spawns with identical repo and goal parameters must both
    /// succeed. The goal anchor is pinned under the registry write lock before
    /// any worktree registration, so the second spawn no longer races the
    /// first spawn's registration window.
    #[gpui::test]
    async fn test_parallel_goal_spawns_with_identical_repo_both_succeed(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;

        let repo_a = multi_repo_umbrella_path().join("repo_a");
        let goal_id = "GOAL-PARALLEL";
        let task_a = multi_repo_task("TASK-PARALLEL-A", AgentTaskStatus::Ready);
        let task_b = multi_repo_task("TASK-PARALLEL-B", AgentTaskStatus::Ready);

        // Both spawns anchor to repo_a but neither task has a worktree yet.
        let first = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, Some(repo_a.clone()), cx)
            })
            .expect("first spawn should pin repo_a");
        let second = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, Some(repo_a.clone()), cx)
            })
            .expect("second spawn with identical parameters must also succeed");
        assert_eq!(first.as_deref(), Some(repo_a.as_path()));
        assert_eq!(second.as_deref(), Some(repo_a.as_path()));

        // Both tasks create worktrees under the same goal in repo_a.
        let task_a_fut = cx.update(|cx| {
            ensure_task_worktree_with_policy(
                project.clone(),
                &task_a,
                Some(goal_id.to_string()),
                None,
                None,
                Some(repo_a.clone()),
                cx,
            )
        });
        let task_b_fut = cx.update(|cx| {
            ensure_task_worktree_with_policy(
                project.clone(),
                &task_b,
                Some(goal_id.to_string()),
                None,
                None,
                Some(repo_a.clone()),
                cx,
            )
        });
        let (path_a, path_b) = futures::join!(task_a_fut, task_b_fut);
        let path_a = path_a.expect("first parallel task worktree must be created");
        let path_b = path_b.expect("second parallel task worktree must be created");
        assert_ne!(path_a, path_b);

        // A diverging repo is still rejected after the anchor is pinned.
        let repo_b = multi_repo_umbrella_path().join("repo_b");
        let error = project
            .read_with(cx, |project, cx| {
                anchor_repo_to_goal(project, goal_id, Some(repo_b), cx)
            })
            .expect_err("a diverging repository must be rejected");
        assert!(
            error.to_string().contains("must share a repository"),
            "unexpected error: {error}"
        );
    }

    /// Repository identity must compare canonical repository roots, not
    /// `Repository` entity ids. A live task worktree owns its own `Repository`
    /// entity but shares the main checkout root with the repository entity the
    /// goal was anchored to.
    #[test]
    fn test_repository_identity_compares_canonical_roots() {
        let path_style = PathStyle::local();
        let main = PathBuf::from(path!("/root/repo"));
        let linked = PathBuf::from(path!("/root/worktrees/repo/agent-task-TASK-1"));

        // The main checkout entity reports its work directory as the canonical
        // root; the linked worktree entity reports the main checkout via
        // `main_worktree_abs_path`, even though its own work directory differs.
        let main_root = repository_root_path(None, &main, path_style);
        let linked_root = repository_root_path(Some(&main), &linked, path_style);
        assert!(
            identity_paths_match(&main_root, &linked_root, path_style),
            "same repository through different entity roots must compare equal: \
             {main_root:?} vs {linked_root:?}"
        );

        // A different repository must not compare equal.
        let other = PathBuf::from(path!("/root/other-repo"));
        let other_root = repository_root_path(None, &other, path_style);
        assert!(
            !identity_paths_match(&main_root, &other_root, path_style),
            "different repositories must not compare equal"
        );

        // The worktrees-directory prefix match used as a fallback when resolving
        // a task worktree path must be case-insensitive on Windows.
        if path_style.is_windows() {
            let base = PathBuf::from(path!("/root/worktrees/repo"));
            let upper = PathBuf::from(base.to_string_lossy().to_uppercase());
            let worktree_path = upper.join("agent-task-TASK-1");
            assert!(
                identity_path_starts_with(&worktree_path, &base, path_style),
                "Windows fallback prefix match must ignore case: {worktree_path:?} vs {base:?}"
            );
        }
    }

    /// The `repository_for_worktree_path` fallback compares a worktree path
    /// against a repository's worktrees base directory. The base itself (equal
    /// path) and paths below it must both match; sibling paths that merely
    /// share a name prefix must not. Windows matches ignore case and separator
    /// style, Unix matches stay case-sensitive.
    #[test]
    fn test_identity_path_starts_with_fallback_matching() {
        let unix_base = PathBuf::from("/root/worktrees/repo");
        let unix_extended = PathBuf::from("/root/worktrees/repo/agent-task-TASK-1");
        assert!(
            identity_path_starts_with(&unix_base, &unix_base, PathStyle::Unix),
            "equal Unix paths must match"
        );
        assert!(
            identity_path_starts_with(&unix_extended, &unix_base, PathStyle::Unix),
            "extended Unix path must match"
        );
        assert!(
            !identity_path_starts_with(
                &PathBuf::from("/root/worktrees/repo-other/agent-task-TASK-1"),
                &unix_base,
                PathStyle::Unix
            ),
            "sibling Unix path sharing a name prefix must not match"
        );
        assert!(
            !identity_path_starts_with(
                &PathBuf::from("/root/Worktrees/repo/agent-task-TASK-1"),
                &unix_base,
                PathStyle::Unix
            ),
            "Unix fallback match must stay case-sensitive"
        );

        let windows_base = PathBuf::from(r"C:\root\worktrees\repo");
        let windows_upper = PathBuf::from(r"c:\ROOT\Worktrees\REPO");
        let windows_extended = PathBuf::from(r"C:\ROOT\WORKTREES\REPO\agent-task-TASK-1");
        assert!(
            identity_path_starts_with(&windows_base, &windows_base, PathStyle::Windows),
            "equal Windows paths must match"
        );
        assert!(
            identity_path_starts_with(&windows_base, &windows_upper, PathStyle::Windows),
            "equal Windows paths differing only in case must match"
        );
        assert!(
            identity_path_starts_with(&windows_extended, &windows_base, PathStyle::Windows),
            "extended Windows path differing in case must match"
        );
        assert!(
            identity_path_starts_with(
                &PathBuf::from("C:/root/worktrees/repo/agent-task-TASK-1"),
                &windows_base,
                PathStyle::Windows
            ),
            "Windows fallback match must ignore separator style"
        );
        assert!(
            !identity_path_starts_with(
                &PathBuf::from(r"C:\root\worktrees\repo-other\agent-task-TASK-1"),
                &windows_base,
                PathStyle::Windows
            ),
            "sibling Windows path sharing a name prefix must not match"
        );
    }

    /// P0: when the task worktree path falls inside an open worktree (an
    /// umbrella root that contains a nested repository anchor),
    /// `find_or_create_worktree` returns the containing worktree. Creation must
    /// fail closed instead of silently registering the umbrella worktree.
    #[gpui::test]
    async fn test_umbrella_worktree_collision_fails_closed(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/umbrella"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" },
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "../worktrees" } }"# },
                "nested": { ".git": { "HEAD": "ref: refs/heads/main\n" } },
            }),
        )
        .await;

        for repo in ["umbrella", "umbrella/nested"] {
            let dot_git = PathBuf::from(format!("/root/{repo}/.git"));
            let sha = format!("{repo}-sha");
            fs.with_git_state(&dot_git, true, |state| {
                state.refs.insert("refs/heads/main".into(), sha.clone());
                state.refs.insert("HEAD".into(), sha.clone());
                state.branches.insert("main".into());
            })
            .unwrap();
        }

        let project = Project::test(fs.clone(), [path!("/root/umbrella").as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let root = project_root_path(&project, cx);
        let nested = root.join("nested");
        let task = multi_repo_task("TASK-COLLIDE", AgentTaskStatus::Ready);

        let (_, anchor_path, workspace_root, path_style, worktree_setting, _) = project
            .read_with(cx, |project, cx| {
                task_worktree_context(project, Some(&nested), cx)
            })
            .expect("nested repository anchor must resolve");
        let expected_worktree_path = task_worktree_path(
            &workspace_root,
            &anchor_path,
            &worktree_setting,
            path_style,
            &task.id,
        )
        .expect("worktree path must resolve");
        assert!(
            expected_worktree_path.starts_with(&root),
            "nested anchor worktree {expected_worktree_path:?} must land inside the open umbrella {root:?}"
        );

        let error = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(nested.clone()),
                    cx,
                )
            })
            .await
            .expect_err("a task worktree inside an open worktree must fail closed");

        let message = error.to_string();
        assert!(
            message.contains("git worktree collision"),
            "error must describe the collision, got: {message}"
        );
        assert!(
            message.contains(&expected_worktree_path.display().to_string()),
            "error must name the task worktree path, got: {message}"
        );
        assert!(
            message.contains(&root.display().to_string()),
            "error must name the containing worktree root, got: {message}"
        );
        assert!(
            message.contains("multi-root") && message.contains("git.worktree_directory"),
            "error must recommend a fix, got: {message}"
        );
        assert!(
            message.contains("absolute and relative paths")
                && message.contains("application data directory"),
            "error must explain the supported setting forms and default, got: {message}"
        );
        assert!(
            !message.contains("must be a relative path"),
            "error must not claim only relative paths are supported, got: {message}"
        );
        assert!(
            !fs.is_dir(&expected_worktree_path).await,
            "created git worktree must be removed on collision"
        );
        assert!(
            task_worktree_path_for_id(&task.id).is_none(),
            "collision must unregister the task worktree"
        );
    }

    /// A relative `git.worktree_directory` in the open linked worktree is
    /// honored when the repository anchor is the main checkout.
    #[gpui::test]
    async fn test_relative_worktree_directory_from_linked_worktree_anchor(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "repo": {
                    ".git": {},
                    "file.txt": "main content",
                },
            }),
        )
        .await;

        let dot_git = PathBuf::from(path!("/root/repo/.git"));
        fs.with_git_state(&dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha".into());
            state.refs.insert("HEAD".into(), "main-sha".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        // The linked worktree is opened as the project. Its project-local
        // settings file sets a relative worktree_directory.
        let linked_path = PathBuf::from(path!("/root/worktrees/feature"));
        fs.insert_tree(
            &linked_path,
            json!({
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "../task-worktrees" } }"# },
            }),
        )
        .await;
        fs.add_linked_worktree_for_repo(
            &dot_git,
            false,
            git::repository::Worktree {
                path: linked_path.clone(),
                ref_name: Some("refs/heads/feature".into()),
                sha: "feature-sha".into(),
                is_main: false,
                is_bare: false,
            },
        )
        .await;

        let project = Project::test(fs.clone(), [linked_path.as_path()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let (_, anchor_path, _, path_style, worktree_setting, _) = project
            .read_with(cx, |project, cx| task_worktree_context(project, None, cx))
            .expect("context must resolve at a linked worktree");
        assert_eq!(anchor_path, PathBuf::from(path!("/root/repo")));

        // The relative setting must be read from the open worktree's settings
        // and resolved against the repository anchor.
        assert!(
            !worktree_setting.is_empty(),
            "relative git.worktree_directory in the open worktree must be honored, \
             got empty setting (global fallback)"
        );

        let task = multi_repo_task("TASK-REL-LINKED", AgentTaskStatus::Ready);
        let result = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(anchor_path.clone()),
                    cx,
                )
            })
            .await;
        let worktree_path =
            result.expect("relative worktree_directory should create the task worktree");

        // The final resolved path lands outside the open linked worktree.
        assert!(
            !worktree_path.starts_with(&linked_path),
            "task worktree {worktree_path:?} must not land inside the open linked worktree"
        );

        let expected_base = PathBuf::from(path!("/root/task-worktrees"))
            .join(slug_for_path(&anchor_path, path_style));
        assert!(
            worktree_path.starts_with(&expected_base),
            "task worktree {worktree_path:?} must resolve relative to the repository anchor under {expected_base:?}"
        );
        assert!(fs.is_dir(&worktree_path).await);
    }

    /// A relative `git.worktree_directory` that resolves inside the open
    /// worktree must fail closed through the collision guard, which evaluates
    /// the final resolved path.
    #[gpui::test]
    async fn test_relative_worktree_directory_collision_guard_evaluates_resolved_path(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/repo"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" },
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "../repo/task-worktrees" } }"# },
            }),
        )
        .await;

        let dot_git = PathBuf::from(path!("/root/repo/.git"));
        fs.with_git_state(&dot_git, true, |state| {
            state.refs.insert("refs/heads/main".into(), "repo-sha".into());
            state.refs.insert("HEAD".into(), "repo-sha".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/repo").as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let repo_root = PathBuf::from(path!("/root/repo"));
        let task = multi_repo_task("TASK-REL-COLLIDE", AgentTaskStatus::Ready);
        let resolved_worktree = repo_root
            .join("task-worktrees")
            .join(slug_for_path(&repo_root, PathStyle::local()))
            .join(format!("agent-task-{}", task.id));

        let error = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(repo_root.clone()),
                    cx,
                )
            })
            .await
            .expect_err(
                "relative worktree_directory resolving inside the open worktree must fail closed",
            );

        let message = error.to_string();
        assert!(
            message.contains("git worktree collision"),
            "error must describe the collision, got: {message}"
        );
        assert!(
            message.contains(&resolved_worktree.display().to_string()),
            "collision guard must evaluate the final resolved path, got: {message}"
        );
        assert!(
            task_worktree_path_for_id(&task.id).is_none(),
            "collision must unregister the task worktree"
        );
        assert!(
            !fs.is_dir(&resolved_worktree).await,
            "created git worktree must be removed on collision"
        );
    }

    /// A project-local `git.worktree_directory` in the umbrella root resolving
    /// outside the umbrella root places task worktrees under the local base.
    #[gpui::test]
    async fn test_task_worktree_honors_project_local_worktree_directory(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/umbrella"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" },
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "../local-worktrees" } }"# },
                "nested": { ".git": { "HEAD": "ref: refs/heads/main\n" } },
            }),
        )
        .await;

        for repo in ["umbrella", "umbrella/nested"] {
            let dot_git = PathBuf::from(format!("/root/{repo}/.git"));
            let sha = format!("{repo}-sha");
            fs.with_git_state(&dot_git, true, |state| {
                state.refs.insert("refs/heads/main".into(), sha.clone());
                state.refs.insert("HEAD".into(), sha.clone());
                state.branches.insert("main".into());
            })
            .unwrap();
        }

        let project = Project::test(fs.clone(), [path!("/root/umbrella").as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let umbrella = PathBuf::from(path!("/root/umbrella"));
        let task = multi_repo_task("TASK-LOCAL-BASE", AgentTaskStatus::Ready);
        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(umbrella.clone()),
                    cx,
                )
            })
            .await
            .expect("project-local worktree_directory should move the task worktree outside the umbrella");

        let local_base = PathBuf::from(path!("/root/local-worktrees"));
        let repo_base = local_base.join(slug_for_path(&umbrella, PathStyle::local()));
        assert!(
            worktree_path.starts_with(&repo_base),
            "task worktree {worktree_path:?} must be under the local base {repo_base:?}"
        );
        assert_eq!(
            worktree_path,
            repo_base.join(format!("agent-task-{}", task.id))
        );
        assert!(fs.is_dir(&worktree_path).await);
    }

    /// Without a project-local setting, task worktrees land in the data-dir
    /// default `<data-dir>/worktrees/<workspace-slug>/<repo-slug>/agent-task-<id>`
    /// rather than a depth-dependent `../worktrees/<repo>` path.
    #[gpui::test]
    async fn test_task_worktree_default_worktree_directory_regression(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let project = insert_multi_repo_project(&fs, cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let task = multi_repo_task("TASK-DEFAULT-BASE", AgentTaskStatus::Ready);
        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(multi_repo_umbrella_path().join("repo_a")),
                    cx,
                )
            })
            .await
            .expect("default worktree directory should create the task worktree");

        let workspace_root = project_root_path(&project, cx);
        let path_style = PathStyle::local();
        let expected_base = task_worktree_data_dir()
            .join("worktrees")
            .join(slug_for_path(&workspace_root, path_style))
            .join(slug_for_path(&multi_repo_umbrella_path().join("repo_a"), path_style));
        assert_eq!(
            worktree_path,
            expected_base.join(format!("agent-task-{}", task.id)),
            "task worktree must follow the data-dir default layout"
        );
        assert!(
            !worktree_path.starts_with(&multi_repo_umbrella_path()),
            "task worktree {worktree_path:?} must not depend on repository depth"
        );
        assert!(fs.is_dir(&worktree_path).await);
    }

    /// A project-local `git.worktree_directory` resolving outside the project
    /// root creates the task worktree on disk outside the host project, and an
    /// isolated subagent thread reads files from that worktree only: relative
    /// paths resolve inside it and absolute host paths are denied.
    #[gpui::test]
    async fn test_task_worktree_outside_project_worktree_directory(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/proj"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" },
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "../../outside" } }"# },
                "file.txt": "host content",
            }),
        )
        .await;

        let dot_git = PathBuf::from(path!("/root/proj/.git"));
        fs.with_git_state(&dot_git, true, |state| {
            state.refs.insert("refs/heads/main".into(), "proj-sha".into());
            state.refs.insert("HEAD".into(), "proj-sha".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/proj").as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let repo_root = PathBuf::from(path!("/root/proj"));
        let task = multi_repo_task("TASK-OUTSIDE", AgentTaskStatus::Ready);
        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(repo_root.clone()),
                    cx,
                )
            })
            .await
            .expect("outside-project worktree_directory should create the task worktree");

        let outside_base = PathBuf::from(path!("/outside"))
            .join(slug_for_path(&repo_root, PathStyle::local()));
        assert!(
            worktree_path.starts_with(&outside_base),
            "task worktree {worktree_path:?} must be under the outside base {outside_base:?}"
        );
        assert!(
            !worktree_path.starts_with(&PathBuf::from(path!("/root"))),
            "task worktree {worktree_path:?} must live outside the project tree"
        );
        assert!(
            worktree_path
                .ends_with(format!("agent-task-{}", task.id))
                && fs.is_dir(&worktree_path).await,
            "task worktree {worktree_path:?} must exist on disk under agent-task-{}",
            task.id
        );

        // Write a file into the created worktree in a fresh subdirectory so
        // the worktree root itself is not clobbered.
        fs.insert_tree(
            worktree_path.join("docs"),
            json!({ "notes.txt": "worktree content" }),
        )
        .await;
        cx.run_until_parked();

        let (worktree_entity, _) = project
            .read_with(cx, |project, cx| project.find_worktree(&worktree_path, cx))
            .expect("task worktree should be open in the project");
        worktree_entity
            .read_with(cx, |tree, _| tree.as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        let action_log = cx.new(|_| ActionLog::new(project.clone()));
        let tool = Arc::new(ReadFileTool::new(project.clone(), action_log, true));

        let thread = cx.update(|cx| {
            let project_context = cx.new(|_cx| crate::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| crate::tools::ContextServerRegistry::new(context_server_store, cx));
            cx.new(|cx| {
                let mut t = crate::Thread::new(
                    project.clone(),
                    project_context,
                    context_server_registry,
                    crate::Templates::new(),
                    None,
                    cx,
                );
                t.set_task_worktree(Some(worktree_path.clone()));
                t
            })
        });

        let (event_stream, _) = ToolCallEventStream::test_with_thread(&thread);

        // A relative path reads the file from the task worktree, never the
        // host repository checkout.
        let result = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: "docs/notes.txt".to_string(),
                    start_line: None,
                    end_line: None,
                };
                tool.clone()
                    .run(ToolInput::resolved(input), event_stream.clone(), cx)
            })
            .await
            .expect("relative path should read the task worktree file");
        let content_str = match result {
            LanguageModelToolResultContent::Text(text) => text,
            other => panic!("expected text output, got: {other:?}"),
        };
        assert!(
            content_str.contains("worktree content"),
            "expected worktree content, got: {content_str}"
        );
        assert!(
            !content_str.contains("host content"),
            "must never read host repository content"
        );

        // An absolute host path is denied in the isolated thread.
        let host_file_abs = PathBuf::from(path!("/root/proj")).join("file.txt");
        let error = cx
            .update(|cx| {
                let input = ReadFileToolInput {
                    path: host_file_abs.to_string_lossy().into_owned(),
                    start_line: None,
                    end_line: None,
                };
                tool.clone()
                    .run(ToolInput::resolved(input), event_stream, cx)
            })
            .await
            .expect_err("absolute host path must be denied in the isolated thread");
        let err_text = tool_error_text(error);
        assert!(
            err_text.contains("is outside the isolated task worktree"),
            "error message must name the allowed root: {err_text}"
        );
    }

    /// An explicit project-local `git.worktree_directory` that keeps task
    /// worktrees inside the open project worktree must fail closed through the
    /// git worktree collision guard, leaving no directory and no registration.
    #[gpui::test]
    async fn test_task_worktree_explicit_setting_inside_open_worktree_collides(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/repo"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" },
                ".zed": { "settings.json": r#"{ "git": { "worktree_directory": "wt-inside" } }"# },
            }),
        )
        .await;

        let dot_git = PathBuf::from(path!("/root/repo/.git"));
        fs.with_git_state(&dot_git, true, |state| {
            state.refs.insert("refs/heads/main".into(), "repo-sha".into());
            state.refs.insert("HEAD".into(), "repo-sha".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root/repo").as_ref()], cx).await;
        project
            .update(cx, |project, cx| project.git_scans_complete(cx))
            .await;
        cx.run_until_parked();

        let repo_root = PathBuf::from(path!("/root/repo"));
        let task = multi_repo_task("TASK-INSIDE-COLLIDE", AgentTaskStatus::Ready);
        let expected_worktree_path = repo_root
            .join("wt-inside")
            .join(slug_for_path(&repo_root, PathStyle::local()))
            .join(format!("agent-task-{}", task.id));

        let error = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    Some(repo_root.clone()),
                    cx,
                )
            })
            .await
            .expect_err("a task worktree inside the open worktree must fail closed");

        let message = error.to_string();
        assert!(
            message.contains("git worktree collision"),
            "error must describe the collision, got: {message}"
        );
        assert!(
            message.contains(&expected_worktree_path.display().to_string()),
            "error must name the task worktree path, got: {message}"
        );
        assert!(
            task_worktree_path_for_id(&task.id).is_none(),
            "collision must unregister the task worktree"
        );
        assert!(
            !fs.is_dir(&expected_worktree_path).await,
            "created git worktree must be removed on collision"
        );
    }

    #[gpui::test]
    async fn test_task_worktree_is_invisible_in_project(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-INVIS-1"),
            parent_id: None,
            goal_id: None,
            title: "Invisible worktree task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let initial_visible_count =
            project.read_with(cx, |project, cx| project.visible_worktrees(cx).count());
        assert_eq!(initial_visible_count, 1);

        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(project.clone(), &task, None, None, None, None, cx)
            })
            .await
            .expect("task worktree should be created");

        // After ensuring task worktree, it exists on disk
        assert!(fs.is_dir(&worktree_path).await);

        // The task worktree must NOT be in visible_worktrees
        let visible_worktrees = project.read_with(cx, |project, cx| {
            project
                .visible_worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>()
        });
        assert_eq!(
            visible_worktrees.len(),
            1,
            "task worktree should not increase visible worktrees count"
        );
        assert!(
            !visible_worktrees.iter().any(|path| {
                path == &worktree_path
                    || util::paths::normalize_lexically(path).ok()
                        == util::paths::normalize_lexically(&worktree_path).ok()
            }),
            "task worktree must not be among project visible worktrees"
        );

        // Invisible task worktrees are retained in project worktrees (worktree_store) for buffers/LSP/tools
        let all_worktrees = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>()
        });
        assert!(
            all_worktrees.iter().any(|path| {
                path == &worktree_path
                    || util::paths::normalize_lexically(path).ok()
                        == util::paths::normalize_lexically(&worktree_path).ok()
            }),
            "task worktree must be present in project worktrees"
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .expect("auto cleanup should succeed");
        assert!(cleaned, "worktree should be cleaned up");

        // After cleanup, worktree is removed from project worktrees
        let remaining_worktrees = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                .collect::<Vec<_>>()
        });
        assert!(
            !remaining_worktrees.iter().any(|path| {
                path == &worktree_path
                    || util::paths::normalize_lexically(path).ok()
                        == util::paths::normalize_lexically(&worktree_path).ok()
            }),
            "task worktree should be removed from project worktrees after auto-cleanup"
        );

        // After cleanup, worktree directory is removed from disk
        assert!(!fs.is_dir(&worktree_path).await);
    }

    #[gpui::test]
    async fn test_ensure_goal_branch_lazy_idempotent_no_worktree(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

        // Before ensure_goal_branch, agent-goal/GOAL-1 does not exist
        let dot_git = std::path::Path::new("/root/.git");
        let has_goal_initially = fs
            .with_git_state(dot_git, false, |state| {
                state.branches.contains("agent-goal/GOAL-1")
            })
            .unwrap();
        assert!(!has_goal_initially);

        // First call: lazily creates ref without worktree checkout
        let branch = cx
            .update(|cx| ensure_goal_branch(project.clone(), "GOAL-1", None, cx))
            .await
            .expect("ensure_goal_branch should succeed");
        assert_eq!(branch, "agent-goal/GOAL-1");

        // Verify ref exists in git
        let has_goal_after = fs
            .with_git_state(dot_git, false, |state| {
                state.branches.contains("agent-goal/GOAL-1")
                    || state.refs.contains_key("refs/heads/agent-goal/GOAL-1")
            })
            .unwrap();
        assert!(has_goal_after, "agent-goal/GOAL-1 must exist in git");

        // Verify NO worktree directory was created for the goal branch
        assert!(
            !fs.is_dir(std::path::Path::new("/root/agent-goal-GOAL-1"))
                .await
        );
        assert!(
            !fs.is_dir(std::path::Path::new("/worktrees/root/agent-goal-GOAL-1"))
                .await
        );

        // Second call: idempotent, returns same branch
        let branch2 = cx
            .update(|cx| ensure_goal_branch(project.clone(), "GOAL-1", None, cx))
            .await
            .expect("second ensure_goal_branch should succeed");
        assert_eq!(branch2, "agent-goal/GOAL-1");
    }

    #[test]
    fn test_normalize_goal_id_and_graduation_ref_guard() {
        reset_registry_for_tests();

        assert_eq!(normalize_goal_id("GOAL-1"), "GOAL-1");
        assert_eq!(normalize_goal_id("agent-goal/GOAL-1"), "GOAL-1");
        assert_eq!(normalize_goal_id("agent-goal/agent-goal/GOAL-1"), "GOAL-1");
        assert_eq!(
            normalize_goal_id("agent-goal/agent-goal/agent-goal/GOAL-1"),
            "GOAL-1"
        );
        assert_eq!(normalize_goal_id("agent-task/TASK-1"), "agent-task/TASK-1");

        assert!(assert_safe_graduation_ref("agent-goal/GOAL-1").is_ok());
        assert!(assert_safe_graduation_ref("refs/heads/agent-goal/GOAL-1").is_ok());
        assert!(assert_safe_graduation_ref("agent-goal/agent-goal/GOAL-1").is_err());
        assert!(assert_safe_graduation_ref("refs/heads/agent-goal/agent-goal/GOAL-1").is_err());
    }

    #[gpui::test]
    async fn test_resume_nested_goal_branch_normalizes_fork_base(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let dot_git = std::path::Path::new("/root/.git");
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-nested".into());
            state.refs.insert("HEAD".into(), "main-sha-nested".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        // Persisted state left behind by a version that compounded the prefix.
        let task_id = AgentTaskId::from("TASK-NESTED-GOAL");
        register_task_worktree_policy(
            &task_id,
            PathBuf::from("/root/agent-task-TASK-NESTED-GOAL"),
            Some("agent-goal/agent-goal/GOAL-X".to_string()),
            Some("agent-goal/agent-goal/GOAL-X".to_string()),
            None,
            None,
        );
        let stored = task_worktree_goal_branch(&task_id).expect("stored goal branch");
        assert_eq!(stored, "agent-goal/agent-goal/GOAL-X");

        // Resume re-ensures the goal branch from the stored value.
        let goal_branch = cx
            .update(|cx| ensure_goal_branch(project.clone(), &stored, None, cx))
            .await
            .expect("ensure goal branch");
        assert_eq!(goal_branch, "agent-goal/GOAL-X");

        let task = AgentTaskSummary {
            id: task_id.clone(),
            parent_id: None,
            goal_id: None,
            title: "Resumed task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    Some(stored),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .expect("ensure task worktree");
        assert!(fs.is_dir(&path).await);

        assert_eq!(
            task_worktree_goal_branch(&task_id),
            Some("agent-goal/GOAL-X".to_string())
        );
        assert_eq!(
            task_worktree_base_ref(&task_id),
            Some("agent-goal/GOAL-X".to_string())
        );

        fs.with_git_state(dot_git, false, |state| {
            assert!(state.branches.contains("agent-goal/GOAL-X"));
            assert!(
                !state.branches.contains("agent-goal/agent-goal/GOAL-X"),
                "nested branch must not be created"
            );
            assert!(state.refs.contains_key("refs/heads/agent-goal/GOAL-X"));
            assert!(
                !state
                    .refs
                    .keys()
                    .any(|r| r.contains("agent-goal/agent-goal/")),
                "phantom nested ref must not be created"
            );
        })
        .unwrap();
    }

    #[gpui::test]
    async fn test_ensure_task_worktree_with_goal_id_and_base_branch(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let dot_git = std::path::Path::new("/root/.git");
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-123".into());
            state.refs.insert("HEAD".into(), "main-sha-123".into());
            state.branches.insert("main".into());
            state
                .refs
                .insert("refs/heads/feature-prev".into(), "prev-sha-456".into());
            state.branches.insert("feature-prev".into());
        })
        .unwrap();

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ENS-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Case 1: task with goal_id forks from goal-tip
        let path1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task1,
                    Some("GOAL-42".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);
        assert_eq!(
            task_worktree_goal_branch(&task1.id),
            Some("agent-goal/GOAL-42".to_string())
        );
        assert_eq!(
            task_worktree_base_ref(&task1.id),
            Some("agent-goal/GOAL-42".to_string())
        );

        // Case 2: task with both goal_id and base_branch -> base_branch prioritized as fork base
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ENS-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    Some("GOAL-42".to_string()),
                    Some("feature-prev".to_string()),
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);
        assert_eq!(
            task_worktree_goal_branch(&task2.id),
            Some("agent-goal/GOAL-42".to_string())
        );
        assert_eq!(
            task_worktree_base_ref(&task2.id),
            Some("feature-prev".to_string())
        );

        // Case 3: base_branch matches agent-goal/* -> auto-creates goal branch
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ENS-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let path3 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task3,
                    None,
                    Some("agent-goal/AUTO-GOAL".to_string()),
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path3).await);
        assert_eq!(
            task_worktree_base_ref(&task3.id),
            Some("agent-goal/AUTO-GOAL".to_string())
        );

        // Case 4: unknown base_branch -> error
        let task4 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ENS-4"),
            parent_id: None,
            goal_id: None,
            title: "Task 4".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let result4 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task4,
                    None,
                    Some("nonexistent-branch".to_string()),
                    None,
                    None,
                    cx,
                )
            })
            .await;
        assert!(result4.is_err());
        let err_msg = result4.unwrap_err().to_string();
        assert!(err_msg.contains("branch not found"));

        // Case 5: task_id without goal_id/base_branch -> previous behavior (from HEAD main)
        let task5 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ENS-5"),
            parent_id: None,
            goal_id: None,
            title: "Task 5".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let path5 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task5, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path5).await);
        assert_eq!(task_worktree_goal_branch(&task5.id), None);
        assert_eq!(task_worktree_base_ref(&task5.id), None);
    }

    #[gpui::test]
    async fn test_acceptance_fast_forward_merge_moves_goal_ref_without_checkout(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                },
                "initial.txt": "initial base"
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        // Seed valid OID shas so `is_ancestor` can walk the commit graph.
        let goal_sha_oid = fs::string_to_oid("goal-sha-100");
        let goal_sha = goal_sha_oid.to_string();
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), goal_sha.clone());
            state.refs.insert("HEAD".into(), goal_sha.clone());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-FF-1"),
            parent_id: None,
            goal_id: None,
            title: "FF Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    Some("GOAL-FF".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("file_ff.txt"),
            &"fast forward content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        // Commit the task worktree, then record a valid-OID task tip whose
        // single parent is the goal tip, proving the fast-forward ancestry.
        cx.spawn({
            let fs = fs.clone();
            let worktree_path = worktree_path.clone();
            let task_id = task.id.to_string();
            move |mut cx| async move {
                commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
            }
        })
        .await
        .unwrap();

        let task_sha_oid = fs::string_to_oid("task-ff-sha-200");
        let task_sha = task_sha_oid.to_string();
        fs.set_commit_data(
            dot_git,
            [(
                git::repository::CommitData {
                    sha: task_sha_oid,
                    parents: smallvec::smallvec![goal_sha_oid],
                    author_name: "Test User".into(),
                    author_email: "test@example.com".into(),
                    commit_timestamp: 0,
                    subject: "FF task".into(),
                    message: "FF task".into(),
                },
                false,
            )],
        );
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/agent-task/TASK-FF-1".into(), task_sha.clone());
            state
                .refs
                .insert("agent-task/TASK-FF-1".into(), task_sha.clone());
        })
        .unwrap();

        let outcome = cx
            .update(|cx| merge_task_branch_into_goal(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            MergeOutcome::FastForward {
                target_ref: "refs/heads/agent-goal/GOAL-FF".to_string(),
                sha: task_sha.clone(),
            },
            "goal tip is an ancestor of the task tip, so the merge must fast-forward"
        );

        let goal_sha = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/agent-goal/GOAL-FF").cloned()
            })
            .unwrap();
        assert_eq!(goal_sha, Some(task_sha));

        let main_sha = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/main").cloned()
            })
            .unwrap();
        assert_eq!(main_sha, Some(goal_sha_oid.to_string()));
    }

    #[gpui::test]
    async fn test_acceptance_non_fast_forward_two_tasks_serialized_dag_parents(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-200".into());
            state.refs.insert("HEAD".into(), "main-sha-200".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task_a = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NFF-A"),
            parent_id: None,
            goal_id: None,
            title: "Task A".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task_b = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NFF-B"),
            parent_id: None,
            goal_id: None,
            title: "Task B".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    Some("GOAL-NFF".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_b,
                    Some("GOAL-NFF".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_a.join("file_a.txt"),
            &"task a content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        fs.save(
            &path_b.join("file_b.txt"),
            &"task b content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_a = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        let sha_a = details_a.merged_into.expect("task a merged").sha;

        let details_b = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_b.id, false, cx))
            .await
            .unwrap();
        assert_eq!(details_b.merge_conflict, None);
        let merged_b = details_b.merged_into.expect("task b merged");
        let merge_sha = merged_b.sha;

        let history = get_goal_history_entries("GOAL-NFF");
        assert_eq!(history.len(), 2, "history should contain 2 merge entries");

        assert_eq!(history[0].0, sha_a);
        assert_eq!(history[0].1, task_a.id);
        assert_eq!(history[0].2, vec!["file_a.txt".to_string()]);

        assert_eq!(history[1].0, merge_sha);
        assert_eq!(history[1].1, task_b.id);
        assert_eq!(history[1].2, vec!["file_b.txt".to_string()]);

        let current_goal_sha = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/agent-goal/GOAL-NFF").cloned()
            })
            .unwrap();
        assert_eq!(current_goal_sha, Some(merge_sha));
    }

    #[gpui::test]
    async fn test_is_ancestor_walks_commit_parents(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        let git_repo = fs.open_repo(dot_git, None).unwrap();

        // Build a small DAG via `commit_tree`, which populates the fake
        // repo's `commit_data` so the reader can walk commit parents:
        //
        //   root -> a -> b
        //               \-> merge (parents: a, c)
        //         a -> c (diverged from b)
        let root = git_repo
            .commit_tree("tree-root".into(), vec![], "root".into(), None)
            .await
            .unwrap();
        let a = git_repo
            .commit_tree("tree-a".into(), vec![root.clone()], "a".into(), None)
            .await
            .unwrap();
        let b = git_repo
            .commit_tree("tree-b".into(), vec![a.clone()], "b".into(), None)
            .await
            .unwrap();
        let c = git_repo
            .commit_tree("tree-c".into(), vec![a.clone()], "c".into(), None)
            .await
            .unwrap();
        let merge = git_repo
            .commit_tree(
                "tree-merge".into(),
                vec![a.clone(), c.clone()],
                "merge".into(),
                None,
            )
            .await
            .unwrap();

        // Ancestors on the first-parent chain are found.
        assert_eq!(
            is_ancestor(&git_repo, &root, &b).await.unwrap(),
            Some(true),
            "root is an ancestor of b"
        );
        assert_eq!(
            is_ancestor(&git_repo, &a, &b).await.unwrap(),
            Some(true),
            "a is an ancestor of b"
        );
        assert_eq!(
            is_ancestor(&git_repo, &b, &a).await.unwrap(),
            Some(false),
            "b is not an ancestor of a"
        );
        // Diverged tips are not ancestors of each other.
        assert_eq!(
            is_ancestor(&git_repo, &b, &c).await.unwrap(),
            Some(false),
            "b and c diverge"
        );
        // A merge commit contains both of its parent histories.
        assert_eq!(
            is_ancestor(&git_repo, &c, &merge).await.unwrap(),
            Some(true),
            "c is an ancestor of the merge commit"
        );
        // Identical tips are trivially ancestors.
        assert_eq!(is_ancestor(&git_repo, &a, &a).await.unwrap(), Some(true));
        // A missing object yields None (unprovable), not false.
        let missing = fs::string_to_oid("missing-commit-sha").to_string();
        assert_eq!(
            is_ancestor(&git_repo, &a, &missing).await.unwrap(),
            None,
            "a missing object cannot be proven either way"
        );
    }

    /// Walks the fake repository's recorded commit graph (merge commits from
    /// `commit_tree`) and the explicit `tip_parents` edges supplied for
    /// synthetic task commits, returning whether `ancestor` is reachable from
    /// `descendant` through commit parents. Parent OIDs recorded by the fake
    /// repo are mapped back to raw tip strings via the supplied aliases.
    fn fake_commit_is_ancestor(
        fs: &FakeFs,
        dot_git: &Path,
        tip_parents: &HashMap<String, Vec<String>>,
        ancestor: &str,
        descendant: &str,
    ) -> bool {
        fs.with_git_state(dot_git, false, |state| {
            // Build a lookup from hashed-parent OID string -> raw sha string.
            let mut oid_to_raw: HashMap<String, String> = HashMap::new();
            for raw in tip_parents.keys() {
                oid_to_raw.insert(fs::string_to_oid(raw).to_string(), raw.clone());
            }
            let graph: HashMap<String, Vec<String>> = state
                .graph_commits
                .iter()
                .map(|commit| {
                    (
                        commit.sha.to_string(),
                        commit
                            .parents
                            .iter()
                            .map(|p| {
                                let p = p.to_string();
                                oid_to_raw.get(&p).cloned().unwrap_or(p)
                            })
                            .collect(),
                    )
                })
                .collect();
            let mut stack = vec![descendant.to_string()];
            let mut visited = HashSet::new();
            while let Some(sha) = stack.pop() {
                if sha == ancestor {
                    return true;
                }
                if !visited.insert(sha.clone()) {
                    continue;
                }
                let resolved = state.refs.get(&sha).cloned().unwrap_or(sha);
                if resolved == ancestor {
                    return true;
                }
                if let Some(parents) = graph.get(&resolved) {
                    stack.extend(parents.iter().cloned());
                }
                if let Some(parents) = tip_parents.get(&resolved) {
                    stack.extend(parents.iter().cloned());
                }
            }
            false
        })
        .unwrap()
    }

    /// Returns the parent list of a merge commit recorded in the fake repo's
    /// graph, mapped back to raw sha strings where known.
    fn fake_commit_parents(
        fs: &FakeFs,
        dot_git: &Path,
        tip_parents: &HashMap<String, Vec<String>>,
        sha: &str,
    ) -> Option<Vec<String>> {
        let mut oid_to_raw: HashMap<String, String> = HashMap::new();
        for raw in tip_parents.keys() {
            oid_to_raw.insert(fs::string_to_oid(raw).to_string(), raw.clone());
        }
        fs.with_git_state(dot_git, false, |state| {
            state
                .graph_commits
                .iter()
                .find(|commit| commit.sha.to_string() == sha)
                .map(|commit| {
                    commit
                        .parents
                        .iter()
                        .map(|p| {
                            let p = p.to_string();
                            oid_to_raw.get(&p).cloned().unwrap_or(p)
                        })
                        .collect()
                })
        })
        .unwrap()
    }

    #[gpui::test]
    async fn test_regression_resumed_task_merge_back_preserves_sibling_integration_merges(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": { "HEAD": "ref: refs/heads/main\n" }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-resume".into());
            state.refs.insert("HEAD".into(), "main-sha-resume".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let goal_id = "GOAL-RESUME";

        let task_a = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RESUME-A"),
            parent_id: None,
            goal_id: None,
            title: "Task A".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task_b = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RESUME-B"),
            parent_id: None,
            goal_id: None,
            title: "Task B".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    Some(goal_id.to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_b,
                    Some(goal_id.to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_a.join("file_a.txt"),
            &"task a content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();
        fs.save(
            &path_b.join("file_b.txt"),
            &"task b content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        // Integrate task A, then task B, producing a goal branch with an
        // integration merge commit for each sibling task.
        let details_a = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        let task_a_tip = details_a.merged_into.expect("task a merged").sha;

        let details_b = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_b.id, false, cx))
            .await
            .unwrap();
        let task_b_tip = details_b.head_sha.clone().expect("task b committed");
        let goal_before_resume = details_b.merged_into.expect("task b merged").sha;

        // Sanity: the goal tip before the resume contains both task tips.
        // Task commits are synthetic strings not recorded in the fake graph,
        // so record the known parent edges for the ancestry walk.
        let mut tip_parents: HashMap<String, Vec<String>> = HashMap::new();
        tip_parents.insert(task_a_tip.clone(), vec![]);
        tip_parents.insert(task_b_tip.clone(), vec![]);
        assert!(fake_commit_is_ancestor(
            &fs,
            dot_git,
            &tip_parents,
            &task_a_tip,
            &goal_before_resume
        ));
        assert!(fake_commit_is_ancestor(
            &fs,
            dot_git,
            &tip_parents,
            &task_b_tip,
            &goal_before_resume
        ));

        // Simulate the resume path: the task worktree is ensured again from the
        // goal while the existing task branch stays on the old tip. The ensure
        // records the CURRENT goal tip as the task's base sha even though the
        // existing task branch does not contain it. A merge-back that trusted
        // `base_sha == goal_sha` as a fast-forward would then move the goal ref
        // to the bare task tip, dropping the sibling integration merges.
        let resumed_path = cx
            .update(|cx| {
                ensure_task_worktree_with_options(
                    project.clone(),
                    &task_a,
                    Some(goal_id.to_string()),
                    None,
                    None,
                    None,
                    false,
                    cx,
                )
            })
            .await
            .unwrap();
        assert_eq!(
            task_worktree_base_sha(&task_a.id),
            Some(goal_before_resume.clone()),
            "re-ensure records the current goal tip as the base sha"
        );
        assert_eq!(
            task_worktree_checkout_target(&task_a.id),
            None,
            "resumed task must remain in worktree (merge-back) mode"
        );

        // The resumed session commits a new change on top of task A's tip.
        fs.save(
            &resumed_path.join("file_a_followup.txt"),
            &"task a followup".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_resumed = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        assert_eq!(details_resumed.commit_error, None);
        assert_eq!(details_resumed.merge_conflict, None);
        let resumed_task_tip = details_resumed.head_sha.clone();
        let merged = details_resumed
            .merged_into
            .expect("resumed task must merge back into the goal branch");
        let goal_after_resume = merged.sha;

        if let Some(ref resumed_task_tip) = resumed_task_tip {
            // The resumed commit was created on top of the existing task tip.
            tip_parents.insert(resumed_task_tip.clone(), vec![task_a_tip.clone()]);
        }

        assert_ne!(
            goal_after_resume, goal_before_resume,
            "goal tip must advance"
        );
        assert_eq!(
            task_worktree_goal_branch(&task_a.id),
            Some(format!("agent-goal/{goal_id}")),
        );

        // The bug advanced the goal ref to the bare task tip, dropping the
        // sibling integration merges. Assert the new goal tip still contains
        // the previous goal tip (with both sibling integration merges), the
        // sibling task tip, and the resumed task's new commit.
        assert!(
            fake_commit_is_ancestor(
                &fs,
                dot_git,
                &tip_parents,
                &goal_before_resume,
                &goal_after_resume
            ),
            "previous goal tip ({goal_before_resume}) must stay reachable from {goal_after_resume}"
        );
        assert!(
            fake_commit_is_ancestor(&fs, dot_git, &tip_parents, &task_b_tip, &goal_after_resume),
            "sibling task tip ({task_b_tip}) must remain reachable from the new goal tip"
        );
        assert!(
            fake_commit_is_ancestor(&fs, dot_git, &tip_parents, &task_a_tip, &goal_after_resume),
            "previous task tip ({task_a_tip}) must remain reachable from the new goal tip"
        );
        if let Some(ref resumed_task_tip) = resumed_task_tip {
            assert_ne!(
                resumed_task_tip, &goal_after_resume,
                "goal tip must not be the bare resumed task tip"
            );
            assert!(
                fake_commit_is_ancestor(
                    &fs,
                    dot_git,
                    &tip_parents,
                    resumed_task_tip,
                    &goal_after_resume
                ),
                "resumed task tip must be reachable from the new goal tip"
            );
        }

        // The new goal tip must be a merge commit (2 parents), not a
        // fast-forward pointer to the task branch tip.
        let merge_parents = fake_commit_parents(&fs, dot_git, &tip_parents, &goal_after_resume)
            .expect("new goal tip must be a recorded merge commit");
        assert_eq!(
            merge_parents.len(),
            2,
            "resumed merge-back must create a two-parent merge commit on the goal branch"
        );
        assert!(
            merge_parents.contains(&goal_before_resume),
            "merge commit parents must include the previous goal tip"
        );
        if let Some(ref resumed_task_tip) = resumed_task_tip {
            assert!(
                merge_parents.contains(resumed_task_tip),
                "merge commit parents must include the resumed task tip"
            );
        }
    }

    #[gpui::test]
    async fn test_acceptance_merge_conflict_fail_open_retention(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-300".into());
            state.refs.insert("HEAD".into(), "main-sha-300".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task_c1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-CONF-1"),
            parent_id: None,
            goal_id: None,
            title: "Task C1".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task_c2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-CONF-2"),
            parent_id: None,
            goal_id: None,
            title: "Task C2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_c1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_c1,
                    Some("GOAL-CONF".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        let path_c2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_c2,
                    Some("GOAL-CONF".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_c1.join("conflict.txt"),
            &"c1 edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        fs.save(
            &path_c2.join("conflict.txt"),
            &"c2 edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_c1 = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_c1.id, false, cx))
            .await
            .unwrap();
        let sha_c1 = details_c1.merged_into.unwrap().sha;

        let details_c2 = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_c2.id, false, cx))
            .await
            .unwrap();

        assert_eq!(details_c2.merged_into, None);
        assert_eq!(
            details_c2.merge_conflict,
            Some(vec!["conflict.txt".to_string()])
        );

        let serialized = serde_json::to_value(&details_c2).unwrap();
        assert_eq!(serialized["merged_into"], serde_json::Value::Null);
        assert_eq!(
            serialized["merge_conflict"],
            serde_json::json!(["conflict.txt"])
        );

        let goal_sha_after = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/agent-goal/GOAL-CONF").cloned()
            })
            .unwrap();
        assert_eq!(goal_sha_after, Some(sha_c1));
        assert!(details_c2.head_sha.is_some());

        mark_task_terminal(&task_c2.id);
        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task_c2.id, cx))
            .await
            .unwrap();
        assert!(!cleaned, "worktree must be retained on merge conflict");
        assert!(
            fs.is_dir(&path_c2).await,
            "worktree directory must survive auto_cleanup on conflict"
        );
        assert_eq!(
            task_worktree_merge_conflict(&task_c2.id),
            Some(vec!["conflict.txt".to_string()])
        );
    }

    #[gpui::test]
    async fn test_acceptance_merge_invariant_before_task_complete(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-400".into());
            state.refs.insert("HEAD".into(), "main-sha-400".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-INV-1"),
            parent_id: None,
            goal_id: None,
            title: "Invariant Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    Some("GOAL-INV".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("inv.txt"),
            &"invariant verified".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        assert!(!is_task_terminal(&task.id));
        assert!(task_worktree_isolation_details(&task.id).is_none());

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();

        assert!(!is_task_terminal(&task.id));
        assert!(task_worktree_isolation_details(&task.id).is_some());
        let merged_sha = details.merged_into.unwrap().sha;

        let goal_sha = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/agent-goal/GOAL-INV").cloned()
            })
            .unwrap();
        assert_eq!(goal_sha, Some(merged_sha));

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task.id);
        assert!(is_task_terminal(&task.id));
        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert!(!fs.is_dir(&worktree_path).await);
    }

    #[gpui::test]
    async fn test_acceptance_e2e_goal_transport_task_a_to_task_b(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-500".into());
            state.refs.insert("HEAD".into(), "main-sha-500".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_a = AgentTaskSummary {
            id: AgentTaskId::from("TASK-E2E-A"),
            parent_id: None,
            goal_id: None,
            title: "Task A".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    Some("GOAL-E2E".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_a.join("module_a.rs"),
            &"pub fn a() -> usize { 42 }".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_a = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        assert!(details_a.merged_into.is_some());

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task_a.id);
        let cleaned_a = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task_a.id, cx))
            .await
            .unwrap();
        assert!(cleaned_a);
        assert!(!fs.is_dir(&path_a).await);

        let task_b = AgentTaskSummary {
            id: AgentTaskId::from("TASK-E2E-B"),
            parent_id: None,
            goal_id: None,
            title: "Task B".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_b,
                    Some("GOAL-E2E".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        let file_a_in_b = path_b.join("module_a.rs");
        assert!(
            fs.is_file(&file_a_in_b).await,
            "TASK-B worktree must contain module_a.rs from TASK-A"
        );
        let content_in_b = fs.load(&file_a_in_b).await.unwrap();
        assert_eq!(content_in_b, "pub fn a() -> usize { 42 }");

        fs.save(
            &path_b.join("module_b.rs"),
            &"pub fn b() -> usize { 84 }".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_b = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_b.id, false, cx))
            .await
            .unwrap();
        assert!(details_b.merged_into.is_some());

        let goal_files = get_goal_files("GOAL-E2E");
        assert!(goal_files.contains_key(PathBuf::from("module_a.rs").as_path()));
        assert!(goal_files.contains_key(PathBuf::from("module_b.rs").as_path()));
    }

    #[gpui::test]
    async fn test_acceptance_reviewer_on_branch_goal_reads_integrated_state(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-rev".into());
            state.refs.insert("HEAD".into(), "main-sha-rev".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_a = AgentTaskSummary {
            id: AgentTaskId::from("TASK-REV-A"),
            parent_id: None,
            goal_id: None,
            title: "Task A".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    Some("GOAL-REV".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_a.join("module_a.rs"),
            &"pub fn a() -> usize { 42 }".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_a = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        assert!(details_a.merged_into.is_some());

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task_a.id);
        let cleaned_a = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task_a.id, cx))
            .await
            .unwrap();
        assert!(cleaned_a);
        assert!(!fs.is_dir(&path_a).await);

        // Reviewer task: on_branch: "goal"
        let reviewer_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-REV-REVIEWER"),
            parent_id: None,
            goal_id: None,
            title: "Reviewer Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_reviewer = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &reviewer_task,
                    Some("GOAL-REV".to_string()),
                    None,
                    Some("goal".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        // Read integrated state: module_a.rs from TASK-A must be present
        let file_a_in_rev = path_reviewer.join("module_a.rs");
        assert!(
            fs.is_file(&file_a_in_rev).await,
            "reviewer on on_branch:goal must see module_a.rs from merged TASK-A"
        );
        let content = fs.load(&file_a_in_rev).await.unwrap();
        assert_eq!(content, "pub fn a() -> usize { 42 }");

        // Read-only profile makes no edits -> changed_files: 0
        let details_rev = cx
            .update(|cx| {
                commit_and_merge_task_worktree(project.clone(), &reviewer_task.id, false, cx)
            })
            .await
            .unwrap();

        assert_eq!(details_rev.mode, "checkout");
        assert_eq!(details_rev.branch, "agent-goal/GOAL-REV");
        assert_eq!(details_rev.base_branch, None);
        assert_eq!(details_rev.changed_files, 0);
        assert_eq!(details_rev.merged_into, None);
        assert_eq!(details_rev.commit_error, None);
        assert_eq!(details_rev.merge_conflict, None);
    }

    #[gpui::test]
    async fn test_acceptance_inspector_on_branch_agent_task_x(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-insp".into());
            state.refs.insert("HEAD".into(), "main-sha-insp".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_x = AgentTaskSummary {
            id: AgentTaskId::from("TASK-X"),
            parent_id: None,
            goal_id: None,
            title: "Task X".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_x = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_x,
                    Some("GOAL-INSP".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_x.join("task_x_file.txt"),
            &"task x artifact content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_x = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_x.id, false, cx))
            .await
            .unwrap();
        assert!(details_x.merged_into.is_some());

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task_x.id);
        let cleaned_x = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task_x.id, cx))
            .await
            .unwrap();
        assert!(cleaned_x);

        // Inspector task: on_branch: "agent-task/TASK-X"
        let inspector_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-INSPECTOR"),
            parent_id: None,
            goal_id: None,
            title: "Inspector Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_insp = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &inspector_task,
                    None,
                    None,
                    Some("agent-task/TASK-X".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        let file_x_in_insp = path_insp.join("task_x_file.txt");
        assert!(
            fs.is_file(&file_x_in_insp).await,
            "inspector on on_branch:agent-task/TASK-X must see task_x_file.txt"
        );
        let content = fs.load(&file_x_in_insp).await.unwrap();
        assert_eq!(content, "task x artifact content");

        let details_insp = cx
            .update(|cx| {
                commit_and_merge_task_worktree(project.clone(), &inspector_task.id, false, cx)
            })
            .await
            .unwrap();

        assert_eq!(details_insp.mode, "checkout");
        assert_eq!(details_insp.branch, "agent-task/TASK-X");
        assert_eq!(details_insp.base_branch, None);
        assert_eq!(details_insp.merged_into, None);
    }

    fn contracted_test_task(id: &str, title: &str) -> AgentTaskSummary {
        AgentTaskSummary {
            id: AgentTaskId::from(id),
            parent_id: None,
            goal_id: None,
            title: title.to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        }
    }

    fn expected_task_worktree_path(
        cx: &mut TestAppContext,
        project: &Entity<Project>,
        task_id: &AgentTaskId,
    ) -> PathBuf {
        cx.update(|cx| {
            let (_, anchor_path, workspace_root, path_style, worktree_setting, _) =
                task_worktree_context(project.read(cx), None, cx).unwrap();
            task_worktree_path(
                &workspace_root,
                &anchor_path,
                &worktree_setting,
                path_style,
                task_id,
            )
            .unwrap()
        })
    }

    /// Commits a task branch, releases its worktree, and returns the sha the
    /// branch is contracted at.
    async fn setup_contracted_task_branch(
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, Arc<FakeFs>, AgentTaskSummary, String) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-contract".into());
            state.refs.insert("HEAD".into(), "main-sha-contract".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = contracted_test_task("TASK-CONTRACT", "Contracted Task");

        let path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(project.clone(), &task, None, None, None, None, cx)
            })
            .await
            .unwrap();
        fs.save(
            &path.join("contracted.txt"),
            &"contracted content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();
        let contracted_sha = details
            .head_sha
            .clone()
            .expect("a committed task branch must record a head sha");
        assert_eq!(task_contracted_sha(&task.id), Some(contracted_sha.clone()));

        // Release the worktree so a reviewer may claim the branch.
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task.id);
        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert_eq!(
            task_contracted_sha(&task.id),
            Some(contracted_sha.clone()),
            "the contracted sha must survive worktree release"
        );

        (project, fs, task, contracted_sha)
    }

    #[gpui::test]
    async fn test_on_branch_worktree_matching_contracted_sha_succeeds(cx: &mut TestAppContext) {
        let (project, fs, reviewed, _contracted_sha) = setup_contracted_task_branch(cx).await;

        let reviewer = contracted_test_task("TASK-CONTRACT-REV", "Reviewer");
        let branch = format!("agent-task/{}", reviewed.id);
        let path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &reviewer,
                    None,
                    None,
                    Some(branch.clone()),
                    None,
                    cx,
                )
            })
            .await
            .expect("a checkout at the contracted sha must succeed");

        assert_eq!(
            path,
            expected_task_worktree_path(cx, &project, &reviewer.id)
        );
        assert!(fs.is_dir(&path).await);
        assert!(
            fs.is_file(&path.join("contracted.txt")).await,
            "the reviewer must see the reviewed branch content"
        );
        assert_eq!(task_worktree_checkout_target(&reviewer.id), Some(branch));
    }

    #[gpui::test]
    async fn test_on_branch_worktree_mismatched_contracted_sha_fails(cx: &mut TestAppContext) {
        let (project, fs, reviewed, contracted_sha) = setup_contracted_task_branch(cx).await;

        // Simulate a reset/rebase window: the branch ref moved away from the
        // sha that was contracted for the task.
        let dot_git = std::path::Path::new(path!("/root/.git"));
        let branch = format!("agent-task/{}", reviewed.id);
        let branch_ref = format!("refs/heads/{branch}");
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert(branch_ref.clone(), "reset-in-progress-sha".into());
            state
                .refs
                .insert(branch.clone(), "reset-in-progress-sha".into());
        })
        .unwrap();

        let reviewer = contracted_test_task("TASK-CONTRACT-REV", "Reviewer");
        let branch = format!("agent-task/{}", reviewed.id);
        let error = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &reviewer,
                    None,
                    None,
                    Some(branch.clone()),
                    None,
                    cx,
                )
            })
            .await
            .expect_err("a checkout off the contracted sha must fail");

        let message = format!("{error:#}");
        assert!(
            message.contains("worktree base != contracted sha"),
            "unexpected error: {message}"
        );
        assert!(
            message.contains(&contracted_sha),
            "the error must name the contracted sha: {message}"
        );

        let reviewer_path = expected_task_worktree_path(cx, &project, &reviewer.id);
        assert!(
            !fs.is_dir(&reviewer_path).await,
            "the rejected worktree must not be left on disk"
        );
        assert_eq!(
            task_worktree_path_for_id(&reviewer.id),
            None,
            "the task worktree must not be started"
        );
        assert_eq!(task_worktree_checkout_target(&reviewer.id), None);
    }

    #[gpui::test]
    async fn test_acceptance_double_checkout_error_and_cleanup_releases(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-exc".into());
            state.refs.insert("HEAD".into(), "main-sha-exc".into());
            state.branches.insert("main".into());
            state
                .refs
                .insert("refs/heads/shared-branch".into(), "shared-sha".into());
            state.branches.insert("shared-branch".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-EXC-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-EXC-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task 1 checks out shared-branch
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task1,
                    None,
                    None,
                    Some("shared-branch".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        // Task 2 concurrently attempts to check out the same shared-branch
        let result2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    Some("shared-branch".to_string()),
                    None,
                    cx,
                )
            })
            .await;
        assert!(result2.is_err());
        let err_msg = result2.unwrap_err().to_string();
        assert_eq!(
            err_msg,
            "branch shared-branch is checked out by task TASK-EXC-1; serialize or use on_branch after it completes"
        );

        drop(guard1);

        // Task 1 completes and cleans up
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task1.id);
        let cleaned1 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task1.id, cx))
            .await
            .unwrap();
        assert!(cleaned1);
        assert!(!fs.is_dir(&path1).await);

        // Task 2 retry now succeeds after Task 1 is terminal/cleaned up
        let path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    Some("shared-branch".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);
    }

    #[gpui::test]
    async fn test_regression_merge_conflict_on_branch_takeover_releases_stale_worktree(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-reg".into());
            state.refs.insert("HEAD".into(), "main-sha-reg".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_b = AgentTaskSummary {
            id: AgentTaskId::from("TASK-B"),
            parent_id: None,
            goal_id: Some("GOAL-REG".to_string()),
            title: "Task B".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let task_a = AgentTaskSummary {
            id: AgentTaskId::from("TASK-A"),
            parent_id: None,
            goal_id: Some("GOAL-REG".to_string()),
            title: "Task A".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let task_rec = AgentTaskSummary {
            id: AgentTaskId::from("TASK-REC"),
            parent_id: None,
            goal_id: None,
            title: "Recovery Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Both Task B and Task A create worktrees branched from the same initial goal state
        let path_b = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_b,
                    Some("GOAL-REG".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        let guard_a = SubagentSessionGuard::test_new(task_a.id.clone());
        let path_a = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_a,
                    Some("GOAL-REG".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_b.join("conflict.txt"),
            &"task b goal edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        fs.save(
            &path_a.join("conflict.txt"),
            &"task a conflicting edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        // Task B commits and merges first, advancing the goal branch
        let details_b = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_b.id, false, cx))
            .await
            .unwrap();
        assert!(details_b.merged_into.is_some());

        // Task A commits and attempts to merge, producing a merge conflict
        let details_a = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_a.id, false, cx))
            .await
            .unwrap();
        assert_eq!(details_a.merged_into, None);
        assert_eq!(
            details_a.merge_conflict,
            Some(vec!["conflict.txt".to_string()])
        );

        // Session guard drops, but task A is NOT marked terminal
        drop(guard_a);
        assert!(!is_task_terminal(&task_a.id));
        assert!(fs.is_dir(&path_a).await);

        // A new spawn with on_branch "agent-task/TASK-A" succeeds!
        let path_rec = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_rec,
                    None,
                    None,
                    Some(format!("agent-task/{}", task_a.id)),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        // Task A's worktree was released, and TASK-REC's worktree now exists
        assert!(!fs.is_dir(&path_a).await);
        assert!(fs.is_dir(&path_rec).await);
    }

    #[gpui::test]
    async fn test_branch_busy_by_active_sessions_not_terminal_status(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-busy".into());
            state.refs.insert("HEAD".into(), "main-sha-busy".into());
            state.branches.insert("main".into());
            state
                .refs
                .insert("refs/heads/branch-c".into(), "branch-c-sha".into());
            state.branches.insert("branch-c".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-C-1"),
            parent_id: None,
            goal_id: None,
            title: "Task C1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-C-2"),
            parent_id: None,
            goal_id: None,
            title: "Task C2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task 1 checks out branch-c with an active session guard
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task1,
                    None,
                    None,
                    Some("branch-c".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        // While Task 1's session is active, Task 2 is blocked
        let err2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    Some("branch-c".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap_err();
        assert_eq!(
            err2.to_string(),
            "branch branch-c is checked out by task TASK-C-1; serialize or use on_branch after it completes"
        );

        // Task 1's session guard drops, but Task 1 is still non-terminal
        drop(guard1);
        assert!(!is_task_terminal(&task1.id));

        // Now Task 2 can claim branch-c because Task 1 is inactive
        let path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    Some("branch-c".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);
        assert!(!fs.is_dir(&path1).await);
    }

    #[gpui::test]
    async fn test_commit_error_worktree_never_released_on_claim(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-err".into());
            state.refs.insert("HEAD".into(), "main-sha-err".into());
            state.branches.insert("main".into());
            state
                .refs
                .insert("refs/heads/branch-d".into(), "branch-d-sha".into());
            state.branches.insert("branch-d".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-D-1"),
            parent_id: None,
            goal_id: None,
            title: "Task D1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-D-2"),
            parent_id: None,
            goal_id: None,
            title: "Task D2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task1,
                    None,
                    None,
                    Some("branch-d".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        // Record a commit error for Task 1
        record_task_worktree_commit_error(&task1.id, "disk full during commit".to_string());

        // Task 1 has zero active sessions, but has a commit error.
        // Task 2 attempts to claim branch-d: must fail with explicit error and NOT evict Task 1.
        let result = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    Some("branch-d".to_string()),
                    None,
                    cx,
                )
            })
            .await;

        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("cannot release worktree for task TASK-D-1 holding branch branch-d due to unrecovered commit error: disk full during commit; inspect or resolve that worktree manually"),
            "unexpected error message: {err_msg}"
        );

        // Task 1's worktree directory must NOT be evicted
        assert!(fs.is_dir(&path1).await);
    }

    #[gpui::test]
    async fn test_acceptance_on_branch_validation_errors(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-val".into());
            state.refs.insert("HEAD".into(), "main-sha-val".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-VAL"),
            parent_id: None,
            goal_id: None,
            title: "Validation Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // 1. on_branch + base_branch mutually exclusive
        let err1 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    Some("base-b".to_string()),
                    Some("on-b".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap_err();
        assert!(err1.to_string().contains("mutually exclusive"));

        // 2. on_branch: "goal" requires goal_id
        let err2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    Some("goal".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap_err();
        assert_eq!(err2.to_string(), "on_branch 'goal' requires goal_id");

        // 3. missing branch -> branch not found
        let err3 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    None,
                    None,
                    Some("nonexistent-branch".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap_err();
        assert_eq!(err3.to_string(), "branch not found: nonexistent-branch");
    }

    #[gpui::test]
    async fn test_acceptance_on_branch_write_commits_directly_without_merge_back(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-dir".into());
            state.refs.insert("HEAD".into(), "main-sha-dir".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_merge_agent = AgentTaskSummary {
            id: AgentTaskId::from("TASK-MERGE-AGENT"),
            parent_id: None,
            goal_id: None,
            title: "Merge Agent".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_merge_agent,
                    Some("GOAL-DIRECT".to_string()),
                    None,
                    Some("goal".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path.join("direct_fix.rs"),
            &"pub fn resolved() -> bool { true }".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| {
                commit_and_merge_task_worktree(project.clone(), &task_merge_agent.id, false, cx)
            })
            .await
            .unwrap();

        assert_eq!(details.mode, "checkout");
        assert_eq!(details.branch, "agent-goal/GOAL-DIRECT");
        assert_eq!(details.base_branch, None);
        assert_eq!(details.changed_files, 1);
        assert_eq!(details.merged_into, None);
        assert_eq!(details.commit_error, None);
        assert_eq!(details.merge_conflict, None);

        let goal_files = get_goal_files("GOAL-DIRECT");
        assert!(goal_files.contains_key(PathBuf::from("direct_fix.rs").as_path()));
    }

    #[gpui::test]
    async fn test_acceptance_goal_graduation_summary_and_tgs_publication(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-grad-100".into());
            state.refs.insert("HEAD".into(), "main-sha-grad-100".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.context_servers.insert(
                        "tgs".into(),
                        project::project_settings::ContextServerSettings::Stdio {
                            enabled: true,
                            remote: false,
                            command: ContextServerCommand {
                                path: "somebinary".into(),
                                args: Vec::new(),
                                env: None,
                                timeout: None,
                                platforms: Default::default(),
                            },
                        }
                        .into(),
                    );
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set up fake TGS context server that receives artifact_publish
        let (tool_calls_tx, mut tool_calls_rx) = mpsc::unbounded();
        let fake_transport = context_server::test::create_fake_transport("tgs", cx.executor())
            .on_request::<context_server::types::requests::Initialize, _>(
                move |_params| async move {
                    context_server::types::InitializeResponse {
                        protocol_version: context_server::types::ProtocolVersion(
                            context_server::types::LATEST_PROTOCOL_VERSION.to_string(),
                        ),
                        server_info: context_server::types::Implementation {
                            name: "tgs".into(),
                            title: None,
                            version: "1.0.0".to_string(),
                            description: None,
                        },
                        capabilities: context_server::types::ServerCapabilities {
                            tools: Some(context_server::types::ToolsCapabilities {
                                list_changed: Some(true),
                            }),
                            ..Default::default()
                        },
                        meta: None,
                    }
                },
            )
            .on_request::<context_server::types::requests::CallTool, _>(move |params| {
                let tool_calls_tx = tool_calls_tx.clone();
                async move {
                    tool_calls_tx.unbounded_send(params).unwrap();
                    context_server::types::CallToolResponse {
                        content: vec![context_server::types::ToolResponseContent::Text {
                            text: "artifact published ok".into(),
                        }],
                        is_error: None,
                        meta: None,
                        structured_content: None,
                    }
                }
            });

        let context_server_store = project.read_with(cx, |p, _| p.context_server_store());
        context_server_store.update(cx, |store, cx| {
            store.start_server(
                Arc::new(ContextServer::new(
                    ContextServerId("tgs".into()),
                    Arc::new(fake_transport),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-GRAD-1"),
            parent_id: None,
            goal_id: None,
            title: "Graduation Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    Some("GOAL-GRAD-1".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("feature.rs"),
            &"pub fn feature() -> bool { true }".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();
        assert!(details.merged_into.is_some());
        let tip_sha = details.merged_into.as_ref().unwrap().sha.clone();

        // Trigger graduation publication
        let summary = cx
            .update(|cx| prepare_and_publish_goal_graduation(project.clone(), "GOAL-GRAD-1", cx))
            .await
            .unwrap();

        assert_eq!(summary.goal_id, "GOAL-GRAD-1");
        assert_eq!(summary.goal_branch, "agent-goal/GOAL-GRAD-1");
        assert_eq!(summary.base_branch, "main");
        assert_eq!(summary.tip_sha, Some(tip_sha));
        assert_eq!(summary.commits_count, 1);
        assert_eq!(summary.merged_tasks, vec!["TASK-GRAD-1".to_string()]);
        assert!(!summary.graduation_blocked);
        assert_eq!(summary.pr_proposal.title, "Graduate goal GOAL-GRAD-1");
        assert!(
            summary
                .pr_proposal
                .body
                .contains("Release Notes:\n\n- N/A\n")
        );
        assert!(summary.pr_proposal.command.contains("gh pr create"));

        // Verify task_ref artifact was published from task commit/merge
        let task_call = tool_calls_rx
            .next()
            .await
            .expect("must receive task artifact_publish call");
        assert_eq!(task_call.name, "artifact_publish");
        let task_args = task_call.arguments.expect("must have task tool arguments");
        assert_eq!(task_args["task_id"], "TASK-GRAD-1");
        assert_eq!(task_args["kind"], "task_ref");

        // Goal-level publication is intentionally skipped: TGS artifacts are
        // task-scoped and `artifact_publish` rejects GOAL-* ids with a
        // non-retryable INVALID_ARGUMENT.
        match tool_calls_rx.try_recv() {
            Err(_) => {}
            Ok(call) => {
                panic!(
                    "expected no goal-level artifact_publish call, got {}",
                    call.name
                )
            }
        }

        // Verify summary stored in registry
        let stored = get_goal_graduation_summary("GOAL-GRAD-1");
        assert!(stored.is_some());
        assert_eq!(stored.unwrap().goal_id, "GOAL-GRAD-1");
    }

    #[gpui::test]
    async fn test_acceptance_goal_graduation_blocked_by_unmerged_conflicts(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-blk".into());
            state.refs.insert("HEAD".into(), "main-sha-blk".into());
            state.branches.insert("main".into());
            state.refs.insert(
                "refs/heads/agent-goal/GOAL-BLK".into(),
                "goal-sha-blk".into(),
            );
            state.branches.insert("agent-goal/GOAL-BLK".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task_ok = AgentTaskId::from("TASK-OK");
        let task_conflict = AgentTaskId::from("TASK-CONF");

        register_task_worktree_policy(
            &task_ok,
            PathBuf::from("/fake/ok"),
            Some("agent-goal/GOAL-BLK".to_string()),
            None,
            None,
            None,
        );
        register_task_worktree_policy(
            &task_conflict,
            PathBuf::from("/fake/conf"),
            Some("agent-goal/GOAL-BLK".to_string()),
            None,
            None,
            None,
        );

        record_goal_tip_sha("GOAL-BLK", "goal-sha-blk".to_string());
        record_task_worktree_merge_conflict(
            &task_conflict,
            vec!["src/conflict.rs".to_string(), "docs/readme.md".to_string()],
        );

        let summary = cx
            .update(|cx| prepare_goal_graduation(project.clone(), "GOAL-BLK", cx))
            .await
            .unwrap();

        assert!(
            summary.graduation_blocked,
            "must be blocked by unmerged conflict"
        );
        assert_eq!(summary.unmerged_conflicts.len(), 1);
        assert_eq!(summary.unmerged_conflicts[0].task_id, "TASK-CONF");
        assert_eq!(
            summary.unmerged_conflicts[0].conflict_files,
            vec!["src/conflict.rs".to_string(), "docs/readme.md".to_string()]
        );
        assert!(
            summary
                .pr_proposal
                .body
                .contains("⚠️ **Graduation is currently blocked by merge conflicts:**")
        );
        assert!(summary.pr_proposal.body.contains("src/conflict.rs"));
        assert!(summary.pr_proposal.body.contains("docs/readme.md"));
        assert!(summary.pr_proposal.body.contains("TASK-CONF"));
    }

    #[gpui::test]
    async fn test_acceptance_cleanup_graduated_goal_removes_branches_and_preserves_main(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state.refs.insert(
                "refs/heads/main".into(),
                "main-sha-preserved-forever".into(),
            );
            state
                .refs
                .insert("HEAD".into(), "main-sha-preserved-forever".into());
            state.branches.insert("main".into());

            state.refs.insert(
                "refs/heads/agent-goal/GOAL-CLEANUP".into(),
                "goal-sha-1".into(),
            );
            state.branches.insert("agent-goal/GOAL-CLEANUP".into());

            state.refs.insert(
                "refs/heads/agent-task/TASK-CLN-1".into(),
                "task-1-sha".into(),
            );
            state.branches.insert("agent-task/TASK-CLN-1".into());

            state.refs.insert(
                "refs/heads/agent-task/TASK-CLN-2".into(),
                "task-2-sha".into(),
            );
            state.branches.insert("agent-task/TASK-CLN-2".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task1 = AgentTaskId::from("TASK-CLN-1");
        let task2 = AgentTaskId::from("TASK-CLN-2");

        register_task_worktree_policy(
            &task1,
            PathBuf::from("/fake/cln1"),
            Some("agent-goal/GOAL-CLEANUP".to_string()),
            None,
            None,
            None,
        );
        register_task_worktree_policy(
            &task2,
            PathBuf::from("/fake/cln2"),
            Some("agent-goal/GOAL-CLEANUP".to_string()),
            None,
            None,
            None,
        );
        record_goal_tip_sha("GOAL-CLEANUP", "goal-sha-1".to_string());
        mark_task_terminal(&task1);
        mark_task_terminal(&task2);

        // Prepare graduation summary so goal has graduation summary
        let _ = cx
            .update(|cx| prepare_goal_graduation(project.clone(), "GOAL-CLEANUP", cx))
            .await
            .unwrap();
        assert!(get_goal_graduation_summary("GOAL-CLEANUP").is_some());

        // Perform cleanup of graduated goal
        cx.update(|cx| cleanup_graduated_goal(project.clone(), "GOAL-CLEANUP", cx))
            .await
            .unwrap();

        // 1. Goal branch and task branches MUST be deleted
        let (has_goal, has_t1, has_t2, main_sha, head_sha) = fs
            .with_git_state(dot_git, false, |state| {
                let g = state.branches.contains("agent-goal/GOAL-CLEANUP")
                    || state
                        .refs
                        .contains_key("refs/heads/agent-goal/GOAL-CLEANUP");
                let t1 = state.branches.contains("agent-task/TASK-CLN-1")
                    || state.refs.contains_key("refs/heads/agent-task/TASK-CLN-1");
                let t2 = state.branches.contains("agent-task/TASK-CLN-2")
                    || state.refs.contains_key("refs/heads/agent-task/TASK-CLN-2");
                let m = state.refs.get("refs/heads/main").cloned();
                let h = state.refs.get("HEAD").cloned();
                (g, t1, t2, m, h)
            })
            .unwrap();

        assert!(!has_goal, "goal branch must be deleted");
        assert!(!has_t1, "task 1 branch must be deleted");
        assert!(!has_t2, "task 2 branch must be deleted");

        // 2. Guarantee: main ref and HEAD MUST BE UNCHANGED
        assert_eq!(
            main_sha,
            Some("main-sha-preserved-forever".to_string()),
            "refs/heads/main MUST remain untouched"
        );
        assert_eq!(
            head_sha,
            Some("main-sha-preserved-forever".to_string()),
            "HEAD MUST remain untouched"
        );

        // 3. Registry cleaned up
        assert!(get_goal_graduation_summary("GOAL-CLEANUP").is_none());
        assert!(goal_tip_sha("GOAL-CLEANUP").is_none());
        assert!(goal_branch_summary_for_task(&task1).is_none());
        assert!(goal_branch_summary_for_task(&task2).is_none());
    }

    #[gpui::test]
    async fn test_acceptance_cleanup_graduated_goal_skips_branches_per_settings(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state.refs.insert(
                "refs/heads/main".into(),
                "main-sha-preserved-forever".into(),
            );
            state
                .refs
                .insert("HEAD".into(), "main-sha-preserved-forever".into());
            state.branches.insert("main".into());

            state.refs.insert(
                "refs/heads/agent-goal/GOAL-SKIP-CLEANUP".into(),
                "goal-sha-skip".into(),
            );
            state.branches.insert("agent-goal/GOAL-SKIP-CLEANUP".into());

            state.refs.insert(
                "refs/heads/agent-task/TASK-SKIP-1".into(),
                "task-skip-1-sha".into(),
            );
            state.branches.insert("agent-task/TASK-SKIP-1".into());

            state.refs.insert(
                "refs/heads/agent-task/TASK-SKIP-2".into(),
                "task-skip-2-sha".into(),
            );
            state.branches.insert("agent-task/TASK-SKIP-2".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task1 = AgentTaskId::from("TASK-SKIP-1");
        let task2 = AgentTaskId::from("TASK-SKIP-2");

        register_task_worktree_policy(
            &task1,
            PathBuf::from("/fake/skip1"),
            Some("agent-goal/GOAL-SKIP-CLEANUP".to_string()),
            None,
            None,
            None,
        );
        register_task_worktree_policy(
            &task2,
            PathBuf::from("/fake/skip2"),
            Some("agent-goal/GOAL-SKIP-CLEANUP".to_string()),
            None,
            None,
            None,
        );
        record_goal_tip_sha("GOAL-SKIP-CLEANUP", "goal-sha-skip".to_string());
        mark_task_terminal(&task1);
        mark_task_terminal(&task2);

        let _ = cx
            .update(|cx| prepare_goal_graduation(project.clone(), "GOAL-SKIP-CLEANUP", cx))
            .await
            .unwrap();
        assert!(get_goal_graduation_summary("GOAL-SKIP-CLEANUP").is_some());

        // Configure both branch deletion settings to false
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let agent = settings.agent.get_or_insert_default();
                    agent.delete_goal_branches_on_graduation = Some(false);
                    agent.delete_task_branches_on_graduation = Some(false);
                });
            });
        });

        let cleanup_result = cx
            .update(|cx| cleanup_graduated_goal(project.clone(), "GOAL-SKIP-CLEANUP", cx))
            .await
            .unwrap();

        // 1. Result reports skipped branches and no deleted branches
        assert!(cleanup_result.deleted_branches.is_empty());
        assert_eq!(
            cleanup_result.skipped_branches,
            vec![
                "agent-goal/GOAL-SKIP-CLEANUP".to_string(),
                "agent-task/TASK-SKIP-1".to_string(),
                "agent-task/TASK-SKIP-2".to_string(),
            ]
        );

        // 2. Branches survived in the fake repository
        let (has_goal, has_t1, has_t2, main_sha, head_sha) = fs
            .with_git_state(dot_git, false, |state| {
                let g = state.branches.contains("agent-goal/GOAL-SKIP-CLEANUP")
                    && state
                        .refs
                        .contains_key("refs/heads/agent-goal/GOAL-SKIP-CLEANUP");
                let t1 = state.branches.contains("agent-task/TASK-SKIP-1")
                    && state.refs.contains_key("refs/heads/agent-task/TASK-SKIP-1");
                let t2 = state.branches.contains("agent-task/TASK-SKIP-2")
                    && state.refs.contains_key("refs/heads/agent-task/TASK-SKIP-2");
                let m = state.refs.get("refs/heads/main").cloned();
                let h = state.refs.get("HEAD").cloned();
                (g, t1, t2, m, h)
            })
            .unwrap();

        assert!(
            has_goal,
            "goal branch must survive when deletion is disabled"
        );
        assert!(
            has_t1,
            "task 1 branch must survive when deletion is disabled"
        );
        assert!(
            has_t2,
            "task 2 branch must survive when deletion is disabled"
        );
        assert_eq!(main_sha, Some("main-sha-preserved-forever".to_string()));
        assert_eq!(head_sha, Some("main-sha-preserved-forever".to_string()));

        // 3. REGISTRY entries are still removed unconditionally
        assert!(get_goal_graduation_summary("GOAL-SKIP-CLEANUP").is_none());
        assert!(goal_tip_sha("GOAL-SKIP-CLEANUP").is_none());
        assert!(goal_branch_summary_for_task(&task1).is_none());
        assert!(goal_branch_summary_for_task(&task2).is_none());
    }

    #[gpui::test]
    async fn test_acceptance_cleanup_graduated_goal_blocked_by_active_sibling(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha".into());
            state.refs.insert("HEAD".into(), "main-sha".into());
            state.branches.insert("main".into());
            state.refs.insert(
                "refs/heads/agent-goal/GOAL-ACTIVE".into(),
                "goal-sha-1".into(),
            );
            state.branches.insert("agent-goal/GOAL-ACTIVE".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task1 = AgentTaskId::from("TASK-ACT-1");
        let task2 = AgentTaskId::from("TASK-ACT-2");

        register_task_worktree_policy(
            &task1,
            PathBuf::from("/fake/act1"),
            Some("agent-goal/GOAL-ACTIVE".to_string()),
            None,
            None,
            None,
        );
        register_task_worktree_policy(
            &task2,
            PathBuf::from("/fake/act2"),
            Some("agent-goal/GOAL-ACTIVE".to_string()),
            None,
            None,
            None,
        );
        record_goal_tip_sha("GOAL-ACTIVE", "goal-sha-1".to_string());

        mark_task_terminal(&task1);
        // task2 is still active (not terminal)!
        assert!(goal_has_active_tasks("GOAL-ACTIVE"));

        let res = cx
            .update(|cx| cleanup_graduated_goal(project.clone(), "GOAL-ACTIVE", cx))
            .await;
        assert!(
            res.is_err(),
            "cleanup must fail when sibling task is active"
        );
        let err_msg = res.unwrap_err().to_string();
        assert!(err_msg.contains("sibling task TASK-ACT-2 is still active"));

        // Now mark task2 terminal
        mark_task_terminal(&task2);
        assert!(!goal_has_active_tasks("GOAL-ACTIVE"));

        let res = cx
            .update(|cx| cleanup_graduated_goal(project.clone(), "GOAL-ACTIVE", cx))
            .await;
        assert!(
            res.is_ok(),
            "cleanup succeeds when all sibling tasks are terminal"
        );
    }

    #[test]
    fn test_acceptance_main_branch_mutation_invariant() {
        // Direct mutations / deletions targeting main or master or HEAD are strictly rejected
        assert!(assert_safe_graduation_ref("main").is_err());
        assert!(assert_safe_graduation_ref("refs/heads/main").is_err());
        assert!(assert_safe_graduation_ref("master").is_err());
        assert!(assert_safe_graduation_ref("refs/heads/master").is_err());
        // Graduation summary creation forbids targeting main
        let bad_summary = prepare_goal_graduation_summary("../main", "main");
        assert!(bad_summary.is_err());
    }

    #[gpui::test]
    async fn test_pool_limit_and_fifo_wait_queue(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-pool".into());
            state.refs.insert("HEAD".into(), "main-sha-pool".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set limit = 2
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-POOL-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-POOL-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-POOL-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task4 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-POOL-4"),
            parent_id: None,
            goal_id: None,
            title: "Task 4".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task 1 and Task 2 active sessions
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        let guard2 = SubagentSessionGuard::test_new(task2.id.clone());
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);

        // Pool is saturated (2 worktrees with active sessions, limit=2).
        // Task 3 ensure is spawned in background — should block!
        let mut ensure_task3 = cx.spawn({
            let project = project.clone();
            let task3 = task3.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task3, cx))
                    .await
            }
        });

        // Run until parked — task3 cannot progress because pool is full
        cx.run_until_parked();
        assert!(
            (&mut ensure_task3).now_or_never().is_none(),
            "task3 must block waiting for slot"
        );

        // Spawn Task 4 — should also block behind Task 3 (FIFO order)
        let mut ensure_task4 = cx.spawn({
            let project = project.clone();
            let task4 = task4.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task4, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut ensure_task4).now_or_never().is_none(),
            "task4 must also block"
        );

        // Now Task 1 drops session guard and cleans up (freeing a slot)
        drop(guard1);
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task1.id);
        let cleaned1 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task1.id, cx))
            .await
            .unwrap();
        assert!(cleaned1);
        assert!(!fs.is_dir(&path1).await);

        // Run until parked — Task 3 (first waiter) should proceed!
        cx.run_until_parked();
        let path3 = (&mut ensure_task3)
            .now_or_never()
            .expect("task3 should have completed after slot freed")
            .unwrap();
        assert!(fs.is_dir(&path3).await);

        // Task 4 must STILL be blocked because pool is at capacity again (Task 2 + Task 3 = 2)
        assert!(
            (&mut ensure_task4).now_or_never().is_none(),
            "task4 must still block after task3 took slot"
        );

        // Now Task 2 finishes and cleans up
        drop(guard2);
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task2.id);
        let cleaned2 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task2.id, cx))
            .await
            .unwrap();
        assert!(cleaned2);

        // Now Task 4 should proceed
        cx.run_until_parked();
        let path4 = (&mut ensure_task4)
            .now_or_never()
            .expect("task4 should have completed after second slot freed")
            .unwrap();
        assert!(fs.is_dir(&path4).await);
    }

    #[gpui::test]
    async fn test_pool_lru_eviction(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-lru".into());
            state.refs.insert("HEAD".into(), "main-sha-lru".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set limit = 2
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-LRU-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-LRU-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-LRU-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Create Task 1 with guard
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();

        fs.save(
            &path1.join("file1.txt"),
            &"content 1".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let commit_res1 = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task1.id, false, cx))
            .await
            .unwrap();
        assert!(commit_res1.head_sha.is_some());

        let guard2 = SubagentSessionGuard::test_new(task2.id.clone());
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .unwrap();

        drop(guard1);
        drop(guard2);

        assert!(!has_active_subagent_session(&task1.id));
        assert!(!has_active_subagent_session(&task2.id));
        assert!(fs.is_dir(&path1).await);
        assert!(fs.is_dir(&path2).await);

        let path3 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task3, cx))
            .await
            .unwrap();

        // Task 1 worktree was removed from disk, entry unregistered
        assert!(
            !fs.is_dir(&path1).await,
            "task 1 worktree must be evicted from disk"
        );
        assert!(
            task_worktree_path_for_id(&task1.id).is_none(),
            "task 1 must be unregistered from registry"
        );

        // Task 2 worktree is preserved (more recently used)
        assert!(fs.is_dir(&path2).await, "task 2 worktree must be preserved");

        // Task 3 worktree is created
        assert!(fs.is_dir(&path3).await, "task 3 worktree must be created");

        // Task 1's branch and commits are preserved in git!
        let dot_git = std::path::Path::new(path!("/root/.git"));
        let branch1_preserved = fs
            .with_git_state(dot_git, false, |state| {
                state.branches.contains("agent-task/TASK-LRU-1")
                    || state.refs.contains_key("refs/heads/agent-task/TASK-LRU-1")
            })
            .unwrap();
        assert!(
            branch1_preserved,
            "task 1 git branch must be preserved upon eviction"
        );
    }

    #[gpui::test]
    async fn test_pool_eviction_safety_rules(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-safe".into());
            state.refs.insert("HEAD".into(), "main-sha-safe".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set limit = 2
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        let task_err = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SAFE-ERR"),
            parent_id: None,
            goal_id: None,
            title: "Task Error".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task_dirty = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SAFE-DIRTY"),
            parent_id: None,
            goal_id: None,
            title: "Task Dirty".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task_new = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SAFE-NEW"),
            parent_id: None,
            goal_id: None,
            title: "Task New".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task Err is created, guard dropped, but has commit_error
        let guard_err = SubagentSessionGuard::test_new(task_err.id.clone());
        let path_err = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task_err, cx))
            .await
            .unwrap();
        drop(guard_err);
        record_task_worktree_commit_error(&task_err.id, "disk quota exceeded".to_string());

        // Task Dirty is created, guard dropped, has uncommitted dirty file
        let guard_dirty = SubagentSessionGuard::test_new(task_dirty.id.clone());
        let path_dirty = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task_dirty, cx))
            .await
            .unwrap();
        drop(guard_dirty);

        fs.save(
            &path_dirty.join("uncommitted_salvage.txt"),
            &"precious edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        // Now spawn Task New:
        // Pool is full (task_err + task_dirty = 2, limit = 2).
        // Candidate 1 (task_err) has commit_error -> SKIPPED (never evicted)!
        // Candidate 2 (task_dirty) is dirty -> salvage-committed before eviction, then evicted!
        let path_new = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task_new, cx))
            .await
            .unwrap();

        // Task Err must NOT have been evicted
        assert!(
            fs.is_dir(&path_err).await,
            "worktree with commit_error must never be evicted"
        );
        assert!(task_worktree_commit_error(&task_err.id).is_some());

        // Task Dirty was evicted
        assert!(
            !fs.is_dir(&path_dirty).await,
            "dirty worktree should be evicted after salvage"
        );

        // Task Dirty's uncommitted edits were salvaged to its branch!
        let recorded = get_task_recorded_files(&task_dirty.id);
        assert!(
            recorded.contains_key(std::path::Path::new("uncommitted_salvage.txt")),
            "dirty edits must be salvage-committed to task branch before eviction"
        );
        assert_eq!(
            recorded[std::path::Path::new("uncommitted_salvage.txt")],
            b"precious edits"
        );

        let dirty_dot_git = std::path::Path::new(path!("/root/.git"));
        let branch_preserved = fs
            .with_git_state(dirty_dot_git, false, |state| {
                state.branches.contains("agent-task/TASK-SAFE-DIRTY")
                    || state
                        .refs
                        .contains_key("refs/heads/agent-task/TASK-SAFE-DIRTY")
            })
            .unwrap();
        assert!(
            branch_preserved,
            "task branch must be preserved upon salvage eviction"
        );

        // Task New worktree is successfully created
        assert!(fs.is_dir(&path_new).await);
    }

    #[gpui::test]
    async fn test_pool_active_session_never_evicted(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-act".into());
            state.refs.insert("HEAD".into(), "main-sha-act".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set limit = 1
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ACT-SAFE-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ACT-SAFE-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task 1 has active session guard
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        // Task 2 attempts to ensure: pool limit is 1, Task 1 is active -> CANNOT be evicted -> Task 2 blocks!
        let mut ensure_task2 = cx.spawn({
            let project = project.clone();
            let task2 = task2.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task2, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut ensure_task2).now_or_never().is_none(),
            "task2 must block because active task1 cannot be evicted"
        );
        assert!(fs.is_dir(&path1).await, "active task1 must not be evicted");

        drop(guard1);
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task1.id);
        let cleaned1 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task1.id, cx))
            .await
            .unwrap();
        assert!(cleaned1);

        cx.run_until_parked();
        let path2 = (&mut ensure_task2)
            .now_or_never()
            .expect("task2 must proceed after cleanup")
            .unwrap();
        assert!(fs.is_dir(&path2).await);
    }

    #[gpui::test]
    async fn test_pool_allow_overflow_bypasses_slot_wait(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-overflow".into());
            state.refs.insert("HEAD".into(), "main-sha-overflow".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-OVERFLOW-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-OVERFLOW-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-OVERFLOW-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let _guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        let path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_options(
                    project.clone(),
                    &task2,
                    None,
                    None,
                    None,
                    None,
                    true,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);
        assert_ne!(path1, path2);
        assert!(fs.is_dir(&path1).await);

        let mut ensure_task3 = cx.spawn({
            let project = project.clone();
            let task3 = task3.clone();
            |cx| async move {
                cx.update(|cx| {
                    ensure_task_worktree_with_options(
                        project, &task3, None, None, None, None, false, cx,
                    )
                })
                .await
            }
        });
        cx.run_until_parked();
        assert!(
            (&mut ensure_task3).now_or_never().is_none(),
            "task3 with allow_overflow=false must block when pool is full"
        );
    }

    #[gpui::test]
    async fn test_ensure_task_worktree_restores_existing_task_branch(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-restore".into());
            state.refs.insert("HEAD".into(), "main-sha-restore".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RESTORE-1"),
            parent_id: None,
            goal_id: None,
            title: "Task Restore".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        fs.save(
            &path1.join("task_file.txt"),
            &"task file content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        cx.spawn({
            let fs = fs.clone();
            let path1 = path1.clone();
            let task_id = task.id.to_string();
            |mut cx| async move { commit_task_worktree(fs, path1, task_id, false, &mut cx).await }
        })
        .await
        .unwrap();

        cx.update(|cx| remove_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(!fs.is_dir(&path1).await);

        let path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_options(
                    project.clone(),
                    &task,
                    None,
                    None,
                    None,
                    None,
                    false,
                    cx,
                )
            })
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);

        let content = fs.load(&path2.join("task_file.txt")).await.unwrap();
        assert_eq!(content, "task file content");
    }

    #[gpui::test]
    async fn test_regression_waiter_woken_on_non_terminal_session_end(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-non-terminal".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-non-terminal".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set pool limit = 2
        // Set limit = 2
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NONTERM-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NONTERM-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NONTERM-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Tasks 1 and 2 occupy the entire pool (limit = 2) with active sessions.
        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        let guard2 = SubagentSessionGuard::test_new(task2.id.clone());
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);

        // Task 3 ensure is spawned in background — must block waiting for slot.
        let mut ensure_task3 = cx.spawn({
            let project = project.clone();
            let task3 = task3.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task3, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut ensure_task3).now_or_never().is_none(),
            "task 3 must block waiting for an available slot"
        );

        // Task 1 session ends NON-terminally (e.g. merge conflict, user canceled, error).
        // Guard drops without marking terminal or cleaning up worktree.
        drop(guard1);

        // Dropping guard1 decrements session count to 0 and notifies waiters.
        // Task 3 wakes up, re-runs eviction loop, sees Task 1 now has 0 active sessions,
        // and LRU-evicts Task 1 without requiring terminal transition or auto-cleanup.
        cx.run_until_parked();
        let path3 = (&mut ensure_task3)
            .now_or_never()
            .expect("task 3 must proceed after session count reached 0 on task 1")
            .unwrap();

        assert!(fs.is_dir(&path3).await, "task 3 worktree must now exist");
        assert!(
            !fs.is_dir(&path1).await,
            "task 1 worktree must have been evicted to make room"
        );
        assert!(
            fs.is_dir(&path2).await,
            "task 2 worktree must remain untouched since it has an active session"
        );

        drop(guard2);
    }

    #[gpui::test]
    async fn test_startup_sweep_lru_eviction_down_to_limit(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-swp".into());
            state.refs.insert("HEAD".into(), "main-sha-swp".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Create 3 worktrees with higher limit
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 5 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SWP-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SWP-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SWP-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let g1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        let g2 = SubagentSessionGuard::test_new(task2.id.clone());
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .unwrap();
        let g3 = SubagentSessionGuard::test_new(task3.id.clone());
        let path3 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task3, cx))
            .await
            .unwrap();

        // End session on task 1 first (oldest LRU), then task 2, then task 3
        drop(g1);
        drop(g2);
        drop(g3);

        // Reset limit to 2
        // Set limit = 2
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        // Run startup sweep with all 3 tasks (non-terminal).
        // Since count (3) > limit (2), startup sweep should LRU evict task 1 (oldest LRU) down to limit 2!
        let swept = cx
            .update(|cx| {
                startup_sweep(
                    project.clone(),
                    Some(&[task1.clone(), task2.clone(), task3.clone()]),
                    cx,
                )
            })
            .await
            .unwrap();

        assert_eq!(swept, vec![task1.id.clone()]);
        assert!(
            !fs.is_dir(&path1).await,
            "task 1 must be evicted down to limit"
        );
        assert!(fs.is_dir(&path2).await, "task 2 must be preserved");
        assert!(fs.is_dir(&path3).await, "task 3 must be preserved");
    }

    #[test]
    fn test_task_title_recording_and_sanitization() {
        reset_registry_for_tests();
        let task_1 = AgentTaskId::from("TASK-TITLES-UNIT-1");
        record_task_title(&task_1, "  Add login page\nsecond line");
        assert_eq!(
            task_worktree_title(&task_1),
            Some("Add login page".to_string())
        );

        let task_2 = AgentTaskId::from("TASK-TITLES-UNIT-2");
        record_task_title(&task_2, "\n\n   Fix memory leak   \nmore text");
        assert_eq!(
            task_worktree_title(&task_2),
            Some("Fix memory leak".to_string())
        );

        let task_empty = AgentTaskId::from("TASK-TITLES-UNIT-EMPTY");
        record_task_title(&task_empty, "");
        assert_eq!(task_worktree_title(&task_empty), None);

        let task_whitespace = AgentTaskId::from("TASK-TITLES-UNIT-WS");
        record_task_title(&task_whitespace, "   \n\t  \n  ");
        assert_eq!(task_worktree_title(&task_whitespace), None);

        let task_unknown = AgentTaskId::from("TASK-TITLES-UNIT-UNKNOWN");
        assert_eq!(task_worktree_title(&task_unknown), None);
    }

    #[gpui::test]
    async fn test_commit_task_worktree_uses_task_title(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-title".into());
            state.refs.insert("HEAD".into(), "main-sha-title".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TITLES-E2E-1"),
            parent_id: None,
            goal_id: None,
            title: "  Meaningful task title\nsecond line description".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("task_file.txt"),
            &"worktree edit content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);

        let snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("commit snapshot must exist in commit history");

        assert_eq!(snapshot.message, "Meaningful task title");

        // Error checkpoint path continues to use WIP message format
        fs.save(
            &worktree_path.join("error_file.txt"),
            &"error checkpoint content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let err_details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, true, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(err_details.commit_error, None);

        let err_snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("error commit snapshot must exist in commit history");

        let branch = format!("agent-task/{}", task.id);
        assert_eq!(
            err_snapshot.message,
            format!("WIP: {branch} error checkpoint")
        );
    }

    #[gpui::test]
    async fn test_commit_task_worktree_fallback_when_no_title_recorded(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-fallback".into());
            state.refs.insert("HEAD".into(), "main-sha-fallback".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TITLES-FALLBACK-1"),
            parent_id: None,
            goal_id: None,
            title: "Temporary Title".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        // Clear recorded title to simulate missing title (e.g. post-restart without TGS summary)
        REGISTRY.write().task_titles.remove(&task.id);
        assert_eq!(task_worktree_title(&task.id), None);

        fs.save(
            &worktree_path.join("fallback_file.txt"),
            &"some edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let branch = format!("agent-task/{}", task.id);
        let expected_message = format!("{branch}: completed task work");

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);

        let snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("commit snapshot must exist in commit history");

        assert_eq!(snapshot.message, expected_message);
    }

    #[gpui::test]
    async fn test_startup_sweep_seeds_task_titles(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-swp-title".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-swp-title".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TITLES-SWEEP-1"),
            parent_id: None,
            goal_id: None,
            title: "  Swept task title \n Details".to_string(),
            status: AgentTaskStatus::Completed,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        assert_eq!(task_worktree_title(&task.id), None);

        let swept = cx
            .update(|cx| startup_sweep(project.clone(), Some(std::slice::from_ref(&task)), cx))
            .await
            .expect("startup_sweep should succeed");
        assert!(swept.is_empty());

        assert_eq!(
            task_worktree_title(&task.id),
            Some("Swept task title".to_string())
        );
    }

    struct MockTgsProvider {
        task_title: Option<String>,
        should_fail: bool,
    }

    impl AgentTaskProvider for MockTgsProvider {
        fn server_id(&self) -> context_server::ContextServerId {
            context_server::ContextServerId("test_tgs".into())
        }

        fn fetch_graph(&self, _cx: &mut App) -> Task<Result<crate::agent_task::AgentTaskGraph>> {
            Task::ready(Err(anyhow::anyhow!("not implemented")))
        }

        fn get_task(
            &self,
            id: &AgentTaskId,
            _cx: &mut App,
        ) -> Task<Result<crate::agent_task::AgentTaskDetail>> {
            if self.should_fail {
                return Task::ready(Err(anyhow::anyhow!("TGS service offline")));
            }
            let title = self.task_title.clone().unwrap_or_default();
            Task::ready(Ok(crate::agent_task::AgentTaskDetail {
                summary: AgentTaskSummary {
                    id: id.clone(),
                    parent_id: None,
                    goal_id: None,
                    title,
                    status: AgentTaskStatus::Ready,
                    attempt: 1,
                    assignee: None,
                    write_scopes: vec![],
                    created_at: None,
                    assigned_profile: None,
                    model: None,
                    session_id: None,
                    metrics: None,
                },
                description: String::new(),
                acceptance_criteria: Vec::new(),
                events_tail: Vec::new(),
            }))
        }

        fn complete_task(&self, _id: &AgentTaskId, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn fail_task(&self, _id: &AgentTaskId, _reason: &str, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn archive_task(&self, _id: &AgentTaskId, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn unarchive_task(&self, _id: &AgentTaskId, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn delete_task(&self, _id: &AgentTaskId, _cx: &mut App) -> Task<Result<()>> {
            Task::ready(Ok(()))
        }

        fn list_artifacts(
            &self,
            _task_id: &AgentTaskId,
            _cx: &mut App,
        ) -> Task<Result<Vec<crate::agent_task::AgentTaskArtifact>>> {
            Task::ready(Ok(Vec::new()))
        }

        fn get_artifact(
            &self,
            _artifact_id: &str,
            _cx: &mut App,
        ) -> Task<Result<crate::agent_task::AgentTaskArtifact>> {
            Task::ready(Err(anyhow::anyhow!("not implemented")))
        }
    }

    #[gpui::test]
    async fn test_commit_task_worktree_fallback_fetches_tgs_title_when_in_memory_empty(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-fallback-tgs".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-fallback-tgs".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let provider = Arc::new(MockTgsProvider {
            task_title: Some("Persisted TGS Title".to_string()),
            should_fail: false,
        });
        register_task_provider(provider);

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TITLES-FALLBACK-TGS"),
            parent_id: None,
            goal_id: None,
            title: "Temporary Title".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        REGISTRY.write().task_titles.remove(&task.id);
        assert_eq!(task_worktree_title(&task.id), None);

        fs.save(
            &worktree_path.join("file.txt"),
            &"some edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);

        let snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("commit snapshot must exist in commit history");

        assert_eq!(snapshot.message, "Persisted TGS Title");
        assert_eq!(
            task_worktree_title(&task.id),
            Some("Persisted TGS Title".to_string())
        );
    }

    #[gpui::test]
    async fn test_commit_task_worktree_fallback_placeholder_when_tgs_has_no_title(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-fallback-empty".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-fallback-empty".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let provider = Arc::new(MockTgsProvider {
            task_title: Some("   ".to_string()),
            should_fail: false,
        });
        register_task_provider(provider);

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TITLES-FALLBACK-NOTITLE"),
            parent_id: None,
            goal_id: None,
            title: "Temporary Title".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        REGISTRY.write().task_titles.remove(&task.id);
        assert_eq!(task_worktree_title(&task.id), None);

        fs.save(
            &worktree_path.join("file.txt"),
            &"some edits".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let branch = format!("agent-task/{}", task.id);
        let expected_message = format!("{branch}: completed task work");

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);

        let snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("commit snapshot must exist in commit history");

        assert_eq!(snapshot.message, expected_message);
    }

    #[gpui::test]
    async fn test_fresh_task_worktree_has_zero_local_modifications(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-fresh".into());
            state.refs.insert("HEAD".into(), "main-sha-fresh".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-FRESH-1"),
            parent_id: None,
            goal_id: None,
            title: "Fresh task worktree".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        assert!(!fs.is_file(&worktree_path.join(".zed/settings.json")).await);
        assert!(!fs.is_dir(&worktree_path.join(".zed")).await);

        let git_repo = fs.open_repo(&worktree_path.join(".git"), None).unwrap();
        let prefix = RepoPath::from_rel_path(&util::rel_path::RelPath::empty());
        let status = git_repo
            .status(std::slice::from_ref(&prefix))
            .await
            .unwrap();
        assert!(
            status.entries.is_empty(),
            "expected zero local modifications right after creation, found: {:?}",
            status.entries
        );
        assert!(task_worktree_changed_files(&task.id).is_empty());
    }

    #[gpui::test]
    async fn test_commit_task_worktree_excludes_gitignored_file(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                },
                ".gitignore": "*.log\n",
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-ignore".into());
            state.refs.insert("HEAD".into(), "main-sha-ignore".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-GITIGNORE-1"),
            parent_id: None,
            goal_id: None,
            title: "Task with ignored files".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        fs.save(
            &worktree_path.join(".gitignore"),
            &"*.log\n".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        fs.save(
            &worktree_path.join("src/lib.rs"),
            &"pub fn run() {}".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();
        fs.save(
            &worktree_path.join("debug.log"),
            &"debug logs that should be ignored".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);
        let changed = task_worktree_changed_files(&task.id);
        assert!(
            !changed.contains(&"debug.log".to_string()),
            "gitignored file debug.log must not be committed, changed: {changed:?}"
        );
        assert!(
            changed.contains(&"src/lib.rs".to_string()),
            "tracked file must be committed"
        );
    }

    #[gpui::test]
    async fn test_main_invariant_goalless_task_main_untouched_after_commit_and_merge(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                },
                "initial.txt": "initial content",
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        let initial_main_sha = "main-sha-invariant-init";
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), initial_main_sha.into());
            state.refs.insert("HEAD".into(), initial_main_sha.into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-GOALLESS-INVARIANT"),
            parent_id: None,
            goal_id: None,
            title: "Goalless task invariant".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("task_only_file.txt"),
            &"task only content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);
        assert_eq!(details.merged_into, None);
        assert_eq!(details.merge_conflict, None);

        let main_ref = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/main").cloned()
            })
            .unwrap();
        assert_eq!(
            main_ref,
            Some(initial_main_sha.to_string()),
            "main ref must remain unchanged for goal-less task"
        );

        let task_branch_ref = fs
            .with_git_state(dot_git, false, |state| {
                state
                    .refs
                    .get(&format!("refs/heads/agent-task/{}", task.id))
                    .cloned()
            })
            .unwrap();
        assert!(task_branch_ref.is_some());
        assert_ne!(
            task_branch_ref,
            Some(initial_main_sha.to_string()),
            "changes must be committed on task branch"
        );

        assert!(
            !fs.is_file(std::path::Path::new(path!("/root/task_only_file.txt")))
                .await
        );
    }

    #[gpui::test]
    async fn test_main_invariant_goal_task_auto_merges_into_goal_branch_and_leaves_main_untouched(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                },
                "initial.txt": "initial content",
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        let initial_main_sha = "main-sha-goal-invariant-init";
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), initial_main_sha.into());
            state.refs.insert("HEAD".into(), initial_main_sha.into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let goal_id = "GOAL-INVARIANT-TEST";
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-GOAL-INVARIANT"),
            parent_id: None,
            goal_id: Some(goal_id.to_string()),
            title: "Goal task invariant".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("goal_merged_file.txt"),
            &"goal merged content".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();

        assert_eq!(details.commit_error, None);
        assert_eq!(details.merge_conflict, None);
        let merged_into = details
            .merged_into
            .expect("must be auto-merged into goal branch");
        assert_eq!(
            merged_into.target_ref,
            format!("refs/heads/agent-goal/{goal_id}")
        );
        assert_ne!(merged_into.sha, initial_main_sha);

        let main_ref = fs
            .with_git_state(dot_git, false, |state| {
                state.refs.get("refs/heads/main").cloned()
            })
            .unwrap();
        assert_eq!(
            main_ref,
            Some(initial_main_sha.to_string()),
            "main ref must remain unchanged for goal task"
        );

        let goal_branch_ref = fs
            .with_git_state(dot_git, false, |state| {
                state
                    .refs
                    .get(&format!("refs/heads/agent-goal/{goal_id}"))
                    .cloned()
            })
            .unwrap();
        assert_eq!(goal_branch_ref, Some(merged_into.sha));

        assert!(
            !fs.is_file(std::path::Path::new(path!("/root/goal_merged_file.txt")))
                .await
        );
    }

    #[test]
    fn test_prepare_goal_graduation_summary_multibyte_utf8_sha() {
        reset_registry_for_tests();
        record_goal_tip_sha("GOAL-UTF8", "🦀🦀🦀abc".to_string());
        let summary = prepare_goal_graduation_summary("GOAL-UTF8", "main")
            .expect("prepare_goal_graduation_summary should succeed for multibyte UTF-8 SHA");
        assert!(
            summary
                .pr_proposal
                .body
                .contains("- Tip SHA: `🦀🦀🦀abc` (🦀🦀🦀abc)")
        );
    }

    #[gpui::test]
    async fn test_prepare_goal_graduation_base_branch_resolution(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-base".into());
            state.refs.insert("HEAD".into(), "main-sha-base".into());
            state.branches.insert("main".into());
            state.refs.insert(
                "refs/heads/agent-goal/GOAL-BASE-1".into(),
                "goal-base-sha-1".into(),
            );
            state.branches.insert("agent-goal/GOAL-BASE-1".into());
            state.refs.insert(
                "refs/heads/agent-goal/GOAL-BASE-2".into(),
                "goal-base-sha-2".into(),
            );
            state.branches.insert("agent-goal/GOAL-BASE-2".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Absent setting falls back to git default branch / "main"
        let summary_fallback = cx
            .update(|cx| prepare_goal_graduation(project.clone(), "GOAL-BASE-1", cx))
            .await
            .unwrap();
        assert_eq!(summary_fallback.base_branch, "main");
        assert_eq!(summary_fallback.refs.base_branch, "main");
        assert_eq!(summary_fallback.refs.base_ref, "refs/heads/main");
        assert_eq!(summary_fallback.pr_proposal.target_branch, "main");
        assert!(summary_fallback.pr_proposal.command.contains("--base main"));
        assert!(
            summary_fallback
                .pr_proposal
                .body
                .contains("graduation into `main`")
        );
        assert!(
            summary_fallback
                .pr_proposal
                .body
                .contains("- Target branch: `main`")
        );

        // Explicit setting wins
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings
                        .agent
                        .get_or_insert_default()
                        .goal_graduation_base_branch = Some("release/v2.0".to_string());
                });
            });
        });

        let summary_explicit = cx
            .update(|cx| prepare_goal_graduation(project.clone(), "GOAL-BASE-2", cx))
            .await
            .unwrap();
        assert_eq!(summary_explicit.base_branch, "release/v2.0");
        assert_eq!(summary_explicit.refs.base_branch, "release/v2.0");
        assert_eq!(summary_explicit.refs.base_ref, "refs/heads/release/v2.0");
        assert_eq!(summary_explicit.pr_proposal.target_branch, "release/v2.0");
        assert!(
            summary_explicit
                .pr_proposal
                .command
                .contains("--base release/v2.0")
        );
        assert!(
            summary_explicit
                .pr_proposal
                .body
                .contains("graduation into `release/v2.0`")
        );
        assert!(
            summary_explicit
                .pr_proposal
                .body
                .contains("- Target branch: `release/v2.0`")
        );
    }

    #[test]
    fn test_register_task_worktree_policy_clears_stale_overlay_and_reset() {
        reset_registry_for_tests();
        let task_id = AgentTaskId::from("TASK-OVERLAY-1");
        register_task_worktree_policy(
            &task_id,
            PathBuf::from("/worktree/first"),
            Some("agent-goal/GOAL-STALE".to_string()),
            Some("agent-goal/GOAL-STALE".to_string()),
            Some("stale-sha".to_string()),
            Some("agent-goal/GOAL-STALE".to_string()),
        );
        record_task_worktree_commit_error(&task_id, "stale error".to_string());
        record_task_worktree_merge_conflict(&task_id, vec!["conflict.rs".to_string()]);
        mark_task_terminal(&task_id);

        assert_eq!(
            task_worktree_goal_branch(&task_id),
            Some("agent-goal/GOAL-STALE".to_string())
        );

        register_task_worktree(&task_id, PathBuf::from("/worktree/second"));
        assert_eq!(task_worktree_goal_branch(&task_id), None);
        assert_eq!(task_worktree_base_ref(&task_id), None);
        assert_eq!(task_worktree_base_sha(&task_id), None);
        assert_eq!(task_worktree_checkout_target(&task_id), None);
        assert_eq!(task_worktree_commit_error(&task_id), None);
        assert_eq!(task_worktree_merge_conflict(&task_id), None);
        assert!(!is_task_terminal(&task_id));

        reset_registry_for_tests();
        assert_eq!(task_worktree_path_for_id(&task_id), None);
    }

    #[gpui::test]
    async fn test_release_stale_task_worktree_detaches_project_before_removal(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ORDER-1"),
            parent_id: None,
            goal_id: None,
            title: "Order assertion task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .expect("ensure worktree should succeed");

        let has_worktree_before = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .any(|worktree| worktree.read(cx).abs_path().as_ref() == path)
        });
        assert!(
            has_worktree_before,
            "worktree must be in project before release"
        );

        fs.set_remove_dir_error(&path, "permanent removal failure".to_string());

        let (repository, anchor_path, _, _, _, _) = project
            .update(cx, |project, cx| task_worktree_context(project, None, cx))
            .unwrap();

        let fs_trait: Arc<dyn Fs> = fs.clone();
        let result = release_stale_task_worktree(
            &project,
            &repository,
            &fs_trait,
            &anchor_path,
            &task.id,
            &path,
            "for order testing",
            false,
            &mut cx.to_async(),
        )
        .await;

        assert!(result.is_err(), "removal should fail due to injected error");

        let has_worktree_after = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .any(|worktree| worktree.read(cx).abs_path().as_ref() == path)
        });
        assert!(
            !has_worktree_after,
            "project worktree must be detached before git/fs removal"
        );
    }

    #[gpui::test]
    async fn test_remove_task_worktree_internal_detaches_project_before_removal(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-ORDER-2"),
            parent_id: None,
            goal_id: None,
            title: "Internal removal order assertion task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .expect("ensure worktree should succeed");

        fs.set_remove_dir_error(&path, "fatal removal error".to_string());

        let remove_task =
            cx.update(|cx| remove_task_worktree_internal(project.clone(), &task.id, false, cx));
        let result = remove_task.await;
        assert!(result.is_err());

        let has_worktree = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .any(|worktree| worktree.read(cx).abs_path().as_ref() == path)
        });
        assert!(
            !has_worktree,
            "worktree must be detached from project before removal failure"
        );
    }

    #[test]
    fn test_is_sharing_violation_helper() {
        let os_sharing_error = anyhow::Error::new(std::io::Error::from_raw_os_error(32));
        assert!(is_sharing_violation(&os_sharing_error));

        let string_sharing_error =
            anyhow::anyhow!("The process cannot access the file: sharing violation");
        assert!(is_sharing_violation(&string_sharing_error));

        let uppercase_sharing_error = anyhow::anyhow!("ERROR: SHARING VIOLATION DETECTED");
        assert!(is_sharing_violation(&uppercase_sharing_error));

        let unrelated_io_error = anyhow::Error::new(std::io::Error::from_raw_os_error(5));
        assert!(!is_sharing_violation(&unrelated_io_error));

        let unrelated_string_error = anyhow::anyhow!("file not found");
        assert!(!is_sharing_violation(&unrelated_string_error));
    }

    #[test]
    fn test_removal_backoff_schedule() {
        assert_eq!(removal_backoff_duration(0), Duration::from_millis(50));
        assert_eq!(removal_backoff_duration(1), Duration::from_millis(100));
        assert_eq!(removal_backoff_duration(2), Duration::from_millis(200));
        assert_eq!(removal_backoff_duration(3), Duration::from_millis(400));
        assert_eq!(removal_backoff_duration(4), Duration::from_millis(800));
        assert_eq!(removal_backoff_duration(5), Duration::from_millis(800));
    }

    #[gpui::test]
    async fn test_removal_retry_fake_fs_sharing_violation_succeeds(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RETRY-SUCCESS"),
            parent_id: None,
            goal_id: None,
            title: "Retry success task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .expect("ensure worktree should succeed");

        fs.set_remove_dir_error(&path, "sharing violation: file locked".to_string());

        let (repository, anchor_path, _, _, _, _) = project
            .update(cx, |project, cx| task_worktree_context(project, None, cx))
            .unwrap();

        // Spawn background task to clear error after two failed attempts (50ms + 100ms backoff)
        let fs_clone = fs.clone();
        let path_clone = path.clone();
        let background_executor = cx.background_executor.clone();
        cx.background_executor
            .spawn(async move {
                background_executor.timer(Duration::from_millis(120)).await;
                fs_clone.clear_remove_dir_error(&path_clone);
            })
            .detach();

        let fs_trait: Arc<dyn Fs> = fs.clone();
        let mut remove_task = cx.spawn({
            let project = project.clone();
            let task_id = task.id.clone();
            let path = path.clone();
            |mut cx| async move {
                release_stale_task_worktree(
                    &project,
                    &repository,
                    &fs_trait,
                    &anchor_path,
                    &task_id,
                    &path,
                    "testing retry",
                    false,
                    &mut cx,
                )
                .await
            }
        });

        // Run until attempt 0 fails and waits 50ms
        cx.run_until_parked();
        // Advance 50ms: attempt 1 runs, fails, and waits 100ms
        cx.executor().advance_clock(Duration::from_millis(50));
        cx.run_until_parked();
        // Advance 70ms (total 120ms): background task clears error
        cx.executor().advance_clock(Duration::from_millis(70));
        cx.run_until_parked();
        // Advance 30ms (total 150ms): attempt 2 runs with error cleared, succeeds
        cx.executor().advance_clock(Duration::from_millis(30));
        cx.run_until_parked();

        let result = (&mut remove_task)
            .now_or_never()
            .expect("removal should have completed after sharing violation cleared");
        assert!(result.is_ok());
        assert!(!fs.is_dir(&path).await);
    }

    #[gpui::test]
    async fn test_removal_retry_exhaustion_records_cleanup_error(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RETRY-FAIL"),
            parent_id: None,
            goal_id: None,
            title: "Retry exhaustion task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .expect("ensure worktree should succeed");

        fs.set_remove_dir_error(&path, "sharing violation: locked file".to_string());

        let mut cleanup_task = cx.spawn({
            let project = project.clone();
            let task_id = task.id.clone();
            |cx| async move {
                cx.update(|cx| auto_cleanup_task_worktree(project, &task_id, cx))
                    .await
            }
        });

        cx.run_until_parked();
        // Advance past all backoffs (50 + 100 + 200 + 400 = 750ms for git, then again for fs fallback)
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();

        let result = (&mut cleanup_task)
            .now_or_never()
            .expect("cleanup should complete after retries exhaust");
        assert!(result.is_err());

        let cleanup_error = task_worktree_cleanup_error(&task.id);
        assert!(
            cleanup_error.is_some(),
            "cleanup error must be recorded after final failure"
        );
        let error_message = cleanup_error.unwrap().to_lowercase();
        assert!(error_message.contains("sharing violation"));
    }

    #[gpui::test]
    async fn test_acquire_slot_timeout_lists_holders(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {}
            }),
        )
        .await;

        let project = Project::test(fs.clone(), ["/root".as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 3 } }"#, cx)
                    .unwrap();
            });
        });

        for index in 1..=3 {
            let task = AgentTaskSummary {
                id: AgentTaskId::from(format!("TASK-HOLDER-{index}")),
                parent_id: None,
                goal_id: None,
                title: format!("Holder task {index}"),
                status: AgentTaskStatus::Ready,
                attempt: 1,
                assignee: None,
                write_scopes: vec!["src/".to_string()],
                created_at: None,
                assigned_profile: None,
                model: None,
                session_id: None,
                metrics: None,
            };
            cx.update(|cx| ensure_task_worktree(project.clone(), &task, cx))
                .await
                .expect("ensure holder worktree should succeed");
            record_task_worktree_commit_error(&task.id, "uncommitted changes".to_string());
        }

        let task4 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WAIT-4"),
            parent_id: None,
            goal_id: None,
            title: "Waiting task 4".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let mut acquire_task = cx.spawn({
            let project = project.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task4, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut acquire_task).now_or_never().is_none(),
            "slot acquisition must be waiting in queue"
        );

        cx.executor().advance_clock(Duration::from_secs(45));
        cx.run_until_parked();

        let result = (&mut acquire_task)
            .now_or_never()
            .expect("slot acquisition should fail with timeout");
        assert!(
            result.is_err(),
            "acquisition must return an error on timeout"
        );

        let error_message = result.unwrap_err().to_string();
        assert!(
            error_message.contains("pool limit: 3"),
            "error message must include pool limit, got: {error_message}"
        );
        assert!(
            error_message.contains("task_worktree_limit"),
            "error message must include task_worktree_limit setting name, got: {error_message}"
        );
        assert!(
            error_message.contains("TASK-HOLDER-1")
                && error_message.contains("TASK-HOLDER-2")
                && error_message.contains("TASK-HOLDER-3"),
            "error message must list holder task ids, got: {error_message}"
        );
        assert!(
            error_message.contains("commit error"),
            "error message must list hold reason 'commit error', got: {error_message}"
        );
    }

    #[gpui::test]
    async fn test_commit_task_worktree_excludes_settings_json_when_out_of_scope(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-exclude".into());
            state.refs.insert("HEAD".into(), "main-sha-exclude".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-OUT-OF-SCOPE-1"),
            parent_id: None,
            goal_id: None,
            title: "Out of scope task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        let head_before = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();

        assert!(!fs.is_file(&worktree_path.join(".zed/settings.json")).await);
        fs.save(
            &worktree_path.join(".zed/settings.json"),
            &r#"{"file_scan_exclusions":["**/target"]}"#.into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.changed_files, 0);
        assert_eq!(details.commit_error, None);
        assert_eq!(details.head_sha, head_before);

        let head_after = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();
        assert_eq!(head_after, head_before);
        assert!(task_worktree_changed_files(&task.id).is_empty());
    }

    #[gpui::test]
    async fn test_commit_task_worktree_commits_settings_json_when_in_scope(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-in-scope".into());
            state.refs.insert("HEAD".into(), "main-sha-in-scope".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-IN-SCOPE-1"),
            parent_id: None,
            goal_id: None,
            title: "In scope task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![".zed/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        let head_before = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();

        assert!(!fs.is_file(&worktree_path.join(".zed/settings.json")).await);
        fs.save(
            &worktree_path.join(".zed/settings.json"),
            &r#"{"file_scan_exclusions":["**/target"]}"#.into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.changed_files, 1);
        assert_eq!(details.commit_error, None);
        assert_ne!(details.head_sha, head_before);

        let head_after = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();
        assert_ne!(head_after, head_before);
        assert_eq!(
            task_worktree_changed_files(&task.id),
            vec![".zed/settings.json".to_string()]
        );
    }

    #[gpui::test]
    async fn test_commit_task_worktree_excludes_settings_json_when_scopes_empty(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-empty".into());
            state.refs.insert("HEAD".into(), "main-sha-empty".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-EMPTY-SCOPES-1"),
            parent_id: None,
            goal_id: None,
            title: "Empty scopes task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        let head_before = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();

        assert!(!fs.is_file(&worktree_path.join(".zed/settings.json")).await);
        fs.save(
            &worktree_path.join(".zed/settings.json"),
            &r#"{"file_scan_exclusions":["**/target"]}"#.into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.changed_files, 0);
        assert_eq!(details.commit_error, None);
        assert_eq!(details.head_sha, head_before);

        let head_after = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();
        assert_eq!(head_after, head_before);
        assert!(task_worktree_changed_files(&task.id).is_empty());
    }

    #[gpui::test]
    async fn test_commit_task_worktree_excludes_settings_json_while_committing_in_scope_changes(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-mixed".into());
            state.refs.insert("HEAD".into(), "main-sha-mixed".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-MIXED-1"),
            parent_id: None,
            goal_id: None,
            title: "Mixed changes task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        let head_before = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.refs.get("HEAD").cloned()
            })
            .unwrap();

        assert!(!fs.is_file(&worktree_path.join(".zed/settings.json")).await);
        fs.save(
            &worktree_path.join(".zed/settings.json"),
            &r#"{"file_scan_exclusions":["**/target"]}"#.into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        fs.save(
            &worktree_path.join("src/lib.rs"),
            &"pub fn hello() {}".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .spawn({
                let fs = fs.clone();
                let worktree_path = worktree_path.clone();
                let task_id = task.id.to_string();
                |mut cx| async move {
                    commit_task_worktree(fs, worktree_path, task_id, false, &mut cx).await
                }
            })
            .await
            .unwrap();

        assert_eq!(details.changed_files, 1);
        assert_eq!(details.commit_error, None);
        assert_ne!(details.head_sha, head_before);

        assert_eq!(
            task_worktree_changed_files(&task.id),
            vec!["src/lib.rs".to_string()]
        );

        let snapshot = fs
            .with_git_state(&worktree_path.join(".git"), false, |state| {
                state.commit_history.last().cloned()
            })
            .unwrap()
            .expect("commit snapshot must exist");

        let committed_paths: Vec<String> = snapshot
            .index_contents
            .keys()
            .map(|p| p.as_unix_str().to_string())
            .collect();
        assert!(committed_paths.contains(&"src/lib.rs".to_string()));
        assert!(!committed_paths.contains(&".zed/settings.json".to_string()));
    }

    #[test]
    fn test_task_worktree_write_scopes_preserved_across_reregistration() {
        reset_registry_for_tests();
        let task_id = AgentTaskId::from("TASK-SCOPES-PRESERVE-1");

        register_task_worktree_policy_with_scopes(
            &task_id,
            PathBuf::from("/worktree/path"),
            None,
            None,
            None,
            None,
            Some(vec!["src/".to_string(), "docs/".to_string()]),
        );

        assert_eq!(
            task_worktree_write_scopes(&task_id),
            vec!["src/".to_string(), "docs/".to_string()]
        );

        // Re-register without scopes preserves existing write_scopes
        register_task_worktree_policy(
            &task_id,
            PathBuf::from("/worktree/path"),
            None,
            None,
            None,
            None,
        );

        assert_eq!(
            task_worktree_write_scopes(&task_id),
            vec!["src/".to_string(), "docs/".to_string()]
        );

        // Re-register with empty scopes preserves existing non-empty write_scopes
        register_task_worktree_policy_with_scopes(
            &task_id,
            PathBuf::from("/worktree/path"),
            None,
            None,
            None,
            None,
            Some(vec![]),
        );

        assert_eq!(
            task_worktree_write_scopes(&task_id),
            vec!["src/".to_string(), "docs/".to_string()]
        );

        // Re-register with new non-empty scopes updates them
        register_task_worktree_policy_with_scopes(
            &task_id,
            PathBuf::from("/worktree/path"),
            None,
            None,
            None,
            None,
            Some(vec!["crates/".to_string()]),
        );

        assert_eq!(
            task_worktree_write_scopes(&task_id),
            vec!["crates/".to_string()]
        );
    }

    #[gpui::test]
    async fn test_auto_cleanup_gated_by_settings(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            "/root",
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-CLEANUP-GATE"),
            parent_id: None,
            goal_id: None,
            title: "Test".to_string(),
            status: AgentTaskStatus::Completed,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&worktree_path).await);

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent.get_or_insert_default().task_lifecycle_mode =
                        Some(agent_settings::TaskLifecycleMode::Agent);
                });
            });
        });

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(!cleaned);
        assert!(fs.is_dir(&worktree_path).await);

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    let agent = settings.agent.get_or_insert_default();
                    agent.task_lifecycle_mode = Some(agent_settings::TaskLifecycleMode::Runtime);
                    agent.cleanup = Some(false);
                });
            });
        });

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(!cleaned);
        assert!(fs.is_dir(&worktree_path).await);

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent.get_or_insert_default().cleanup = Some(true);
                });
            });
        });
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent.get_or_insert_default().cleanup = Some(true);
                });
            });
        });

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert!(!fs.is_dir(&worktree_path).await);
    }

    #[gpui::test]
    async fn test_publish_ref_artifact_gated_by_settings(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                },
                "initial.txt": "initial"
            }),
        )
        .await;

        let (tool_calls_tx, mut tool_calls_rx) = futures::channel::mpsc::unbounded();
        let fake_transport = context_server::test::create_fake_transport("tgs", cx.executor())
            .on_request::<context_server::types::requests::Initialize, _>(
                move |_params| async move {
                    context_server::types::InitializeResponse {
                        protocol_version: context_server::types::ProtocolVersion(
                            context_server::types::LATEST_PROTOCOL_VERSION.to_string(),
                        ),
                        server_info: context_server::types::Implementation {
                            name: "tgs".into(),
                            title: None,
                            version: "1.0.0".to_string(),
                            description: None,
                        },
                        capabilities: context_server::types::ServerCapabilities {
                            tools: Some(context_server::types::ToolsCapabilities {
                                list_changed: Some(true),
                            }),
                            ..Default::default()
                        },
                        meta: None,
                    }
                },
            )
            .on_request::<context_server::types::requests::CallTool, _>(move |params| {
                let tool_calls_tx = tool_calls_tx.clone();
                async move {
                    tool_calls_tx.unbounded_send(params).unwrap();
                    context_server::types::CallToolResponse {
                        content: vec![context_server::types::ToolResponseContent::Text {
                            text: "artifact published ok".into(),
                        }],
                        is_error: None,
                        meta: None,
                        structured_content: None,
                    }
                }
            });

        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.project.context_servers.insert(
                        "tgs".into(),
                        project::project_settings::ContextServerSettings::Stdio {
                            enabled: true,
                            remote: false,
                            command: context_server::ContextServerCommand {
                                path: "somebinary".into(),
                                args: Vec::new(),
                                env: None,
                                timeout: None,
                                platforms: Default::default(),
                            },
                        }
                        .into(),
                    );
                    settings.agent.get_or_insert_default().publish_ref_artifact = Some(false);
                });
            });
        });

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        let context_server_store = project.read_with(cx, |p, _| p.context_server_store());
        context_server_store.update(cx, |store, cx| {
            store.start_server(
                Arc::new(context_server::ContextServer::new(
                    context_server::ContextServerId("tgs".into()),
                    Arc::new(fake_transport),
                )),
                cx,
            );
        });
        cx.run_until_parked();

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NO-REF-PUB"),
            parent_id: None,
            goal_id: None,
            title: "Test".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task,
                    Some("GOAL-NO-REF-PUB".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &worktree_path.join("file.txt"),
            &"change".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task.id, false, cx))
            .await
            .unwrap();
        assert!(details.merged_into.is_some());

        // With publish_ref_artifact = false, no TGS call should be received.
        assert!(tool_calls_rx.try_recv().is_err());

        // Now enable publish_ref_artifact and verify that publication occurs.
        cx.update(|cx| {
            cx.update_global::<SettingsStore, _>(|store, cx| {
                store.update_user_settings(cx, |settings| {
                    settings.agent.get_or_insert_default().publish_ref_artifact = Some(true);
                });
            });
        });

        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WITH-REF-PUB"),
            parent_id: None,
            goal_id: None,
            title: "Test 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path2 = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task2,
                    Some("GOAL-NO-REF-PUB".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &worktree_path2.join("file2.txt"),
            &"change 2".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details2 = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task2.id, false, cx))
            .await
            .unwrap();
        assert!(details2.merged_into.is_some());

        let call = tool_calls_rx
            .try_recv()
            .expect("should receive artifact_publish call when enabled");
        assert_eq!(call.name, "artifact_publish");
    }

    #[gpui::test]
    async fn test_regression_waiters_do_not_reserve_slots_against_themselves(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-waiters".into());
            state.refs.insert("HEAD".into(), "main-sha-waiters".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 2 } }"#, cx)
                    .unwrap();
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WAIT-REG-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WAIT-REG-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task3 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WAIT-REG-3"),
            parent_id: None,
            goal_id: None,
            title: "Task 3".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task4 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-WAIT-REG-4"),
            parent_id: None,
            goal_id: None,
            title: "Task 4".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let guard1 = SubagentSessionGuard::test_new(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path1).await);

        let guard2 = SubagentSessionGuard::test_new(task2.id.clone());
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path2).await);

        let mut ensure_task3 = cx.spawn({
            let project = project.clone();
            let task3 = task3.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task3, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!((&mut ensure_task3).now_or_never().is_none());

        let mut ensure_task4 = cx.spawn({
            let project = project.clone();
            let task4 = task4.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task4, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!((&mut ensure_task4).now_or_never().is_none());

        drop(guard1);
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task1.id);
        let cleaned1 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task1.id, cx))
            .await
            .unwrap();
        assert!(cleaned1);
        assert!(!fs.is_dir(&path1).await);

        cx.run_until_parked();
        let path3 = (&mut ensure_task3)
            .now_or_never()
            .expect("task3 should succeed after slot 1 freed")
            .unwrap();
        assert!(fs.is_dir(&path3).await);

        drop(guard2);
        mark_task_terminal(&task2.id);
        let cleaned2 = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task2.id, cx))
            .await
            .unwrap();
        assert!(cleaned2);
        assert!(!fs.is_dir(&path2).await);

        cx.run_until_parked();
        let path4 = (&mut ensure_task4)
            .now_or_never()
            .expect("task4 should succeed after slot 2 freed")
            .unwrap();
        assert!(fs.is_dir(&path4).await);
    }

    #[gpui::test]
    async fn test_slot_wait_timeout_unregisters_holder_and_session_guard(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-timeout".into());
            state.refs.insert("HEAD".into(), "main-sha-timeout".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .unwrap();
            });
        });

        let holder_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-OCCUPIER-1"),
            parent_id: None,
            goal_id: None,
            title: "Occupier Task 1".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        cx.update(|cx| ensure_task_worktree(project.clone(), &holder_task, cx))
            .await
            .expect("ensure holder worktree should succeed");
        record_task_worktree_commit_error(&holder_task.id, "real disk failure".to_string());

        for i in 1..=3 {
            let failed_task = AgentTaskSummary {
                id: AgentTaskId::from(format!("TASK-FAILED-SPAWN-{i}")),
                parent_id: None,
                goal_id: None,
                title: format!("Failed spawn task {i}"),
                status: AgentTaskStatus::Ready,
                attempt: 1,
                assignee: None,
                write_scopes: vec!["src/".to_string()],
                created_at: None,
                assigned_profile: None,
                model: None,
                session_id: None,
                metrics: None,
            };

            let _guard = SubagentSessionGuard::test_new(failed_task.id.clone());
            let mut spawn_task = cx.spawn({
                let project = project.clone();
                let failed_task = failed_task.clone();
                |cx| async move {
                    cx.update(|cx| ensure_task_worktree(project, &failed_task, cx))
                        .await
                }
            });

            cx.run_until_parked();
            assert!((&mut spawn_task).now_or_never().is_none());

            cx.executor().advance_clock(Duration::from_secs(45));
            cx.run_until_parked();

            let res = (&mut spawn_task)
                .now_or_never()
                .expect("spawn must finish with error on timeout");
            assert!(res.is_err());

            assert!(
                !has_active_subagent_session(&failed_task.id),
                "failed task session must be unregistered"
            );
            assert!(
                !REGISTRY.read().entries.contains_key(&failed_task.id),
                "failed task entry must be removed from registry"
            );
        }

        let next_waiter = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NEXT-WAITER"),
            parent_id: None,
            goal_id: None,
            title: "Next Waiter Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let mut next_spawn = cx.spawn({
            let project = project.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &next_waiter, cx))
                    .await
            }
        });

        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(45));
        cx.run_until_parked();

        let err_msg = (&mut next_spawn)
            .now_or_never()
            .expect("must time out")
            .unwrap_err()
            .to_string();

        assert!(
            err_msg.contains("TASK-OCCUPIER-1"),
            "holders list must contain actual occupier, got: {err_msg}"
        );
        assert!(
            !err_msg.contains("TASK-FAILED-SPAWN-1")
                && !err_msg.contains("TASK-FAILED-SPAWN-2")
                && !err_msg.contains("TASK-FAILED-SPAWN-3"),
            "holders list must not contain timed-out failed spawns, got: {err_msg}"
        );
    }

    #[gpui::test]
    async fn test_empty_commit_error_does_not_hold_worktree_and_allows_eviction_or_cleanup(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-empty-err".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-empty-err".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-EMPTY-ERR"),
            parent_id: None,
            goal_id: None,
            title: "Task with empty error".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let worktree_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();

        record_task_worktree_commit_error(&task.id, "".to_string());
        assert_eq!(task_worktree_commit_error(&task.id), None);
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Safe
        );

        record_task_worktree_commit_error(&task.id, "   ".to_string());
        assert_eq!(task_worktree_commit_error(&task.id), None);
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Safe
        );

        record_task_worktree_commit_error(&task.id, "commit failed: ".to_string());
        assert_eq!(task_worktree_commit_error(&task.id), None);
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Safe
        );

        record_task_worktree_commit_error(&task.id, "staging failed: ".to_string());
        assert_eq!(task_worktree_commit_error(&task.id), None);
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Safe
        );

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&task.id);
        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(cleaned, "empty commit error must not block auto-cleanup");
        assert!(!fs.is_dir(&worktree_path).await);
    }

    #[gpui::test]
    async fn test_checkout_mode_commit_with_filtered_settings_returns_clean_details_no_commit_error(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-checkout".into());
            state.refs.insert("HEAD".into(), "main-sha-checkout".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task_setup = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SETUP-1"),
            parent_id: None,
            goal_id: None,
            title: "Setup task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec!["src/".to_string()],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_setup = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &task_setup,
                    Some("GOAL-10".to_string()),
                    None,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_setup.join("src/lib.rs"),
            &"pub fn hello() {}".into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details_setup = cx
            .update(|cx| commit_and_merge_task_worktree(project.clone(), &task_setup.id, false, cx))
            .await
            .unwrap();
        assert!(details_setup.merged_into.is_some());
        mark_task_terminal(&task_setup.id);
        cx.update(|cx| auto_cleanup_task_worktree(project.clone(), &task_setup.id, cx))
            .await
            .unwrap();

        // TASK-178 scenario: checkout-mode reviewer session on agent-goal/GOAL-10, read-only
        let reviewer_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-178"),
            parent_id: None,
            goal_id: None,
            title: "Reviewer TASK-178".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path_reviewer = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &reviewer_task,
                    Some("GOAL-10".to_string()),
                    None,
                    Some("agent-goal/GOAL-10".to_string()),
                    None,
                    cx,
                )
            })
            .await
            .unwrap();

        fs.save(
            &path_reviewer.join(".zed/settings.json"),
            &r#"{"file_scan_exclusions":["**/target"]}"#.into(),
            text::LineEnding::Unix,
        )
        .await
        .unwrap();

        let details = cx
            .update(|cx| {
                commit_and_merge_task_worktree(project.clone(), &reviewer_task.id, false, cx)
            })
            .await
            .unwrap();

        assert_eq!(details.mode, "checkout");
        assert_eq!(details.branch, "agent-goal/GOAL-10");
        assert_eq!(details.changed_files, 0);
        assert_eq!(
            details.commit_error, None,
            "commit_error must be None for fully filtered changes"
        );
        assert_eq!(task_worktree_commit_error(&reviewer_task.id), None);
        assert_eq!(
            worktree_release_safety(&reviewer_task.id),
            WorktreeReleaseSafety::Safe
        );
    }

    #[gpui::test]
    async fn test_failing_spawn_frees_slot_for_next_task(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-fail-spawn".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-fail-spawn".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .unwrap();
            });
        });

        let failing_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-FAIL-EARLY"),
            parent_id: None,
            goal_id: None,
            title: "Failing Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let fail_res = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &failing_task,
                    None,
                    Some("main".to_string()),
                    Some("main".to_string()),
                    None,
                    cx,
                )
            })
            .await;
        assert!(
            fail_res.is_err(),
            "mutually exclusive on_branch and base_branch must fail"
        );
        assert!(!has_active_subagent_session(&failing_task.id));
        assert!(!REGISTRY.read().entries.contains_key(&failing_task.id));

        let missing_branch_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-FAIL-MISSING-BRANCH"),
            parent_id: None,
            goal_id: None,
            title: "Missing branch task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let fail_branch_res = cx
            .update(|cx| {
                ensure_task_worktree_with_policy(
                    project.clone(),
                    &missing_branch_task,
                    None,
                    None,
                    Some("nonexistent-branch".to_string()),
                    None,
                    cx,
                )
            })
            .await;
        assert!(fail_branch_res.is_err(), "missing branch must fail");
        assert!(!has_active_subagent_session(&missing_branch_task.id));
        assert!(
            !REGISTRY
                .read()
                .entries
                .contains_key(&missing_branch_task.id)
        );

        let succeeding_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-SUCCEED-AFTER-FAIL"),
            parent_id: None,
            goal_id: None,
            title: "Succeeding Task".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let succeed_path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &succeeding_task, cx))
            .await
            .expect("slot must be free and available for next task");
        assert!(fs.is_dir(&succeed_path).await);
    }

    #[gpui::test]
    async fn test_pool_stale_guard_with_dead_owner_salvaged_and_evicted(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-stale".into());
            state.refs.insert("HEAD".into(), "main-sha-stale".into());
            state.branches.insert("main".into());
        })
        .expect("git state setup");

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .expect("settings update");
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-STALE-OWNER-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-STALE-OWNER-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Task 1 gets created with a stale guard (owner is gone/dead)
        let _guard1 = SubagentSessionGuard::test_new_stale(task1.id.clone());
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .expect("ensure task 1");
        assert!(fs.is_dir(&path1).await);

        // Add dirty uncommitted file in task 1 worktree
        fs.save(
            &path1.join("salvage_file.txt"),
            &"important dirty changes".into(),
            text::LineEnding::Unix,
        )
        .await
        .expect("save dirty file");

        // Stale guard means no active session, and safety is Safe
        assert!(!has_active_subagent_session(&task1.id));
        assert_eq!(
            worktree_release_safety(&task1.id),
            WorktreeReleaseSafety::Safe
        );

        // Task 2 ensures worktree: pool limit is 1, Task 1 is evicted via salvage path
        let path2 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task2, cx))
            .await
            .expect("task 2 acquires slot by evicting stale task 1");

        assert!(
            !fs.is_dir(&path1).await,
            "stale task 1 worktree must be removed"
        );
        assert!(fs.is_dir(&path2).await, "task 2 worktree must exist");

        // Verify task 1 uncommitted changes were salvaged to branch
        let branch_name = format!("agent-task/{}", task1.id);
        fs.with_git_state(dot_git, true, |state| {
            assert!(
                state.branches.contains(&branch_name),
                "salvaged branch must exist"
            );
        })
        .expect("git state verification");
    }

    #[gpui::test]
    async fn test_pool_live_resumed_session_not_evicted(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-resume".into());
            state.refs.insert("HEAD".into(), "main-sha-resume".into());
            state.branches.insert("main".into());
        })
        .expect("git state setup");

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(r#"{ "agent": { "task_worktree_limit": 1 } }"#, cx)
                    .expect("settings update");
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RESUME-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Completed,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-RESUME-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Create Task 1 worktree initially
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .expect("ensure task 1");
        assert!(fs.is_dir(&path1).await);
        mark_task_terminal(&task1.id);

        // Resume session for completed Task 1 with live owner
        let resumed_guard = SubagentSessionGuard::test_new(task1.id.clone());
        assert!(has_active_subagent_session(&task1.id));
        assert_eq!(
            worktree_release_safety(&task1.id),
            WorktreeReleaseSafety::ActiveSession
        );

        // Task 2 attempts to ensure: pool limit is 1, Task 1 is live resumed session -> must NOT evict -> Task 2 blocks!
        let mut ensure_task2 = cx.spawn({
            let project = project.clone();
            let task2 = task2.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task2, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut ensure_task2).now_or_never().is_none(),
            "task 2 must block because resumed task 1 has live owner"
        );
        assert!(fs.is_dir(&path1).await, "task 1 must remain");

        // End the resumed session
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        drop(resumed_guard);
        assert!(!has_active_subagent_session(&task1.id));

        // Now task 2 can proceed
        cx.run_until_parked();
        let path2 = (&mut ensure_task2)
            .now_or_never()
            .expect("task 2 must unblock")
            .expect("task 2 worktree path");
        assert!(fs.is_dir(&path2).await);
    }

    #[test]
    fn test_timeout_path_leaves_zero_phantoms() {
        reset_registry_for_tests();
        let task_id = AgentTaskId::from("TASK-TIMEOUT-PHANTOM");

        let guard = SubagentSessionGuard::test_new(task_id.clone());
        assert_eq!(active_guards_count(&task_id), 1);
        assert!(has_active_subagent_session(&task_id));

        drop(guard);
        assert_eq!(active_guards_count(&task_id), 0);
        assert!(!has_active_subagent_session(&task_id));
    }

    #[test]
    fn test_turn_end_sweep_releases_guards() {
        reset_registry_for_tests();
        let task_a = AgentTaskId::from("TASK-SWEEP-A");
        let task_b = AgentTaskId::from("TASK-SWEEP-B");

        let thread_1 = acp::SessionId::new("thread-turn-1");
        let thread_2 = acp::SessionId::new("thread-turn-2");

        let tool_use_1 = LanguageModelToolUseId::from("tool-call-1");
        let tool_use_2 = LanguageModelToolUseId::from("tool-call-2");

        let owner_1a = SubagentSessionOwner {
            thread_id: thread_1.clone(),
            tool_use_id: tool_use_1.clone(),
            thread: None,
            is_test_live: true,
        };
        let owner_1b = SubagentSessionOwner {
            thread_id: thread_1.clone(),
            tool_use_id: tool_use_2,
            thread: None,
            is_test_live: true,
        };
        let owner_2 = SubagentSessionOwner {
            thread_id: thread_2,
            tool_use_id: LanguageModelToolUseId::from("tool-call-other"),
            thread: None,
            is_test_live: true,
        };

        let _guard_1a = register_subagent_session_guard(&task_a, owner_1a);
        let _guard_1b = register_subagent_session_guard(&task_a, owner_1b);
        let _guard_2 = register_subagent_session_guard(&task_b, owner_2);

        assert_eq!(active_guards_count(&task_a), 2);
        assert_eq!(active_guards_count(&task_b), 1);

        // Sweeping a single tool use removes only that tool's guard
        sweep_guards_for_tool_use(&thread_1, &tool_use_1);
        assert_eq!(active_guards_count(&task_a), 1);
        assert!(has_active_subagent_session(&task_a));

        // Sweeping thread_1 removes all remaining guards for thread_1
        sweep_guards_for_thread(&thread_1);
        assert_eq!(active_guards_count(&task_a), 0);
        assert!(!has_active_subagent_session(&task_a));
        assert_eq!(active_guards_count(&task_b), 1);
        assert!(has_active_subagent_session(&task_b));
    }

    struct TurnPoolTest {
        thread: Entity<crate::Thread>,
        project: Entity<Project>,
        fs: Arc<FakeFs>,
    }

    /// Sets up a git-backed project plus a thread driven by the fake model, so
    /// tests can run real turns against the task worktree pool.
    async fn setup_turn_pool_test(cx: &mut TestAppContext, limit: usize) -> TurnPoolTest {
        init_test(cx);
        let model = cx.update(|cx| LanguageModelRegistry::test(cx).model("fake"));

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-turn-pool".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-turn-pool".into());
            state.branches.insert("main".into());
        })
        .expect("git state setup");

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        cx.update(|cx| {
            cx.update_global(|store: &mut SettingsStore, cx| {
                store
                    .set_user_settings(
                        &format!(r#"{{ "agent": {{ "task_worktree_limit": {limit} }} }}"#),
                        cx,
                    )
                    .expect("settings update");
            });
        });

        let templates = crate::Templates::new();
        let thread = cx.update(|cx| {
            let project_context = cx.new(|_cx| prompt_store::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| crate::ContextServerRegistry::new(context_server_store, cx));
            cx.new(|cx| {
                crate::Thread::new(
                    project.clone(),
                    project_context,
                    context_server_registry,
                    templates,
                    Some(model),
                    cx,
                )
            })
        });

        TurnPoolTest {
            thread,
            project,
            fs,
        }
    }

    fn task_summary(task_id: &str) -> AgentTaskSummary {
        AgentTaskSummary {
            id: AgentTaskId::from(task_id),
            parent_id: None,
            goal_id: None,
            title: task_id.to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        }
    }

    /// Registers a subagent session guard owned by `thread`, like the
    /// `spawn_agent` tool does for a subagent task.
    fn register_thread_session_guard(
        thread: &Entity<crate::Thread>,
        task_id: &AgentTaskId,
        cx: &mut TestAppContext,
    ) -> SubagentSessionGuard {
        let thread_id = thread.read_with(cx, |thread, _| thread.id().clone());
        SubagentSessionGuard::new(
            task_id.clone(),
            SubagentSessionOwner {
                thread_id,
                tool_use_id: LanguageModelToolUseId::from(format!("tool-{task_id}").as_str()),
                thread: Some(thread.downgrade()),
                is_test_live: false,
            },
        )
    }

    /// Starts a real turn on `thread` and leaves it waiting on the model.
    fn start_turn(cx: &mut TestAppContext, thread: &Entity<crate::Thread>) {
        thread
            .update(cx, |thread, cx| {
                thread.send(ClientUserMessageId::new(), ["work"], cx)
            })
            .expect("turn must start");
        cx.run_until_parked();
    }

    /// Tears a turn down the way a subagent session teardown does: the driving
    /// future is dropped without going through `Thread::cancel`.
    fn drop_turn_future(cx: &mut TestAppContext, thread: &Entity<crate::Thread>) {
        let turn_task = thread
            .update(cx, |thread, _| thread.test_take_running_turn_task())
            .expect("turn must be running");
        drop(turn_task);
        cx.run_until_parked();
    }

    /// Regression test for the pool slot leak: repeatedly running subagent turn
    /// lifecycles that are torn down without cancelling must not pin slots.
    #[gpui::test]
    async fn test_turn_teardown_releases_pool_slots(cx: &mut TestAppContext) {
        let test = setup_turn_pool_test(cx, 2).await;
        let thread_id = test.thread.read_with(cx, |thread, _| thread.id().clone());

        // These guards are never dropped: turn cleanup must sweep them.
        let mut guards = Vec::new();
        for index in 0..3 {
            let task = task_summary(&format!("TASK-TURN-POOL-{index}"));

            start_turn(cx, &test.thread);
            assert!(crate::thread::is_thread_turn_running(&thread_id));

            guards.push(register_thread_session_guard(&test.thread, &task.id, cx));
            assert!(has_active_subagent_session(&task.id));

            let path = cx
                .update(|cx| ensure_task_worktree(test.project.clone(), &task, cx))
                .await
                .expect("task worktree slot must be available");
            assert!(test.fs.is_dir(&path).await);

            drop_turn_future(cx, &test.thread);

            assert!(
                !test
                    .thread
                    .read_with(cx, |thread, _| thread.is_turn_running()),
                "running_turn must be cleared when the turn future is dropped"
            );
            assert!(
                !crate::thread::is_thread_turn_running(&thread_id),
                "thread must not stay registered as running"
            );
            assert_eq!(
                active_guards_count(&task.id),
                0,
                "session guards must be swept so the slot can be released"
            );
        }

        // The pool limit is still 2; a fourth task must still get a slot.
        let next_task = task_summary("TASK-TURN-POOL-NEXT");
        let next_path = cx
            .update(|cx| ensure_task_worktree(test.project.clone(), &next_task, cx))
            .await
            .expect("new task must acquire a slot without raising the limit");
        assert!(test.fs.is_dir(&next_path).await);

        drop(guards);
    }

    /// Dropping the driving future (not `Thread::cancel`) must clear the turn,
    /// drop the thread from the running set, and sweep its session guards.
    #[gpui::test]
    async fn test_dropped_turn_future_sweeps_session_guards(cx: &mut TestAppContext) {
        let test = setup_turn_pool_test(cx, 1).await;
        let thread_id = test.thread.read_with(cx, |thread, _| thread.id().clone());
        let task = task_summary("TASK-DROP-FUTURE");

        start_turn(cx, &test.thread);
        let guard = register_thread_session_guard(&test.thread, &task.id, cx);
        assert!(has_active_subagent_session(&task.id));

        drop_turn_future(cx, &test.thread);

        assert!(
            !test
                .thread
                .read_with(cx, |thread, _| thread.is_turn_running()),
            "running_turn must be None after the future is dropped"
        );
        assert!(
            !crate::thread::is_thread_turn_running(&thread_id),
            "thread must no longer be registered as running"
        );
        assert_eq!(active_guards_count(&task.id), 0);
        assert!(!has_active_subagent_session(&task.id));

        drop(guard);
    }

    /// A guard left behind by a turn that leaked before the fix must not pin a
    /// slot: acquiring a slot heals threads that upgrade but have no turn.
    #[gpui::test]
    async fn test_acquire_sweeps_guards_of_idle_threads(cx: &mut TestAppContext) {
        let test = setup_turn_pool_test(cx, 1).await;
        let thread_id = test.thread.read_with(cx, |thread, _| thread.id().clone());

        // Reproduce the leaked state: the thread id is registered as running,
        // but the thread itself has no running turn.
        let leaked_running_turn = crate::thread::register_running_turn_for_tests(thread_id.clone());
        let stale_task = task_summary("TASK-IDLE-THREAD-STALE");
        let stale_guard = register_thread_session_guard(&test.thread, &stale_task.id, cx);
        assert!(has_active_subagent_session(&stale_task.id));
        assert!(
            !test
                .thread
                .read_with(cx, |thread, _| thread.is_turn_running())
        );

        let stale_path = cx
            .update(|cx| ensure_task_worktree(test.project.clone(), &stale_task, cx))
            .await
            .expect("stale task worktree");
        assert!(test.fs.is_dir(&stale_path).await);

        // The limit is 1, so the new task only gets a slot if the idle thread's
        // guards are swept and its worktree becomes evictable.
        let next_task = task_summary("TASK-IDLE-THREAD-NEXT");
        let next_path = cx
            .update(|cx| ensure_task_worktree(test.project.clone(), &next_task, cx))
            .await
            .expect("acquire must heal the leaked session and evict the stale worktree");
        assert!(test.fs.is_dir(&next_path).await);
        assert!(!test.fs.is_dir(&stale_path).await);

        drop(stale_guard);
        drop(leaked_running_turn);
    }

    #[gpui::test]
    async fn test_lru_eviction_skipped_when_cleanup_disabled(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-nocleanup".into());
            state
                .refs
                .insert("HEAD".into(), "main-sha-nocleanup".into());
            state.branches.insert("main".into());
        })
        .expect("git state setup");

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        // Set limit = 1 and cleanup = false
        cx.update(|cx| {
            cx.update_global(|store: &mut settings::SettingsStore, cx| {
                store
                    .set_user_settings(
                        r#"{ "agent": { "task_worktree_limit": 1, "cleanup": false } }"#,
                        cx,
                    )
                    .expect("settings update");
            });
        });

        let task1 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NOCLEANUP-1"),
            parent_id: None,
            goal_id: None,
            title: "Task 1".to_string(),
            status: AgentTaskStatus::Completed,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };
        let task2 = AgentTaskSummary {
            id: AgentTaskId::from("TASK-NOCLEANUP-2"),
            parent_id: None,
            goal_id: None,
            title: "Task 2".to_string(),
            status: AgentTaskStatus::Ready,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        // Create Task 1 worktree and commit it so it is Safe for eviction
        let path1 = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task1, cx))
            .await
            .expect("ensure task 1");
        assert!(fs.is_dir(&path1).await);
        let commit_res = commit_task_worktree(
            fs.clone(),
            path1.clone(),
            task1.id.to_string(),
            false,
            &mut cx.to_async(),
        )
        .await
        .expect("commit task 1");
        assert!(commit_res.head_sha.is_some());
        assert_eq!(
            worktree_release_safety(&task1.id),
            WorktreeReleaseSafety::Safe
        );

        // Task 2 attempts to acquire a slot: because cleanup is disabled, Task 1 must NOT be evicted!
        let mut ensure_task2 = cx.spawn({
            let project = project.clone();
            let task2 = task2.clone();
            |cx| async move {
                cx.update(|cx| ensure_task_worktree(project, &task2, cx))
                    .await
            }
        });

        cx.run_until_parked();
        assert!(
            (&mut ensure_task2).now_or_never().is_none(),
            "task 2 must block because cleanup is disabled and eviction is skipped"
        );
        assert!(fs.is_dir(&path1).await, "task 1 must remain intact");
    }

    #[gpui::test]
    async fn retry_on_git_lock_contention_retries_then_succeeds(cx: &mut TestAppContext) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();

        let result = retry_on_git_lock_contention(&cx.background_executor, || {
            let attempts = attempts_clone.clone();
            async move {
                let count = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if count < 2 {
                    anyhow::bail!("fatal: Unable to create '.git/index.lock': File exists");
                } else {
                    Ok("success")
                }
            }
        })
        .await;

        let Ok(val) = result else {
            panic!("expected Ok, got Err");
        };
        assert_eq!(val, "success");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[gpui::test]
    async fn retry_on_git_lock_contention_fails_fast_on_non_contention(cx: &mut TestAppContext) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();

        let result: Result<()> = retry_on_git_lock_contention(&cx.background_executor, || {
            let attempts = attempts_clone.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("fatal: branch 'feature' not found");
            }
        })
        .await;

        let Err(err) = result else {
            panic!("expected Err, got Ok");
        };
        assert_eq!(err.to_string(), "fatal: branch 'feature' not found");
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[gpui::test]
    async fn retry_on_git_lock_contention_fails_after_max_retries(cx: &mut TestAppContext) {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_clone = attempts.clone();

        let result: Result<()> = retry_on_git_lock_contention(&cx.background_executor, || {
            let attempts = attempts_clone.clone();
            async move {
                attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                anyhow::bail!("fatal: Unable to create '.git/index.lock': File exists");
            }
        })
        .await;

        let Err(err) = result else {
            panic!("expected Err, got Ok");
        };
        assert!(is_git_lock_contention(&err.to_string()));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[gpui::test]
    async fn test_dependent_task_retains_worktree(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-dep".into());
            state.refs.insert("HEAD".into(), "main-sha-dep".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let host_task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-HOST-1"),
            parent_id: None,
            goal_id: None,
            title: "Host Task".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &host_task, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path).await);

        register_task_dependency("TASK-DEP-1", "TASK-HOST-1", AgentTaskStatus::Ready);
        mark_task_terminal(&host_task.id);
        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        assert_eq!(task_worktree_retention_reason(&host_task.id), None);

        let provider = Arc::new(MockTgsProvider {
            task_title: None,
            should_fail: false,
        });
        register_task_provider(provider);

        assert_eq!(
            task_worktree_retention_reason(&host_task.id),
            Some("dependent:TASK-DEP-1".to_string())
        );
        assert_eq!(
            worktree_release_safety(&host_task.id),
            WorktreeReleaseSafety::Retained
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &host_task.id, cx))
            .await
            .unwrap();
        assert!(!cleaned);
        assert!(fs.is_dir(&path).await);

        set_dependent_task_status(&AgentTaskId::from("TASK-DEP-1"), AgentTaskStatus::Completed);
        assert_eq!(task_worktree_retention_reason(&host_task.id), None);
        assert_eq!(
            worktree_release_safety(&host_task.id),
            WorktreeReleaseSafety::Safe
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &host_task.id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert!(!fs.is_dir(&path).await);
    }

    #[gpui::test]
    async fn test_timeout_expiry_allows_cleanup(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-time".into());
            state.refs.insert("HEAD".into(), "main-sha-time".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let task = AgentTaskSummary {
            id: AgentTaskId::from("TASK-TIME-1"),
            parent_id: None,
            goal_id: None,
            title: "Timing Task".to_string(),
            status: AgentTaskStatus::Running,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &task, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path).await);

        set_task_worktree_retention_timeout(Some(Duration::from_secs(1800)));
        mark_task_terminal(&task.id);

        assert_eq!(
            task_worktree_retention_reason(&task.id),
            Some("retention-window".to_string())
        );
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Retained
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(!cleaned);
        assert!(fs.is_dir(&path).await);

        set_task_terminal_at(
            &task.id,
            Some(std::time::Instant::now() - Duration::from_secs(1801)),
        );
        assert_eq!(task_worktree_retention_reason(&task.id), None);
        assert_eq!(
            worktree_release_safety(&task.id),
            WorktreeReleaseSafety::Safe
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &task.id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert!(!fs.is_dir(&path).await);
    }

    #[gpui::test]
    async fn test_active_holder_blocks_eviction_and_cleanup(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".git": {
                    "HEAD": "ref: refs/heads/main\n"
                }
            }),
        )
        .await;

        let dot_git = std::path::Path::new(path!("/root/.git"));
        fs.with_git_state(dot_git, true, |state| {
            state
                .refs
                .insert("refs/heads/main".into(), "main-sha-holder".into());
            state.refs.insert("HEAD".into(), "main-sha-holder".into());
            state.branches.insert("main".into());
        })
        .unwrap();

        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;

        let host_id = AgentTaskId::from("TASK-HOST-HOLDER");
        let host_task = AgentTaskSummary {
            id: host_id.clone(),
            parent_id: None,
            goal_id: None,
            title: "Host Holder Task".to_string(),
            status: AgentTaskStatus::Completed,
            attempt: 1,
            assignee: None,
            write_scopes: vec![],
            created_at: None,
            assigned_profile: None,
            model: None,
            session_id: None,
            metrics: None,
        };

        let path = cx
            .update(|cx| ensure_task_worktree(project.clone(), &host_task, cx))
            .await
            .unwrap();
        assert!(fs.is_dir(&path).await);

        set_task_worktree_retention_timeout(Some(Duration::ZERO));
        mark_task_terminal(&host_id);

        register_worktree_holder(&host_id, "session-guest-99");
        assert_eq!(
            worktree_holders(&host_id),
            vec!["session-guest-99".to_string()]
        );
        assert_eq!(
            task_worktree_retention_reason(&host_id),
            Some("holder:session-guest-99".to_string())
        );
        assert_eq!(
            worktree_release_safety(&host_id),
            WorktreeReleaseSafety::Retained
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &host_id, cx))
            .await
            .unwrap();
        assert!(!cleaned);
        assert!(fs.is_dir(&path).await);

        let remove_res = cx
            .update(|cx| remove_task_worktree(project.clone(), &host_id, cx))
            .await;
        assert!(remove_res.is_err());
        assert!(
            remove_res
                .unwrap_err()
                .to_string()
                .contains("worktree is retained (holder:session-guest-99)")
        );

        unregister_worktree_holder(&host_id, "session-guest-99");
        assert!(worktree_holders(&host_id).is_empty());
        assert_eq!(task_worktree_retention_reason(&host_id), None);
        assert_eq!(
            worktree_release_safety(&host_id),
            WorktreeReleaseSafety::Safe
        );

        let cleaned = cx
            .update(|cx| auto_cleanup_task_worktree(project.clone(), &host_id, cx))
            .await
            .unwrap();
        assert!(cleaned);
        assert!(!fs.is_dir(&path).await);
    }

    #[gpui::test]
    async fn test_retention_reason_exposed_and_prioritized(cx: &mut TestAppContext) {
        init_test(cx);
        let task_id = AgentTaskId::from("TASK-REASONS");

        assert_eq!(task_worktree_retention_reason(&task_id), None);

        set_task_worktree_retention_timeout(Some(Duration::from_secs(1800)));
        mark_task_terminal(&task_id);
        assert_eq!(
            task_worktree_retention_reason(&task_id),
            Some("retention-window".to_string())
        );

        let provider = Arc::new(MockTgsProvider {
            task_title: None,
            should_fail: false,
        });
        register_task_provider(provider);
        register_task_dependency("TASK-DEPENDENT-A", "TASK-REASONS", AgentTaskStatus::Ready);
        assert_eq!(
            task_worktree_retention_reason(&task_id),
            Some("dependent:TASK-DEPENDENT-A".to_string())
        );

        register_worktree_holder(&task_id, "session-alpha");
        assert_eq!(
            task_worktree_retention_reason(&task_id),
            Some("holder:session-alpha".to_string())
        );

        unregister_worktree_holder(&task_id, "session-alpha");
        assert_eq!(
            task_worktree_retention_reason(&task_id),
            Some("dependent:TASK-DEPENDENT-A".to_string())
        );

        clear_dependent_tasks();
        assert_eq!(
            task_worktree_retention_reason(&task_id),
            Some("retention-window".to_string())
        );

        set_task_terminal_at(
            &task_id,
            Some(std::time::Instant::now() - Duration::from_secs(1801)),
        );
        assert_eq!(task_worktree_retention_reason(&task_id), None);
    }
}
