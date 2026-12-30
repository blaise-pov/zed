use crate::{
    Thread, ToolCallEventStream, ToolPermissionContext, ToolPermissionDecision,
    decide_permission_for_path_with_profile,
};
use agent_client_protocol::schema::v2 as acp;
use agent_settings::{AgentPermissionMode, AgentProfileSettings};
use agent_skills::is_agents_skills_path;
use anyhow::{Result, anyhow, bail};
use fs::Fs;
use gpui::{App, Entity, Task, WeakEntity};
use project::{Project, ProjectPath};
use settings::Settings;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use util::{paths::component_matches_ignore_ascii_case, paths::normalize_path, rel_path::RelPath};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensitiveSettingsKind {
    Local,
    Global,
    AgentSkills,
    Hidden,
}

/// Returns true when any normal component of the path is dot-prefixed
/// (e.g. `.github/`, `.env`). `.` and `..` components never match.
pub fn is_dot_path(path: &Path) -> bool {
    path.components().any(|component| match component {
        std::path::Component::Normal(name) => {
            let s = name.to_string_lossy();
            s.starts_with('.') && s.len() > 1
        }
        _ => false,
    })
}

/// Result of resolving a path within the project with symlink safety checks.
///
/// See [`resolve_project_path`].
#[derive(Debug, Clone)]
pub enum ResolvedProjectPath {
    /// The path resolves to a location safely within the project boundaries.
    Safe(ProjectPath),
    /// The path resolves through a symlink to a location outside the project.
    /// Agent tools should prompt the user before proceeding with access.
    SymlinkEscape {
        /// The project-relative path (before symlink resolution).
        project_path: ProjectPath,
        /// The canonical (real) filesystem path the symlink points to.
        canonical_target: PathBuf,
    },
}

/// Asynchronously canonicalizes the absolute paths of all worktrees in a
/// project using the provided `Fs`. The returned paths can be passed to
/// [`resolve_project_path`] and related helpers so that they don't need to
/// perform blocking filesystem I/O themselves.
pub async fn canonicalize_worktree_roots<C: gpui::AppContext>(
    project: &Entity<Project>,
    fs: &Arc<dyn Fs>,
    cx: &C,
) -> Vec<PathBuf> {
    let abs_paths: Vec<Arc<Path>> = project.read_with(cx, |project, cx| {
        project
            .worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path())
            .collect()
    });

    let mut canonical_roots = Vec::with_capacity(abs_paths.len());
    for abs_path in &abs_paths {
        match fs.canonicalize(abs_path).await {
            Ok(canonical) => canonical_roots.push(canonical),
            Err(_) => canonical_roots.push(abs_path.to_path_buf()),
        }
    }
    canonical_roots
}

/// Walks up ancestors of `path` to find the deepest one that exists on disk and
/// can be canonicalized, then reattaches the remaining suffix components.
///
/// This is needed for paths where the leaf (or intermediate directories) don't
/// exist yet but an ancestor may be a symlink. For example, when creating
/// `.zed/settings.json` where `.zed` is a symlink to an external directory.
///
/// Note: intermediate directories *can* be symlinks (not just leaf entries),
/// so we must walk the full ancestor chain. For example:
///   `ln -s /external/config /project/.zed`
/// makes `.zed` an intermediate symlink directory.
async fn canonicalize_with_ancestors(path: &Path, fs: &dyn Fs) -> Option<PathBuf> {
    let mut current: Option<&Path> = Some(path);
    let mut suffix_components = Vec::new();
    loop {
        match current {
            Some(ancestor) => match fs.canonicalize(ancestor).await {
                Ok(canonical) => {
                    let mut result = canonical;
                    for component in suffix_components.into_iter().rev() {
                        result.push(component);
                    }
                    return Some(result);
                }
                Err(_) => {
                    if let Some(file_name) = ancestor.file_name() {
                        suffix_components.push(file_name.to_os_string());
                    }
                    current = ancestor.parent();
                }
            },
            None => return None,
        }
    }
}

/// Returns the canonicalized global agent skills directory
/// (`~/.agents/skills`).
///
/// Recomputed on every call rather than cached: the underlying
/// `canonicalize_with_ancestors` is a few `stat` syscalls (which the OS
/// page cache already handles), and a process-wide cache would either go
/// stale if the user moved `~/.agents/skills`, or pollute across tests
/// using different `FakeFs` instances.
async fn canonical_global_skills_dir(fs: &dyn Fs) -> Option<PathBuf> {
    canonicalize_with_ancestors(&agent_skills::global_skills_dir(), fs).await
}

fn is_within_any_worktree(canonical_path: &Path, canonical_worktree_roots: &[PathBuf]) -> bool {
    canonical_worktree_roots
        .iter()
        .any(|root| canonical_path.starts_with(root))
}

/// If `path` names `~/.agents/skills` or one of its descendants, return the
/// canonicalized absolute path. Returns `None` for any path that resolves
/// outside the global skills tree, for relative paths that don't start with
/// `~`, or if the skills directory itself can't be canonicalized (fail closed
/// — better to refuse access than to compare against a non-canonical path).
///
/// This is the gate that lets `read_file` / `list_directory` reach into the
/// global skills directory — which lives outside any worktree — without
/// also opening up arbitrary external paths.
pub async fn resolve_global_skill_path(path: &Path, fs: &dyn Fs) -> Option<PathBuf> {
    let normalized_path = resolve_lexical_global_skill_path(path)?;

    // Canonicalize both sides so symlinks can't sneak the path out of the
    // skills tree (and so different but equivalent path representations
    // match). The lexical check above intentionally runs first, so a
    // symlinked `~/.agents/skills` root can't broaden the allowlist to every
    // path under the symlink target. A linked immediate skill directory is
    // allowed separately, but only for paths that stay under that skill target.
    let canonical_path = fs.canonicalize(&normalized_path).await.ok()?;
    let canonical_skills_dir = canonical_global_skills_dir(fs).await?;

    if canonical_path.starts_with(&canonical_skills_dir)
        || is_in_linked_global_skill_dir(
            &normalized_path,
            &canonical_path,
            &canonical_skills_dir,
            fs,
        )
        .await
    {
        Some(canonical_path)
    } else {
        None
    }
}

async fn is_in_linked_global_skill_dir(
    path: &Path,
    canonical_path: &Path,
    canonical_skills_dir: &Path,
    fs: &dyn Fs,
) -> bool {
    let skills_dir = normalize_path(&agent_skills::global_skills_dir());
    let Ok(relative_path) = path.strip_prefix(&skills_dir) else {
        return false;
    };
    let Some(Component::Normal(skill_dir_name)) = relative_path.components().next() else {
        return false;
    };

    let skill_dir = skills_dir.join(skill_dir_name);
    let Ok(canonical_skill_dir) = fs.canonicalize(&skill_dir).await else {
        return false;
    };

    !canonical_skill_dir.starts_with(canonical_skills_dir)
        && canonical_path.starts_with(&canonical_skill_dir)
        && fs
            .is_file(&skill_dir.join(agent_skills::SKILL_FILE_NAME))
            .await
}

