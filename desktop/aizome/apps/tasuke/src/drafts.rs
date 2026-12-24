//! What's written in a composer and not sent. A conversation nothing was
//! sent in yet is listed under Drafts, one with something said keeps its
//! place and is marked, and both are kept on disk so closing the window
//! loses neither.

use std::time::Duration;

use aizome_kit::prelude::*;

use crate::app::{ConvId, Conversation, Msg, Page, Tasuke};

/// How long after a change the drafts are saved: typing doesn't write a file a key.
const KEEP: Duration = Duration::from_secs(1);

/// What a save goes by: whether the composer on the page changed since.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    id: ConvId,
    version: u64,
    files: usize,
    project: Option<String>,
}

impl Conversation {
    /// Something is written or attached, and not sent.
    pub fn has_draft(&self) -> bool {
        !self.draft_attachments.is_empty() || !self.draft.text().trim().is_empty()
    }

    /// Only a draft: nothing was sent in it yet.
    pub fn is_draft(&self) -> bool {
        self.is_empty() && !self.is_busy() && self.has_draft()
    }

    /// The draft in one line: its first words, else what's attached.
    pub fn draft_line(&self) -> String {
        let text = self.draft.text();
        match text.lines().map(str::trim).find(|l| !l.is_empty()) {
            Some(line) => line.chars().take(120).collect(),
            None => self.draft_attachments.first().map(|a| a.name.clone()).unwrap_or_default(),
        }
    }

    /// Whether the draft has every word of `query`.
    pub(crate) fn draft_has(&self, query: &str) -> bool {
        if !self.has_draft() {
            return false;
        }
        let mut text = self.draft.text().to_lowercase();
        for a in &self.draft_attachments {
            text.push('\n');
            text.push_str(&a.name.to_lowercase());
        }
        query.to_lowercase().split_whitespace().all(|w| text.contains(w))
    }
}

impl Tasuke {
    /// The conversations nothing was sent in yet, the newest first.
    pub fn drafts(&self) -> Vec<&Conversation> {
        let mut v: Vec<&Conversation> = self.conversations.iter().filter(|c| c.is_draft()).collect();
        v.sort_by(|a, b| b.updated.cmp(&a.updated).then(b.id.cmp(&a.id)));
        v
    }

    /// Runs `write` on a conversation's composer. A draft's age is from its first words.
    pub(crate) fn writing(&mut self, id: ConvId, write: impl FnOnce(&mut Conversation)) {
        let now = self.now();
        let Some(c) = self.conversation_mut(id) else { return };
        let fresh = c.is_empty() && !c.has_draft();
        write(c);
        if fresh && c.is_draft() {
            c.updated = now;
        }
    }

    pub(crate) fn discard_draft(&mut self, id: ConvId) {
        let Some(c) = self.conversation_mut(id) else { return };
        for a in c.draft_attachments.iter().filter(|a| a.staged) {
            let _ = std::fs::remove_file(&a.path);
        }
        c.clear_draft();
    }

    /// After every message: save the drafts soon if the page's changed.
    pub(crate) fn watch_drafts(&mut self, cx: &mut Cx<Msg>) {
        if self.backend.is_fixture() {
            return;
        }
        let seen = match self.page {
            Page::Conversation(id) => self.conversation(id).map(|c| Seen {
                id,
                version: c.draft.version(),
                files: c.draft_attachments.len(),
                project: c.project.clone(),
            }),
            _ => None,
        };
        if seen != self.drafts_seen {
            self.drafts_seen = seen;
            if !self.drafts_waiting {
                self.drafts_waiting = true;
                cx.after(KEEP, Msg::KeepDrafts);
            }
        }
    }
}

#[cfg(feature = "live")]
pub use disk::{Kept, read};
#[cfg(feature = "live")]
pub(crate) use disk::session_key;

/// One file a draft in the data folder's `drafts`, named for its conversation.
#[cfg(feature = "live")]
mod disk {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    use aizome_kit::EditorAction;

