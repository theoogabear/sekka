//! Antigravity-style Projects for Tasuke: named workspaces grouping one or more
//! code repositories/directories so sessions automatically know relevant paths,
//! git branches, top-level files, and project-scoped memories.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::ids::Timestamp;
use crate::options::home_dir;

/// Maximum characters emitted by [`project_context_block`].
const MAX_PROJECT_BLOCK_CHARS: usize = 1600;
/// Maximum characters of a project's description in it.
const MAX_ABOUT_CHARS: usize = 600;

/// A named project stored in `memory.db` (`projects` table).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    /// Normalized slug (e.g. `"sekka"`, `"wow-quest-pilot"`).
    pub id: String,
    /// Human display name (e.g. `"Sekka"`, `"WoW Quest Pilot"`).
    pub name: String,
    /// One or more workspace / repository root directories.
    #[serde(default)]
    pub paths: Vec<PathBuf>,
    /// Optional concise summary of what this project is about.
    #[serde(default)]
    pub description: String,
    /// The person's standing instructions for every conversation in it, at
    /// most [`tasuke_models::prompt::MAX_PROJECT_INSTRUCTIONS_CHARS`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    pub created: Timestamp,
    pub updated: Timestamp,
}

impl Project {
    /// Configured workspace root (`paths[0]`), whether or not it currently
    /// exists on disk.
    pub fn workspace_root(&self) -> Option<&Path> {
        self.paths.first().map(PathBuf::as_path)
    }

    /// Workspace root directory (`paths[0]`) when it exists on disk.
    ///
    /// Never silently falls through to a tracked folder (`paths[1..]`) when the
    /// workspace root is missing.
    pub fn primary_dir(&self) -> Option<&Path> {
        self.workspace_root().filter(|p| p.is_dir())
    }

    /// True when a workspace root is configured (`paths[0]`) but is currently
    /// missing from disk.
    pub fn workspace_root_missing(&self) -> bool {
        self.workspace_root().is_some_and(|p| !p.is_dir())
    }

    /// Extra tracked folders (`paths[1..]`) scoped to this project.
    pub fn tracked_folders(&self) -> &[PathBuf] {
        self.paths.get(1..).unwrap_or(&[])
    }
}

/// Normalize a user/model project identifier into a safe slug (`a-z0-9-_`).
pub fn normalize_project_id(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
            last_dash = false;
        } else if (c == '-' || c.is_whitespace() || c == '/' || c == '.') && !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Expand leading `~` or `~/` in a project directory path cleanly.
pub fn expand_project_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(trimmed)
}

/// Resolve the git directory for `root`, handling both standard `.git/`
/// directories and worktree `.git` pointer files (`gitdir: ...`).
pub(crate) fn resolve_git_dir(root: &Path) -> Option<PathBuf> {
    let dot_git = root.join(".git");
    if dot_git.is_dir() {
        Some(dot_git)
    } else if dot_git.is_file() {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let target = raw.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
        Some(if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            root.join(target)
        })
    } else {
        None
    }
}

/// Resolve the shared common git directory for `gitdir`, following a worktree
/// `commondir` pointer file when present.
pub(crate) fn resolve_git_common_dir(gitdir: &Path) -> PathBuf {
    let commondir = gitdir.join("commondir");
    if let Ok(raw) = std::fs::read_to_string(&commondir)
        && let Some(target) = raw.lines().next().map(str::trim).filter(|s| !s.is_empty())
    {
        return if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            gitdir.join(target)
        };
    }
    gitdir.to_path_buf()
}

/// Read the active git branch or short commit hash from `.git/HEAD` (supports
/// both standard repositories and git worktrees where `.git` is a `gitdir:`
/// pointer file). Pure filesystem read: zero subprocess overhead.
pub fn inspect_git_branch(root: &Path) -> Option<String> {
    let head_path = resolve_git_dir(root)?.join("HEAD");
    let head = std::fs::read_to_string(head_path).ok()?;
    let line = head.lines().next()?.trim();
    if let Some(branch) = line.strip_prefix("ref: refs/heads/") {
        Some(branch.to_owned())
    } else if let Some(refname) = line.strip_prefix("ref: ") {
        Some(refname.to_owned())
    } else if line.len() >= 7 && line.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(format!("detached@{}", &line[..8.min(line.len())]))
    } else {
        None
    }
}

