//! What a conversation's checkout has changed, for reading before it's
//! kept: every file's diff in one page (`Page::Changes`).

use std::collections::HashSet;
use std::path::PathBuf;

use aizome_kit::prelude::*;

use crate::app::{ConvId, Msg, Page, Tasuke};

/// Lines opened at first: a small change is all there, a large one starts
/// as a list.
const OPEN_LINES: usize = 400;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Scope {
    #[default]
    Uncommitted,
    /// Those and the branch's own commits.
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
    pub from: Option<String>,
    pub kind: Kind,
    pub added: usize,
    pub removed: usize,
    pub binary: bool,
    pub diff: String,
    /// Lines left out of `diff`.
    pub cut: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub branch: Option<String>,
    /// What the branch is compared with; `None` on that branch itself.
    pub base: Option<String>,
    pub files: Vec<FileChange>,
    /// Files changed but not listed.
    pub more: usize,
}

impl Changes {
    pub fn totals(&self) -> (usize, usize) {
        self.files.iter().fold((0, 0), |(a, r), f| (a + f.added, r + f.removed))
    }
}

#[derive(Clone, Debug, Default)]
pub struct Review {
    pub conversation: Option<ConvId>,
    pub scope: Scope,
    pub loading: bool,
    pub changes: Option<Changes>,
    pub error: Option<String>,
    /// The files whose diffs show, by path.
    pub open: HashSet<String>,
    /// Which read is awaited: an earlier one that comes late is dropped.
    read: u64,
}

impl Tasuke {
    /// The checkout a conversation works in, and the branch it was made from.
    pub fn checkout(&self, id: ConvId) -> Option<(PathBuf, Option<String>)> {
        let c = self.conversation(id).filter(|c| !c.is_remote())?;
        if let Some(wt) = &c.worktree {
            return Some((wt.path.clone(), wt.base_branch.clone()));
        }
        let project = self.projects.iter().find(|p| Some(&p.id) == c.project.as_ref())?;
        let root = project.paths.first().filter(|f| f.exists && f.git_branch.is_some())?;
        Some((PathBuf::from(&root.path), None))
    }

    pub(crate) fn enter_changes(&mut self, id: ConvId, cx: &mut Cx<Msg>) {
        if self.checkout(id).is_none() {
            return;
        }
        if self.review.conversation != Some(id) {
            let read = self.review.read;
            self.review = Review { conversation: Some(id), read, ..Review::default() };
        }
        self.enter_page(Page::Changes);
        self.read_changes(cx);
    }

    pub(crate) fn read_changes(&mut self, cx: &mut Cx<Msg>) {
        let Some((dir, base)) = self.review.conversation.and_then(|id| self.checkout(id)) else { return };
        self.review.read += 1;
        self.review.loading = true;
        let (read, scope) = (self.review.read, self.review.scope);
        if self.backend_is_fixture() {
            let changes = crate::fixture::changes(scope);
            self.changes_read(read, Ok(changes));
            return;
        }
        #[cfg(feature = "live")]
        cx.spawn(move || Msg::ChangesRead(read, Box::new(crate::live::changes(&dir, scope, base.as_deref()))));
        #[cfg(not(feature = "live"))]
        let _ = (dir, base, cx);
    }

    pub(crate) fn changes_read(&mut self, read: u64, result: Result<Changes, String>) {
        let r = &mut self.review;
        if read != r.read {
            return;
        }
        r.loading = false;
        match result {
            Ok(c) => {
                if r.changes.is_none() {
                    let mut lines = 0;
                    for f in &c.files {
                        lines += f.diff.lines().count();
                        if lines > OPEN_LINES {
                            break;
                        }
                        r.open.insert(f.path.clone());
                    }
                }
                (r.changes, r.error) = (Some(c), None);
            }
            Err(e) => (r.changes, r.error) = (None, Some(e)),
        }
    }

    pub(crate) fn changes_scope(&mut self, scope: Scope, cx: &mut Cx<Msg>) {
        self.review.scope = scope;
        self.read_changes(cx);
    }

    pub(crate) fn changes_toggle(&mut self, path: Option<String>) {
        let r = &mut self.review;
        match path {
            Some(p) => {
                if !r.open.remove(&p) {
                    r.open.insert(p);
                }
            }
            None => {
                let all: HashSet<String> =
                    r.changes.iter().flat_map(|c| &c.files).map(|f| f.path.clone()).collect();
                r.open = if all.is_subset(&r.open) { HashSet::new() } else { all };
            }
        }
    }
}
