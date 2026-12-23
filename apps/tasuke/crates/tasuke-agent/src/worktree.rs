//! Shared git worktree lifecycle helpers for both persistent conversation
//! worktrees (`<data_dir>/worktrees/<project>/<slug>`) and ephemeral
//! delegated-agent isolation (`$TMPDIR/tasuke-worktree-<hex>`).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::ids::random_hex;
use crate::options::DataDir;
use crate::projects::normalize_project_id;

/// Where a newly created worktree should live on disk.
#[derive(Clone, Debug)]
pub enum Placement {
    /// Detached temporary worktree in `$TMPDIR` for delegated subtasks.
    Ephemeral,
    /// Persistent branch worktree under `<data_dir>/worktrees/<project_id>/<slug>`.
    Persistent {
        data_dir: DataDir,
        project_id: String,
        slug: String,
    },
}

/// Result of creating a git worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub repo_root: PathBuf,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub base_ref: String,
    pub base_head: String,
}

/// Root directory where Tasuke stores persistent conversation worktrees.
pub fn worktrees_root(data_dir: &DataDir) -> PathBuf {
    data_dir.path().join("worktrees")
}

/// True when `path` resides inside Tasuke's managed worktrees directory.
pub fn is_managed_worktree(data_dir: &DataDir, path: &Path) -> bool {
    let root = worktrees_root(data_dir);
    if path.starts_with(&root) {
        return true;
    }
    if let (Ok(canon_root), Ok(canon_path)) = (std::fs::canonicalize(&root), std::fs::canonicalize(path)) {
        return canon_path.starts_with(&canon_root);
    }
    false
}

/// Turn freeform text (a prompt, title, or branch name) into a compact safe
/// slug (`a-z0-9-`, max 36 chars) suitable for branch names and directory names.
pub fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 36 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Suggest a default worktree branch name (`tasuke/<slug>`) from prompt/title
/// text, falling back to `fallback_id` when no slug words exist.
pub fn suggest_branch_name(hint: &str, fallback_id: &str) -> String {
    let slug = sanitize_slug(hint);
    let tail = if slug.is_empty() {
        let fb = sanitize_slug(fallback_id);
        if fb.is_empty() { random_hex(4) } else { fb }
    } else {
        slug
    };
    format!("tasuke/{tail}")
}

/// Validate a git branch name via `git check-ref-format --branch`.
pub fn validate_branch_name(repo_root: &Path, branch: &str) -> Result<(), String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("Branch name cannot be empty.".into());
    }
    if branch.starts_with('-') || branch.contains(char::is_whitespace) {
        return Err(format!("Invalid git branch name: '{branch}'"));
    }
    let out = Command::new("git")
        .args(["check-ref-format", "--branch", branch])
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("running git check-ref-format: {e}"))?;
    if !out.status.success() {
        return Err(format!("Invalid git branch name: '{branch}'"));
    }
    Ok(())
}

/// Locate the git repository top-level directory containing `dir`.
pub fn repo_root_for(dir: &Path) -> Result<PathBuf, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .map_err(|e| format!("running git to locate repository: {e}"))?;
    if !out.status.success() {
        return Err(format!("not a git repository: {}", dir.display()));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() {
        return Err(format!("could not resolve git repository root for {}", dir.display()));
    }
    Ok(PathBuf::from(text))
}

