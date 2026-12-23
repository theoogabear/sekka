//! What a checkout has changed, file by file, for reviewing an agent's work:
//! against the last commit, or against where its branch left its base.
//! Only reads; takes no locks.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Lines of one file's diff kept, and the largest untracked file read.
const FILE_LINES: usize = 1500;
const UNTRACKED_BYTES: u64 = 512 * 1024;
/// Files listed. A build's output left unignored can be tens of thousands.
const FILES: usize = 400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Against the last commit, with files git doesn't track yet.
    #[default]
    Uncommitted,
    /// All that and the branch's own commits.
    Branch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    /// Where it was, when it moved.
    pub from: Option<String>,
    pub kind: Kind,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    /// Its hunks, each under its `@@` line.
    pub diff: String,
    /// Lines left out of `diff`.
    pub cut: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub root: PathBuf,
    pub branch: Option<String>,
    /// The branch this one is compared with; `None` on that branch itself.
    pub base: Option<String>,
    pub files: Vec<FileChange>,
    /// Files changed but not listed.
    pub more: usize,
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git couldn't be run: {e}"))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr);
        return Err(why.lines().next().unwrap_or("git failed").trim_start_matches("fatal: ").to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The changes in the checkout holding `dir`. `base` is the branch it was
/// made from, when known; else the repository's default branch is used.
pub fn read(dir: &Path, scope: Scope, base: Option<&str>) -> Result<Changes, String> {
    let root = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"])?.trim_end_matches('\n'));
    let branch = git(&root, &["symbolic-ref", "--short", "-q", "HEAD"]).ok().map(|b| b.trim().to_owned());
    let base = base_branch(&root, base).filter(|b| Some(b) != branch.as_ref());
    let head = match git(&root, &["rev-parse", "--verify", "-q", "HEAD"]) {
        Ok(h) => h.trim().to_owned(),
        // Nothing committed yet: everything is new.
        Err(_) => git(&root, &["hash-object", "-t", "tree", "/dev/null"])?.trim().to_owned(),
    };
    let from = match (scope, &base) {
        (Scope::Branch, Some(b)) => git(&root, &["merge-base", b, "HEAD"])?.trim().to_owned(),
        _ => head,
    };
    let text = git(
        &root,
        &[
            "-c",
            "core.quotepath=false",
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--find-renames",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &from,
            "--",
        ],
    )?;
    let mut files = parse(&text);
    let mut more = files.len().saturating_sub(FILES);
    files.truncate(FILES);
    for path in git(&root, &["ls-files", "--others", "--exclude-standard", "-z"])?.split('\0').filter(|p| !p.is_empty())
    {
        if files.len() < FILES {
            files.push(untracked(&root, path));
        } else {
            more += 1;
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(Changes { root, branch, base, files, more })
}

fn base_branch(root: &Path, given: Option<&str>) -> Option<String> {
    let exists = |b: &str| git(root, &["rev-parse", "--verify", "-q", &format!("{b}^{{commit}}")]).is_ok();
    // A leading dash would be read as an option.
    if let Some(b) = given.map(str::trim).filter(|b| !b.is_empty() && !b.starts_with('-') && exists(b)) {
        return Some(b.to_owned());
    }
    if let Ok(b) = git(root, &["symbolic-ref", "--short", "-q", "refs/remotes/origin/HEAD"]) {
        let b = b.trim();
        let local = b.strip_prefix("origin/").unwrap_or(b);
        if exists(local) {
            return Some(local.to_owned());
        }
        if exists(b) {
            return Some(b.to_owned());
        }
    }
    ["main", "master"].into_iter().find(|b| exists(b)).map(str::to_owned)
}

fn untracked(root: &Path, path: &str) -> FileChange {
    let mut f = FileChange {
        path: path.to_owned(),
        from: None,
        kind: Kind::Added,
        added: 0,
        removed: 0,
        binary: true,
        diff: String::new(),
        cut: 0,
    };
    let full = root.join(path);
    // Not through a link: it's the link that's new, not what it points at.
    let small = std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file() && m.len() <= UNTRACKED_BYTES);
    let Some(text) = small.then(|| std::fs::read(&full).ok()).flatten().and_then(|b| String::from_utf8(b).ok()) else {
        return f;
    };
    if text.contains('\0') {
        return f;
    }
    f.binary = false;
    f.added = text.lines().count();
    if f.added > 0 {
        f.diff = format!("@@ -0,0 +1,{} @@", f.added);
        for l in text.lines().take(FILE_LINES) {
            f.diff.push_str("\n+");
            f.diff.push_str(l);
        }
        f.cut = f.added.saturating_sub(FILE_LINES);
    }
    f
}

/// A path as git's headers write it: in quotes when it holds a control character.
fn name(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\t').trim_matches('"');
    if raw == "/dev/null" { None } else { Some(raw.strip_prefix(prefix).unwrap_or(raw).to_owned()) }
}

fn parse(text: &str) -> Vec<FileChange> {
    let mut out: Vec<FileChange> = Vec::new();
    let mut in_hunks = false;
    let mut kept = 0;
    for line in text.lines() {
        // Every line inside a hunk starts with ' ', '+', '-' or '\'.
        if let Some(names) = line.strip_prefix("diff --git ") {
            // "a/X b/X": the headers below correct it when it was renamed.
            let half = names.len().saturating_sub(1) / 2;
            let path = names.get(half + 1..).and_then(|n| name(n, "b/")).unwrap_or_default();
            out.push(FileChange {
                path,
                from: None,
                kind: Kind::Modified,
                added: 0,
                removed: 0,
                binary: false,
                diff: String::new(),
                cut: 0,
            });
            (in_hunks, kept) = (false, 0);
            continue;
        }
        let Some(f) = out.last_mut() else { continue };
        if !in_hunks && !line.starts_with("@@") {
            if line.starts_with("new file") {
                f.kind = Kind::Added;
            } else if line.starts_with("deleted file") {
                f.kind = Kind::Deleted;
            } else if let Some(p) = line.strip_prefix("rename from ") {
                (f.kind, f.from) = (Kind::Renamed, name(p, ""));
            } else if let Some(p) = line.strip_prefix("rename to ") {
                f.path = name(p, "").unwrap_or_default();
            } else if line.starts_with("Binary files ") {
                f.binary = true;
            } else if let Some(p) = line.strip_prefix("--- ").and_then(|p| name(p, "a/")) {
                if f.from.is_none() {
                    f.path = p;
                }
            } else if let Some(p) = line.strip_prefix("+++ ").and_then(|p| name(p, "b/")) {
                f.path = p;
            }
            continue;
        }
        in_hunks = true;
        match line.as_bytes().first() {
            Some(b'+') => f.added += 1,
            Some(b'-') => f.removed += 1,
            _ => {}
        }
        if kept == FILE_LINES {
            f.cut += 1;
            continue;
        }
        if kept > 0 {
            f.diff.push('\n');
        }
        f.diff.push_str(line);
        kept += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) {
        let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
        all.extend(args);
        git(dir, &all).unwrap_or_else(|e| panic!("git {args:?}: {e}"));
    }

    fn repo(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tasuke-changes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        run(&d, &["init", "-q", "-b", "main"]);
        d
    }

    fn brief(c: &Changes) -> Vec<(&str, Kind, usize, usize)> {
        c.files.iter().map(|f| (f.path.as_str(), f.kind, f.added, f.removed)).collect()
    }

    #[test]
    fn uncommitted_and_whole_branch() {
        let d = repo("scopes");
        std::fs::write(d.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(d.join("old name.txt"), "stay\nthe\nsame\nplease\n").unwrap();
        std::fs::write(d.join("gone.txt"), "x\n").unwrap();
        run(&d, &["add", "."]);
        run(&d, &["commit", "-qm", "first"]);
        run(&d, &["switch", "-qc", "work"]);
        std::fs::write(d.join("b.txt"), "committed\n").unwrap();
        run(&d, &["add", "."]);
        run(&d, &["commit", "-qm", "second"]);

        // A removed line that looks like a header.
        std::fs::write(d.join("a.txt"), "one\n-- 2\nthree\n").unwrap();
        run(&d, &["mv", "old name.txt", "new name.txt"]);
        run(&d, &["rm", "-q", "gone.txt"]);
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("sub/new.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        std::fs::write(d.join("pic.bin"), [0u8, 159, 146]).unwrap();

        let c = read(&d.join("sub"), Scope::Uncommitted, None).unwrap();
        assert_eq!((c.branch.as_deref(), c.base.as_deref()), (Some("work"), Some("main")));
        assert_eq!(
            brief(&c),
            [
                ("a.txt", Kind::Modified, 1, 1),
                ("gone.txt", Kind::Deleted, 0, 1),
                ("new name.txt", Kind::Renamed, 0, 0),
                ("pic.bin", Kind::Added, 0, 0),
                ("sub/new.rs", Kind::Added, 2, 0),
            ]
        );
        assert_eq!(c.files[0].diff, "@@ -1,3 +1,3 @@\n one\n-two\n+-- 2\n three");
        assert_eq!(c.files[2].from.as_deref(), Some("old name.txt"));
        assert!(c.files[3].binary);
        assert_eq!(c.files[4].diff, "@@ -0,0 +1,2 @@\n+fn a() {}\n+fn b() {}");

        let whole = read(&d, Scope::Branch, None).unwrap();
        assert!(brief(&whole).contains(&("b.txt", Kind::Added, 1, 0)));
        assert_eq!(whole.files.len(), 6);

        // Then a line that reads like one of the header's is taken away.
        run(&d, &["add", "."]);
        run(&d, &["commit", "-qm", "third"]);
        std::fs::write(d.join("a.txt"), "one\nthree\n").unwrap();
        let c = read(&d, Scope::Uncommitted, None).unwrap();
        assert_eq!(brief(&c), [("a.txt", Kind::Modified, 0, 1)]);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn nothing_committed_no_base_and_no_repository() {
        let d = repo("empty");
        std::fs::write(d.join("a.txt"), "x\n").unwrap();
        run(&d, &["add", "."]);
        let c = read(&d, Scope::Branch, Some("--output=/tmp/x")).unwrap();
        assert_eq!((brief(&c), &c.base), (vec![("a.txt", Kind::Added, 1, 0)], &None));
        std::fs::remove_dir_all(&d).unwrap();
        std::fs::create_dir_all(&d).unwrap();
        assert!(read(&d, Scope::Uncommitted, None).unwrap_err().contains("not a git repository"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn long_files_are_cut_but_counted() {
        let d = repo("long");
        std::fs::write(d.join("a.txt"), "x\n".repeat(FILE_LINES + 10)).unwrap();
        let f = read(&d, Scope::Uncommitted, None).unwrap().files.remove(0);
        assert_eq!((f.added, f.cut), (FILE_LINES + 10, 10));
        run(&d, &["add", "."]);
        let f = read(&d, Scope::Uncommitted, None).unwrap().files.remove(0);
        assert_eq!((f.added, f.cut), (FILE_LINES + 10, 11), "the @@ line counts too");
        std::fs::remove_dir_all(d).unwrap();
    }
}
