//! Claude Code's own subagents (its `Agent` tool), read from its stream.
//!
//! A subagent's messages come down the same stream as its parent's, with
//! `parent_tool_use_id` set. They are the subagent's work, not the
//! conversation's: here they become what the subagent is doing. `system`
//! messages say when each starts and ends. One running in the background
//! outlives the `result` that ends Claude's reply; when it's done, Claude
//! wakes, says so, and sends another `result`.
//!
//! A command left running in the background (`Bash` with `run_in_background`)
//! wakes Claude the same way. `background_tasks_changed` lists what's running.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::acp::{extract_content_text, str_field};
use crate::event::{Subagent, SubagentStatus};
use crate::ids::{CallId, Timestamp};
use crate::options::home_dir;

#[derive(Default)]
pub(crate) struct ClaudeAgents {
    /// By the tool call that started each.
    agents: HashMap<String, Subagent>,
    background: HashSet<String>,
    /// What else runs in the background, commands above all: each one's id and
    /// what it's for.
    commands: Vec<(String, String)>,
    /// Something in the background ended since Claude last looked, so Claude
    /// wakes to hear of it once it has finished what it's saying.
    unheard: bool,
}

fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// The subagent a message belongs to, by the call that started it.
pub(crate) fn owner(msg: &Value) -> Option<&str> {
    text(msg, "parent_tool_use_id")
}

impl ClaudeAgents {
    pub(crate) fn any_in_background(&self) -> bool {
        self.background.iter().any(|id| self.agents.get(id).is_some_and(Subagent::is_running))
    }

    /// What the commands still running in the background are for.
    pub(crate) fn commands(&self) -> impl ExactSizeIterator<Item = &str> {
        self.commands.iter().map(|(_, what)| what.as_str())
    }

    /// Claude has yet to say its last word on what it left in the background.
    pub(crate) fn will_wake(&self) -> bool {
        self.unheard || !self.commands.is_empty() || self.any_in_background()
    }

    /// Claude woke, or a tool answered it: what it's sent next tells it of all
    /// that ended before. (Not `message_start`, which trails the request.)
    pub(crate) fn heard(&mut self) {
        self.unheard = false;
    }

    /// `background_tasks_changed`: all that's running now. Whether that ended
    /// or began something.
    pub(crate) fn running(&mut self, msg: &Value) -> bool {
        if text(msg, "subtype") != Some("background_tasks_changed") {
            return false;
        }
        let Some(tasks) = msg.get("tasks").and_then(Value::as_array) else { return false };
        let now: Vec<_> = tasks
            .iter()
            .filter(|t| text(t, "task_type") != Some("local_agent"))
            .filter_map(|t| {
                let id = text(t, "task_id")?;
                Some((id.to_owned(), text(t, "description").unwrap_or("a command").to_owned()))
            })
            .collect();
        if self.commands.iter().any(|(id, _)| !now.iter().any(|(n, _)| n == id)) {
            self.unheard = true;
        }
        let changed = now != self.commands;
        self.commands = now;
        changed
    }

    pub(crate) fn in_background(&self, call: &str) -> bool {
        self.background.contains(call)
    }

    fn start(&mut self, call: &str, title: Option<&str>) -> Subagent {
        let a = Subagent {
            id: call.to_owned(),
            call: CallId::new(call),
            title: crate::subagents::title_for(title, "Subagent"),
            provider: Some(tasuke_models::CloudProvider::Anthropic),
            model: None,
            status: SubagentStatus::Running,
            activity: String::new(),
            started: Timestamp::now(),
            ended: None,
        };
        self.agents.insert(call.to_owned(), a.clone());
        a
    }

    /// Claude called a tool. If it's the one that starts a subagent, that.
    pub(crate) fn called(&mut self, call: &str, tool: &str, input: &Value) -> Option<Subagent> {
        if !matches!(tool, "Agent" | "Task") {
            return None;
        }
        if input.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            self.background.insert(call.to_owned());
        }
        if self.agents.contains_key(call) {
            return None;
        }
        Some(self.start(call, text(input, "description")))
    }

    /// A `system` message.
    pub(crate) fn system(&mut self, msg: &Value) -> Option<Subagent> {
        let call = text(msg, "tool_use_id")?;
        match text(msg, "subtype")? {
            "task_started" => {
                // A subagent's own subagents aren't followed: their call isn't in the conversation.
                let nested = msg.get("spawn_depth").and_then(Value::as_u64).is_some_and(|d| d > 1);
                if text(msg, "task_type") != Some("local_agent") || nested {
                    return None;
                }
                if msg.get("is_backgrounded").and_then(Value::as_bool) == Some(true) {
                    self.background.insert(call.to_owned());
                }
                if self.agents.get(call).is_some_and(Subagent::is_running) {
                    return None;
                }
                Some(self.start(call, text(msg, "description")))
            }
            "task_notification" => {
                let status = match text(msg, "status") {
                    Some("completed") => SubagentStatus::Done,
                    Some("failed") => SubagentStatus::Failed,
                    _ => SubagentStatus::Stopped,
                };
                let ended = self.end(call, status, text(msg, "summary").unwrap_or(""));
                self.unheard |= ended.is_some() && self.background.contains(call);
                ended
            }
            _ => None,
        }
    }

    /// A message of a subagent's own.
    pub(crate) fn message(&mut self, call: &str, msg: &Value) -> Option<Subagent> {
        let a = self.agents.get_mut(call).filter(|a| a.is_running())?;
        if msg.get("type").and_then(Value::as_str) != Some("assistant") {
            return None;
        }
        let before = a.clone();
        if let Some(m) = msg.pointer("/message/model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
            a.model = Some(m.to_owned());
        }
        let blocks = msg.pointer("/message/content").and_then(Value::as_array).into_iter().flatten();
        for b in blocks.filter(|b| text(b, "type") == Some("tool_use")) {
            let tool = text(b, "name").unwrap_or("tool");
            let input = b.get("input").unwrap_or(&Value::Null);
            let (title, _, detail, _) = super::classify_claude_tool(tool, input, &home_dir());
            let what = str_field(input, &["description"]).unwrap_or(&detail);
            a.activity = crate::subagents::clip(&if what.is_empty() || title.contains(what) {
                format!("{tool}: {title}")
            } else {
                format!("{tool}: {what}")
            });
        }
        (*a != before).then(|| a.clone())
    }

    /// The call that started one returned. In the background, that's only
    /// Claude being told it began.
    pub(crate) fn returned(&mut self, call: &str, failed: bool, result: Option<&Value>) -> Option<Subagent> {
        if self.background.contains(call) && !failed {
            return None;
        }
        let status = if failed { SubagentStatus::Failed } else { SubagentStatus::Done };
        self.end(call, status, &extract_content_text(result).unwrap_or_default())
    }

    fn end(&mut self, call: &str, status: SubagentStatus, report: &str) -> Option<Subagent> {
        let a = self.agents.get_mut(call).filter(|a| a.is_running())?;
        a.end(status, report);
        Some(a.clone())
    }
}