/// Parse an `owner/repo` slug from a git remote URL (SSH, HTTPS, or `ssh://`).
pub(crate) fn parse_git_remote_slug(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed).trim_end_matches('/');
    let path = if let Some(rest) = trimmed.strip_prefix("https://").or_else(|| trimmed.strip_prefix("http://")) {
        rest.split_once('/')?.1
    } else if let Some(rest) = trimmed.strip_prefix("ssh://") {
        rest.split_once('/')?.1
    } else if let Some((_, rest)) = trimmed.split_once(':') {
        rest
    } else {
        return None;
    };
    let mut parts = path.trim_start_matches('/').split('/').filter(|s| !s.is_empty());
    let owner = parts.next()?;
    let repo = parts.next()?;
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Read the `owner/repo` slug of the repository's `origin` remote (or first
/// configured remote) directly from `.git/config` (including worktree
/// `commondir`). Pure filesystem read: zero subprocess overhead.
pub fn inspect_git_repo_slug(root: &Path) -> Option<String> {
    let gitdir = resolve_git_dir(root)?;
    let config_path = if gitdir.join("config").is_file() {
        gitdir.join("config")
    } else {
        let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
        let target = common.lines().next()?.trim();
        let common_dir = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            gitdir.join(target)
        };
        common_dir.join("config")
    };
    let raw = std::fs::read_to_string(config_path).ok()?;
    let mut section = String::new();
    let mut origin_url: Option<String> = None;
    let mut first_remote_url: Option<String> = None;
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = rest.trim().to_owned();
            continue;
        }
        if let Some(remote_name) = section.strip_prefix("remote \"").and_then(|s| s.strip_suffix('"'))
            && let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            let value = value.trim().to_owned();
            if remote_name == "origin" {
                origin_url = Some(value);
                break;
            } else if first_remote_url.is_none() {
                first_remote_url = Some(value);
            }
        }
    }
    origin_url.or(first_remote_url).and_then(|u| parse_git_remote_slug(&u))
}

/// Build a concise, low-token system-prompt block describing the active
/// session's project, active working directory (or worktree), and any tracked
/// folders. Detailed repository/branch/worktree inspection is pull-based via
/// `list_projects` and `list_worktrees`.
pub fn project_context_line(
    project: &Project,
    active_cwd: Option<&Path>,
    worktree_branch: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    let cwd = active_cwd.or_else(|| project.primary_dir());
    let mut head = format!("Project: {} (id: {}).", project.name, project.id);
    if let Some(dir) = cwd {
        head.push_str(&format!(" cwd: {}", dir.display()));
        if let Some(br) = worktree_branch.filter(|b| !b.trim().is_empty()) {
            head.push_str(&format!(" [worktree: {br}]"));
        } else if let Some(br) = inspect_git_branch(dir) {
            head.push_str(&format!(" [git: {br}]"));
        }
    } else if let Some(root) = project.workspace_root() {
        head.push_str(&format!(" Workspace root missing: {}", root.display()));
    }
    lines.push(head);
    if !project.description.trim().is_empty() {
        // Clipped here: a line too long for the block would be left out whole.
        let about = project.description.trim();
        let mut clipped: String = about.chars().take(MAX_ABOUT_CHARS).collect();
        if clipped.len() < about.len() {
            clipped.push('…');
        }
        lines.push(format!("About: {clipped}"));
    }
    let tracked = project.tracked_folders();
    if !tracked.is_empty() {
        let joined: Vec<String> = tracked
            .iter()
            .map(|p| {
                if p.is_dir() {
                    p.display().to_string()
                } else {
                    format!("{} (missing)", p.display())
                }
            })
            .collect();
        lines.push(format!("Tracked folders: {}", joined.join(", ")));
    }
    lines.push("Use list_projects or list_worktrees for repository, branch, or worktree details.".to_owned());

    let mut out = String::new();
    for line in lines {
        if out.len() + line.len() + 1 > MAX_PROJECT_BLOCK_CHARS {
            break;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&line);
    }
    out
}

