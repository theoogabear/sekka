//! Agents working for a turn, as the person watching it sees them.
//!
//! A `delegate_task` child can run in another process: Claude Code and
//! Antigravity reach it through `tasuke mcp-serve`, whose replies carry
//! nothing until the child is done. So the child keeps a small status file
//! under `<data>/subagents/<parent session>/`, whichever process it runs in
//! ([`Reporter`]), and the parent's turn reads them ([`Watch`]) and puts
//! them on its own event stream.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::event::{Subagent, SubagentStatus};
use crate::ids::{CallId, SessionId, Timestamp};
use crate::options::DataDir;

const POLL_EVERY: Duration = Duration::from_millis(250);
const STEP_CHARS: usize = 600;
const REPORT_CHARS: usize = 8000;

/// What an agent is doing, short enough to send with every step.
pub(crate) fn clip(text: &str) -> String {
    cut(text, STEP_CHARS)
}

/// What it reported, sent once.
pub(crate) fn clip_report(text: &str) -> String {
    cut(text, REPORT_CHARS)
}

fn cut(text: &str, chars: usize) -> String {
    let text = text.trim();
    match text.char_indices().nth(chars) {
        Some((at, _)) => format!("{}…", text[..at].trim_end()),
        None => text.to_owned(),
    }
}

/// A job's name: its title, or the start of what it was asked.
pub(crate) fn title_for(title: Option<&str>, task: &str) -> String {
    let words = title.map(str::trim).filter(|t| !t.is_empty()).unwrap_or(task);
    let line = words.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("Delegated task");
    match line.char_indices().nth(80) {
        Some((at, _)) => format!("{}…", line[..at].trim_end()),
        None => line.to_owned(),
    }
}

fn dir(data: &DataDir, parent: &SessionId) -> PathBuf {
    data.path().join("subagents").join(parent.as_str())
}

/// What the file holds: the agent, and what tells the parent which of its
/// calls started it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Status {
    target: String,
    task: String,
    agent: Subagent,
}

/// The child's side. Dropped before [`Reporter::finish`], it says it stopped.
pub(crate) struct Reporter {
    path: Option<PathBuf>,
    status: Status,
}

impl Reporter {
    /// `parent` is `None` when no conversation is watching.
    pub(crate) fn start(
        data: &DataDir,
        parent: Option<&SessionId>,
        id: &str,
        target: &str,
        task: &str,
        title: Option<&str>,
        model: (Option<tasuke_models::CloudProvider>, String),
    ) -> Reporter {
        let path = parent.map(|p| dir(data, p).join(format!("{id}.json")));
        let agent = Subagent {
            id: id.to_owned(),
            call: CallId::new(""),
            title: title_for(title, task),
            provider: model.0,
            model: Some(model.1),
            status: SubagentStatus::Running,
            activity: String::new(),
            started: Timestamp::now(),
            ended: None,
        };
        let mut r = Reporter { path, status: Status { target: target.to_owned(), task: task.to_owned(), agent } };
        r.write();
        r
    }

    pub(crate) fn activity(&mut self, what: &str) {
        self.status.agent.activity = clip(what);
        self.write();
    }

    pub(crate) fn finish(mut self, status: SubagentStatus, report: &str, model: Option<&str>) {
        if let Some(m) = model {
            self.status.agent.model = Some(m.to_owned());
        }
        self.status.agent.end(status, report);
        self.write();
    }

    /// Whole or not at all: the parent may be reading.
    fn write(&mut self) {
        let Some(path) = &self.path else { return };
        let written = (|| {
            if let Some(d) = path.parent() {
                std::fs::create_dir_all(d)?;
            }
            let tmp = path.with_extension("tmp");
            std::fs::write(&tmp, serde_json::to_vec(&self.status)?)?;
            std::fs::rename(&tmp, path)
        })();
        if let Err(e) = written {
            log::warn!("tasuke: a delegated task's status couldn't be written: {e}");
            self.path = None;
        }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        if self.status.agent.is_running() {
            self.status.agent.end(SubagentStatus::Stopped, "");
            self.write();
        }
    }
}

struct Call {
    id: CallId,
    target: String,
    task: String,
    /// The status file it was matched to.
    file: Option<PathBuf>,
    open: bool,
}

/// The parent's side: which calls are delegating, and what came of them.
pub(crate) struct Watch {
    dir: Option<PathBuf>,
    calls: Vec<Call>,
    seen: HashMap<PathBuf, Subagent>,
    next: Instant,
}

impl Watch {
    /// At the start of a turn. A session runs one turn at a time, so files
    /// already there were left by a process that was killed.
    pub(crate) fn new(data: &DataDir, parent: &SessionId) -> Watch {
        let dir = dir(data, parent);
        for old in files(&dir) {
            let _ = std::fs::remove_file(old);
        }
        Watch { dir: Some(dir), calls: Vec::new(), seen: HashMap::new(), next: Instant::now() }
    }

    /// The model called `delegate_task`, by whatever name its harness gives it.
    pub(crate) fn call(&mut self, id: &CallId, target: &str, task: &str) {
        if self.calls.iter().any(|c| &c.id == id) {
            return;
        }
        self.calls.push(Call {
            id: id.clone(),
            target: target.trim().to_owned(),
            task: task.trim().to_owned(),
            file: None,
            open: true,
        });
    }

