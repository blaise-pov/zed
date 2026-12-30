//! Task worktree placement.
//!
//! Task worktrees live in a per-repository subdirectory of a base directory:
//!
//! ```text
//! <base>/<repo-slug>/agent-task-<task_id>
//! ```
//!
//! `base` is either the parsed `git.worktree_directory` setting, or, when the
//! setting is unset, `<data-dir>/worktrees/<workspace-slug>` so the default
//! location does not depend on how deep the repository is nested and never
//! lands inside an open worktree.
//!
//! The repository slug is derived from the canonical repository anchor path,
//! so two repositories with the same directory name in different subtrees get
//! distinct slugs, and a symlinked repository gets the same slug as its real
//! path.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;
use fs::Fs;
use project::git_store::parse_worktree_directory_setting;
use sha2::{Digest, Sha256};
use util::paths::PathStyle;

/// Maximum length of a repository slug, including the `-` and the 6 hex hash
/// characters appended to the sanitized name.
pub const MAX_SLUG_LEN: usize = 63;

/// Maximum length of the sanitized name portion of a slug, leaving room for the
/// `-` separator and the 6 hex hash characters.
const MAX_NAME_LEN: usize = MAX_SLUG_LEN - 1 - 6;

thread_local! {
    #[cfg(any(test, feature = "test-support"))]
    static DATA_DIR_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    #[cfg(any(test, feature = "test-support"))]
    static HOME_DIR_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Returns the application data directory used for default task worktree
/// placement. Tests may redirect it with [`set_data_dir_override_for_tests`]
/// so default-base assertions do not write into the real user data directory.
pub fn task_worktree_data_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(override_dir) = DATA_DIR_OVERRIDE.with(|cell| cell.borrow().clone()) {
            return override_dir;
        }
    }
    paths::data_dir().clone()
}

/// Returns the home directory used to expand `~` in
/// `git.worktree_directory`. Tests may redirect it with
/// [`set_home_dir_override_for_tests`].
pub fn task_worktree_home_dir() -> PathBuf {
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(override_dir) = HOME_DIR_OVERRIDE.with(|cell| cell.borrow().clone()) {
            return override_dir;
        }
    }
    util::paths::home_dir().clone()
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_data_dir_override_for_tests(data_dir: Option<PathBuf>) {
    DATA_DIR_OVERRIDE.with(|cell| *cell.borrow_mut() = data_dir);
}

/// A drive-qualified absolute test data directory. Using a drive-qualified
/// path keeps the string stable after FakeFs path normalization, which
/// prefixes root-relative paths with the current drive on Windows.
#[cfg(any(test, feature = "test-support"))]
pub fn default_test_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from(r"C:\test-data")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/test-data")
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn default_test_home_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        PathBuf::from(r"C:\home\zed")
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/home/zed")
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn set_home_dir_override_for_tests(home: Option<PathBuf>) {
    HOME_DIR_OVERRIDE.with(|cell| *cell.borrow_mut() = home);
}