/// Concise system-prompt block for `project` using its workspace root.
pub fn project_context_block(project: &Project) -> String {
    project_context_line(project, None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_slugs_and_inspect_git_and_worktrees() {
        assert_eq!(normalize_project_id("WoW Quest Pilot!"), "wow-quest-pilot");
        assert_eq!(normalize_project_id("  sekka/main  "), "sekka-main");
        assert_eq!(normalize_project_id("my_app_2"), "my_app_2");

        let dir = std::env::temp_dir().join(format!("tasuke-proj-test-{}", crate::ids::random_hex(4)));
        let repo = dir.join("my-repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(repo.join("target")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/projects\n").unwrap();
        std::fs::write(
            repo.join(".git/config"),
            "[remote \"origin\"]\n\turl = git@github.com:theoogabear/sekka.git\n",
        )
        .unwrap();
        std::fs::write(repo.join("AGENTS.md"), "# Guide\n").unwrap();
        std::fs::write(repo.join("Cargo.toml"), "[package]\n").unwrap();

        assert_eq!(inspect_git_branch(&repo).as_deref(), Some("feat/projects"));
        assert_eq!(inspect_git_repo_slug(&repo).as_deref(), Some("theoogabear/sekka"));
        assert_eq!(
            parse_git_remote_slug("https://github.com/bitemyapp/sekka.git").as_deref(),
            Some("bitemyapp/sekka")
        );
        assert_eq!(
            parse_git_remote_slug("ssh://git@github.com/theoogabear/sekka").as_deref(),
            Some("theoogabear/sekka")
        );

        // Worktree `.git` pointer file works too (including commondir for config).
        let wt = dir.join("my-wt");
        let gitdir = dir.join("wt-gitdir");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/worktree-branch\n").unwrap();
        std::fs::write(gitdir.join("commondir"), format!("{}\n", repo.join(".git").display())).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
        assert_eq!(inspect_git_branch(&wt).as_deref(), Some("worktree-branch"));
        assert_eq!(inspect_git_repo_slug(&wt).as_deref(), Some("theoogabear/sekka"));

        let tracked = dir.join("extra-docs");
        std::fs::create_dir_all(&tracked).unwrap();
        let proj = Project {
            id: "my-repo".into(),
            name: "My Repo".into(),
            paths: vec![repo.clone(), tracked.clone()],
            description: "Sample project".into(),
            instructions: String::new(),
            created: Timestamp(1),
            updated: Timestamp(1),
        };
        assert_eq!(proj.workspace_root(), Some(repo.as_path()));
        assert_eq!(proj.primary_dir(), Some(repo.as_path()));
        assert_eq!(proj.tracked_folders(), std::slice::from_ref(&tracked));
        assert!(!proj.workspace_root_missing());

        let block = project_context_block(&proj);
        assert!(block.contains("Project: My Repo (id: my-repo)."), "{block}");
        assert!(block.contains("[git: feat/projects]"), "{block}");
        assert!(block.contains(&tracked.display().to_string()), "{block}");
        assert!(block.contains("list_projects"), "{block}");

        // Worktree override shows active worktree cwd + branch cleanly.
        let wordy = Project { description: "é".repeat(5000), ..proj.clone() };
        let wordy = project_context_block(&wordy);
        assert!(wordy.contains("éé…") && wordy.contains("Tracked folders: "), "{wordy}");

        let wt_block = project_context_line(&proj, Some(&wt), Some("worktree-branch"));
        assert!(wt_block.contains(&wt.display().to_string()), "{wt_block}");
        assert!(wt_block.contains("[worktree: worktree-branch]"), "{wt_block}");

        // Missing workspace root never silently falls through to a tracked folder.
        let missing_proj = Project {
            id: "missing-root".into(),
            name: "Missing Root".into(),
            paths: vec![dir.join("does-not-exist"), tracked.clone()],
            description: String::new(),
            instructions: String::new(),
            created: Timestamp(1),
            updated: Timestamp(1),
        };
        assert!(missing_proj.workspace_root_missing());
        assert_eq!(missing_proj.primary_dir(), None);
        let missing_block = project_context_block(&missing_proj);
        assert!(missing_block.contains("Workspace root missing:"), "{missing_block}");

        std::fs::remove_dir_all(dir).unwrap();
    }
}