fn branch_exists(repo_root: &Path, branch: &str) -> bool {
    Command::new("git")
        .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")])
        .current_dir(repo_root)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn resolve_head_oid(repo_root: &Path, rev: &str) -> Result<String, String> {
    let out = Command::new("git")
        .args(["rev-parse", "--verify", rev])
        .current_dir(repo_root)
        .output()
        .map_err(|e| format!("resolving git ref '{rev}': {e}"))?;
    if !out.status.success() {
        return Err(format!("cannot create a git worktree: ref '{rev}' could not be resolved"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn default_base_ref(repo_root: &Path) -> String {
    if let Some(snap) = crate::git_state::inspect_repo(repo_root, &std::collections::HashMap::new())
        && !snap.default_branch.trim().is_empty()
        && resolve_head_oid(repo_root, &snap.default_branch).is_ok()
    {
        return snap.default_branch;
    }
    "HEAD".to_owned()
}

fn unique_dir_path(base_dir: &Path, slug: &str) -> PathBuf {
    let clean = sanitize_slug(slug);
    let stem = if clean.is_empty() { format!("wt-{}", random_hex(4)) } else { clean };
    let first = base_dir.join(&stem);
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let candidate = base_dir.join(format!("{stem}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base_dir.join(format!("{stem}-{}", random_hex(4)))
}

fn unique_auto_branch(repo_root: &Path, initial: &str) -> String {
    if !branch_exists(repo_root, initial) {
        return initial.to_owned();
    }
    for n in 2..1000 {
        let candidate = format!("{initial}-{n}");
        if !branch_exists(repo_root, &candidate) {
            return candidate;
        }
    }
    format!("{initial}-{}", random_hex(4))
}

/// Create an ephemeral detached git worktree off `HEAD` in `$TMPDIR`.
pub fn create_ephemeral(cwd: &Path) -> Result<CreatedWorktree, String> {
    create(cwd, Placement::Ephemeral, None, None, false)
}

/// Create a persistent branch git worktree under `<data_dir>/worktrees/<project_id>/<slug>`.
///
/// - `branch`: optional explicit branch name. When `None` or empty, generates a
///   unique `tasuke/<slug>` branch from `slug_hint`.
/// - `base_ref`: optional base branch/commit. Defaults to the repo's default branch (or `HEAD`).
/// - `carry_changes`: if `true` and `repo_dir` has uncommitted changes, stashes
///   them (including untracked files) and applies them into the new worktree.
pub fn create_persistent(
    data_dir: &DataDir,
    project_id: &str,
    repo_dir: &Path,
    branch: Option<&str>,
    slug_hint: &str,
    base_ref: Option<&str>,
    carry_changes: bool,
) -> Result<CreatedWorktree, String> {
    let norm_proj = normalize_project_id(project_id);
    let proj_dir = if norm_proj.is_empty() { "project".to_owned() } else { norm_proj };
    let explicit_branch = branch.map(str::trim).filter(|s| !s.is_empty());
    let slug = match explicit_branch {
        Some(b) => sanitize_slug(b.strip_prefix("tasuke/").unwrap_or(b)),
        None => sanitize_slug(slug_hint),
    };
    let placement = Placement::Persistent {
        data_dir: data_dir.clone(),
        project_id: proj_dir,
        slug: if slug.is_empty() { random_hex(4) } else { slug },
    };
    create(repo_dir, placement, explicit_branch, base_ref, carry_changes)
}

/// Shared git worktree creation entry point.
pub fn create(
    source_dir: &Path,
    placement: Placement,
    explicit_branch: Option<&str>,
    base_ref: Option<&str>,
    carry_changes: bool,
) -> Result<CreatedWorktree, String> {
    let repo_root = repo_root_for(source_dir).map_err(|_| {
        format!("creating a git worktree requires a git repository (not found at {})", source_dir.display())
    })?;

    match placement {
        Placement::Ephemeral => {
            let base = base_ref.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("HEAD");
            let base_head = resolve_head_oid(&repo_root, base)?;
            let path = std::env::temp_dir().join(format!("tasuke-worktree-{}", random_hex(8)));
            let add_out = Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(&path)
                .arg(base)
                .current_dir(&repo_root)
                .output()
                .map_err(|e| format!("creating git worktree: {e}"))?;
            if !add_out.status.success() {
                let err = String::from_utf8_lossy(&add_out.stderr).trim().to_owned();
                return Err(format!("git worktree add failed: {err}"));
            }
            Ok(CreatedWorktree { repo_root, path, branch: None, base_ref: base.to_owned(), base_head })
        }
        Placement::Persistent { data_dir, project_id, slug } => {
            let base = match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
                Some(b) => b.to_owned(),
                None => default_base_ref(&repo_root),
            };
            let base_head = resolve_head_oid(&repo_root, &base)?;

            let branch_name = match explicit_branch {
                Some(b) => {
                    validate_branch_name(&repo_root, b)?;
                    if branch_exists(&repo_root, b) {
                        return Err(format!("Branch '{b}' already exists. Choose a different branch name."));
                    }
                    b.to_owned()
                }
                None => {
                    let candidate = suggest_branch_name(&slug, &random_hex(4));
                    let unique = unique_auto_branch(&repo_root, &candidate);
                    validate_branch_name(&repo_root, &unique)?;
                    unique
                }
            };

            let parent_dir = worktrees_root(&data_dir).join(&project_id);
            std::fs::create_dir_all(&parent_dir)
                .map_err(|e| format!("creating worktree directory {}: {e}", parent_dir.display()))?;
            let path = unique_dir_path(&parent_dir, &slug);

            let mut stashed = false;
            if carry_changes && !is_worktree_clean(source_dir).unwrap_or(true) {
                let stash_out = Command::new("git")
                    .args(["stash", "push", "-u", "-m", "tasuke-worktree-handoff"])
                    .current_dir(source_dir)
                    .output()
                    .map_err(|e| format!("stashing changes before worktree handoff: {e}"))?;
                if !stash_out.status.success() {
                    let err = String::from_utf8_lossy(&stash_out.stderr).trim().to_owned();
                    return Err(format!("failed to stash uncommitted changes: {err}"));
                }
                stashed = true;
            }

            let add_out = Command::new("git")
                .args(["worktree", "add", "-b", &branch_name])
                .arg(&path)
                .arg(&base)
                .current_dir(&repo_root)
                .output();

            let add_out = match add_out {
                Ok(o) if o.status.success() => o,
                Ok(o) => {
                    if stashed {
                        let _ = Command::new("git").args(["stash", "pop"]).current_dir(source_dir).output();
                    }
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                    return Err(format!("git worktree add failed: {err}"));
                }
                Err(e) => {
                    if stashed {
                        let _ = Command::new("git").args(["stash", "pop"]).current_dir(source_dir).output();
                    }
                    return Err(format!("creating git worktree: {e}"));
                }
            };
            let _ = add_out;

            if stashed {
                let pop = Command::new("git").args(["stash", "pop"]).current_dir(&path).output();
                if let Ok(o) = pop
                    && !o.status.success()
                {
                    let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                    // Keep the worktree (the stash remains in git stash list so no work is lost).
                    log::warn!("tasuke: worktree created at {}, but stash pop had conflicts: {err}", path.display());
                }
            }

            Ok(CreatedWorktree {
                repo_root,
                path,
                branch: Some(branch_name),
                base_ref: base,
                base_head,
            })
        }
    }
}

/// True when `path` has no staged, unstaged, or untracked changes.
pub fn is_worktree_clean(path: &Path) -> Result<bool, String> {
    if !path.is_dir() {
        return Ok(true);
    }
    let out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(path)
        .output()
        .map_err(|e| format!("checking git status in {}: {e}", path.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(format!("git status failed: {err}"));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().is_empty())
}

/// Remove a git worktree cleanly. Refuses when dirty unless `force` is true.
pub fn remove_worktree(repo_root: &Path, path: &Path, force: bool) -> Result<(), String> {
    if !force && path.is_dir() && !is_worktree_clean(path)? {
        return Err("Worktree has uncommitted changes. Commit, stash, or discard them before removing.".into());
    }
    let mut cmd = Command::new("git");
    cmd.arg("worktree").arg("remove");
    if force {
        cmd.arg("--force");
    }
    cmd.arg(path).current_dir(repo_root);
    let out = cmd.output().map_err(|e| format!("running git worktree remove: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if !path.exists() {
            let _ = Command::new("git").args(["worktree", "prune"]).current_dir(repo_root).output();
            return Ok(());
        }
        return Err(format!("git worktree remove failed: {err}"));
    }
    let _ = Command::new("git").args(["worktree", "prune"]).current_dir(repo_root).output();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_temp_repo(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tasuke-wt-{label}-{}", random_hex(5)));
        std::fs::create_dir_all(&dir).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(&dir).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-b", "main"]);
        run(&["config", "user.email", "test@sekka.local"]);
        run(&["config", "user.name", "Tasuke Test"]);
        std::fs::write(dir.join("README.md"), "hello\n").unwrap();
        run(&["add", "README.md"]);
        run(&["commit", "-m", "initial"]);
        dir
    }

    #[test]
    fn persistent_worktree_creates_disambiguates_and_checks_cleanliness() {
        let repo = init_temp_repo("persist");
        let data_root = std::env::temp_dir().join(format!("tasuke-wt-data-{}", random_hex(5)));
        let data_dir = DataDir::new(data_root.clone());

        let wt1 = create_persistent(&data_dir, "sekka", &repo, None, "Fix sidebar chips", None, false).unwrap();
        assert_eq!(wt1.branch.as_deref(), Some("tasuke/fix-sidebar-chips"));
        assert!(wt1.path.is_dir());
        assert!(is_managed_worktree(&data_dir, &wt1.path));
        assert!(is_worktree_clean(&wt1.path).unwrap());

        // Second auto worktree with same slug disambiguates both directory and branch with -2.
        let wt2 = create_persistent(&data_dir, "sekka", &repo, None, "Fix sidebar chips", None, false).unwrap();
        assert_eq!(wt2.branch.as_deref(), Some("tasuke/fix-sidebar-chips-2"));
        assert_ne!(wt1.path, wt2.path);
        assert!(wt2.path.is_dir());

        // Dirty worktree refuses non-force removal.
        std::fs::write(wt1.path.join("dirty.txt"), "wip\n").unwrap();
        assert!(!is_worktree_clean(&wt1.path).unwrap());
        assert!(remove_worktree(&repo, &wt1.path, false).is_err());

        // Clean worktree removes cleanly.
        remove_worktree(&repo, &wt2.path, false).unwrap();
        assert!(!wt2.path.exists());

        // Force removal cleans up dirty worktree.
        remove_worktree(&repo, &wt1.path, true).unwrap();
        assert!(!wt1.path.exists());

        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&data_root);
    }

    #[test]
    fn carry_changes_moves_uncommitted_files_into_new_worktree() {
        let repo = init_temp_repo("carry");
        let data_root = std::env::temp_dir().join(format!("tasuke-wt-carry-{}", random_hex(5)));
        let data_dir = DataDir::new(data_root.clone());

        std::fs::write(repo.join("README.md"), "modified\n").unwrap();
        std::fs::write(repo.join("new.txt"), "untracked\n").unwrap();

        let wt = create_persistent(&data_dir, "sekka", &repo, Some("feat/carry"), "carry", Some("main"), true).unwrap();
        assert_eq!(wt.branch.as_deref(), Some("feat/carry"));
        assert_eq!(std::fs::read_to_string(wt.path.join("README.md")).unwrap(), "modified\n");
        assert_eq!(std::fs::read_to_string(wt.path.join("new.txt")).unwrap(), "untracked\n");
        assert!(is_worktree_clean(&repo).unwrap());

        remove_worktree(&repo, &wt.path, true).unwrap();
        let _ = std::fs::remove_dir_all(&repo);
        let _ = std::fs::remove_dir_all(&data_root);
    }

    #[test]
    fn rejects_invalid_branch_names() {
        let repo = init_temp_repo("invalid-branch");
        assert!(validate_branch_name(&repo, "feat/good-name").is_ok());
        assert!(validate_branch_name(&repo, "bad name").is_err());
        assert!(validate_branch_name(&repo, "..bad").is_err());
        assert!(validate_branch_name(&repo, "-leading-dash").is_err());
        let _ = std::fs::remove_dir_all(&repo);
    }
}