/// Computes a filesystem-safe, deterministic slug for a canonical path.
///
/// The slug is the sanitized final path component (characters outside
/// `[A-Za-z0-9._-]` replaced with `_`, truncated to 56 characters), followed by
/// `-` and the first 6 lowercase hex characters of the SHA-256 over the
/// canonical path string. On Windows, the path is normalized and lowercased
/// before hashing so the hash is stable on case-insensitive filesystems.
///
/// The total length never exceeds [`MAX_SLUG_LEN`].
pub fn slug_for_path(canonical_path: &Path, path_style: PathStyle) -> String {
    let normalized_owned;
    let canonical_path = if path_style.is_windows() {
        normalized_owned = path_style.normalize_lexically(canonical_path);
        normalized_owned.as_path()
    } else {
        canonical_path
    };

    let hash_input = if path_style.is_windows() {
        canonical_path.to_string_lossy().to_lowercase()
    } else {
        canonical_path.to_string_lossy().into_owned()
    };
    let digest = Sha256::digest(hash_input.as_bytes());
    let hash6: String = digest[..3].iter().map(|byte| format!("{byte:02x}")).collect();

    let name = path_style
        .file_name(canonical_path)
        .or_else(|| normalized_or(canonical_path).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .take(MAX_NAME_LEN)
        .collect();
    if sanitized.is_empty() {
        sanitized.push('_');
    }
    sanitized.push('-');
    sanitized.push_str(&hash6);
    debug_assert!(sanitized.len() <= MAX_SLUG_LEN);
    sanitized
}

fn normalized_or(path: &Path) -> &Path {
    if path.components().count() == 0 {
        Path::new(".")
    } else {
        path
    }
}

/// Resolves the task worktree base directory lexically, without touching the
/// filesystem.
///
/// When `worktree_directory_setting` is non-empty it is parsed with
/// [`parse_worktree_directory_setting`]. When it is empty (unset), the base is
/// `<data_dir>/worktrees/<workspace-slug>`, where the workspace slug is derived
/// from `workspace_root` (the project's primary visible worktree, or the
/// repository anchor when no visible worktree exists).
pub fn resolve_task_worktree_base_lexical(
    workspace_root: &Path,
    repository_anchor_path: &Path,
    worktree_directory_setting: &str,
    home: &Path,
    data_dir: &Path,
    path_style: PathStyle,
) -> Result<PathBuf> {
    if !worktree_directory_setting.is_empty() {
        return parse_worktree_directory_setting(
            repository_anchor_path,
            worktree_directory_setting,
            home,
            path_style,
        );
    }

    let workspace_root = path_style.normalize_lexically(workspace_root);
    let workspace_slug = slug_for_path(&workspace_root, path_style);
    Ok(path_style.join_path(data_dir.join("worktrees"), workspace_slug)?)
}

/// Canonicalizes `path` through `fs`, resolving the longest existing prefix
/// and re-attaching the non-existing suffix.
///
/// FakeFs only canonicalizes existing paths; it returns an error for paths
/// that do not exist. The walk falls back to the next existing ancestor, and
/// returns `path` unchanged when no ancestor exists.
pub async fn canonicalize_prefix(fs: &Arc<dyn Fs>, path: &Path) -> PathBuf {
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    let mut current = Some(path.to_path_buf());
    while let Some(candidate) = current {
        if candidate.as_os_str().is_empty() {
            break;
        }
        if let Ok(canonical) = fs.canonicalize(&candidate).await {
            let mut result = canonical;
            for component in suffix.iter().rev() {
                result.push(component);
            }
            return result;
        }
        if let Some(file_name) = candidate.file_name() {
            suffix.push(file_name.to_os_string());
        }
        current = candidate.parent().map(Path::to_path_buf);
    }
    path.to_path_buf()
}

/// Rejects a resolved base directory that cannot safely hold task worktrees.
///
/// Rejected:
/// - the filesystem root (`/` on Unix, a drive root such as `C:\` on Windows),
/// - the home directory itself (paths under home are allowed),
/// - an existing regular file,
/// - any path with an ancestor component named `.git`.
pub fn check_task_worktree_base_sanity(base: &Path, home: &Path, path_style: PathStyle) -> Result<()> {
    let base = path_style.normalize_lexically(base);
    let home = path_style.normalize_lexically(home);

    if is_filesystem_root(&base, path_style) {
        anyhow::bail!(
            "git worktree directory '{}' must not be the filesystem root",
            base.display()
        );
    }

    if identity_eq(&base, &home, path_style) {
        anyhow::bail!(
            "git worktree directory '{}' must not be the home directory",
            base.display()
        );
    }

    if is_git_ancestor(&base) {
        anyhow::bail!(
            "git worktree directory '{}' must not be inside a .git directory",
            base.display()
        );
    }

    if base.exists() && !base.is_dir() {
        anyhow::bail!(
            "git worktree directory '{}' exists and is not a directory",
            base.display()
        );
    }

    Ok(())
}

async fn check_task_worktree_base_is_directory(fs: &Arc<dyn Fs>, base: &Path) -> Result<()> {
    if fs.is_file(base).await {
        anyhow::bail!(
            "git worktree directory '{}' exists and is not a directory",
            base.display()
        );
    }
    Ok(())
}

fn is_filesystem_root(path: &Path, path_style: PathStyle) -> bool {
    match path_style {
        PathStyle::Unix => path == Path::new("/"),
        PathStyle::Windows => {
            let mut components = path.components();
            matches!(components.next(), Some(Component::Prefix(_)))
                && matches!(components.next(), Some(Component::RootDir))
                && components.next().is_none()
        }
    }
}

fn is_git_ancestor(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => util::paths::component_matches_ignore_ascii_case(name, ".git"),
        _ => false,
    })
}