    /// [`Watch::call`] for a harness's own record of an MCP call: only
    /// `delegate_task` takes both a target and a task.
    pub(crate) fn call_with(&mut self, id: &CallId, input: Option<&serde_json::Value>) {
        let arg = |k| input.and_then(|i| i.get(k)).and_then(serde_json::Value::as_str);
        if let (Some(target), Some(task)) = (arg("target"), arg("task")) {
            self.call(id, target, task);
        }
    }

    /// What changed since the last look, at most every [`POLL_EVERY`].
    pub(crate) fn poll(&mut self) -> Vec<Subagent> {
        if self.next > Instant::now() || !self.calls.iter().any(|c| c.open) {
            return Vec::new();
        }
        self.look()
    }

    /// The call returned: its agent's last word, or that it stopped when the
    /// process running it died without one.
    pub(crate) fn returned(&mut self, id: &CallId) -> Vec<Subagent> {
        if !self.calls.iter().any(|c| &c.id == id && c.open) {
            return Vec::new();
        }
        let mut out = self.look();
        let Some(call) = self.calls.iter_mut().find(|c| &c.id == id) else { return out };
        call.open = false;
        if let Some(file) = call.file.take() {
            let _ = std::fs::remove_file(&file);
            if let Some(mut a) = self.seen.remove(&file).filter(Subagent::is_running) {
                a.end(SubagentStatus::Stopped, "");
                out.push(a);
            }
        }
        out
    }

    fn look(&mut self) -> Vec<Subagent> {
        self.next = Instant::now() + POLL_EVERY;
        let Some(dir) = &self.dir else { return Vec::new() };
        let mut out = Vec::new();
        for file in files(dir) {
            let Some(status) =
                std::fs::read(&file).ok().and_then(|b| serde_json::from_slice::<Status>(&b).ok())
            else {
                continue;
            };
            let Some(call) = self.claim(&file, &status) else { continue };
            let agent = Subagent { call, ..status.agent };
            if self.seen.get(&file) != Some(&agent) {
                self.seen.insert(file, agent.clone());
                out.push(agent);
            }
        }
        out
    }

    /// The call `file` belongs to: the one it was matched to before, else an
    /// unmatched one that asked for the same thing.
    fn claim(&mut self, file: &Path, s: &Status) -> Option<CallId> {
        if let Some(c) = self.calls.iter().find(|c| c.file.as_deref() == Some(file)) {
            return Some(c.id.clone());
        }
        let same = |c: &&mut Call| {
            c.open && c.file.is_none() && c.target == s.target.trim() && c.task == s.task.trim()
        };
        let c = self.calls.iter_mut().find(same)?;
        c.file = Some(file.to_owned());
        Some(c.id.clone())
    }
}

/// The status files, in the order the agents started (session ids sort by time).
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(name: &str) -> (PathBuf, DataDir, SessionId) {
        let root = std::env::temp_dir().join(format!("tasuke-subagents-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (root.clone(), DataDir::new(root), SessionId::generate(Timestamp::now()))
    }

    fn start(d: &DataDir, p: &SessionId, id: &str, task: &str) -> Reporter {
        Reporter::start(d, Some(p), id, "local/m", task, Some("Name"), (None, "m".into()))
    }

    #[test]
    fn a_child_is_followed_from_its_start_to_its_report() {
        let (root, d, p) = root("follow");
        let mut w = Watch::new(&d, &p);
        w.call(&CallId::new("c1"), "local/m", "one");
        w.call(&CallId::new("c2"), "local/m", "two");
        // The second call's child starts first.
        let mut two = start(&d, &p, "a", "two");
        let one = start(&d, &p, "b", "one");
        let calls: Vec<_> = w.look().iter().map(|a| (a.call.as_str().to_owned(), a.is_running())).collect();
        assert_eq!(calls, [("c2".to_owned(), true), ("c1".to_owned(), true)]);
        assert!(w.look().is_empty(), "nothing changed");
        two.activity("Read a file");
        assert_eq!(w.look()[0].activity, "Read a file");
        two.finish(SubagentStatus::Done, "All good.", Some("m-2"));
        let last = w.returned(&CallId::new("c2"));
        assert_eq!(last.len(), 1);
        assert_eq!((last[0].status, last[0].activity.as_str()), (SubagentStatus::Done, "All good."));
        assert_eq!(last[0].model.as_deref(), Some("m-2"));
        drop(one);
        assert_eq!(w.returned(&CallId::new("c1"))[0].status, SubagentStatus::Stopped);
        assert!(files(&dir(&d, &p)).is_empty(), "read files don't pile up");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_killed_child_is_stopped_and_its_file_is_not_the_next_turns() {
        let (root, d, p) = root("killed");
        let mut w = Watch::new(&d, &p);
        w.call(&CallId::new("c1"), "local/m", "one");
        std::mem::forget(start(&d, &p, "a", "one"));
        assert!(w.look()[0].is_running());
        assert_eq!(w.returned(&CallId::new("c1"))[0].status, SubagentStatus::Stopped);

        std::mem::forget(start(&d, &p, "b", "one"));
        let mut next = Watch::new(&d, &p);
        next.call(&CallId::new("c2"), "local/m", "one");
        assert!(next.look().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn titles_and_reports_are_cut_between_characters() {
        assert_eq!(title_for(None, "\n  Look at it\nthen say"), "Look at it");
        assert_eq!(title_for(Some(" "), "x"), "x");
        assert_eq!(title_for(Some(&"é".repeat(90)), "").chars().count(), 81);
        assert_eq!(clip(&"é".repeat(700)).chars().count(), STEP_CHARS + 1);
    }
}