pub(crate) fn expand_home_prefix(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }

    let mut components = path.components();
    let first_component = components.next()?;
    if !matches!(first_component, Component::Normal(component) if component == "~") {
        return None;
    }

    let mut expanded = paths::home_dir().clone();
    for component in components {
        match component {
            Component::Normal(component) => expanded.push(component),
            Component::CurDir => {}
            Component::ParentDir => expanded.push(".."),
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(expanded)
}

fn expand_and_normalize_absolute_path(path: &Path) -> Option<PathBuf> {
    let expanded_path = expand_home_prefix(path)?;
    let normalized_path = normalize_path(&expanded_path);
    normalized_path.is_absolute().then_some(normalized_path)
}

fn resolve_lexical_global_skill_path(path: &Path) -> Option<PathBuf> {
    let normalized_path = expand_and_normalize_absolute_path(path)?;
    let normalized_skills_dir = normalize_path(&agent_skills::global_skills_dir());

    normalized_path
        .starts_with(&normalized_skills_dir)
        .then_some(normalized_path)
}

/// If `path` names `~/.agents/skills` or one of its descendants, return a
/// canonical absolute path for it. Unlike [`resolve_global_skill_path`], the
/// target path may or may not exist on disk yet — the caller decides whether
/// to read, write, or create it. Returns `None` for any other path, including
/// siblings of the global skills tree or paths that would escape it with `..`
/// or symlinks.
pub async fn resolve_creatable_global_skill_path(path: &Path, fs: &dyn Fs) -> Option<PathBuf> {
    let normalized_path = resolve_lexical_global_skill_path(path)?;
    let canonical_path = canonicalize_with_ancestors(&normalized_path, fs).await?;
    let canonical_skills_dir = canonical_global_skills_dir(fs).await?;

    if canonical_path.starts_with(&canonical_skills_dir) {
        Some(canonical_path)
    } else {
        None
    }
}

fn is_strict_descendant(path: &Path, ancestor: &Path) -> bool {
    path != ancestor && path.starts_with(ancestor)
}

/// Returns whether `path` resolves to the global agent skills directory itself.
///
/// This is used by destructive tools to reject operations targeting the root
/// `~/.agents/skills` directory while still allowing operations on individual
/// skills or resources beneath it.
pub async fn resolves_to_global_skills_dir(path: &Path, fs: &dyn Fs) -> bool {
    let Some(normalized_path) = resolve_lexical_global_skill_path(path) else {
        return false;
    };
    let Some(canonical_path) = canonicalize_with_ancestors(&normalized_path, fs).await else {
        return false;
    };
    let Some(canonical_skills_dir) = canonical_global_skills_dir(fs).await else {
        return false;
    };

    canonical_path == canonical_skills_dir
}

/// Filters a previously-resolved global skills path so that callers which
/// must never act on `~/.agents/skills` itself (move, delete) only see paths
/// that point strictly below the skills root.
async fn restrict_to_skill_descendant(
    canonical_path: Option<PathBuf>,
    fs: &dyn Fs,
) -> Option<PathBuf> {
    let canonical_path = canonical_path?;
    let canonical_skills_dir = canonical_global_skills_dir(fs).await?;
    is_strict_descendant(&canonical_path, &canonical_skills_dir).then_some(canonical_path)
}

/// Like [`resolve_global_skill_path`], but only succeeds for paths strictly
/// below `~/.agents/skills`, not the skills directory itself.
pub async fn resolve_global_skill_descendant_path(path: &Path, fs: &dyn Fs) -> Option<PathBuf> {
    restrict_to_skill_descendant(resolve_global_skill_path(path, fs).await, fs).await
}

/// Like [`resolve_creatable_global_skill_path`], but only succeeds for paths
/// strictly below `~/.agents/skills`, not the skills directory itself.
pub async fn resolve_creatable_global_skill_descendant_path(
    path: &Path,
    fs: &dyn Fs,
) -> Option<PathBuf> {
    restrict_to_skill_descendant(resolve_creatable_global_skill_path(path, fs).await, fs).await
}

/// Returns the kind of sensitive settings or agent skills location this path targets, if any:
/// either inside a `.zed/` local-settings directory, inside `.agents/skills/`, or inside
/// the global config dir.
///
/// `canonical_worktree_roots` should be the result of
/// [`canonicalize_worktree_roots`]; it's used to re-check the local
/// `.zed/` and `.agents/skills/` protections against the canonical form
/// of `path`, which catches two classes of bypass that the raw-component
/// scan misses:
///
///   1. `..` traversal, e.g. `.agents/foo/../skills/SKILL.md`. The raw
///      components are `[.agents, foo, .., skills, SKILL.md]`, so the
///      consecutive-pair match in [`is_agents_skills_path`] fails.
///   2. Intra-project symlinks, e.g. a symlink `safe -> .zed` followed
///      by `safe/settings.json`. `resolve_project_path` correctly classes
///      this as *not* a symlink escape (it stays inside the project), so
///      the raw-path check is our only line of defense and it doesn't see
///      `.zed` either.
///
/// After canonicalizing we strip the matching worktree root before
/// re-scanning components, so that a worktree literally rooted at a path
/// like `~/projects/.zed/foo` doesn't classify every file inside it as
/// `.zed/` local-settings — only files that have `.zed` (or
/// `.agents/skills`) inside the worktree are flagged.
pub async fn sensitive_settings_kind(
    path: &Path,
    canonical_worktree_roots: &[PathBuf],
    fs: &dyn Fs,
) -> Option<SensitiveSettingsKind> {
    let local_settings_folder = paths::local_settings_folder_name();

    // Fast path: scan the raw path components before any I/O. Covers the
    // common case where the agent passes a path that literally contains
    // `.zed/` or `.agents/skills/`.
    if path.components().any(|component| {
        component_matches_ignore_ascii_case(component.as_os_str(), local_settings_folder)
    }) {
        return Some(SensitiveSettingsKind::Local);
    }

    if is_agents_skills_path(path) {
        return Some(SensitiveSettingsKind::AgentSkills);
    }

    let may_be_specific_kind = path.components().any(|component| match component {
        Component::Normal(name) => {
            let s = name.to_string_lossy();
            component_matches_ignore_ascii_case(component.as_os_str(), local_settings_folder)
                || s.eq_ignore_ascii_case(".agents")
        }
        _ => false,
    });

    if !may_be_specific_kind {
        if !path.is_absolute() && is_dot_path(path) {
            return Some(SensitiveSettingsKind::Hidden);
        } else if path.is_absolute() {
            for root in canonical_worktree_roots {
                if let Ok(relative) = path.strip_prefix(root) {
                    if is_dot_path(relative) {
                        return Some(SensitiveSettingsKind::Hidden);
                    }
                }
            }
        }
    }

    let mut canonical_paths = Vec::new();
    if let Some(canonical_path) = canonicalize_with_ancestors(path, fs).await {
        canonical_paths.push(canonical_path);
    } else if path.is_relative() {
        for root in canonical_worktree_roots {
            if let Some(root_name) = root.file_name() {
                if let Ok(suffix) = path.strip_prefix(root_name) {
                    if let Some(canonical) =
                        canonicalize_with_ancestors(&root.join(suffix), fs).await
                    {
                        canonical_paths.push(canonical);
                    }
                }
            }
            if let Some(canonical) = canonicalize_with_ancestors(&root.join(path), fs).await {
                canonical_paths.push(canonical);
            }
        }
    }

    for canonical_path in canonical_paths {
        // Re-check the local protections against the canonical path,
        // restricted to within the project's worktrees, to catch `..`
        // and intra-project-symlink bypasses (see doc comment above).
        for root in canonical_worktree_roots {
            let Ok(relative) = canonical_path.strip_prefix(root) else {
                continue;
            };

            if relative.components().any(|component| {
                component_matches_ignore_ascii_case(component.as_os_str(), local_settings_folder)
            }) {
                return Some(SensitiveSettingsKind::Local);
            }
            if is_agents_skills_path(relative) {
                return Some(SensitiveSettingsKind::AgentSkills);
            }
            if is_dot_path(relative) {
                return Some(SensitiveSettingsKind::Hidden);
            }

            // The canonical path can only live inside one worktree, so
            // stop after the first match.
            break;
        }

        if let Some(canonical_skills_dir) = canonical_global_skills_dir(fs).await {
            if canonical_path.starts_with(&canonical_skills_dir) {
                return Some(SensitiveSettingsKind::AgentSkills);
            }
        }

        if let Some(canonical_config_dir) =
            canonicalize_with_ancestors(paths::config_dir(), fs).await
        {
            if canonical_path.starts_with(&canonical_config_dir) {
                return Some(SensitiveSettingsKind::Global);
            }
        }
    }

    None
}

/// Resolves a path within the project, checking for symlink escapes.
///
/// This is the primary entry point for agent tools that need to resolve a
/// user-provided path string into a validated `ProjectPath`. It combines
/// path lookup (`find_project_path`) with symlink safety verification.
///
/// `canonical_worktree_roots` should be obtained from
/// [`canonicalize_worktree_roots`] before calling this function so that no
/// blocking I/O is needed here.
///
/// # Returns
///
/// - `Ok(ResolvedProjectPath::Safe(project_path))` — the path resolves to a
///   location within the project boundaries.
/// - `Ok(ResolvedProjectPath::SymlinkEscape { .. })` — the path resolves
///   through a symlink to a location outside the project. Agent tools should
///   prompt the user before proceeding.
/// - `Err(..)` — the path could not be found in the project or could not be
///   verified. The error message is suitable for returning to the model.
pub fn resolve_project_path(
    project: &Project,
    path: impl AsRef<Path>,
    canonical_worktree_roots: &[PathBuf],
    cx: &App,
) -> Result<ResolvedProjectPath> {
    let path = path.as_ref();
    let has_parent_component = path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        || path
            .to_str()
            .is_some_and(|path| path.split(['/', '\\']).any(|component| component == ".."));

    if !path.is_absolute() && has_parent_component {
        if util::paths::normalize_lexically(path).is_err() {
            bail!("Path {} is not in the project", path.display());
        }
        let escapes_worktree_root = project.visible_worktrees(cx).any(|worktree| {
            let worktree = worktree.read(cx);
            path.strip_prefix(worktree.root_name().as_std_path())
                .is_ok_and(|after_root| util::paths::normalize_lexically(after_root).is_err())
        });
        if escapes_worktree_root {
            bail!("Path {} is not in the project", path.display());
        }
    }

    let project_path = project
        .find_project_path(path, cx)
        .or_else(|| {
            if has_parent_component {
                return None;
            }
            let parent_path = path.parent()?;
            let parent_project_path = project.find_project_path(parent_path, cx)?;
            let file_name = path.file_name()?.to_str()?;
            let file_rel = RelPath::from_unix_str(file_name).ok()?;
            Some(ProjectPath {
                worktree_id: parent_project_path.worktree_id,
                path: parent_project_path.path.join(file_rel).into(),
            })
        })
        .or_else(|| {
            if path.is_absolute() {
                project.project_path_for_absolute_path(path, cx)
            } else {
                None
            }
        })
        .ok_or_else(|| anyhow!("Path {} is not in the project", path.display()))?;

    let worktree = project
        .worktree_for_id(project_path.worktree_id, cx)
        .ok_or_else(|| anyhow!("Could not resolve path {}", path.display()))?;
    let snapshot = worktree.read(cx);

    // Fast path: if the entry exists in the snapshot and is not marked
    // external, we know it's safe (the background scanner already verified).
    if let Some(entry) = snapshot.entry_for_path(&project_path.path) {
        if !entry.is_external {
            return Ok(ResolvedProjectPath::Safe(project_path));
        }

        // Entry is external (set by the worktree scanner when a symlink's
        // canonical target is outside the worktree root). Return the
        // canonical path if the entry has one, otherwise fall through to
        // filesystem-level canonicalization.
        if let Some(canonical) = &entry.canonical_path {
            if is_within_any_worktree(canonical.as_ref(), canonical_worktree_roots) {
                return Ok(ResolvedProjectPath::Safe(project_path));
            }

            return Ok(ResolvedProjectPath::SymlinkEscape {
                project_path,
                canonical_target: canonical.to_path_buf(),
            });
        }
    }

    // For missing/create-mode paths (or external descendants without their own
    // canonical_path), resolve symlink safety through snapshot metadata rather
    // than std::fs canonicalization. This keeps behavior correct for non-local
    // worktrees and in-memory fs backends.
    for ancestor in project_path.path.ancestors() {
        let Some(ancestor_entry) = snapshot.entry_for_path(ancestor) else {
            continue;
        };

        if !ancestor_entry.is_external {
            return Ok(ResolvedProjectPath::Safe(project_path));
        }

        let Some(canonical_ancestor) = ancestor_entry.canonical_path.as_ref() else {
            continue;
        };

        let suffix = project_path.path.strip_prefix(ancestor).map_err(|_| {
            anyhow!(
                "Path {} could not be resolved in the project",
                path.display()
            )
        })?;

        let canonical_target = if suffix.is_empty() {
            canonical_ancestor.to_path_buf()
        } else {
            canonical_ancestor.join(suffix.as_std_path())
        };

        if is_within_any_worktree(&canonical_target, canonical_worktree_roots) {
            return Ok(ResolvedProjectPath::Safe(project_path));
        }

        return Ok(ResolvedProjectPath::SymlinkEscape {
            project_path,
            canonical_target,
        });
    }

    Ok(ResolvedProjectPath::Safe(project_path))
}

/// Returns true if `path` is inside `task_worktree` (or equal to it).
pub fn is_inside_task_worktree(path: &Path, task_worktree: &Path) -> bool {
    let norm_path = util::paths::normalize_lexically(path).unwrap_or_else(|_| normalize_path(path));
    let norm_task = util::paths::normalize_lexically(task_worktree)
        .unwrap_or_else(|_| normalize_path(task_worktree));

    #[cfg(windows)]
    {
        if norm_path.starts_with(&norm_task) {
            return true;
        }
        let path_str = norm_path.to_string_lossy();
        let task_str = norm_task.to_string_lossy();
        if path_str.eq_ignore_ascii_case(&task_str) {
            return true;
        }
        let task_has_trailing_sep = task_str.ends_with('\\') || task_str.ends_with('/');
        if path_str.len() > task_str.len()
            && path_str[..task_str.len()].eq_ignore_ascii_case(&task_str)
        {
            if task_has_trailing_sep {
                return true;
            }
            let next_byte = path_str.as_bytes()[task_str.len()];
            if next_byte == b'\\' || next_byte == b'/' {
                return true;
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        norm_path.starts_with(&norm_task)
    }
}

/// Rebases a path onto the task worktree when running in an isolated subagent thread.
/// Bare relative paths or paths prefixed with the task worktree directory name are rebased
/// onto the task worktree absolute path.
pub fn rebase_task_worktree_path(task_worktree: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }

    let worktree_name = task_worktree
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    if !worktree_name.is_empty() {
        if let Ok(stripped) = path.strip_prefix(worktree_name) {
            return task_worktree.join(stripped);
        }
        #[cfg(windows)]
        {
            let mut components = path.components();
            if let Some(Component::Normal(first)) = components.next() {
                if first.to_string_lossy().eq_ignore_ascii_case(worktree_name) {
                    return task_worktree.join(components.as_path());
                }
            }
        }
    }

    task_worktree.join(path)
}

/// Resolves a user-provided path for a mutating tool, returning the
/// [`ProjectPath`] and the effective (rebased) path it resolved to.
///
/// Mirrors the resolution used by `EditSession::new`: when the session runs in
/// an isolated task worktree, relative and worktree-prefixed paths are rebased
/// onto it first. The path is then resolved via `Project::find_project_path`
/// and, for absolute paths, via `Project::project_path_for_absolute_path`,
/// which also finds invisible worktrees (such as task worktrees).
///
/// The returned `PathBuf` is the effective (rebased) path, useful for
/// subsequent checks that expect an absolute path.
pub fn resolve_tool_project_path(
    project: &Project,
    task_worktree: Option<&Path>,
    raw_path: &str,
    cx: &App,
) -> Result<(ProjectPath, PathBuf)> {
    let effective_path = match task_worktree {
        Some(task_worktree) => rebase_task_worktree_path(task_worktree, Path::new(raw_path)),
        None => PathBuf::from(raw_path),
    };

    let project_path = project
        .find_project_path(&effective_path, cx)
        .or_else(|| {
            if effective_path.is_absolute() {
                project.project_path_for_absolute_path(&effective_path, cx)
            } else {
                None
            }
        })
        .ok_or_else(|| {
            anyhow!(
                "Path '{}' is not in this project or any of its worktrees",
                raw_path
            )
        })?;

    Ok((project_path, effective_path))
}

/// Resolves a path for an agent tool, applying strict read confinement when `task_worktree` is `Some`.
///
/// Semantics when `task_worktree` is `Some`:
/// - Bare relative path, or path prefixed with the worktree dir name -> rebase onto task worktree abs path
/// - Absolute path inside the task worktree -> allowed as-is
/// - Anything resolving OUTSIDE the task worktree -> hard deny naming the allowed root
///
/// Non-isolated threads (`task_worktree` is `None`): behavior byte-identical to `resolve_project_path`.
pub fn resolve_tool_path(
    project: &Project,
    task_worktree: Option<&Path>,
    path: impl AsRef<Path>,
    canonical_worktree_roots: &[PathBuf],
    cx: &App,
) -> Result<ResolvedProjectPath> {
    let path = path.as_ref();
    let Some(task_worktree) = task_worktree else {
        return resolve_project_path(project, path, canonical_worktree_roots, cx);
    };

    let effective_path = rebase_task_worktree_path(task_worktree, path);
    if !is_inside_task_worktree(&effective_path, task_worktree) {
        bail!(
            "Path '{}' is outside the isolated task worktree '{}'",
            path.display(),
            task_worktree.display()
        );
    }

    let resolved = resolve_project_path(project, &effective_path, canonical_worktree_roots, cx)?;
    match &resolved {
        ResolvedProjectPath::Safe(project_path) => {
            let worktree = project
                .worktree_for_id(project_path.worktree_id, cx)
                .ok_or_else(|| anyhow!("Could not resolve path {}", path.display()))?;
            let worktree_abs = worktree.read(cx).abs_path();
            if !is_inside_task_worktree(worktree_abs.as_ref(), task_worktree) {
                bail!(
                    "Path '{}' is outside the isolated task worktree '{}'",
                    path.display(),
                    task_worktree.display()
                );
            }

            let snapshot = worktree.read(cx);
            if let Some(entry) = snapshot.entry_for_path(&project_path.path) {
                if let Some(canonical) = &entry.canonical_path {
                    if !is_inside_task_worktree(canonical.as_ref(), task_worktree) {
                        bail!(
                            "Path '{}' is outside the isolated task worktree '{}'",
                            path.display(),
                            task_worktree.display()
                        );
                    }
                }
            }

            for ancestor in project_path.path.ancestors() {
                let Some(ancestor_entry) = snapshot.entry_for_path(ancestor) else {
                    continue;
                };
                let Some(canonical_ancestor) = ancestor_entry.canonical_path.as_ref() else {
                    continue;
                };
                let suffix = project_path
                    .path
                    .strip_prefix(ancestor)
                    .unwrap_or(RelPath::empty());
                let target = if suffix.is_empty() {
                    canonical_ancestor.to_path_buf()
                } else {
                    canonical_ancestor.join(suffix.as_std_path())
                };
                if !is_inside_task_worktree(&target, task_worktree) {
                    bail!(
                        "Path '{}' is outside the isolated task worktree '{}'",
                        path.display(),
                        task_worktree.display()
                    );
                }
            }

            Ok(resolved)
        }
        ResolvedProjectPath::SymlinkEscape {
            canonical_target, ..
        } => {
            if !is_inside_task_worktree(canonical_target, task_worktree) {
                bail!(
                    "Path '{}' is outside the isolated task worktree '{}'",
                    path.display(),
                    task_worktree.display()
                );
            }
            Ok(resolved)
        }
    }
}

/// Prompts the user for permission when a path resolves through a symlink to a
/// location outside the project. This check is an additional gate after
/// settings-based deny decisions: even if a tool is configured as "always allow,"
/// a symlink escape still requires explicit user approval.
pub fn authorize_symlink_access(
    tool_name: &str,
    display_path: &str,
    canonical_target: &Path,
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<()>> {
    let title = format!(
        "`{}` points outside the project (symlink to `{}`)",
        display_path,
        canonical_target.display(),
    );

    let context = ToolPermissionContext::symlink_target(
        tool_name,
        vec![canonical_target.display().to_string()],
    );

    event_stream.authorize_always_prompt(title, context, cx)
}

pub fn authorize_with_sensitive_settings(
    kind: Option<SensitiveSettingsKind>,
    context: ToolPermissionContext,
    title: &str,
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<()>> {
    match kind {
        Some(SensitiveSettingsKind::Local) => {
            event_stream.authorize_always_prompt(format!("{title} (local settings)"), context, cx)
        }
        Some(SensitiveSettingsKind::Global) => {
            event_stream.authorize_always_prompt(format!("{title} (settings)"), context, cx)
        }
        Some(SensitiveSettingsKind::AgentSkills) => event_stream.authorize_always_prompt(
            format!("{title} (agent skills)"),
            context.for_agent_skills(),
            cx,
        ),
        Some(SensitiveSettingsKind::Hidden) => event_stream.authorize_always_prompt(
            format!("{title} (hidden / configuration file)"),
            context,
            cx,
        ),
        None => event_stream.authorize(title, context, cx),
    }
}

/// Creates a single authorization prompt for multiple symlink escapes.
/// Each escape is a `(display_path, canonical_target)` pair.
///
/// Accepts `&[(&str, PathBuf)]` to match the natural return type of
/// [`detect_symlink_escape`], avoiding intermediate owned-to-borrowed
/// conversions at call sites.
pub fn authorize_symlink_escapes(
    tool_name: &str,
    escapes: &[(&str, PathBuf)],
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<()>> {
    debug_assert!(!escapes.is_empty());

    if escapes.len() == 1 {
        return authorize_symlink_access(tool_name, escapes[0].0, &escapes[0].1, event_stream, cx);
    }

    let targets = escapes
        .iter()
        .map(|(path, target)| format!("`{}` → `{}`", path, target.display()))
        .collect::<Vec<_>>()
        .join(" and ");
    let title = format!("{} (symlinks outside project)", targets);

    let context = ToolPermissionContext::symlink_target(
        tool_name,
        escapes
            .iter()
            .map(|(_, target)| target.display().to_string())
            .collect(),
    );

    event_stream.authorize_always_prompt(title, context, cx)
}

/// Checks whether a path escapes the project via symlink, without creating
/// an authorization task. Useful for pre-filtering paths before settings checks.
pub fn path_has_symlink_escape(
    project: &Project,
    path: impl AsRef<Path>,
    canonical_worktree_roots: &[PathBuf],
    cx: &App,
) -> bool {
    matches!(
        resolve_project_path(project, path, canonical_worktree_roots, cx),
        Ok(ResolvedProjectPath::SymlinkEscape { .. })
    )
}

/// Collects symlink escape info for a path without creating an authorization task.
/// Returns `Some((display_path, canonical_target))` if the path escapes via symlink.
pub fn detect_symlink_escape<'a>(
    project: &Project,
    display_path: &'a str,
    canonical_worktree_roots: &[PathBuf],
    cx: &App,
) -> Option<(&'a str, PathBuf)> {
    match resolve_project_path(project, display_path, canonical_worktree_roots, cx).ok()? {
        ResolvedProjectPath::Safe(_) => None,
        ResolvedProjectPath::SymlinkEscape {
            canonical_target, ..
        } => Some((display_path, canonical_target)),
    }
}

/// Collects symlink escape info for two paths (source and destination) and
/// returns any escapes found. This deduplicates the common pattern used by
/// tools that operate on two paths (copy, move).
///
/// Returns a `Vec` of `(display_path, canonical_target)` pairs for paths
/// that escape the project via symlink. The returned vec borrows the display
/// paths from the input strings.
pub fn collect_symlink_escapes<'a>(
    project: &Project,
    source_path: &'a str,
    destination_path: &'a str,
    canonical_worktree_roots: &[PathBuf],
    cx: &App,
) -> Vec<(&'a str, PathBuf)> {
    let mut escapes = Vec::new();
    if let Some(escape) = detect_symlink_escape(project, source_path, canonical_worktree_roots, cx)
    {
        escapes.push(escape);
    }
    if let Some(escape) =
        detect_symlink_escape(project, destination_path, canonical_worktree_roots, cx)
    {
        escapes.push(escape);
    }
    escapes
}

pub fn is_path_in_profile_write_scope(
    tool_name: &str,
    path: &Path,
    project: &Entity<Project>,
    canonical_worktree_roots: &[PathBuf],
    profile: Option<&AgentProfileSettings>,
    cx: &App,
) -> bool {
    let Some(profile) = profile else {
        return false;
    };
    let Some(tool_permissions) = &profile.tool_permissions else {
        return false;
    };
    let Some(tool_rules) = tool_permissions.tools.get(tool_name) else {
        return false;
    };
    let Some(write_scopes) = &tool_rules.write_scopes else {
        return false;
    };

    let Ok(ResolvedProjectPath::Safe(project_path)) =
        resolve_project_path(project.read(cx), path, canonical_worktree_roots, cx)
    else {
        return false;
    };

    let worktree = project
        .read(cx)
        .worktree_for_id(project_path.worktree_id, cx);
    let matched_with_root = worktree
        .as_ref()
        .map(|w| {
            let root_name = w.read(cx).root_name();
            let combined = root_name.join(&project_path.path);
            write_scopes.is_match(&combined)
        })
        .unwrap_or(false);

    write_scopes.is_match(&project_path.path) || matched_with_root
}

/// Validates that `path` is permitted by the profile's `write_scopes` filesystem policy.
pub fn check_profile_write_scope(
    tool_name: &str,
    path: &Path,
    project: &Entity<Project>,
    canonical_worktree_roots: &[PathBuf],
    profile: Option<&AgentProfileSettings>,
    task_worktree: Option<&Path>,
    cx: &App,
) -> Result<()> {
    if let Some(task_worktree) = task_worktree {
        let project_ref = project.read(cx);
        let resolved = resolve_project_path(project_ref, path, canonical_worktree_roots, cx);
        let in_task_worktree = match resolved {
            Ok(ResolvedProjectPath::Safe(project_path)) => project_ref
                .worktree_for_id(project_path.worktree_id, cx)
                .map(|w| is_inside_task_worktree(w.read(cx).abs_path().as_ref(), task_worktree))
                .unwrap_or(false),
            Ok(ResolvedProjectPath::SymlinkEscape { .. }) => false,
            Err(_) => is_inside_task_worktree(path, task_worktree),
        };

        if !in_task_worktree {
            bail!(
                "PolicyDenied: Cannot {} '{}': path is outside isolated task worktree '{}'",
                tool_name,
                path.display(),
                task_worktree.display()
            );
        }
    }

    let Some(profile) = profile else {
        return Ok(());
    };
    if profile.effective_permission_mode() == AgentPermissionMode::Unrestricted {
        return Ok(());
    }
    let Some(tool_permissions) = &profile.tool_permissions else {
        return Ok(());
    };
    let Some(tool_rules) = tool_permissions.tools.get(tool_name) else {
        return Ok(());
    };
    let Some(write_scopes) = &tool_rules.write_scopes else {
        return Ok(());
    };

    let resolved = resolve_project_path(project.read(cx), path, canonical_worktree_roots, cx);
    let project_path = match resolved {
        Ok(ResolvedProjectPath::Safe(p)) => p,
        Ok(ResolvedProjectPath::SymlinkEscape {
            canonical_target, ..
        }) => {
            bail!(
                "PolicyDenied: Cannot {} '{}': path escapes project boundaries via symlink to '{}' (disallowed for profile '{}')",
                tool_name,
                path.display(),
                canonical_target.display(),
                profile.name
            );
        }
        Err(_) => {
            bail!(
                "PolicyDenied: Cannot {} '{}': path is outside project worktrees (disallowed for profile '{}')",
                tool_name,
                path.display(),
                profile.name
            );
        }
    };

    let worktree = project
        .read(cx)
        .worktree_for_id(project_path.worktree_id, cx);
    let matched_with_root = worktree
        .as_ref()
        .map(|w| {
            let root_name = w.read(cx).root_name();
            let combined = root_name.join(&project_path.path);
            write_scopes.is_match(&combined)
        })
        .unwrap_or(false);

    if write_scopes.is_match(&project_path.path) || matched_with_root {
        Ok(())
    } else {
        let scopes: Vec<&str> = write_scopes.scopes.iter().map(|s| s.as_ref()).collect();
        bail!(
            "PolicyDenied: '{}' outside write_scopes {:?} for profile '{}'",
            path.display(),
            scopes,
            profile.name
        );
    }
}

/// Checks authorization for file edits, handling symlink escapes and
/// sensitive settings paths.
///
/// # Authorization precedence
///
/// When a symlink escape is detected, the symlink authorization prompt
/// *replaces* (rather than supplements) the normal tool-permission prompt.
/// This is intentional: the symlink prompt already requires explicit user
/// approval and displays the canonical target, which provides strictly more
/// security-relevant information than the generic tool confirmation. Requiring
/// two sequential prompts for the same operation would degrade UX without
/// meaningfully improving security, since the user must already approve the
/// more specific symlink-escape prompt.
pub fn authorize_file_edit(
    tool_name: &str,
    path: &Path,
    thread: &WeakEntity<Thread>,
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<()>> {
    authorize_file_edit_with_resolved(tool_name, path, None, thread, event_stream, cx)
}

pub fn authorize_file_edit_with_resolved(
    tool_name: &str,
    path: &Path,
    resolved_path: Option<&Path>,
    thread: &WeakEntity<Thread>,
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<()>> {
    let path_str = path.to_string_lossy();

    let settings = agent_settings::AgentSettings::get_global(cx);
    let profile = event_stream.profile_settings(cx);
    let decision =
        decide_permission_for_path_with_profile(tool_name, &path_str, settings, profile.as_ref());

    if let ToolPermissionDecision::Deny(reason) = decision {
        return Task::ready(Err(anyhow!("{}", reason)));
    }

    let path_owned = path.to_path_buf();
    let check_path_owned = resolved_path
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| path.to_path_buf());
    let title = format!("Edit {}", util::markdown::MarkdownInlineCode(&path_str));
    let tool_name = tool_name.to_string();
    let thread = thread.clone();
    let event_stream = event_stream.clone();

    // The raw-path sensitivity checks are synchronous (pure path inspection).
    // We still have to spawn anyway to resolve symlink escapes against the
    // worktree, but we can short-circuit straight to the appropriate
    // SensitiveSettingsKind on these fast paths and skip the async
    // `sensitive_settings_kind` canonicalization step below.
    let local_settings_folder = paths::local_settings_folder_name();
    let is_local_settings = path.components().any(|component| {
        component_matches_ignore_ascii_case(component.as_os_str(), local_settings_folder)
    }) || check_path_owned.components().any(|component| {
        component_matches_ignore_ascii_case(component.as_os_str(), local_settings_folder)
    });
    let is_agents_skills = is_agents_skills_path(path) || is_agents_skills_path(&check_path_owned);

    cx.spawn(async move |cx| {
        // Resolve the path and check for symlink escapes.
        let (project_entity, fs) = thread.read_with(cx, |thread, cx| {
            let project = thread.project().clone();
            let fs = project.read(cx).fs().clone();
            (project, fs)
        })?;

        let canonical_roots = canonicalize_worktree_roots(&project_entity, &fs, cx).await;

        let profile = cx.update(|cx| event_stream.profile_settings(cx));
        let mode = profile
            .as_ref()
            .map_or(AgentPermissionMode::Interactive, |p| {
                p.effective_permission_mode()
            });

        let task_worktree = cx.update(|cx| event_stream.task_worktree(cx));
        cx.update(|cx| {
            check_profile_write_scope(
                &tool_name,
                &check_path_owned,
                &project_entity,
                &canonical_roots,
                profile.as_ref(),
                task_worktree.as_deref(),
                cx,
            )
        })?;

        if mode == AgentPermissionMode::Unrestricted && task_worktree.is_none() {
            return Ok(());
        }

        let resolved = project_entity.read_with(cx, |project, cx| {
            resolve_project_path(project, &check_path_owned, &canonical_roots, cx)
        });

        if let Ok(ResolvedProjectPath::SymlinkEscape {
            canonical_target, ..
        }) = &resolved
        {
            if mode == AgentPermissionMode::Autonomous {
                bail!(
                    "PolicyDenied: Path '{}' escapes project boundaries via symlink to '{}' (disallowed for autonomous profile '{}')",
                    path_owned.display(),
                    canonical_target.display(),
                    profile.as_ref().map_or("unknown", |p| &p.name)
                );
            }

            let authorize = cx.update(|cx| {
                authorize_symlink_access(
                    &tool_name,
                    &path_owned.to_string_lossy(),
                    canonical_target,
                    &event_stream,
                    cx,
                )
            });
            return authorize.await;
        }

        // Create-mode paths may not resolve yet, so also inspect the parent path
        // for symlink escapes before applying settings-based allow decisions.
        if resolved.is_err() {
            if let Some(parent_path) = check_path_owned.parent() {
                let parent_resolved = project_entity.read_with(cx, |project, cx| {
                    resolve_project_path(project, parent_path, &canonical_roots, cx)
                });

                if let Ok(ResolvedProjectPath::SymlinkEscape {
                    canonical_target, ..
                }) = &parent_resolved
                {
                    if mode == AgentPermissionMode::Autonomous {
                        bail!(
                            "PolicyDenied: Path '{}' escapes project boundaries via symlink to '{}' (disallowed for autonomous profile '{}')",
                            path_owned.display(),
                            canonical_target.display(),
                            profile.as_ref().map_or("unknown", |p| &p.name)
                        );
                    }

                    let authorize = cx.update(|cx| {
                        authorize_symlink_access(
                            &tool_name,
                            &path_owned.to_string_lossy(),
                            canonical_target,
                            &event_stream,
                            cx,
                        )
                    });
                    return authorize.await;
                }
            }
        }

        // Check sensitive settings asynchronously. Short-circuit on the
        // raw-path fast paths to skip the canonicalization in
        // `sensitive_settings_kind`; the slow path still runs for paths
        // that don't trivially look sensitive, so `..` traversal and
        // intra-project-symlink bypasses are still caught there.
        let settings_kind = if is_local_settings {
            Some(SensitiveSettingsKind::Local)
        } else if is_agents_skills {
            Some(SensitiveSettingsKind::AgentSkills)
        } else {
            sensitive_settings_kind(&check_path_owned, &canonical_roots, fs.as_ref()).await
        };

        let is_sensitive = settings_kind.is_some();
        if is_sensitive {
            let in_write_scope = cx.update(|cx| {
                is_path_in_profile_write_scope(
                    &tool_name,
                    &check_path_owned,
                    &project_entity,
                    &canonical_roots,
                    profile.as_ref(),
                    cx,
                )
            });
            if in_write_scope {
                return Ok(());
            }
            if mode == AgentPermissionMode::Autonomous {
                if settings_kind == Some(SensitiveSettingsKind::Hidden) {
                    bail!(
                        "PolicyDenied: Editing hidden path '{}' is disallowed for autonomous profile '{}' without explicit write_scope",
                        path_owned.display(),
                        profile.as_ref().map_or("unknown", |p| &p.name)
                    );
                }
                bail!(
                    "PolicyDenied: Editing sensitive settings at '{}' is disallowed for autonomous profile '{}' without explicit write_scope",
                    path_owned.display(),
                    profile.as_ref().map_or("unknown", |p| &p.name)
                );
            }
        }

        if mode == AgentPermissionMode::Autonomous {
            return Ok(());
        }

        let explicitly_allowed = matches!(decision, ToolPermissionDecision::Allow);
        if explicitly_allowed && !is_sensitive {
            return Ok(());
        }

        match settings_kind {
            Some(SensitiveSettingsKind::Local) => {
                let authorize = cx.update(|cx| {
                    let context = ToolPermissionContext::new(
                        &tool_name,
                        vec![path_owned.to_string_lossy().to_string()],
                    );
                    event_stream.authorize_always_prompt(
                        format!("{title} (local settings)"),
                        context,
                        cx,
                    )
                });
                return authorize.await;
            }
            Some(SensitiveSettingsKind::Global) => {
                let authorize = cx.update(|cx| {
                    let context = ToolPermissionContext::new(
                        &tool_name,
                        vec![path_owned.to_string_lossy().to_string()],
                    );
                    event_stream.authorize_always_prompt(format!("{title} (settings)"), context, cx)
                });
                return authorize.await;
            }
            Some(SensitiveSettingsKind::AgentSkills) => {
                let authorize = cx.update(|cx| {
                    let context = ToolPermissionContext::new(
                        &tool_name,
                        vec![path_owned.to_string_lossy().to_string()],
                    )
                    .for_agent_skills();
                    event_stream.authorize_always_prompt(
                        format!("{title} (agent skills)"),
                        context,
                        cx,
                    )
                });
                return authorize.await;
            }
            Some(SensitiveSettingsKind::Hidden) => {
                let authorize = cx.update(|cx| {
                    let context = ToolPermissionContext::new(
                        &tool_name,
                        vec![path_owned.to_string_lossy().to_string()],
                    );
                    event_stream.authorize_always_prompt(
                        format!("{title} (hidden / configuration file)"),
                        context,
                        cx,
                    )
                });
                return authorize.await;
            }
            None => {}
        }

        match resolved {
            Ok(_) => Ok(()),
            Err(_) => {
                let authorize = cx.update(|cx| {
                    let context = ToolPermissionContext::new(
                        &tool_name,
                        vec![path_owned.to_string_lossy().to_string()],
                    );
                    event_stream.authorize(&title, context, cx)
                });
                authorize.await
            }
        }
    })
}

/// The user's choice when prompted about how to handle unsaved changes
/// in a buffer that the agent wants to edit or overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyBufferDecision {
    /// Save the buffer's pending edits to disk, then proceed.
    /// (Edit-mode prompt only.)
    Save,
    /// Discard the buffer's pending edits (reload from disk), then proceed.
    Discard,
    /// Keep the buffer's pending edits and cancel the agent's operation.
    /// (Overwrite-mode prompt only.)
    Keep,
}

/// Which prompt to show when the agent encounters a dirty buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyBufferPromptKind {
    /// The agent wants to apply targeted edits on top of the current
    /// content. Offers Save (persist edits, then edit on top) vs Discard
    /// (revert to disk, then edit).
    Edit,
    /// The agent wants to overwrite the file's entire contents. Offers
    /// Keep (cancel the overwrite to preserve the user's work) vs
    /// Discard (reload from disk and let the agent overwrite).
    Overwrite,
}

/// Prompts the user about how to handle a dirty buffer that the agent
/// wants to edit or overwrite. Returns the chosen action; the caller is
/// responsible for actually performing the corresponding side effect
/// (save / reload / cancel) before continuing.
pub fn authorize_dirty_buffer(
    kind: DirtyBufferPromptKind,
    event_stream: &ToolCallEventStream,
    cx: &mut App,
) -> Task<Result<DirtyBufferDecision>> {
    let (message, options) = match kind {
        DirtyBufferPromptKind::Edit => (
            "This file has unsaved changes. Do you want to save or discard them \
             before the agent continues editing?"
                .to_string(),
            vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("save"),
                    "Save",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("discard"),
                    "Discard",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        ),
        DirtyBufferPromptKind::Overwrite => (
            "This file has unsaved changes and the agent wants to overwrite it.".to_string(),
            vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("discard"),
                    "Overwrite",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("keep"),
                    "Cancel",
                    acp::PermissionOptionKind::RejectOnce,
                ),
            ],
        ),
    };

    let prompt = event_stream.prompt_for_decision(None, Some(message), options, cx);
    cx.spawn(async move |_cx| {
        let option_id = prompt.await?;
        match option_id.0.as_ref() {
            "save" => Ok(DirtyBufferDecision::Save),
            "discard" => Ok(DirtyBufferDecision::Discard),
            "keep" => Ok(DirtyBufferDecision::Keep),
            other => Err(anyhow!(
                "Unexpected dirty-buffer decision option_id: {other}"
            )),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::Fs;
    use gpui::{AppContext, TestAppContext};
    use project::{FakeFs, Project};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
        });
    }

    async fn worktree_roots(
        project: &Entity<Project>,
        fs: &Arc<dyn Fs>,
        cx: &TestAppContext,
    ) -> Vec<PathBuf> {
        let abs_paths: Vec<Arc<Path>> = project.read_with(cx, |project, cx| {
            project
                .worktrees(cx)
                .map(|wt| wt.read(cx).abs_path())
                .collect()
        });

        let mut roots = Vec::with_capacity(abs_paths.len());
        for p in &abs_paths {
            match fs.canonicalize(p).await {
                Ok(c) => roots.push(c),
                Err(_) => roots.push(p.to_path_buf()),
            }
        }
        roots
    }

    #[gpui::test]
    async fn test_resolve_creatable_global_skill_path_allows_tilde_path(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill");
        let expected_path = agent_skills::global_skills_dir().join("my-skill");

        let resolved = resolve_creatable_global_skill_path(&input_path, fs.as_ref())
            .await
            .expect("global skill path should resolve");

        assert_eq!(resolved, expected_path);
    }

    #[gpui::test]
    async fn test_resolve_global_skill_path_allows_tilde_path(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let skill_file = agent_skills::global_skills_dir()
            .join("my-skill")
            .join("SKILL.md");
        fs.insert_tree(
            skill_file
                .parent()
                .expect("skill file should have a parent"),
            json!({ "SKILL.md": "---\nname: my-skill\ndescription: test\n---" }),
        )
        .await;

        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .join("SKILL.md");
        let resolved = resolve_global_skill_path(&input_path, fs.as_ref())
            .await
            .expect("global skill file should resolve");

        assert_eq!(resolved, skill_file);
    }

    #[gpui::test]
    async fn test_resolve_global_skill_path_allows_symlinked_skill_dir(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let skills_dir = agent_skills::global_skills_dir();
        fs.insert_tree(
            path!("/external/my-skill"),
            json!({
                "SKILL.md": "---\nname: my-skill\ndescription: test\n---",
                "references": { "guide.md": "details" }
            }),
        )
        .await;
        fs.create_dir(&skills_dir)
            .await
            .expect("global skills directory should be created");
        fs.create_symlink(
            &skills_dir.join("my-skill"),
            PathBuf::from(path!("/external/my-skill")),
        )
        .await
        .expect("skill directory should be symlinked");

        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .join("references")
            .join("guide.md");
        let resolved = resolve_global_skill_path(&input_path, fs.as_ref())
            .await
            .expect("symlinked global skill resource should resolve");

        assert_eq!(
            resolved,
            PathBuf::from(path!("/external/my-skill/references/guide.md"))
        );
    }

    #[gpui::test]
    async fn test_resolve_global_skill_path_rejects_escape_from_symlinked_skill_dir(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let skills_dir = agent_skills::global_skills_dir();
        fs.insert_tree(
            path!("/external/my-skill"),
            json!({
                "SKILL.md": "---\nname: my-skill\ndescription: test\n---",
            }),
        )
        .await;
        fs.insert_tree(path!("/private"), json!({ "secret.txt": "secret" }))
            .await;
        fs.create_symlink(
            &PathBuf::from(path!("/external/my-skill/secret")),
            PathBuf::from(path!("/private")),
        )
        .await
        .expect("nested symlink should be created");
        fs.create_dir(&skills_dir)
            .await
            .expect("global skills directory should be created");
        fs.create_symlink(
            &skills_dir.join("my-skill"),
            PathBuf::from(path!("/external/my-skill")),
        )
        .await
        .expect("skill directory should be symlinked");

        let input_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("my-skill")
            .join("secret")
            .join("secret.txt");

        assert!(
            resolve_global_skill_path(&input_path, fs.as_ref())
                .await
                .is_none(),
            "nested symlinks inside a symlinked skill must not broaden global skill access",
        );
    }

    #[gpui::test]
    async fn test_resolve_creatable_global_skill_path_rejects_other_home_paths(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let sibling_path = PathBuf::from("~").join(".agents").join("not-skills");
        let escaped_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("..")
            .join("not-skills");

        assert!(
            resolve_creatable_global_skill_path(&sibling_path, fs.as_ref())
                .await
                .is_none()
        );
        assert!(
            resolve_creatable_global_skill_path(&escaped_path, fs.as_ref())
                .await
                .is_none()
        );
    }

    #[gpui::test]
    async fn test_resolve_creatable_global_skill_path_rejects_symlink_escape(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        let skills_dir = agent_skills::global_skills_dir();
        fs.create_dir(&skills_dir)
            .await
            .expect("global skills directory should be created");
        fs.create_dir(path!("/external").as_ref())
            .await
            .expect("external directory should be created");
        fs.create_symlink(&skills_dir.join("link"), PathBuf::from(path!("/external")))
            .await
            .expect("symlink should be created");

        let escaped_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("link")
            .join("new-dir");

        assert!(
            resolve_creatable_global_skill_path(&escaped_path, fs.as_ref())
                .await
                .is_none()
        );
    }

    #[gpui::test]
    async fn test_global_skill_path_resolvers_reject_absolute_paths_when_skills_dir_is_symlink_to_root(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(paths::home_dir(), json!({ ".agents": {} }))
            .await;
        fs.insert_tree(path!("/tmp"), json!({ "outside.txt": "outside" }))
            .await;

        let skills_dir = agent_skills::global_skills_dir();
        fs.create_symlink(&skills_dir, PathBuf::from(path!("/")))
            .await
            .expect("global skills directory should be symlinked to root");

        let outside_path = PathBuf::from(path!("/tmp/outside.txt"));
        assert!(
            resolve_global_skill_path(&outside_path, fs.as_ref())
                .await
                .is_none(),
            "existing absolute paths outside the lexical global skills tree should not resolve",
        );
        assert!(
            resolve_creatable_global_skill_path(&outside_path, fs.as_ref())
                .await
                .is_none(),
            "creatable absolute paths outside the lexical global skills tree should not resolve",
        );

        let traversed_path = PathBuf::from("~")
            .join(".agents")
            .join("skills")
            .join("..")
            .join("outside");
        assert!(
            resolve_creatable_global_skill_path(&traversed_path, fs.as_ref())
                .await
                .is_none(),
            "paths that normalize outside the lexical global skills tree should not resolve",
        );
    }

    #[gpui::test]
    async fn test_global_skill_path_resolvers_reject_absolute_paths_when_skills_dir_is_symlink_to_home(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            paths::home_dir(),
            json!({
                ".agents": {},
                "outside.txt": "outside",
            }),
        )
        .await;

        let skills_dir = agent_skills::global_skills_dir();
        fs.create_symlink(&skills_dir, paths::home_dir().clone())
            .await
            .expect("global skills directory should be symlinked to home");

        let outside_path = paths::home_dir().join("outside.txt");
        assert!(
            resolve_global_skill_path(&outside_path, fs.as_ref())
                .await
                .is_none(),
            "existing absolute paths outside the lexical global skills tree should not resolve",
        );
        assert!(
            resolve_creatable_global_skill_path(&outside_path, fs.as_ref())
                .await
                .is_none(),
            "creatable absolute paths outside the lexical global skills tree should not resolve",
        );
    }

    #[gpui::test]
    async fn test_resolve_project_path_safe_for_normal_files(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/project"),
            json!({
                "src": {
                    "main.rs": "fn main() {}",
                    "lib.rs": "pub fn hello() {}"
                },
                "README.md": "# Project"
            }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved = resolve_project_path(project, "project/src/main.rs", &roots, cx)
                .expect("should resolve normal file");
            assert!(
                matches!(resolved, ResolvedProjectPath::Safe(_)),
                "normal file should be Safe, got: {:?}",
                resolved
            );

            let resolved = resolve_project_path(project, "project/README.md", &roots, cx)
                .expect("should resolve readme");
            assert!(
                matches!(resolved, ResolvedProjectPath::Safe(_)),
                "readme should be Safe, got: {:?}",
                resolved
            );
        });
    }

    #[gpui::test]
    async fn test_resolve_project_path_detects_symlink_escape(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {
                    "src": {
                        "main.rs": "fn main() {}"
                    }
                },
                "external": {
                    "secret.txt": "top secret"
                }
            }),
        )
        .await;

        fs.create_symlink(path!("/root/project/link").as_ref(), "../external".into())
            .await
            .expect("should create symlink");

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved = resolve_project_path(project, "project/link", &roots, cx)
                .expect("should resolve symlink path");
            match &resolved {
                ResolvedProjectPath::SymlinkEscape {
                    canonical_target, ..
                } => {
                    assert_eq!(
                        canonical_target,
                        Path::new(path!("/root/external")),
                        "canonical target should point to external directory"
                    );
                }
                ResolvedProjectPath::Safe(_) => {
                    panic!("symlink escaping project should be detected as SymlinkEscape");
                }
            }
        });
    }

    #[gpui::test]
    async fn test_resolve_project_path_allows_intra_project_symlinks(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root/project"),
            json!({
                "real_dir": {
                    "file.txt": "hello"
                }
            }),
        )
        .await;

        fs.create_symlink(path!("/root/project/link_dir").as_ref(), "real_dir".into())
            .await
            .expect("should create symlink");

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved = resolve_project_path(project, "project/link_dir", &roots, cx)
                .expect("should resolve intra-project symlink");
            assert!(
                matches!(resolved, ResolvedProjectPath::Safe(_)),
                "intra-project symlink should be Safe, got: {:?}",
                resolved
            );
        });
    }

    #[gpui::test]
    async fn test_resolve_project_path_missing_child_under_external_symlink(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "project": {},
                "external": {
                    "existing.txt": "hello"
                }
            }),
        )
        .await;

        fs.create_symlink(path!("/root/project/link").as_ref(), "../external".into())
            .await
            .expect("should create symlink");

        let project = Project::test(fs.clone(), [path!("/root/project").as_ref()], cx).await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved = resolve_project_path(project, "project/link/new_dir", &roots, cx)
                .expect("should resolve missing child path under symlink");
            match resolved {
                ResolvedProjectPath::SymlinkEscape {
                    canonical_target, ..
                } => {
                    assert_eq!(
                        canonical_target,
                        Path::new(path!("/root/external/new_dir")),
                        "missing child path should resolve to escaped canonical target",
                    );
                }
                ResolvedProjectPath::Safe(_) => {
                    panic!("missing child under external symlink should be SymlinkEscape");
                }
            }
        });
    }

    #[gpui::test]
    async fn test_resolve_project_path_allows_cross_worktree_symlinks(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "worktree_one": {},
                "worktree_two": {
                    "shared_dir": {
                        "file.txt": "hello"
                    }
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/worktree_one/link_to_worktree_two").as_ref(),
            PathBuf::from("../worktree_two/shared_dir"),
        )
        .await
        .expect("should create symlink");

        let project = Project::test(
            fs.clone(),
            [
                path!("/root/worktree_one").as_ref(),
                path!("/root/worktree_two").as_ref(),
            ],
            cx,
        )
        .await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved =
                resolve_project_path(project, "worktree_one/link_to_worktree_two", &roots, cx)
                    .expect("should resolve cross-worktree symlink");
            assert!(
                matches!(resolved, ResolvedProjectPath::Safe(_)),
                "cross-worktree symlink should be Safe, got: {:?}",
                resolved
            );
        });
    }

    #[gpui::test]
    async fn test_resolve_project_path_missing_child_under_cross_worktree_symlink(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "worktree_one": {},
                "worktree_two": {
                    "shared_dir": {}
                }
            }),
        )
        .await;

        fs.create_symlink(
            path!("/root/worktree_one/link_to_worktree_two").as_ref(),
            PathBuf::from("../worktree_two/shared_dir"),
        )
        .await
        .expect("should create symlink");

        let project = Project::test(
            fs.clone(),
            [
                path!("/root/worktree_one").as_ref(),
                path!("/root/worktree_two").as_ref(),
            ],
            cx,
        )
        .await;
        cx.run_until_parked();
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);

            let resolved = resolve_project_path(
                project,
                "worktree_one/link_to_worktree_two/new_dir",
                &roots,
                cx,
            )
            .expect("should resolve missing child under cross-worktree symlink");
            assert!(
                matches!(resolved, ResolvedProjectPath::Safe(_)),
                "missing child under cross-worktree symlink should be Safe, got: {:?}",
                resolved
            );
        });
    }

    async fn setup_thread_and_project(
        fs: Arc<FakeFs>,
        cx: &mut TestAppContext,
    ) -> (Entity<Project>, Entity<Thread>) {
        let project = Project::test(fs.clone(), [path!("/root").as_ref()], cx).await;
        cx.run_until_parked();

        let (_project_context, _context_server_registry, thread) = cx.update(|cx| {
            let project_context = cx.new(|_cx| crate::ProjectContext::default());
            let context_server_store = project.read(cx).context_server_store();
            let context_server_registry =
                cx.new(|cx| crate::tools::ContextServerRegistry::new(context_server_store, cx));
            let thread = cx.new(|cx| {
                Thread::new(
                    project.clone(),
                    project_context.clone(),
                    context_server_registry.clone(),
                    crate::Templates::new(),
                    None,
                    cx,
                )
            });
            (project_context, context_server_registry, thread)
        });
        (project, thread)
    }

    #[gpui::test]
    async fn test_authorize_file_edit_autonomous_explicit_write_scope_succeeds(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".zed": {
                    "settings.json": "{\n}\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_allowed".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: Some(
                    agent_settings::WriteScopes::new(vec![Arc::from(".zed/settings.json")])
                        .unwrap(),
                ),
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_allowed".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Deny,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.zed/settings.json"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_ok(), "expected Ok(()), got: {:?}", result);
    }

    #[gpui::test]
    async fn test_authorize_file_edit_autonomous_crates_write_scope_fails(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".zed": {
                    "settings.json": "{\n}\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_crates_only".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: Some(
                    agent_settings::WriteScopes::new(vec![Arc::from("crates/**")]).unwrap(),
                ),
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_crates_only".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Deny,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.zed/settings.json"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_err(), "expected error, got: {:?}", result);
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("PolicyDenied"),
            "expected PolicyDenied in error, got: {err_str}"
        );
    }

    #[gpui::test]
    async fn test_authorize_file_edit_interactive_prompts_confirmation(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".zed": {
                    "settings.json": "{\n}\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("interactive_agent".into());
        let profile = AgentProfileSettings {
            name: "interactive_agent".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: None,
            permission_mode: Some(AgentPermissionMode::Interactive),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, mut rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.zed/settings.json"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let auth = rx.expect_authorization().await;
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .ok();

        let result = auth_task.await;
        assert!(result.is_ok(), "expected Ok(()), got: {:?}", result);
    }

    #[gpui::test]
    async fn test_authorize_file_edit_autonomous_default_allow_without_explicit_scope_fails(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".zed": {
                    "settings.json": "{\n}\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_default_allow".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: None,
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_default_allow".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Allow,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.zed/settings.json"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_err(), "expected error, got: {:?}", result);
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("without explicit write_scope"),
            "expected error containing 'without explicit write_scope', got: {err_str}"
        );
        assert!(
            err_str.contains("PolicyDenied"),
            "expected PolicyDenied in error, got: {err_str}"
        );
    }

    #[test]
    fn test_is_dot_path_matches_files_and_dirs() {
        assert!(is_dot_path(Path::new(".env")));
        assert!(is_dot_path(Path::new(".github/workflows/ci.yml")));
    }

    #[test]
    fn test_is_dot_path_ignores_normal_paths() {
        assert!(!is_dot_path(Path::new("src/main.rs")));
        assert!(!is_dot_path(Path::new("Cargo.toml")));
    }

    #[test]
    fn test_is_dot_path_matches_nested_dot_components() {
        assert!(is_dot_path(Path::new("foo/.bar/baz")));
    }

    #[test]
    fn test_is_dot_path_ignores_current_and_parent() {
        assert!(!is_dot_path(Path::new(".")));
        assert!(!is_dot_path(Path::new("..")));
        assert!(!is_dot_path(Path::new("./src/main.rs")));
        assert!(!is_dot_path(Path::new("../src/main.rs")));
    }

    #[test]
    fn test_is_dot_path_matches_through_parent_dir() {
        assert!(is_dot_path(Path::new("src/../.env")));
    }

    #[cfg(windows)]
    #[test]
    fn test_is_dot_path_ignores_windows_prefix() {
        assert!(is_dot_path(Path::new(r"C:\repo\.env")));
    }

    #[gpui::test]
    async fn test_sensitive_settings_kind_prefers_specific_kinds(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".zed": {
                    "settings.json": "{}\n"
                },
                ".env": "FOO=bar\n"
            }),
        )
        .await;
        let (project, _thread) = setup_thread_and_project(fs.clone(), cx).await;
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = canonicalize_worktree_roots(&project, &fs_arc, cx).await;

        let zed_kind = sensitive_settings_kind(
            Path::new("root/.zed/settings.json"),
            &roots,
            fs_arc.as_ref(),
        )
        .await;
        assert_eq!(zed_kind, Some(SensitiveSettingsKind::Local));

        let env_kind =
            sensitive_settings_kind(Path::new("root/.env"), &roots, fs_arc.as_ref()).await;
        assert_eq!(env_kind, Some(SensitiveSettingsKind::Hidden));
    }

    #[gpui::test]
    async fn test_authorize_file_edit_dotfile_interactive_prompts(cx: &mut TestAppContext) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".env": "SECRET=123\n"
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("interactive_agent".into());
        let profile = AgentProfileSettings {
            name: "interactive_agent".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: None,
            permission_mode: Some(AgentPermissionMode::Interactive),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, mut rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.env"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let auth = rx.expect_authorization().await;
        let title = match &auth.tool_call.title {
            agent_client_protocol::schema::MaybeUndefined::Value(title) => title.as_str(),
            _ => "",
        };
        assert!(
            title.contains("(hidden / configuration file)"),
            "expected prompt title to contain '(hidden / configuration file)', got: {title}"
        );
        auth.response
            .send(acp_thread::SelectedPermissionOutcome::new(
                acp::PermissionOptionId::new("allow"),
                acp::PermissionOptionKind::AllowOnce,
            ))
            .ok();

        let result = auth_task.await;
        assert!(result.is_ok(), "expected Ok(()), got: {:?}", result);
    }

    #[gpui::test]
    async fn test_authorize_file_edit_dotdir_autonomous_without_scope_fails(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".github": {
                    "ci.yml": "name: CI\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_crates_only".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: Some(
                    agent_settings::WriteScopes::new(vec![Arc::from("crates/**")]).unwrap(),
                ),
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_crates_only".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Deny,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.github/ci.yml"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_err(), "expected error, got: {:?}", result);
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("PolicyDenied"),
            "expected PolicyDenied in error, got: {err_str}"
        );
    }

    #[gpui::test]
    async fn test_authorize_file_edit_dotdir_autonomous_with_explicit_scope_succeeds(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".github": {
                    "ci.yml": "name: CI\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_github_allowed".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: Some(
                    agent_settings::WriteScopes::new(vec![Arc::from(".github/**")]).unwrap(),
                ),
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_github_allowed".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Deny,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.github/ci.yml"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_ok(), "expected Ok(()), got: {:?}", result);
    }

    #[gpui::test]
    async fn test_authorize_file_edit_dotdir_autonomous_default_allow_without_scope_fails(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".github": {
                    "ci.yml": "name: CI\n"
                }
            }),
        )
        .await;

        let (_project, thread) = setup_thread_and_project(fs, cx).await;

        let profile_id = agent_settings::AgentProfileId("autonomous_default_allow".into());
        let mut tools = collections::HashMap::default();
        tools.insert(
            Arc::from("edit_file"),
            agent_settings::ToolRules {
                default: Some(settings::ToolPermissionMode::Allow),
                always_allow: vec![],
                always_deny: vec![],
                always_confirm: vec![],
                write_scopes: None,
                invalid_patterns: vec![],
            },
        );
        let profile = AgentProfileSettings {
            name: "autonomous_default_allow".into(),
            origin: Default::default(),
            tools: collections::IndexMap::default(),
            enable_all_context_servers: false,
            context_servers: collections::IndexMap::default(),
            default_model: None,
            custom_prompt_path: None,
            system_prompt_template: None,
            description: None,
            skills: None,
            delegation: None,
            tool_permissions: Some(agent_settings::ToolPermissions {
                default: settings::ToolPermissionMode::Allow,
                tools,
            }),
            permission_mode: Some(AgentPermissionMode::Autonomous),
            terminal_wrapper_command: None,
            task_isolation: agent_settings::TaskIsolation::default(),
            task_worktree_language_servers: None,
            task_worktree_repo: None,
            working_dir: None,
            private_files_exceptions: Vec::new(),
        };

        cx.update(|cx| {
            let mut settings = agent_settings::AgentSettings::get_global(cx).clone();
            settings.profiles.insert(profile_id.clone(), profile);
            agent_settings::AgentSettings::override_global(settings, cx);
        });

        let (event_stream, _rx) = ToolCallEventStream::test_with_profile(profile_id);
        let auth_task = cx.update(|cx| {
            authorize_file_edit(
                "edit_file",
                Path::new("root/.github/ci.yml"),
                &thread.downgrade(),
                &event_stream,
                cx,
            )
        });

        let result = auth_task.await;
        assert!(result.is_err(), "expected error, got: {:?}", result);
        let err_str = result.unwrap_err().to_string();
        assert!(
            err_str.contains("PolicyDenied: Editing hidden path 'root/.github/ci.yml' is disallowed for autonomous profile 'autonomous_default_allow' without explicit write_scope"),
            "expected exact PolicyDenied message, got: {err_str}"
        );
    }

    #[gpui::test]
    async fn test_authorize_dotfile_traversal_blocked(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                "src": {},
                ".env": "SECRET=1\n"
            }),
        )
        .await;
        let (project, _thread) = setup_thread_and_project(fs.clone(), cx).await;
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = canonicalize_worktree_roots(&project, &fs_arc, cx).await;

        let kind =
            sensitive_settings_kind(Path::new("root/src/../.env"), &roots, fs_arc.as_ref()).await;
        assert_eq!(kind, Some(SensitiveSettingsKind::Hidden));
    }

    #[gpui::test]
    async fn test_authorize_dotfile_symlink_blocked(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/root"),
            json!({
                ".github": {
                    "ci.yml": "name: CI\n"
                }
            }),
        )
        .await;
        fs.create_symlink(path!("/root/link_dir").as_ref(), PathBuf::from(".github"))
            .await
            .expect("create symlink");

        let (project, _thread) = setup_thread_and_project(fs.clone(), cx).await;
        let fs_arc: Arc<dyn Fs> = fs;
        let roots = canonicalize_worktree_roots(&project, &fs_arc, cx).await;

        let kind =
            sensitive_settings_kind(Path::new("root/link_dir/ci.yml"), &roots, fs_arc.as_ref())
                .await;
        assert_eq!(kind, Some(SensitiveSettingsKind::Hidden));
    }

    #[gpui::test]
    async fn test_resolve_tool_path_task_worktree_confinement(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        let host_root = path!("/root");
        let task_worktree_path = path!("/worktrees/agent-task-99");

        fs.insert_tree(
            host_root,
            json!({
                "host_file.rs": "fn host() {}",
            }),
        )
        .await;

        fs.insert_tree(
            task_worktree_path,
            json!({
                "task_file.rs": "fn task() {}",
                "nested": {
                    "sub.rs": ""
                }
            }),
        )
        .await;

        let (project, _thread) = setup_thread_and_project(fs.clone(), cx).await;
        let (tree, _) = project
            .update(cx, |project, cx| {
                project.find_or_create_worktree(Path::new(task_worktree_path), false, cx)
            })
            .await
            .unwrap();
        tree.read_with(cx, |tree, _| tree.as_local().unwrap().scan_complete())
            .await;
        cx.run_until_parked();

        let fs_arc: Arc<dyn Fs> = fs;
        let roots = canonicalize_worktree_roots(&project, &fs_arc, cx).await;

        cx.read(|cx| {
            let project = project.read(cx);
            let task_path = Path::new(task_worktree_path);

            // 1. Bare relative path rebases onto task worktree
            let res = resolve_tool_path(project, Some(task_path), "task_file.rs", &roots, cx)
                .expect("relative path should resolve in task worktree");
            assert!(matches!(res, ResolvedProjectPath::Safe(_)));

            // 2. Worktree-name-prefixed relative path rebases onto task worktree
            let res = resolve_tool_path(
                project,
                Some(task_path),
                "agent-task-99/task_file.rs",
                &roots,
                cx,
            )
            .expect("prefixed path should resolve in task worktree");
            assert!(matches!(res, ResolvedProjectPath::Safe(_)));

            // 3. Absolute path inside task worktree allowed as-is
            let abs_task_file = Path::new(task_worktree_path).join("nested").join("sub.rs");
            let res = resolve_tool_path(project, Some(task_path), &abs_task_file, &roots, cx)
                .expect("abs path inside task worktree should resolve");
            assert!(matches!(res, ResolvedProjectPath::Safe(_)));

            // 4. Absolute path outside task worktree denied with clear message
            let abs_host_file = Path::new(host_root).join("host_file.rs");
            let err = resolve_tool_path(project, Some(task_path), &abs_host_file, &roots, cx)
                .unwrap_err();
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("is outside the isolated task worktree"),
                "error should name allowed root: {err_msg}"
            );

            // 5. Non-isolated thread (task_worktree is None) allows host file
            let res = resolve_tool_path(project, None, &abs_host_file, &roots, cx)
                .expect("non-isolated thread should resolve host file");
            assert!(matches!(res, ResolvedProjectPath::Safe(_)));
        });
    }
}