fn identity_eq(a: &Path, b: &Path, path_style: PathStyle) -> bool {
    if path_style.is_windows() {
        a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
    } else {
        a == b
    }
}

/// Resolves the full task worktree placement for `repository_anchor_path`.
///
/// Returns `(base, worktree_path)` where `base` is the per-repository directory
/// (`<resolved-base>/<repo-slug>`) and `worktree_path` is
/// `<base>/agent-task-<task_id>`. The resolved base is canonicalized (resolving
/// symlinks in the existing prefix), sanity-checked, and missing parent
/// directories of `base` are created.
pub async fn resolve_task_worktree_placement(
    fs: &Arc<dyn Fs>,
    workspace_root: &Path,
    repository_anchor_path: &Path,
    worktree_directory_setting: &str,
    home: &Path,
    data_dir: &Path,
    path_style: PathStyle,
    task_id: &str,
) -> Result<(PathBuf, PathBuf)> {
    let lexical_base = resolve_task_worktree_base_lexical(
        workspace_root,
        repository_anchor_path,
        worktree_directory_setting,
        home,
        data_dir,
        path_style,
    )?;
    let canonical_base = canonicalize_prefix(fs, &lexical_base).await;

    let canonical_anchor = canonicalize_prefix(fs, repository_anchor_path).await;
    let canonical_home = canonicalize_prefix(fs, home).await;
    check_task_worktree_base_sanity(&canonical_base, &canonical_home, path_style)?;
    check_task_worktree_base_is_directory(fs, &canonical_base).await?;

    let repo_slug = slug_for_path(&canonical_anchor, path_style);
    let base = canonical_base.join(&repo_slug);

    fs.create_dir(&base)
        .await
        .map_err(|error| error.context(format!("creating worktree base {}", base.display())))?;

    let worktree_path = base.join(format!("agent-task-{task_id}"));
    Ok((base, worktree_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_slug_for_path_sanitizes_and_hashes() {
        let slug = slug_for_path(Path::new("/code/my-project"), PathStyle::Unix);
        assert!(slug.starts_with("my-project-"), "{slug}");
        assert_eq!(slug.len(), "my-project-".len() + 6);
        assert_eq!(slug_for_path(Path::new("/code/my-project"), PathStyle::Unix), slug);

        let other = slug_for_path(Path::new("/other/my-project"), PathStyle::Unix);
        assert_ne!(other, slug);

        let sanitized = slug_for_path(Path::new("/code/my project (v2)"), PathStyle::Unix);
        assert!(sanitized.starts_with("my_project__v2_-"), "{sanitized}");
        assert!(
            sanitized
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        );
    }

    #[test]
    fn test_slug_length_is_bounded() {
        let long_name = "a".repeat(200);
        let slug = slug_for_path(&Path::new("/code").join(long_name), PathStyle::Unix);
        assert!(slug.len() <= MAX_SLUG_LEN, "{} chars: {slug}", slug.len());
        assert_eq!(slug.len(), MAX_SLUG_LEN);
    }

    #[test]
    fn test_slug_windows_is_case_insensitive_stable() {
        let mixed = slug_for_path(Path::new(r"C:\Code\MyRepo"), PathStyle::Windows);
        let lower = slug_for_path(Path::new(r"c:\code\myrepo"), PathStyle::Windows);
        assert_eq!(
            mixed.rsplit('-').next(),
            lower.rsplit('-').next(),
            "Windows slug hash must be case-insensitive stable: {mixed} vs {lower}"
        );
    }

    #[test]
    fn test_lexical_base_absolute_windows() {
        let home = Path::new(r"C:\Users\zed");
        let data_dir = Path::new(r"C:\Users\zed\AppData\Local\Zed");
        let anchor = Path::new(r"C:\code\repo");
        let ws = Path::new(r"C:\code\repo");

        assert_eq!(
            resolve_task_worktree_base_lexical(ws, anchor, r"D:\x", home, data_dir, PathStyle::Windows)
                .unwrap(),
            PathBuf::from(r"D:\x")
        );
        assert_eq!(
            resolve_task_worktree_base_lexical(ws, anchor, "D:/x", home, data_dir, PathStyle::Windows)
                .unwrap(),
            PathBuf::from(r"D:\x")
        );
        assert_eq!(
            resolve_task_worktree_base_lexical(
                ws,
                anchor,
                r"\\srv\share\x",
                home,
                data_dir,
                PathStyle::Windows
            )
            .unwrap(),
            PathBuf::from(r"\\srv\share\x")
        );
    }

    #[test]
    fn test_lexical_base_unix_absolute_tilde_relative_and_default() {
        let home = Path::new("/home/zed");
        let data_dir = Path::new("/home/zed/.local/share/zed");
        let anchor = Path::new("/code/repo");
        let ws = Path::new("/code/repo");

        assert_eq!(
            resolve_task_worktree_base_lexical(ws, anchor, "/x", home, data_dir, PathStyle::Unix)
                .unwrap(),
            PathBuf::from("/x")
        );
        assert_eq!(
            resolve_task_worktree_base_lexical(ws, anchor, "~/x", home, data_dir, PathStyle::Unix)
                .unwrap(),
            PathBuf::from("/home/zed/x")
        );
        assert_eq!(
            resolve_task_worktree_base_lexical(
                ws,
                anchor,
                "../worktrees",
                home,
                data_dir,
                PathStyle::Unix
            )
            .unwrap(),
            PathBuf::from("/code/worktrees")
        );
        let default = resolve_task_worktree_base_lexical(ws, anchor, "", home, data_dir, PathStyle::Unix)
            .unwrap();
        let ws_slug = slug_for_path(ws, PathStyle::Unix);
        assert_eq!(default, data_dir.join("worktrees").join(ws_slug));
    }

    #[test]
    fn test_lexical_base_depth_independent() {
        let home = Path::new("/home/zed");
        let data_dir = Path::new("/data");
        let ws = Path::new("/code/workspace");
        for anchor in ["/code/workspace", "/code/workspace/a", "/code/workspace/a/b/c"] {
            let base = resolve_task_worktree_base_lexical(
                ws,
                Path::new(anchor),
                "",
                home,
                data_dir,
                PathStyle::Unix,
            )
            .unwrap();
            assert_eq!(
                base,
                data_dir
                    .join("worktrees")
                    .join(slug_for_path(ws, PathStyle::Unix))
            );
        }
    }

    #[test]
    fn test_sanity_rejects_root_home_file_and_dot_git() {
        let home = Path::new("/home/zed");
        let err = check_task_worktree_base_sanity(Path::new("/"), home, PathStyle::Unix)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be the filesystem root"), "{err}");

        let err = check_task_worktree_base_sanity(home, home, PathStyle::Unix)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be the home directory"), "{err}");

        assert!(
            check_task_worktree_base_sanity(Path::new("/home/zed/worktrees"), home, PathStyle::Unix)
                .is_ok()
        );

        let err = check_task_worktree_base_sanity(
            Path::new("/repo/.git/worktrees"),
            home,
            PathStyle::Unix,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("must not be inside a .git directory"), "{err}");

        let err = check_task_worktree_base_sanity(Path::new(r"C:\"), home, PathStyle::Windows)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must not be the filesystem root"), "{err}");

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let err = check_task_worktree_base_sanity(&file, home, PathStyle::Unix)
            .unwrap_err()
            .to_string();
        assert!(err.contains("exists and is not a directory"), "{err}");
    }

    #[gpui::test]
    async fn test_resolve_placement_creates_parents_and_is_deterministic(
        cx: &mut gpui::TestAppContext,
    ) {
        let path_style = PathStyle::local();
        let fake_fs = fs::FakeFs::new(cx.executor());
        fake_fs
            .insert_tree(
                "/code/repo",
                json!({
                    ".git": {},
                }),
            )
            .await;
        let fs: Arc<dyn Fs> = fake_fs.clone();

        let home = Path::new("/home/zed");
        let data_dir = Path::new("/data");
        let (base, path) = resolve_task_worktree_placement(
            &fs,
            Path::new("/code/repo"),
            Path::new("/code/repo"),
            "",
            home,
            data_dir,
            path_style,
            "TASK-1",
        )
        .await
        .unwrap();
        let repo_slug = slug_for_path(Path::new("/code/repo"), path_style);
        let ws_slug = slug_for_path(Path::new("/code/repo"), path_style);
        assert_eq!(
            base,
            data_dir.join("worktrees").join(ws_slug).join(&repo_slug)
        );

        assert_eq!(path, base.join("agent-task-TASK-1"));
        assert!(fs.is_dir(&base).await);

        let (base2, path2) = resolve_task_worktree_placement(
            &fs,
            Path::new("/code/repo"),
            Path::new("/code/repo"),
            "",
            home,
            data_dir,
            path_style,
            "TASK-1",
        )
        .await
        .unwrap();
        assert_eq!(base, base2);
        assert_eq!(path, path2);
    }

    #[gpui::test]
    async fn test_canonicalize_prefix_resolves_symlink(cx: &mut gpui::TestAppContext) {
        let real = tempfile::tempdir().unwrap();
        let link_dir = tempfile::tempdir().unwrap();
        let repo_real = real.path().join("repo");
        std::fs::create_dir_all(&repo_real).unwrap();
        let link = link_dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repo_real, &link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_dir(&repo_real, &link).unwrap();

        let real_fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let canonical_real = canonicalize_prefix(&real_fs, &repo_real).await;
        let canonical_link = canonicalize_prefix(&real_fs, &link).await;
        assert_eq!(
            slug_for_path(&canonical_real, PathStyle::local()),
            slug_for_path(&canonical_link, PathStyle::local()),
            "symlinked repository slug must equal the real path slug"
        );

        // A non-existing suffix is reattached after the canonical prefix.
        let suffix_path = link.join("agent-task-TASK-1");
        let canonical_suffix = canonicalize_prefix(&real_fs, &suffix_path).await;
        assert_eq!(
            canonical_suffix,
            canonical_real.join("agent-task-TASK-1"),
            "canonicalize_prefix must resolve the existing prefix and reattach the suffix"
        );
    }

    #[test]
    fn test_same_named_workspaces_get_distinct_default_bases() {
        let home = Path::new("/home/zed");
        let data_dir = Path::new("/data");
        let style = PathStyle::Unix;
        let ws_a = Path::new("/code/one/my-workspace");
        let ws_b = Path::new("/code/two/my-workspace");
        let base_a =
            resolve_task_worktree_base_lexical(ws_a, ws_a, "", home, data_dir, style).unwrap();
        let base_b =
            resolve_task_worktree_base_lexical(ws_b, ws_b, "", home, data_dir, style).unwrap();
        assert_ne!(
            base_a, base_b,
            "two same-named workspaces in different subtrees must get distinct default bases"
        );
        assert!(base_a.starts_with(data_dir.join("worktrees")));
        assert!(base_b.starts_with(data_dir.join("worktrees")));
    }
}
