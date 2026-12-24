//! Standing instructions for a project: the person's own, kept with the
//! project, and the repository's (`AGENTS.md` or `CLAUDE.md`), read from where
//! the turn works. The vendors' own agents read the repository's by
//! themselves, so only Tasuke's loop is given those.

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::ids::Tokens;
use crate::projects::Project;

/// The repository's shared instructions: the first of these that's there.
const SHARED: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];
/// The person's own for a checkout, kept out of git.
const LOCAL: &str = "AGENTS.local.md";

/// The most of a repository's instructions sent, whatever the model holds.
const MOST_REPO_CHARS: usize = 32_000;
/// The least, so that a small model still gets the start of them.
const LEAST_REPO_CHARS: usize = 2_000;
/// The most read from one file.
const MOST_BYTES: u64 = 256 * 1024;

/// The person's instructions for `project`, as the model is told them.
pub(crate) fn project_block(project: &Project) -> String {
    let words = project.instructions.trim();
    if words.is_empty() {
        return String::new();
    }
    format!("The person's instructions for this project. Follow them in every conversation about it:\n{words}")
}

/// Tells one set of a project's instructions from another, across restarts:
/// an agent that is told them only when its session starts needs a new one
/// when they change. None when there are none.
pub(crate) fn fingerprint(project: Option<&Project>) -> Option<String> {
    let words = project.map(|p| p.instructions.trim()).filter(|w| !w.is_empty())?;
    // FNV-1a: the standard library's hasher may change between releases.
    let hash = words.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    Some(format!("{hash:016x}"))
}

/// The repository's instructions for a turn that works in `cwd` on a project
/// whose root is `root`, cut to a tenth of a context of `context` tokens.
pub(crate) fn repo_block(cwd: Option<&Path>, root: Option<&Path>, context: Tokens) -> String {
    let Some(dir) = cwd.or(root) else { return String::new() };
    // A worktree has no copy of a file git ignores: the project's root has it.
    let local = find(dir, &[LOCAL]).or_else(|| find(root?, &[LOCAL]));
    let files: Vec<(PathBuf, String)> = find(dir, &SHARED).into_iter().chain(local).collect();

    // About three characters a token.
    let mut left = (context.0 as usize / 10 * 3).clamp(LEAST_REPO_CHARS, MOST_REPO_CHARS);
    let mut parts = Vec::new();
    for (path, words) in files {
        let path = path.display();
        let kept: String = words.chars().take(left).collect();
        left -= kept.chars().count();
        let mut part = format!(
            "The instructions kept with this code, from {path}. Follow them when working on it; what the person says, \
             here or in their own instructions, comes first."
        );
        if !kept.is_empty() {
            part.push('\n');
            part.push_str(&kept);
        }
        if kept.len() < words.len() {
            part.push_str(&format!("\n[Cut short to save room. Read the rest in {path} before changing anything.]"));
        }
        parts.push(part);
    }
    parts.join("\n\n")
}

/// The first of `names` in `dir` with something in it.
fn find(dir: &Path, names: &[&str]) -> Option<(PathBuf, String)> {
    let dir = dir.canonicalize().ok()?;
    names.iter().find_map(|name| {
        let path = dir.join(name);
        // A repository may be anyone's: a link in it mustn't send some other
        // file of the person's to a model.
        let real = path.canonicalize().ok().filter(|p| p.starts_with(&dir) && p.is_file())?;
        let mut bytes = Vec::new();
        std::fs::File::open(real).ok()?.take(MOST_BYTES).read_to_end(&mut bytes).ok()?;
        let words = String::from_utf8_lossy(&bytes).trim().to_owned();
        (!words.is_empty()).then_some((path, words))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMY: Tokens = Tokens(200_000);

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let dir = std::env::temp_dir().join(format!("tasuke-instructions-{}", crate::ids::random_hex(6)));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir.canonicalize().unwrap())
        }

        fn write(&self, name: &str, words: &str) {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, words).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn agents_md_comes_before_claude_md() {
        let d = Dir::new();
        assert_eq!(repo_block(Some(&d.0), None, ROOMY), "");
        d.write("CLAUDE.md", "Use tabs.");
        assert!(repo_block(Some(&d.0), None, ROOMY).ends_with("\nUse tabs."));
        d.write("AGENTS.md", "  \n");
        assert!(repo_block(Some(&d.0), None, ROOMY).ends_with("\nUse tabs."), "an empty file says nothing");
        d.write("AGENTS.md", "Use spaces.");
        let block = repo_block(Some(&d.0), None, ROOMY);
        assert!(block.contains("AGENTS.md") && block.ends_with("\nUse spaces.") && !block.contains("Use tabs."));
    }

    #[test]
    fn a_worktree_has_its_own_and_the_roots_local_one() {
        let d = Dir::new();
        d.write("root/AGENTS.md", "On main.");
        d.write("root/AGENTS.local.md", "Mine alone.");
        d.write("tree/AGENTS.md", "On the branch.");
        let (root, tree) = (d.0.join("root"), d.0.join("tree"));
        let block = repo_block(Some(&tree), Some(&root), ROOMY);
        assert!(block.contains("On the branch.") && block.contains("Mine alone.") && !block.contains("On main."));
        d.write("tree/AGENTS.local.md", "For this tree.");
        let block = repo_block(Some(&tree), Some(&root), ROOMY);
        assert!(block.contains("For this tree.") && !block.contains("Mine alone."));
        // Without a folder of its own, a turn works at the root.
        assert!(repo_block(None, Some(&root), ROOMY).contains("On main."));
    }

    #[test]
    fn long_ones_are_cut_to_the_context_and_say_so() {
        let d = Dir::new();
        d.write("AGENTS.md", &"é".repeat(50_000));
        d.write("AGENTS.local.md", "Mine alone.");
        let sent = |context| repo_block(Some(&d.0), None, Tokens(context)).matches('é').count();
        assert_eq!((sent(4_000), sent(32_768), sent(1_000_000)), (2_000, 9_828, 32_000));
        let block = repo_block(Some(&d.0), None, ROOMY);
        assert_eq!(block.matches("[Cut short").count(), 2, "one with no room left is still pointed to");
        assert!(block.contains(&format!("Read the rest in {}", d.0.join("AGENTS.local.md").display())));
    }

    #[test]
    fn a_link_out_of_the_repository_is_not_followed() {
        let d = Dir::new();
        d.write("secret", "hunter2");
        d.write("repo/docs/guide.md", "Use spaces.");
        let repo = d.0.join("repo");
        std::os::unix::fs::symlink(d.0.join("secret"), repo.join("AGENTS.md")).unwrap();
        assert_eq!(repo_block(Some(&repo), None, ROOMY), "");
        std::os::unix::fs::symlink("docs/guide.md", repo.join("CLAUDE.md")).unwrap();
        assert!(repo_block(Some(&repo), None, ROOMY).ends_with("\nUse spaces."));
    }
}