    use crate::app::{Backend, ChatPermissions, Conversation, RemoteConv, Tasuke};
    use crate::attachments::{Attachment, is_staged, unique_stamp};
    use crate::transcript::Millis;

    /// A draft as it's saved, with what a conversation not started yet was set to.
    #[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    pub struct Kept {
        text: String,
        #[serde(default)]
        attachments: Vec<tasuke_agent::Attachment>,
        /// Set only where nothing was sent yet: a session keeps its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unsent: Option<Unsent>,
    }

    #[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Unsent {
        at: Millis,
        project: Option<String>,
        permissions: ChatPermissions,
        /// A new worktree on sending: its branch and base.
        worktree: Option<(String, String)>,
        /// The machine it's to run on, and its address.
        machine: Option<(String, String)>,
    }

    pub(crate) fn session_key(id: &tasuke_agent::SessionId) -> String {
        format!("s-{id}")
    }

    fn remote_key(machine: &str, session: &str) -> String {
        let name: String = format!("{}-{session}", machine.to_ascii_lowercase())
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
            .collect();
        format!("r-{name}")
    }

    fn folder(data: &tasuke_agent::DataDir) -> PathBuf {
        data.path().join("drafts")
    }

    fn file(dir: &Path, key: &str) -> PathBuf {
        dir.join(format!("{key}.json"))
    }

    /// Every draft saved, by its conversation's key.
    pub fn read(data: &tasuke_agent::DataDir) -> HashMap<String, Kept> {
        let mut found = HashMap::new();
        for e in std::fs::read_dir(folder(data)).into_iter().flatten().flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "json") {
                continue;
            }
            let Some(key) = path.file_stem().and_then(|s| s.to_str()).map(str::to_owned) else { continue };
            match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| {
                serde_json::from_slice(&b).map_err(|e| e.to_string())
            }) {
                Ok(kept) => {
                    found.insert(key, kept);
                }
                Err(e) => log::warn!("reading the draft {}: {e}", path.display()),
            }
        }
        found
    }

    fn write(dir: &Path, key: &str, kept: &Kept) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        // Whole or not at all: a full disk mustn't cost the draft already saved.
        let part = dir.join(format!("{key}.part"));
        std::fs::write(&part, serde_json::to_vec(kept)?)?;
        std::fs::rename(part, file(dir, key))
    }

    impl Conversation {
        fn draft_name(&mut self) -> String {
            if let Some(s) = &self.session {
                return session_key(s.id());
            }
            if let Some(r) = &self.remote
                && let Some(sid) = &r.session_id
            {
                return remote_key(&r.machine, sid);
            }
            self.draft_key.get_or_insert_with(|| format!("n-{}", unique_stamp())).clone()
        }

        fn to_keep(&mut self) -> Option<(String, Kept)> {
            if !self.has_draft() {
                return None;
            }
            let key = self.draft_name();
            let unsent = key.starts_with("n-").then(|| Unsent {
                at: self.updated,
                project: self.project.clone(),
                permissions: self.permissions(),
                worktree: self
                    .pending_worktree
                    .then(|| (self.pending_worktree_branch.clone(), self.pending_worktree_base.clone())),
                machine: self.remote.as_ref().map(|r| (r.machine.clone(), r.address.clone())),
            });
            let attachments = self.draft_attachments.iter().map(Attachment::to_agent).collect();
            Some((key, Kept { text: self.draft.text(), attachments, unsent }))
        }

        /// A saved draft back in the composer, unless something is written there.
        pub(crate) fn take_kept(&mut self, key: String, kept: Kept) {
            if self.has_draft() {
                return;
            }
            let (here, gone): (Vec<_>, Vec<_>) = kept.attachments.iter().cloned().partition(|a| a.path.exists());
            self.draft.perform(EditorAction::Insert(kept.text.clone()));
            self.draft_attachments = here
                .into_iter()
                .map(|a| {
                    let staged = is_staged(&a.path);
                    Attachment { staged, ..Attachment::from_agent(a) }
                })
                .collect();
            if let Some(first) = gone.first() {
                self.draft_notice = Some(match gone.len() {
                    1 => format!("{} was attached here and is gone.", first.name),
                    n => format!("{} and {} more were attached here and are gone.", first.name, n - 1),
                });
            }
            self.draft_kept = Some((key, kept));
        }
    }

    impl Tasuke {
        /// Save what changed among the drafts, and forget the sent and the emptied.
        pub(crate) fn keep_drafts(&mut self) {
            let Backend::Live(env) = &self.backend else { return };
            let dir = folder(&env.data);
            let mut failed = None;
            for c in &mut self.conversations {
                let now = c.to_keep();
                if now == c.draft_kept {
                    continue;
                }
                if let Some((key, kept)) = &now
                    && let Err(e) = write(&dir, key, kept)
                {
                    failed = Some(e);
                    continue;
                }
                if let Some((old, _)) = &c.draft_kept
                    && now.as_ref().is_none_or(|(key, _)| key != old)
                    && let Err(e) = std::fs::remove_file(file(&dir, old))
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    failed = Some(e);
                    continue;
                }
                c.draft_kept = now;
            }
            if let Some(e) = failed {
                self.sidebar_error = Some(format!("Couldn't save a draft: {e}"));
            }
        }

        /// The drafts left once the saved conversations took theirs: ones
        /// never sent, and ones for conversations on other machines, which
        /// wait for those to be listed.
        pub(crate) fn restore_drafts(&mut self, left: HashMap<String, Kept>) {
            for (key, kept) in left {
                if key.starts_with("r-") {
                    self.remote_drafts.insert(key, kept);
                    continue;
                }
                let Some(unsent) = kept.unsent.clone() else {
                    log::warn!("the conversation of the draft {key} is gone");
                    continue;
                };
                if self.conversations.iter().any(|c| c.draft_key.as_deref() == Some(key.as_str())) {
                    continue;
                }
                let p = unsent.permissions;
                let id = self.add_conversation(unsent.at, p.act, p.mode, p.screen, p.clipboard, p.desktop);
                let Some(c) = self.conversation_mut(id) else { continue };
                c.project = unsent.project;
                if let Some((branch, base)) = unsent.worktree {
                    c.pending_worktree = true;
                    c.pending_worktree_branch = branch;
                    c.pending_worktree_base = base;
                }
                c.remote = unsent.machine.map(|(machine, address)| RemoteConv {
                    machine,
                    address,
                    session_id: None,
                    model_label: None,
                    model: None,
                    provider: None,
                    effort: None,
                    transcript_loaded: true,
                    starting: false,
                    loading: false,
                    disconnected: false,
                });
                c.draft_key = Some(key.clone());
                c.take_kept(key, kept);
            }
            self.restore_remote_drafts();
        }

        pub(crate) fn restore_remote_drafts(&mut self) {
            if self.remote_drafts.is_empty() {
                return;
            }
            for c in &mut self.conversations {
                let Some(r) = &c.remote else { continue };
                let Some(key) = r.session_id.as_deref().map(|sid| remote_key(&r.machine, sid)) else { continue };
                if let Some(kept) = self.remote_drafts.remove(&key) {
                    c.take_kept(key, kept);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::app::Page;

        fn write_in(t: &mut Tasuke, text: &str) -> crate::app::ConvId {
            let id = t.new_conversation_id();
            t.page = Page::Conversation(id);
            t.writing(id, |c| {
                c.draft.perform(EditorAction::Insert(text.into()));
            });
            id
        }

        #[test]
        fn a_closed_window_keeps_every_draft_until_it_is_sent_or_emptied() {
            let root = std::env::temp_dir().join(format!("tasuke-drafts-kept-{}", std::process::id()));
            let data = tasuke_agent::DataDir::new(root.clone());
            let open = || crate::live::app_for_test(&root);

            let mut t = open();
            let first = write_in(&mut t, "one\nmore");
            t.conversation_mut(first).unwrap().project = Some("docs".into());
            t.conversation_mut(first).unwrap().pending_worktree = true;
            let second = write_in(&mut t, "two");
            assert_ne!(first, second, "a new conversation doesn't reopen a draft");
            let gone = tasuke_agent::Attachment {
                path: root.join("gone.png"),
                name: "gone.png".into(),
                mime: "image/png".into(),
                bytes: 1,
            };
            t.conversation_mut(second).unwrap().draft_attachments.push(Attachment::from_agent(gone));
            // One in a conversation that has been going.
            let session = tasuke_agent::Session::create_in_project(&data, None).unwrap();
            let key = session_key(session.id());
            let going = t.add_conversation(1, false, Default::default(), false, false, false);
            let c = t.conversation_mut(going).unwrap();
            c.session = Some(session);
            c.draft.perform(EditorAction::Insert("a follow-up".into()));
            t.keep_drafts();
            assert_eq!(read(&data).len(), 3);
            assert!(t.sidebar_error.is_none());

            let mut t = open();
            let mut saved = read(&data);
            let follow_up = saved.remove(&key).unwrap();
            assert_eq!((follow_up.text.as_str(), follow_up.unsent.is_none()), ("a follow-up", true));
            t.restore_drafts(saved);
            let drafts: Vec<_> = t.drafts().iter().map(|c| (c.draft_line(), c.project.clone())).collect();
            assert_eq!(drafts.len(), 2);
            assert!(drafts.contains(&("one".into(), Some("docs".into()))) && drafts.contains(&("two".into(), None)));
            let one = t.drafts().iter().find(|c| c.draft_line() == "one").unwrap().id;
            let two = t.drafts().iter().find(|c| c.draft_line() == "two").unwrap().id;
            assert!(t.conversation(one).unwrap().pending_worktree);
            let c = t.conversation(two).unwrap();
            assert!(c.draft_attachments.is_empty() && c.draft_notice.as_deref().unwrap().contains("gone.png"));
            // Read again (after an import), nothing shows twice.
            t.restore_drafts(read(&data));
            assert_eq!(t.drafts().len(), 2);

            t.discard_draft(one);
            t.keep_drafts();
            assert_eq!(read(&data).len(), 2);
            // Sent: it's a session's now, and the next words are saved as the session's.
            let session = tasuke_agent::Session::create_in_project(&data, None).unwrap();
            let sent_key = session_key(session.id());
            let c = t.conversation_mut(two).unwrap();
            c.session = Some(session);
            t.keep_drafts();
            let saved = read(&data);
            assert_eq!(saved.len(), 2, "moved, not copied");
            assert!(saved[&sent_key].unsent.is_none());
            std::fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn a_draft_for_another_machine_waits_for_its_conversation() {
            let root = std::env::temp_dir().join(format!("tasuke-drafts-remote-{}", std::process::id()));
            let mut t = crate::live::app_for_test(&root);
            let kept = Kept { text: "later".into(), attachments: Vec::new(), unsent: None };
            t.restore_drafts([(remote_key("Big.Box", "abc"), kept)].into());
            assert!(t.drafts().is_empty());
            let id = t.add_conversation(1, true, Default::default(), false, false, false);
            t.conversation_mut(id).unwrap().remote = Some(RemoteConv {
                machine: "big.box".into(),
                address: "100.0.0.1".into(),
                session_id: Some("abc".into()),
                model_label: None,
                model: None,
                provider: None,
                effort: None,
                transcript_loaded: false,
                starting: false,
                loading: false,
                disconnected: false,
            });
            t.restore_remote_drafts();
            assert_eq!(t.conversation(id).unwrap().draft.text(), "later");
        }
    }
}
