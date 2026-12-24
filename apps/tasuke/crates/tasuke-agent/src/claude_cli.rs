//! Official unmodified Claude Code CLI (`claude`) turn runner.
//!
//! When `CloudProvider::Anthropic` is linked via the user's local `claude` CLI
//! (`HarnessKind::Wrapper(WrapperSpec::CLAUDE_CODE)`), Tasuke delegates turns
//! over bidirectional NDJSON (`claude -p --input-format stream-json --output-format
//! stream-json`) without reading OAuth tokens or modifying the binary.
//!
//! Compliance & cost boundaries:
//! - Spawns `claude` through [`tasuke_models::claude_cli::command`], stripping
//!   `ANTHROPIC_API_KEY` so ambient env vars never flip billing to Console API.
//! - Passes `--strict-mcp-config --mcp-config <json>` so external `claude.ai`
//!   connectors aren't loaded into Tasuke turns (~88K prompt bloat avoided).
//! - Routes `can_use_tool` control requests into Tasuke's native approval cards.
//! - Surfaces `rate_limit_event.rate_limit_info.isUsingOverage` warnings cleanly.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tasuke_models::{Paths, PermissionMode, ThinkingEffort, acp as acp_model, claude_cli as cc_model};

use crate::acp::{
    acp_idle_timeout, acp_pool_disabled, build_appended_context, classify_acp_tool, extract_content_text, str_field,
    summarize_raw_value,
};
use crate::agent::Control;
use crate::chat::Message;
use crate::event::{Approval, Decision, Event, FinishReason, Level, ToolCall, ToolOutput, ToolStatus, Usage};
use crate::harness::WrapperSpec;
use crate::ids::{CallId, Timestamp, Tokens, TurnNumber};
use crate::options::{Options, home_dir};
use crate::session::{Record, Session, SessionTurnLock, Writer};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(50);
const CANCEL_GRACE: Duration = Duration::from_millis(800);
const SHUTDOWN_GRACE: Duration = Duration::from_millis(400);
const MAX_WARM_ENTRIES: usize = 2;
const REAPER_MIN_SLEEP: Duration = Duration::from_millis(50);
const REAPER_MAX_SLEEP: Duration = Duration::from_secs(5);
const TITLE_TIMEOUT: Duration = Duration::from_secs(20);

#[path = "claude_agents.rs"]
mod agents;
use agents::ClaudeAgents;

/// How long to wait for Claude to wake after the last of what it left in the
/// background ends.
const WAKE_GRACE: Duration = Duration::from_secs(20);

/// How long a turn waits, with Claude silent, for commands left running in the
/// background. Claude Code stops most sooner itself; a server may never end.
const COMMAND_WAIT: Duration = if cfg!(test) { Duration::from_secs(3) } else { Duration::from_secs(2 * 60 * 60) };

struct ClaudeOut<'a> {
    /// The `delegate_task` calls under way in `tasuke mcp-serve`.
    agents: crate::subagents::Watch,
    ctl: &'a Control,
    writer: Option<Writer>,
    turn: TurnNumber,
    pending: Option<Event>,
    resolved_model: Option<String>,
    lock: Option<SessionTurnLock>,
    /// The messages sent while Claude worked, each with how much it had said.
    steered: Vec<(usize, String)>,
}

/// A message written to Claude while it works, until it says it has read it.
struct SentSteer {
    uuid: String,
    id: String,
    text: String,
    attachments: Vec<crate::chat::Attachment>,
}

/// The message Claude says it has just taken in. `command_lifecycle` comes at
/// once; the replay (`--replay-user-messages`) can trail what Claude streams.
fn taken_in(msg: &Value) -> Option<&str> {
    match msg.get("type").and_then(Value::as_str)? {
        "command_lifecycle" if msg.get("state").and_then(Value::as_str) == Some("started") => {
            msg.get("command_uuid").and_then(Value::as_str)
        }
        "user" if msg.get("isReplay").and_then(Value::as_bool) == Some(true) => msg.get("uuid").and_then(Value::as_str),
        _ => None,
    }
}

/// The conversation this turn adds: what was asked, and what Claude said
/// before and after each message sent while it worked.
fn spoken(first: Message, said: &str, steered: &[(usize, String)]) -> Vec<Message> {
    let mut messages = vec![first];
    let mut from = 0;
    let say = |messages: &mut Vec<Message>, part: &str| {
        if !part.trim().is_empty() {
            messages.push(Message::assistant(part.trim().to_owned()));
        }
    };
    for (at, text) in steered {
        say(&mut messages, &said[from..*at]);
        messages.push(Message::user(text.clone()));
        from = *at;
    }
    say(&mut messages, &said[from..]);
    messages
}

impl ClaudeOut<'_> {
    fn send(&mut self, event: Event) {
        if let Event::ToolOutput { id, .. } = &event {
            for agent in self.agents.returned(id) {
                self.send(Event::Subagent { agent });
            }
        }
        self.ctl.send(event.clone());
        match (&mut self.pending, &event) {
            (Some(Event::TextDelta { text: a }), Event::TextDelta { text: b }) => a.push_str(b),
            (Some(Event::ReasoningDelta { text: a }), Event::ReasoningDelta { text: b }) => a.push_str(b),
            // Not in the middle of what's being said: that would record it as two answers.
            (_, Event::Subagent { .. }) => self.record(&Record::Event { turn: self.turn, event }),
            _ => {
                self.flush();
                if matches!(event, Event::TextDelta { .. } | Event::ReasoningDelta { .. }) {
                    self.pending = Some(event);
                } else {
                    self.record(&Record::Event { turn: self.turn, event });
                }
            }
        }
    }

    fn poll_agents(&mut self) {
        for agent in self.agents.poll() {
            self.send(Event::Subagent { agent });
        }
    }

    fn send_live(&self, event: Event) {
        self.ctl.send(event);
    }

    fn flush(&mut self) {
        if let Some(e) = self.pending.take() {
            self.record(&Record::Event { turn: self.turn, event: e });
        }
    }

    fn record(&mut self, record: &Record) {
        if let Some(w) = &mut self.writer
            && let Err(e) = w.append(record)
        {
            log::warn!("tasuke(claude): writing the session: {e}");
            self.writer = None;
        }
    }

    /// End the turn after writing and syncing `TurnFinished` and releasing the session lock.
    fn finish(mut self, reason: FinishReason, usage: Usage) {
        let resolved_model = self.resolved_model.take();
        let event = Event::TurnFinished { reason, usage, decode_tps: None, resolved_model };
        self.flush();
        self.record(&Record::Event { turn: self.turn, event: event.clone() });
        if let Some(w) = &mut self.writer {
            let _ = w.sync();
        }
        let ClaudeOut { ctl, writer, lock, .. } = self;
        drop(writer);
        drop(lock);
        ctl.send(event);
    }
}

struct ClaudeProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    reader: Option<std::thread::JoinHandle<()>>,
    err_reader: Option<std::thread::JoinHandle<()>>,
    stderr_tail: Arc<Mutex<Vec<String>>>,
    next_id: u64,
}

impl ClaudeProcess {
    fn spawn(binary: &Path, cwd: &Path, args: &[String], session: Option<&str>) -> Result<Self, String> {
        let mut cmd = cc_model::command(binary);
        crate::askpass::offer(&mut cmd, session);
        let mut child = cmd
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("starting Claude Code CLI: {e}"))?;
        let stdin = child.stdin.take().ok_or_else(|| "missing stdin pipe".to_owned())?;
        let stdout = child.stdout.take().ok_or_else(|| "missing stdout pipe".to_owned())?;
        let stderr = child.stderr.take();

        let (tx, rx) = mpsc::channel::<Value>();
        let reader = std::thread::Builder::new()
            .name("tasuke-claude-read".into())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(v) = serde_json::from_str::<Value>(trimmed)
                        && tx.send(v).is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("spawning Claude reader thread: {e}"))?;

        let stderr_tail = Arc::new(Mutex::new(Vec::new()));
        let err_buf = stderr_tail.clone();
        let err_reader = stderr.and_then(|s| {
            std::thread::Builder::new()
                .name("tasuke-claude-err".into())
                .spawn(move || {
                    for line in BufReader::new(s).lines() {
                        let Ok(line) = line else { break };
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let mut tail = err_buf.lock().unwrap_or_else(|e| e.into_inner());
                        if tail.len() >= 8 {
                            tail.remove(0);
                        }
                        tail.push(trimmed.to_owned());
                    }
                })
                .ok()
        });

        Ok(Self { child, stdin: Some(stdin), rx, reader: Some(reader), err_reader, stderr_tail, next_id: 1 })
    }

    fn alloc_req_id(&mut self, prefix: &str) -> String {
        let id = self.next_id;
        self.next_id += 1;
        format!("{prefix}_{id}")
    }

    fn last_stderr(&self) -> String {
        let tail = self.stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
        tail.join(" · ")
    }

    fn write_json(&mut self, v: &Value) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("Claude Code CLI stdin already closed".into());
        };
        let line = format!("{v}\n");
        stdin.write_all(line.as_bytes()).map_err(|e| format!("writing to Claude Code CLI: {e}"))?;
        stdin.flush().map_err(|e| format!("flushing Claude Code CLI: {e}"))
    }

    fn control_call(
        &mut self,
        subtype: &str,
        extra: &[(&str, Value)],
        ctl: Option<&Control>,
        timeout: Duration,
    ) -> Result<Value, RpcError> {
        let req_id = self.alloc_req_id(subtype);
        let mut req_obj = Map::new();
        req_obj.insert("subtype".into(), json!(subtype));
        for (k, v) in extra {
            req_obj.insert((*k).to_owned(), v.clone());
        }
        let payload = json!({
            "type": "control_request",
            "request_id": req_id,
            "request": Value::Object(req_obj),
        });
        self.write_json(&payload).map_err(RpcError::Transport)?;

        let deadline = Instant::now() + timeout;
        loop {
            if ctl.is_some_and(Control::cancelled) {
                return Err(RpcError::Cancelled);
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(RpcError::Transport(format!("Claude Code CLI timed out during {subtype}")));
            };
            match self.rx.recv_timeout(rem.min(POLL_INTERVAL)) {
                Ok(msg) => {
                    if msg.get("type").and_then(Value::as_str) == Some("control_response")
                        && msg.pointer("/response/request_id").and_then(Value::as_str) == Some(req_id.as_str())
                    {
                        if msg.pointer("/response/subtype").and_then(Value::as_str) == Some("error") {
                            let m = msg
                                .pointer("/response/error")
                                .and_then(Value::as_str)
                                .unwrap_or("control request failed")
                                .to_owned();
                            return Err(RpcError::Server(m));
                        }
                        return Ok(msg.pointer("/response/response").cloned().unwrap_or(Value::Null));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let tail = self.last_stderr();
                    let msg = if tail.is_empty() {
                        format!("Claude Code CLI exited during {subtype}")
                    } else {
                        format!("Claude Code CLI exited during {subtype}: {tail}")
                    };
                    return Err(RpcError::Transport(msg));
                }
            }
        }
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn drain_and_check_alive(&mut self) -> bool {
        if !self.is_alive() {
            return false;
        }
        loop {
            match self.rx.try_recv() {
                Ok(_) => continue,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    fn shutdown(mut self) {
        drop(self.stdin.take());
        acp_model::terminate_process_group(&mut self.child, SHUTDOWN_GRACE);
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        if let Some(er) = self.err_reader.take() {
            let _ = er.join();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WarmClaudeKey {
    binary_path: PathBuf,
    cwd: String,
    mcp_config_json: String,
    bypass_permissions: bool,
    effort: Option<ThinkingEffort>,
    append_context: String,
    config_dir: PathBuf,
    data_dir: PathBuf,
    runtime_dir: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LoadedClaudeSession {
    session_id: String,
    resolved_model: Option<String>,
    mode_id: &'static str,
    model_id: String,
}

struct WarmClaudeEntry {
    key: WarmClaudeKey,
    proc: ClaudeProcess,
    session: LoadedClaudeSession,
    idle_since: Instant,
}

#[derive(Default)]
struct WarmClaudePoolState {
    entries: Vec<WarmClaudeEntry>,
}

static WARM_CLAUDE_POOL: OnceLock<Mutex<WarmClaudePoolState>> = OnceLock::new();
static CLAUDE_REAPER_STARTED: AtomicBool = AtomicBool::new(false);

fn warm_pool() -> &'static Mutex<WarmClaudePoolState> {
    WARM_CLAUDE_POOL.get_or_init(|| Mutex::new(WarmClaudePoolState::default()))
}

fn ensure_claude_reaper() {
    if !CLAUDE_REAPER_STARTED.swap(true, Ordering::AcqRel) {
        let _ = std::thread::Builder::new().name("tasuke-claude-reaper".into()).spawn(run_claude_reaper);
    }
}

fn take_warm(key: &WarmClaudeKey, expected_session_id: Option<&str>) -> Option<(ClaudeProcess, LoadedClaudeSession)> {
    if acp_pool_disabled() {
        return None;
    }
    let expected = expected_session_id?.trim();
    if expected.is_empty() {
        return None;
    }
    let timeout = acp_idle_timeout();
    let now = Instant::now();
    let (matched, to_shutdown) = {
        let mut state = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut stale = Vec::new();
        let mut i = 0;
        while i < state.entries.len() {
            if timeout.is_zero() || now.saturating_duration_since(state.entries[i].idle_since) >= timeout {
                stale.push(state.entries.remove(i));
            } else {
                i += 1;
            }
        }
        let found = state
            .entries
            .iter()
            .rposition(|e| e.key == *key && e.session.session_id == expected)
            .map(|idx| state.entries.remove(idx));
        (found, stale)
    };
    for entry in to_shutdown {
        entry.proc.shutdown();
    }
    let mut entry = matched?;
    if entry.proc.drain_and_check_alive() {
        Some((entry.proc, entry.session))
    } else {
        entry.proc.shutdown();
        None
    }
}

fn park_warm(key: WarmClaudeKey, mut proc: ClaudeProcess, session: LoadedClaudeSession) {
    if acp_pool_disabled() || session.session_id.is_empty() || !proc.drain_and_check_alive() {
        proc.shutdown();
        return;
    }
    let evicted = {
        let mut state = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
        let mut removed = Vec::new();
        let mut i = 0;
        while i < state.entries.len() {
            if !state.entries[i].proc.drain_and_check_alive() {
                removed.push(state.entries.remove(i));
            } else {
                i += 1;
            }
        }
        while state.entries.len() >= MAX_WARM_ENTRIES {
            removed.push(state.entries.remove(0));
        }
        state.entries.push(WarmClaudeEntry { key, proc, session, idle_since: Instant::now() });
        removed
    };
    ensure_claude_reaper();
    for entry in evicted {
        entry.proc.shutdown();
    }
}

fn run_claude_reaper() {
    loop {
        let sleep_for = {
            let timeout = acp_idle_timeout();
            let now = Instant::now();
            let (mut expired, has_warm) = {
                let mut state = warm_pool().lock().unwrap_or_else(|e| e.into_inner());
                let mut expired = Vec::new();
                let mut i = 0;
                while i < state.entries.len() {
                    let is_stale = timeout.is_zero()
                        || now.saturating_duration_since(state.entries[i].idle_since) >= timeout
                        || !state.entries[i].proc.drain_and_check_alive();
                    if is_stale {
                        expired.push(state.entries.remove(i));
                    } else {
                        i += 1;
                    }
                }
                (expired, !state.entries.is_empty())
            };
            for entry in expired.drain(..) {
                entry.proc.shutdown();
            }
            if !has_warm || timeout.is_zero() {
                REAPER_MAX_SLEEP
            } else {
                timeout.clamp(REAPER_MIN_SLEEP, REAPER_MAX_SLEEP)
            }
        };
        std::thread::sleep(sleep_for);
    }
}

/// Shut down any idle warm Claude Code CLI child processes kept for fast
/// consecutive turns.
pub fn shutdown_warm_claude() {
    if let Some(pool) = WARM_CLAUDE_POOL.get() {
        let drained = {
            let mut state = pool.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut state.entries)
        };
        for entry in drained {
            entry.proc.shutdown();
        }
    }
}

enum RpcError {
    Cancelled,
    Transport(String),
    Server(String),
}

/// Run one user turn through the unmodified official Claude Code CLI (`claude`).
pub(crate) fn run(
    spec: WrapperSpec,
    session: &Session,
    text: &str,
    options: Options,
    ctl: &Control,
    lock: Option<SessionTurnLock>,
) {
    let (_history, last) = session.history().unwrap_or_else(|_| (Vec::new(), TurnNumber(0)));
    let turn = last.next();
    let writer = match Writer::open(session) {
        Ok(w) => Some(w),
        Err(e) => {
            ctl.send(Event::Notice { level: Level::Warning, text: format!("This conversation can't be saved: {e}") });
            None
        }
    };
    let agents = crate::subagents::Watch::new(&options.data_dir, session.id());
    let mut out = ClaudeOut { ctl, agents, writer, turn, pending: None, resolved_model: None, lock, steered: Vec::new() };
    let attachments = crate::session::stage_attachments(&session.files_dir(), turn, &options.attachments);
    let mut options = options;
    options.attachments = attachments.clone();
    out.record(&Record::User { turn, text: text.to_owned(), attachments: attachments.clone(), at: Timestamp::now() });
    out.send(Event::TurnStarted {
        turn,
        provider: options.provider,
        model: (!options.model.is_empty()).then(|| options.model.clone()),
        host: None,
    });

    let (reason, assistant_text, usage) = run_inner(spec, session, text, &options, ctl, &mut out);
    if !assistant_text.trim().is_empty() {
        let user_msg = if attachments.is_empty() {
            Message::user(text.to_owned())
        } else {
            let mut parts = Vec::new();
            if !text.is_empty() {
                parts.push(crate::chat::Part::Text { text: text.to_owned() });
            }
            for att in &attachments {
                if att.is_image() {
                    parts.push(crate::chat::Part::Image { path: att.path.clone() });
                } else {
                    parts.push(crate::chat::Part::File {
                        path: att.path.clone(),
                        name: att.name.clone(),
                        mime: att.mime.clone(),
                    });
                }
            }
            Message::new(crate::chat::Role::User, crate::chat::Content::Parts(parts))
        };
        for message in spoken(user_msg, &assistant_text, &std::mem::take(&mut out.steered)) {
            out.record(&Record::Message { message });
        }
    }
    out.finish(reason, usage);
}

enum AttemptOutcome {
    Finished {
        reason: FinishReason,
        assistant_text: String,
        usage: Usage,
        park: Option<(ClaudeProcess, LoadedClaudeSession)>,
    },
    RetryCold,
    RetryFreshSession,
}

fn claude_effort_arg(effort: Option<ThinkingEffort>) -> Option<&'static str> {
    match effort {
        None => None,
        Some(ThinkingEffort::Off | ThinkingEffort::Low) => Some("low"),
        Some(ThinkingEffort::Medium) => Some("medium"),
        Some(ThinkingEffort::High) => Some("high"),
        Some(ThinkingEffort::XHigh) => Some("max"),
    }
}

#[allow(clippy::too_many_arguments)]
fn build_turn_args(
    spec: WrapperSpec,
    mode_id: &str,
    bypass_permissions: bool,
    model: &str,
    effort: Option<ThinkingEffort>,
    append_context: &str,
    mcp_config_json: &str,
    resume_sid: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-p".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
        "--replay-user-messages".into(),
        "--permission-prompt-tool".into(),
        "stdio".into(),
        "--permission-prompts".into(),
        "host".into(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        mcp_config_json.to_owned(),
        "--permission-mode".into(),
        mode_id.to_owned(),
    ];
    if bypass_permissions {
        args.push("--allow-dangerously-skip-permissions".into());
    }
    if !model.is_empty() && model != spec.default_model_slug {
        args.push("--model".into());
        args.push(model.to_owned());
    }
    if let Some(eff) = claude_effort_arg(effort) {
        args.push("--effort".into());
        args.push(eff.to_owned());
    }
    if !append_context.is_empty() {
        args.push("--append-system-prompt".into());
        args.push(append_context.to_owned());
    }
    if let Some(sid) = resume_sid.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--resume".into());
        args.push(sid.to_owned());
    }
    args
}

fn run_inner(
    spec: WrapperSpec,
    session: &Session,
    text: &str,
    options: &Options,
    ctl: &Control,
    out: &mut ClaudeOut<'_>,
) -> (FinishReason, String, Usage) {
    let Some(binary_path) = spec.find_binary() else {
        out.send(Event::Error { text: spec.install_hint.into(), retryable: false });
        return (FinishReason::Failed, String::new(), Usage::default());
    };

    let paths = Paths {
        config_dir: Paths::from_env().config_dir,
        data_dir: options.data_dir.path().to_path_buf(),
        runtime_dir: Paths::from_env().runtime_dir,
    };
    let cwd: PathBuf = options.working_dir.clone().filter(|d| d.is_dir()).unwrap_or_else(home_dir);
    let cwd_str = cwd.display().to_string();
    let perm_mode = options.effective_permission_mode();
    let bypass_permissions = spec.should_pass_bypass_flag(options.act, perm_mode);
    let (mcp_config_json, mcp_attached) = if spec.capabilities.stdio_mcp_servers {
        crate::mcp_bridge::claude_mcp_config_json(options)
    } else {
        (r#"{"mcpServers":{}}"#.to_owned(), false)
    };
    let append_context = if spec.capabilities.system_prompt_append {
        build_appended_context(options, mcp_attached)
    } else {
        String::new()
    };

    let warm_key = WarmClaudeKey {
        binary_path,
        cwd: cwd_str.clone(),
        mcp_config_json,
        bypass_permissions,
        effort: options.thinking_effort,
        append_context,
        config_dir: paths.config_dir,
        data_dir: paths.data_dir,
        runtime_dir: paths.runtime_dir,
    };

    let existing_state = session.claude_session_state().filter(|s| {
        s.project == options.project
            && match s.cwd.as_deref() {
                Some(saved_cwd) => saved_cwd == cwd_str,
                None => session.worktree().is_none(),
            }
    });
    let existing_id = existing_state.as_ref().map(|s| s.session_id.clone());
    let existing_synced = existing_state.as_ref().map(|s| s.synced_turn).unwrap_or(TurnNumber(0));
    let mut use_warm = true;
    let mut use_resume = existing_id.is_some();

    for _attempt in 0..3 {
        let resume_arg = if use_resume { existing_id.as_deref() } else { None };
        let handoff_after = if use_resume { existing_synced } else { TurnNumber(0) };
        match run_attempt(
            spec,
            session,
            &warm_key,
            &cwd,
            perm_mode,
            bypass_permissions,
            resume_arg,
            handoff_after,
            text,
            options,
            ctl,
            out,
            use_warm,
        ) {
            AttemptOutcome::RetryCold => {
                use_warm = false;
                continue;
            }
            AttemptOutcome::RetryFreshSession => {
                use_warm = false;
                use_resume = false;
                continue;
            }
            AttemptOutcome::Finished { reason, assistant_text, usage, park } => {
                if let Some((proc, loaded)) = park {
                    park_warm(warm_key, proc, loaded);
                }
                return (reason, assistant_text, usage);
            }
        }
    }

    (FinishReason::Failed, String::new(), Usage::default())
}

#[allow(clippy::too_many_arguments)]
fn run_attempt(
    spec: WrapperSpec,
    session: &Session,
    warm_key: &WarmClaudeKey,
    cwd: &Path,
    perm_mode: PermissionMode,
    bypass_permissions: bool,
    resume_sid: Option<&str>,
    handoff_after: TurnNumber,
    text: &str,
    options: &Options,
    ctl: &Control,
    out: &mut ClaudeOut<'_>,
    allow_warm: bool,
) -> AttemptOutcome {
    let model = options.model.trim();
    let mut active_mode_id = spec.claude_permission_mode(options.act, perm_mode);

    let warm = if allow_warm { take_warm(warm_key, resume_sid) } else { None };
    let used_warm = warm.is_some();
    let (mut proc, mut known_sid, prev_mode_id, prev_model_id) = match warm {
        Some((p, loaded)) => {
            out.resolved_model = loaded.resolved_model.clone();
            (p, Some(loaded.session_id), Some(loaded.mode_id), Some(loaded.model_id))
        }
        None => {
            let args = build_turn_args(
                spec,
                active_mode_id,
                bypass_permissions,
                model,
                options.thinking_effort,
                &warm_key.append_context,
                &warm_key.mcp_config_json,
                resume_sid,
            );
            let mut p = match ClaudeProcess::spawn(&warm_key.binary_path, cwd, &args, Some(session.id().as_str())) {
                Ok(p) => p,
                Err(e) => {
                    out.send(Event::Error { text: e, retryable: true });
                    return AttemptOutcome::Finished {
                        reason: FinishReason::Failed,
                        assistant_text: String::new(),
                        usage: Usage::default(),
                        park: None,
                    };
                }
            };
            match p.control_call("initialize", &[], Some(ctl), HANDSHAKE_TIMEOUT) {
                Ok(_) => {}
                Err(RpcError::Cancelled) => {
                    p.shutdown();
                    return AttemptOutcome::Finished {
                        reason: FinishReason::Cancelled,
                        assistant_text: String::new(),
                        usage: Usage::default(),
                        park: None,
                    };
                }
                Err(RpcError::Server(m)) => {
                    p.shutdown();
                    out.send(Event::Error {
                        text: format!("Claude Code initialize failed: {m}"),
                        retryable: false,
                    });
                    return AttemptOutcome::Finished {
                        reason: FinishReason::Failed,
                        assistant_text: String::new(),
                        usage: Usage::default(),
                        park: None,
                    };
                }
                Err(RpcError::Transport(e)) => {
                    p.shutdown();
                    if resume_sid.is_some() && !used_warm {
                        return AttemptOutcome::RetryFreshSession;
                    }
                    out.send(Event::Error { text: friendly_claude_error(&e), retryable: true });
                    return AttemptOutcome::Finished {
                        reason: FinishReason::Failed,
                        assistant_text: String::new(),
                        usage: Usage::default(),
                        park: None,
                    };
                }
            }
            (p, resume_sid.map(str::to_owned), Some(active_mode_id), Some(model.to_owned()))
        }
    };

    if used_warm && prev_mode_id != Some(active_mode_id) {
        match proc.control_call("set_permission_mode", &[("mode", json!(active_mode_id))], Some(ctl), HANDSHAKE_TIMEOUT) {
            Ok(_) => {}
            Err(RpcError::Cancelled) => {
                proc.shutdown();
                return AttemptOutcome::Finished {
                    reason: FinishReason::Cancelled,
                    assistant_text: String::new(),
                    usage: Usage::default(),
                    park: None,
                };
            }
            Err(RpcError::Transport(_)) => {
                proc.shutdown();
                return AttemptOutcome::RetryCold;
            }
            Err(RpcError::Server(m)) => {
                out.send(Event::Notice {
                    level: Level::Warning,
                    text: format!("Claude Code kept its current permission mode ({m})."),
                });
            }
        }
    }

    let mut active_model_id = prev_model_id.unwrap_or_default();
    if used_warm && active_model_id != model {
        let req_model = if model.is_empty() { spec.default_model_slug } else { model };
        match proc.control_call("set_model", &[("model", json!(req_model))], Some(ctl), HANDSHAKE_TIMEOUT) {
            Ok(res) => {
                if let Some(m) = res.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.resolved_model = Some(m.to_owned());
                } else if !model.is_empty() && model != spec.default_model_slug {
                    out.resolved_model = Some(model.to_owned());
                }
                active_model_id = model.to_owned();
            }
            Err(RpcError::Cancelled) => {
                proc.shutdown();
                return AttemptOutcome::Finished {
                    reason: FinishReason::Cancelled,
                    assistant_text: String::new(),
                    usage: Usage::default(),
                    park: None,
                };
            }
            Err(RpcError::Transport(_)) => {
                proc.shutdown();
                return AttemptOutcome::RetryCold;
            }
            Err(RpcError::Server(m)) => {
                out.send(Event::Notice {
                    level: Level::Warning,
                    text: format!("Claude Code kept its current model (could not select {req_model}: {m})."),
                });
            }
        }
    } else if !model.is_empty() && model != spec.default_model_slug && out.resolved_model.is_none() {
        out.resolved_model = Some(model.to_owned());
    }

    let prompt_text = match session.handoff_transcript_between(
        handoff_after,
        out.turn,
        crate::session::HANDOFF_MAX_CHARS,
    ) {
        Some(handoff) => format!("{handoff}\n\n{text}"),
        None => text.to_owned(),
    };
    let user_msg = build_user_message(&prompt_text, options);
    if let Err(e) = proc.write_json(&user_msg) {
        proc.shutdown();
        if used_warm {
            return AttemptOutcome::RetryCold;
        }
        out.send(Event::Error { text: e, retryable: true });
        return AttemptOutcome::Finished {
            reason: FinishReason::Failed,
            assistant_text: String::new(),
            usage: Usage::default(),
            park: None,
        };
    }

    let mut assistant_text = String::new();
    let mut usage = Usage::default();
    let mut live_usage = LiveClaudeUsage::default();
    let mut announced_tools: HashSet<String> = HashSet::new();
    let mut handled_output_tools: HashSet<String> = HashSet::new();
    let mut streamed_text_ids: HashSet<String> = HashSet::new();
    let mut streamed_thinking_ids: HashSet<String> = HashSet::new();
    let mut current_msg_id: Option<String> = None;
    let mut subagents = ClaudeAgents::default();
    // Claude finished a reply with agents or commands still working in the
    // background: since when, and what its replies so far cost.
    let mut between_replies: Option<Instant> = None;
    let mut earlier_replies = Usage::default();
    // It has woken to hear from one, but not yet said anything.
    let mut woken = false;
    // Written to Claude, but not yet read by it. One that arrives as Claude
    // finishes is read after that reply's `result`, and gets a reply of its own.
    let mut unread: Vec<SentSteer> = Vec::new();
    let mut steers = 0;
    let mut warned_overage = false;
    let mut emitted_any = false;
    let mut cancel_deadline: Option<Instant> = None;
    let mut idle_deadline = Instant::now().checked_add(options.request_timeout);
    let wall_deadline = options.time_limit.and_then(|limit| Instant::now().checked_add(limit));

    let reason = loop {
        out.poll_agents();
        // Not before Claude has said something: until then this attempt may
        // be given up for another, which would never hear of it.
        if emitted_any && cancel_deadline.is_none() && !ctl.cancelled() {
            for s in ctl.take_steers() {
                steers += 1;
                let attachments =
                    crate::session::stage_steered(&session.files_dir(), out.turn, steers, &s.attachments);
                let uuid = random_uuid();
                let mut message = user_message(&s.text, &attachments, None);
                message["uuid"] = json!(uuid);
                if let Err(e) = proc.write_json(&message) {
                    log::warn!("tasuke(claude): sending a message to the running turn: {e}");
                    break;
                }
                unread.push(SentSteer { uuid, id: s.id, text: s.text, attachments });
                if between_replies.is_some() {
                    between_replies = Some(Instant::now());
                }
            }
        }
        if let Some(since) = between_replies {
            if ctl.cancelled() {
                // Nothing is being written, so nothing would answer an interrupt.
                break FinishReason::Cancelled;
            }
            if !woken && !subagents.any_in_background() {
                let running = subagents.commands().collect::<Vec<_>>().join(", ");
                if running.is_empty() {
                    if since.elapsed() >= WAKE_GRACE {
                        break FinishReason::Answered;
                    }
                } else if since.elapsed() >= COMMAND_WAIT {
                    // `proc` is shut down below rather than kept: once parked,
                    // nobody would see what Claude does when it wakes.
                    out.send(Event::Notice {
                        level: Level::Warning,
                        text: format!("Stopped waiting for what was still running in the background: {running}."),
                    });
                    break FinishReason::Answered;
                }
            }
        }
        if ctl.cancelled() && cancel_deadline.is_none() {
            cancel_deadline = Some(Instant::now() + CANCEL_GRACE);
            send_interrupt(&mut proc);
        }
        if let Some(until) = cancel_deadline
            && Instant::now() >= until
        {
            break FinishReason::Cancelled;
        }
        if cancel_deadline.is_none()
            && let Some(timeout) = check_turn_timeout(
                Instant::now(),
                // A command can be quiet for as long as it likes: see COMMAND_WAIT.
                idle_deadline.filter(|_| woken || between_replies.is_none() || subagents.commands().len() == 0),
                wall_deadline,
            )
        {
            send_interrupt(&mut proc);
            match timeout {
                TurnTimeout::Idle => {
                    out.send(Event::Error {
                        text: "Claude Code CLI turn timed out (no activity)".into(),
                        retryable: true,
                    });
                }
                TurnTimeout::WallClock => {
                    out.send(Event::Notice {
                        level: Level::Warning,
                        text: "Stopped at this request's time limit.".into(),
                    });
                }
            }
            break FinishReason::TimeLimit;
        }

        let msg = match proc.rx.recv_timeout(POLL_INTERVAL) {
            Ok(v) => {
                idle_deadline = Instant::now().checked_add(options.request_timeout);
                v
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if cancel_deadline.is_some() {
                    break FinishReason::Cancelled;
                }
                if used_warm && !emitted_any {
                    proc.shutdown();
                    return AttemptOutcome::RetryCold;
                }
                if !used_warm && resume_sid.is_some() && !emitted_any {
                    proc.shutdown();
                    return AttemptOutcome::RetryFreshSession;
                }
                let tail = proc.last_stderr();
                let msg = if tail.is_empty() {
                    "Claude Code CLI disconnected before finishing the turn".to_owned()
                } else {
                    friendly_claude_error(&tail)
                };
                out.send(Event::Error { text: msg, retryable: true });
                break FinishReason::Failed;
            }
        };

        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        if let Some(uuid) = taken_in(&msg) {
            if let Some(at) = unread.iter().position(|s| s.uuid == uuid) {
                let s = unread.remove(at);
                between_replies = None;
                let words = if s.text.trim().is_empty() { "See the attached file(s).".to_owned() } else { s.text.clone() };
                out.steered.push((assistant_text.len(), words));
                out.send(Event::Steered { id: s.id, text: s.text, attachments: s.attachments, at: Timestamp::now() });
            }
            continue;
        }
        if let Some(call) = agents::owner(&msg).map(str::to_owned) {
            emitted_any = true;
            if let Some(agent) = subagents.message(&call, &msg) {
                out.send(Event::Subagent { agent });
            }
            // Its calls that asked are cards in the conversation, and need their ends.
            if kind == "user" {
                send_tool_results(&msg, Some(&announced_tools), &mut handled_output_tools, &mut subagents, out);
            }
            continue;
        }
        match kind {
            "system" => {
                let sub = msg.get("subtype").and_then(Value::as_str).unwrap_or("");
                if subagents.running(&msg) && between_replies.is_some() {
                    between_replies = Some(Instant::now());
                }
                if let Some(agent) = subagents.system(&msg) {
                    if between_replies.is_some() {
                        between_replies = Some(Instant::now());
                    }
                    out.send(Event::Subagent { agent });
                }
                // An approved plan takes Claude out of plan mode.
                match msg.get("permissionMode").and_then(Value::as_str) {
                    Some("default") => active_mode_id = "default",
                    Some("plan") => active_mode_id = "plan",
                    _ => {}
                }
                if sub == "init" {
                    woken = between_replies.is_some();
                    subagents.heard();
                    if let Some(sid) = msg.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())
                        && known_sid.as_deref() != Some(sid)
                    {
                        known_sid = Some(sid.to_owned());
                        out.record(&Record::ClaudeSession {
                            session_id: sid.to_owned(),
                            synced_turn: None,
                            cwd: Some(warm_key.cwd.clone()),
                            project: options.project.clone(),
                            at: Timestamp::now(),
                        });
                    }
                    if let Some(m) = msg.get("model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        out.resolved_model = Some(m.to_owned());
                    }
                }
            }
            "rate_limit_event" => {
                if let Some(info) = msg.get("rate_limit_info") {
                    let windows = tasuke_models::limits::parse_claude_rate_limit_info(info);
                    if !windows.is_empty() {
                        let snap = tasuke_models::RateLimitSnapshot {
                            provider: tasuke_models::CloudProvider::Anthropic,
                            auth_kind: tasuke_models::LimitAuthKind::ClaudeCli,
                            account_key: "claude-cli".to_owned(),
                            account_label: Some("Claude subscription".to_owned()),
                            source: Some("Claude Code".into()),
                            plan: None,
                            note: None,
                            windows,
                            observed_at: tasuke_models::limits::now_unix(),
                        };
                        let path = options.data_dir.path().join("limits.json");
                        let merged = tasuke_models::RateLimitStore::record(&path, snap.clone()).unwrap_or(snap);
                        out.send_live(Event::RateLimitUpdated { snapshot: merged });
                    }
                    if !warned_overage && info.get("isUsingOverage").and_then(Value::as_bool) == Some(true) {
                        warned_overage = true;
                        out.send(Event::Notice {
                            level: Level::Warning,
                            text: format!(
                                "Claude Code reported Extra Usage (usage credits) on this request. Check plan limits at {}.",
                                cc_model::CLAUDE_USAGE_SETTINGS_URL
                            ),
                        });
                    }
                }
            }
            "stream_event" => {
                emitted_any = true;
                if between_replies.take().is_some() {
                    if !woken {
                        subagents.heard();
                    }
                    if !assistant_text.is_empty() {
                        assistant_text.push_str("\n\n");
                        out.send(Event::TextDelta { text: "\n\n".into() });
                    }
                }
                let msg_id = msg
                    .get("api_message_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| current_msg_id.clone());
                if let Some(ev) = msg.get("event") {
                    match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                        "message_start" => {
                            if let Some(id) = ev.pointer("/message/id").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                current_msg_id = Some(id.to_owned());
                            }
                            if let Some(m) = ev.pointer("/message/model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                out.resolved_model = Some(m.to_owned());
                            }
                            if let Some(u) = ev.pointer("/message/usage") {
                                live_usage.on_message_start(current_msg_id.as_deref(), u);
                                out.send_live(Event::UsageUpdate {
                                    usage: live_usage.snapshot(announced_tools.len() as u32),
                                });
                            }
                        }
                        "message_delta" => {
                            if let Some(u) = ev.get("usage") {
                                live_usage.on_message_delta(u);
                                out.send_live(Event::UsageUpdate {
                                    usage: live_usage.snapshot(announced_tools.len() as u32),
                                });
                            }
                        }
                        "content_block_delta" => {
                            if let Some(delta) = ev.get("delta") {
                                match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                                    "text_delta" => {
                                        if let Some(t) = delta.get("text").and_then(Value::as_str)
                                            && !t.is_empty()
                                        {
                                            if let Some(ref id) = msg_id {
                                                streamed_text_ids.insert(id.clone());
                                            }
                                            assistant_text.push_str(t);
                                            out.send(Event::TextDelta { text: t.to_owned() });
                                        }
                                    }
                                    "thinking_delta" => {
                                        if let Some(t) = delta
                                            .get("thinking")
                                            .or_else(|| delta.get("text"))
                                            .and_then(Value::as_str)
                                            && !t.is_empty()
                                        {
                                            if let Some(ref id) = msg_id {
                                                streamed_thinking_ids.insert(id.clone());
                                            }
                                            out.send(Event::ReasoningDelta { text: t.to_owned() });
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "assistant" => {
                emitted_any = true;
                if let Some(m) = msg.pointer("/message/model").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    out.resolved_model = Some(m.to_owned());
                }
                let msg_id = msg
                    .pointer("/message/id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if let Some(u) = msg.pointer("/message/usage")
                    && live_usage.on_assistant_message(msg_id.as_deref(), u)
                {
                    out.send_live(Event::UsageUpdate {
                        usage: live_usage.snapshot(announced_tools.len() as u32),
                    });
                }
                if let Some(blocks) = msg.pointer("/message/content").and_then(Value::as_array) {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str).unwrap_or("") {
                            "thinking" => {
                                let already = msg_id.as_ref().is_some_and(|id| streamed_thinking_ids.contains(id));
                                if !already
                                    && let Some(t) = b.get("thinking").and_then(Value::as_str)
                                    && !t.is_empty()
                                {
                                    if let Some(ref id) = msg_id {
                                        streamed_thinking_ids.insert(id.clone());
                                    }
                                    out.send(Event::ReasoningDelta { text: t.to_owned() });
                                }
                            }
                            "text" => {
                                let already = msg_id.as_ref().is_some_and(|id| streamed_text_ids.contains(id));
                                if !already
                                    && let Some(t) = b.get("text").and_then(Value::as_str)
                                    && !t.is_empty()
                                {
                                    if let Some(ref id) = msg_id {
                                        streamed_text_ids.insert(id.clone());
                                    }
                                    assistant_text.push_str(t);
                                    out.send(Event::TextDelta { text: t.to_owned() });
                                }
                            }
                            "tool_use" => {
                                let tid = b.get("id").and_then(Value::as_str).unwrap_or("cc-tool").to_owned();
                                if announced_tools.insert(tid.clone()) {
                                    let tool_name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let input = b.get("input").unwrap_or(&Value::Null);
                                    let (title, tkind, detail, read_only) =
                                        classify_claude_tool(tool_name, input, &home_dir());
                                    let call_id = CallId::new(tid);
                                    out.agents.call_with(&call_id, Some(input));
                                    out.send(Event::ToolCall {
                                        id: call_id.clone(),
                                        call: ToolCall::AcpTool { title, kind: tkind, detail, read_only },
                                        needs: Approval::None,
                                    });
                                    out.send(Event::ToolStarted { id: call_id });
                                    if let Some(agent) = subagents.called(b.get("id").and_then(Value::as_str).unwrap_or(""), tool_name, input) {
                                        out.send(Event::Subagent { agent });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "user" => {
                subagents.heard();
                send_tool_results(&msg, None, &mut handled_output_tools, &mut subagents, out);
            }
            "control_request" => {
                emitted_any = true;
                let req_id = msg.get("request_id").and_then(Value::as_str).map(str::to_owned);
                let req = msg.get("request").unwrap_or(&Value::Null);
                let sub = req.get("subtype").and_then(Value::as_str).unwrap_or("");
                if let Some(req_id) = req_id {
                    if sub == "can_use_tool" {
                        handle_permission_request(
                            &req_id,
                            req,
                            options,
                            wall_deadline,
                            &mut proc,
                            &mut announced_tools,
                            &mut handled_output_tools,
                            out,
                        );
                        idle_deadline = Instant::now().checked_add(options.request_timeout);
                    } else {
                        let _ = proc.write_json(&json!({
                            "type": "control_response",
                            "response": {
                                "subtype": "error",
                                "request_id": req_id,
                                "error": format!("Unsupported control request: {sub}"),
                            }
                        }));
                    }
                }
            }
            "result" => {
                if let Some(sid) = msg.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty())
                    && known_sid.as_deref() != Some(sid)
                {
                    known_sid = Some(sid.to_owned());
                    out.record(&Record::ClaudeSession {
                        session_id: sid.to_owned(),
                        synced_turn: None,
                        cwd: Some(warm_key.cwd.clone()),
                        project: options.project.clone(),
                        at: Timestamp::now(),
                    });
                }
                if let Some(u) = msg.get("usage") {
                    usage = parse_claude_usage(u, &msg, announced_tools.len() as u32, live_usage.max_prompt_tokens());
                } else {
                    usage = live_usage.snapshot(announced_tools.len() as u32);
                }
                if let Some(mu) = msg.get("modelUsage").and_then(Value::as_object)
                    && let Some((canonical, _)) = mu.iter().next()
                {
                    out.resolved_model = Some(canonical.clone());
                }
                let is_error = msg.get("is_error").and_then(Value::as_bool) == Some(true);
                let sub = msg.get("subtype").and_then(Value::as_str).unwrap_or("success");
                if is_error || (sub != "success" && !sub.is_empty()) {
                    let raw_err = extract_result_error(&msg);
                    if !used_warm
                        && resume_sid.is_some()
                        && !emitted_any
                        && is_missing_session_error(&raw_err)
                    {
                        proc.shutdown();
                        return AttemptOutcome::RetryFreshSession;
                    }
                    out.send(Event::Error { text: friendly_claude_error(&raw_err), retryable: false });
                    break FinishReason::Failed;
                }
                if assistant_text.trim().is_empty()
                    && let Some(res_text) = msg.get("result").and_then(Value::as_str)
                    && !res_text.trim().is_empty()
                {
                    assistant_text.push_str(res_text);
                    out.send(Event::TextDelta { text: res_text.to_owned() });
                }
                if cancel_deadline.is_none()
                    && (subagents.will_wake() || !unread.is_empty() || !ctl.close_steering())
                {
                    earlier_replies = add_usage(earlier_replies, usage);
                    between_replies = Some(Instant::now());
                    woken = false;
                    continue;
                }
                usage = add_usage(earlier_replies, usage);
                let stop = msg.get("stop_reason").and_then(Value::as_str).unwrap_or("end_turn");
                break if stop == "cancelled" || cancel_deadline.is_some() {
                    FinishReason::Cancelled
                } else {
                    FinishReason::Answered
                };
            }
            _ => {}
        }
    };

    if between_replies.is_some() {
        // It ended waiting, after a reply already counted here.
        usage = earlier_replies;
    }

    if reason == FinishReason::Answered
        && let Some(ref sid) = known_sid
    {
        out.record(&Record::ClaudeSession {
            session_id: sid.clone(),
            synced_turn: Some(out.turn),
            cwd: Some(warm_key.cwd.clone()),
            project: options.project.clone(),
            at: Timestamp::now(),
        });
    }

    if reason == FinishReason::Answered
        && !acp_pool_disabled()
        && unread.is_empty()
        && !subagents.will_wake()
        && let Some(sid) = known_sid
        && proc.is_alive()
    {
        let loaded = LoadedClaudeSession {
            session_id: sid,
            resolved_model: out.resolved_model.clone(),
            mode_id: active_mode_id,
            model_id: active_model_id,
        };
        return AttemptOutcome::Finished { reason, assistant_text, usage, park: Some((proc, loaded)) };
    }

    proc.shutdown();
    AttemptOutcome::Finished { reason, assistant_text, usage, park: None }
}

/// Generate a short conversation title using a tool-free, non-persistent
/// `claude -p` pass (`--safe-mode --tools "" --strict-mcp-config --effort low`).
pub(crate) fn generate_title_claude(spec: WrapperSpec, options: &Options, prompt_text: &str) -> Option<String> {
    let binary = spec.find_binary()?;
    let cwd = options.working_dir.clone().filter(|d| d.is_dir()).unwrap_or_else(home_dir);
    let explicit = options.model.trim();
    let model = if !explicit.is_empty() && explicit != spec.default_model_slug { explicit } else { "haiku" };
    let args = vec![
        "-p".into(),
        "--input-format".into(),
        "stream-json".into(),
        "--output-format".into(),
        "stream-json".into(),
        "--verbose".into(),
        "--include-partial-messages".into(),
        "--safe-mode".into(),
        "--tools".into(),
        "".into(),
        "--strict-mcp-config".into(),
        "--mcp-config".into(),
        r#"{"mcpServers":{}}"#.into(),
        "--no-session-persistence".into(),
        "--permission-prompts".into(),
        "none".into(),
        "--permission-mode".into(),
        "plan".into(),
        "--effort".into(),
        "low".into(),
        "--model".into(),
        model.to_owned(),
    ];

    let mut proc = ClaudeProcess::spawn(&binary, &cwd, &args, None).ok()?;
    if proc.control_call("initialize", &[], None, TITLE_TIMEOUT).is_err() {
        proc.shutdown();
        return None;
    }
    let user_msg = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": prompt_text,
        }
    });
    if proc.write_json(&user_msg).is_err() {
        proc.shutdown();
        return None;
    }

    let mut raw_title = String::new();
    let deadline = Instant::now() + TITLE_TIMEOUT;
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match proc.rx.recv_timeout(rem.min(POLL_INTERVAL)) {
            Ok(msg) => match msg.get("type").and_then(Value::as_str).unwrap_or("") {
                "stream_event" => {
                    if msg.pointer("/event/type").and_then(Value::as_str) == Some("content_block_delta")
                        && msg.pointer("/event/delta/type").and_then(Value::as_str) == Some("text_delta")
                        && let Some(t) = msg.pointer("/event/delta/text").and_then(Value::as_str)
                    {
                        raw_title.push_str(t);
                    }
                }
                "assistant" if raw_title.is_empty() => {
                    if let Some(blocks) = msg.pointer("/message/content").and_then(Value::as_array) {
                        for b in blocks {
                            if b.get("type").and_then(Value::as_str) == Some("text")
                                && let Some(t) = b.get("text").and_then(Value::as_str)
                            {
                                raw_title.push_str(t);
                            }
                        }
                    }
                }
                "result" => {
                    if raw_title.trim().is_empty()
                        && msg.get("is_error").and_then(Value::as_bool) != Some(true)
                        && let Some(t) = msg.get("result").and_then(Value::as_str)
                    {
                        raw_title.push_str(t);
                    }
                    break;
                }
                _ => {}
            },
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    proc.shutdown();
    crate::title::sanitize_title(&raw_title)
}

/// The results in a `user` message. `only` limits them to calls already shown.
fn send_tool_results(
    msg: &Value,
    only: Option<&HashSet<String>>,
    handled_output_tools: &mut HashSet<String>,
    subagents: &mut ClaudeAgents,
    out: &mut ClaudeOut<'_>,
) {
        if let Some(blocks) = msg.pointer("/message/content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let tid = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("cc-tool").to_owned();
                if only.is_some_and(|ids| !ids.contains(&tid)) {
                    continue;
                }
                if !handled_output_tools.insert(tid.clone()) {
                    continue;
                }
                let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                let rejected_meta = msg
                    .get("tool_result_meta")
                    .and_then(Value::as_array)
                    .is_some_and(|arr| {
                        arr.iter().any(|meta| {
                            meta.get("id").and_then(Value::as_str) == Some(tid.as_str())
                                && meta.get("non_execution_kind").and_then(Value::as_str) == Some("user-rejected")
                        })
                    });
                let text = extract_content_text(b.get("content"))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| summarize_raw_value(b.get("content")));
                let status = if rejected_meta {
                    ToolStatus::Denied
                } else if is_err {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Done
                };
                let agent = subagents.returned(&tid, status != ToolStatus::Done, b.get("content"));
                // What comes back at once from a background agent is Claude
                // Code's note to Claude, not a result: the agent's report follows.
                let text = if status == ToolStatus::Done && subagents.in_background(&tid) { String::new() } else { text };
                out.send(Event::ToolOutput {
                    id: CallId::new(tid),
                    output: ToolOutput { status, text, exit_code: None, truncated: false, image: None },
                });
                if let Some(agent) = agent {
                    out.send(Event::Subagent { agent });
                }
            }
        }
}

#[allow(clippy::too_many_arguments)]
fn handle_permission_request(
    req_id: &str,
    req: &Value,
    options: &Options,
    wall_deadline: Option<Instant>,
    proc: &mut ClaudeProcess,
    announced_tools: &mut HashSet<String>,
    handled_output_tools: &mut HashSet<String>,
    out: &mut ClaudeOut<'_>,
) {
    let tool_name = req.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
    let raw_input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let tid = req
        .get("tool_use_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("cc-perm-{req_id}"));
    let call_id = CallId::new(tid.clone());
    announced_tools.insert(tid.clone());
    // Claude asking the person something isn't an action: Act off and Bypass don't answer for them.
    if let Some(call) = asks_person(tool_name, &raw_input) {
        ask_person(req_id, &raw_input, call, call_id, wall_deadline, proc, handled_output_tools, out);
        return;
    }
    out.agents.call_with(&call_id, Some(&raw_input));
    let (title, kind, detail, read_only) = classify_claude_tool(tool_name, &raw_input, &home_dir());


    let mut options = std::borrow::Cow::Borrowed(options);
    out.ctl.refresh_mode(&mut options);
    if !options.act {
        let reason = "Act is off, so Tasuke only looks and explains.";
        send_permission_deny(proc, req_id, reason);
        handled_output_tools.insert(tid);
        out.send(Event::ToolCall {
            id: call_id.clone(),
            call: ToolCall::AcpTool { title, kind, detail, read_only },
            needs: Approval::Refused { reason: reason.into() },
        });
        out.send(Event::ToolOutput {
            id: call_id,
            output: ToolOutput {
                status: ToolStatus::Refused,
                text: reason.into(),
                exit_code: None,
                truncated: false,
                image: None,
            },
        });
        return;
    }

    let bypass = options.effective_permission_mode() == PermissionMode::Bypass;
    let ask_reason = req
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("Claude Code requested permission: {s}"))
        .unwrap_or_else(|| "Claude Code requested permission to run this action.".into());

    out.send(Event::ToolCall {
        id: call_id.clone(),
        call: ToolCall::AcpTool { title, kind, detail, read_only },
        needs: if bypass { Approval::None } else { Approval::Ask { reason: ask_reason } },
    });

    let decision = if bypass {
        Some(Decision::Allow)
    } else {
        out.ctl.wait_decision_until(&call_id, wall_deadline)
    };
    match decision {
        Some(Decision::Allow)
            if !out.ctl.cancelled() && wall_deadline.is_none_or(|until| Instant::now() < until) =>
        {
            send_permission_allow(proc, req_id, &raw_input);
            out.send(Event::ToolStarted { id: call_id });
        }
        Some(Decision::Deny { note }) => {
            let reason = note.unwrap_or_else(|| "The person declined this action.".into());
            send_permission_deny(proc, req_id, &reason);
            handled_output_tools.insert(tid);
            out.send(Event::ToolOutput {
                id: call_id,
                output: ToolOutput {
                    status: ToolStatus::Denied,
                    text: reason,
                    exit_code: None,
                    truncated: false,
                    image: None,
                },
            });
        }
        _ => {
            send_permission_deny(proc, req_id, "Action cancelled.");
            handled_output_tools.insert(tid);
            out.send(Event::ToolOutput {
                id: call_id,
                output: ToolOutput {
                    status: ToolStatus::Cancelled,
                    text: "Cancelled.".into(),
                    exit_code: None,
                    truncated: false,
                    image: None,
                },
            });
        }
    }
}

/// The question or plan in a permission request for one of Claude's tools that
/// only asks.
fn asks_person(tool: &str, input: &Value) -> Option<ToolCall> {
    match tool {
        "AskUserQuestion" => {
            let questions = serde_json::from_value(input.get("questions")?.clone()).ok()?;
            Some(ToolCall::AskUser { questions })
        }
        "ExitPlanMode" => {
            let plan = input.get("plan").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            Some(ToolCall::ReviewPlan { plan })
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn ask_person(
    req_id: &str,
    input: &Value,
    call: ToolCall,
    id: CallId,
    wall_deadline: Option<Instant>,
    proc: &mut ClaudeProcess,
    handled_output_tools: &mut HashSet<String>,
    out: &mut ClaudeOut<'_>,
) {
    let is_plan = matches!(call, ToolCall::ReviewPlan { .. });
    let reason = if is_plan { "Claude has a plan ready." } else { "Claude has a question." };
    out.send(Event::ToolCall { id: id.clone(), call, needs: Approval::Ask { reason: reason.into() } });
    let decision = out.ctl.wait_decision_until(&id, wall_deadline).filter(|_| !out.ctl.cancelled());
    let refusal = match decision {
        Some(Decision::Allow) if is_plan => {
            // A plan is made with Act off. Yes to it is yes to carrying it out, one step at a time.
            out.ctl.act_on_plan();
            send_permission_allow(proc, req_id, input);
            out.send(Event::ToolStarted { id });
            return;
        }
        Some(Decision::Answer { answers }) if !is_plan => {
            let mut input = input.clone();
            if let Some(o) = input.as_object_mut() {
                o.insert("answers".into(), json!(answers));
            }
            send_permission_allow(proc, req_id, &input);
            out.send(Event::ToolStarted { id });
            return;
        }
        Some(Decision::Deny { note }) => {
            let said = note.as_deref().map(str::trim).filter(|n| !n.is_empty());
            let text = match (is_plan, said) {
                (true, Some(n)) => format!("The person wants the plan changed: {n}"),
                (true, None) => "The person didn't approve the plan. Ask what to change.".to_owned(),
                (false, Some(n)) => format!("The person didn't choose. They said: {n}"),
                (false, None) => "The person skipped the question. Use your judgement, or stop if you can't.".to_owned(),
            };
            (ToolStatus::Denied, text)
        }
        Some(_) => (ToolStatus::Denied, "The person skipped the question.".to_owned()),
        None => (ToolStatus::Cancelled, "Cancelled.".to_owned()),
    };
    send_permission_deny(proc, req_id, &refusal.1);
    handled_output_tools.insert(id.as_str().to_owned());
    out.send(Event::ToolOutput {
        id,
        output: ToolOutput { status: refusal.0, text: refusal.1, exit_code: None, truncated: false, image: None },
    });
}

fn send_permission_allow(proc: &mut ClaudeProcess, req_id: &str, original_input: &Value) {
    let updated = if original_input.is_object() { original_input.clone() } else { json!({}) };
    let _ = proc.write_json(&json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": req_id,
            "response": {
                "behavior": "allow",
                "updatedInput": updated,
            }
        }
    }));
}

fn send_permission_deny(proc: &mut ClaudeProcess, req_id: &str, message: &str) {
    let _ = proc.write_json(&json!({
        "type": "control_response",
        "response": {
            "subtype": "success",
            "request_id": req_id,
            "response": {
                "behavior": "deny",
                "message": message,
            }
        }
    }));
}

fn send_interrupt(proc: &mut ClaudeProcess) {
    let req_id = proc.alloc_req_id("interrupt");
    let _ = proc.write_json(&json!({
        "type": "control_request",
        "request_id": req_id,
        "request": { "subtype": "interrupt" },
    }));
}

fn build_user_message(text: &str, options: &Options) -> Value {
    let sees = options.screen_vision && options.vision && options.vision_policy != crate::vision::VisionPolicy::Off;
    user_message(text, &options.attachments, options.preflight_frame.as_ref().filter(|_| sees).map(|f| (&**f, options)))
}

fn user_message(
    text: &str,
    attachments: &[crate::chat::Attachment],
    screen: Option<(&crate::vision::CapturedFrame, &Options)>,
) -> Value {
    let base_text = if text.trim().is_empty() && !attachments.is_empty() { "See the attached file(s)." } else { text };

    if attachments.is_empty() && screen.is_none() {
        return json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": base_text,
            }
        });
    }

    let mut blocks = vec![json!({ "type": "text", "text": base_text })];
    for att in attachments {
        if att.is_image() {
            match std::fs::read(&att.path) {
                Ok(bytes) => {
                    let mime = crate::vision::media_type_for(&bytes, &att.path);
                    blocks.push(json!({
                        "type": "text",
                        "text": format!("[Attached image: {} ({}, {} bytes) at {}]", att.name, mime, bytes.len(), att.path.display()),
                    }));
                    blocks.push(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": mime,
                            "data": crate::llm::base64(&bytes),
                        }
                    }));
                }
                Err(_) => {
                    blocks.push(json!({
                        "type": "text",
                        "text": format!("[Attached image {} is no longer on disk at {}]", att.name, att.path.display()),
                    }));
                }
            }
        } else if att.mime == "application/pdf"
            && let Ok(bytes) = std::fs::read(&att.path)
            && bytes.len() <= crate::chat::INLINE_PDF_LIMIT
        {
            blocks.push(json!({
                "type": "document",
                "source": {
                    "type": "base64",
                    "media_type": "application/pdf",
                    "data": crate::llm::base64(&bytes),
                },
                "title": att.name,
            }));
            blocks.push(json!({
                "type": "text",
                "text": format!("[Attached PDF: {} ({} bytes) at {}]", att.name, bytes.len(), att.path.display()),
            }));
        } else {
            let formatted = crate::chat::format_file_part_text(
                &att.path,
                &att.name,
                &att.mime,
                crate::chat::INLINE_TEXT_LIMIT,
            );
            blocks.push(json!({ "type": "text", "text": formatted }));
        }
    }

    if let Some((frame, options)) = screen
        && let Ok(encoded) = frame.encode_overview(options.vision_max_width, crate::vision::DEFAULT_JPEG_QUALITY)
    {
        blocks.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/jpeg",
                "data": crate::llm::base64(&encoded.bytes),
            }
        }));
    }

    json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": blocks,
        }
    })
}

fn random_uuid() -> String {
    let h = crate::ids::random_hex(16);
    format!("{}-{}-4{}-a{}-{}", &h[..8], &h[8..12], &h[13..16], &h[17..20], &h[20..32])
}

/// Normalize a Claude Code tool invocation into `(title, kind, detail, read_only)`
/// compatible with `ToolCall::AcpTool` and Tasuke's read-only step folding.
pub(crate) fn classify_claude_tool(tool_name: &str, input: &Value, home: &Path) -> (String, String, String, bool) {
    if let Some(mcp_name) = tool_name.strip_prefix("mcp__tasuke__") {
        let synthetic = format!("mcp_tasuke_{mcp_name}");
        let (title, detail, read_only) = classify_acp_tool(&synthetic, "other", Some(input), home);
        return (title, "other".to_owned(), detail, read_only);
    }

    match tool_name {
        "Bash" | "PowerShell" => {
            let cmd = str_field(input, &["command", "CommandLine", "cmd"]).unwrap_or(tool_name);
            let (title, detail, read_only) = classify_acp_tool(cmd, "execute", Some(input), home);
            (title, "execute".to_owned(), detail, read_only)
        }
        "Read" | "View" => {
            let (title, detail, read_only) = classify_acp_tool("File", "read", Some(input), home);
            (title, "read".to_owned(), detail, read_only)
        }
        "Glob" | "Grep" | "LS" => {
            let (title, detail, read_only) = classify_acp_tool(tool_name, "search", Some(input), home);
            (title, "search".to_owned(), detail, read_only)
        }
        "WebFetch" | "WebSearch" => {
            let (title, detail, read_only) = classify_acp_tool(tool_name, "fetch", Some(input), home);
            (title, "fetch".to_owned(), detail, read_only)
        }
        "Edit" | "MultiEdit" | "NotebookEdit" => {
            let seed = str_field(input, &["file_path", "path", "Path", "AbsolutePath", "TargetFile"])
                .map(|p| format!("File {p}"))
                .unwrap_or_else(|| tool_name.to_owned());
            let (title, detail, read_only) = classify_acp_tool(&seed, "edit", Some(input), home);
            (title, "edit".to_owned(), detail, read_only)
        }
        "Write" => {
            let seed = str_field(input, &["file_path", "path", "Path", "AbsolutePath", "TargetFile"])
                .map(|p| format!("File {p}"))
                .unwrap_or_else(|| tool_name.to_owned());
            let (title, detail, read_only) = classify_acp_tool(&seed, "write", Some(input), home);
            (title, "write".to_owned(), detail, read_only)
        }
        _ => {
            let (title, detail, read_only) = classify_acp_tool(tool_name, "other", Some(input), home);
            (title, "other".to_owned(), detail, read_only)
        }
    }
}

#[derive(Default)]
struct LiveClaudeUsage {
    completed: Usage,
    current_id: Option<String>,
    current_prompt: u64,
    current_cached: u64,
    current_cache_write: u64,
    current_output: u64,
    has_current: bool,
    seen_ids: HashSet<String>,
}

impl LiveClaudeUsage {
    fn flush_current(&mut self) {
        if !self.has_current {
            return;
        }
        self.completed.requests += 1;
        self.completed.prompt_tokens += Tokens(self.current_prompt);
        self.completed.cached_tokens += Tokens(self.current_cached);
        self.completed.cache_write_tokens += Tokens(self.current_cache_write);
        self.completed.completion_tokens += Tokens(self.current_output);
        self.completed.max_prompt_tokens = self.completed.max_prompt_tokens.max(Tokens(self.current_prompt));
        self.current_prompt = 0;
        self.current_cached = 0;
        self.current_cache_write = 0;
        self.current_output = 0;
        self.has_current = false;
        self.current_id = None;
    }

    fn on_message_start(&mut self, msg_id: Option<&str>, u: &Value) {
        self.flush_current();
        if let Some(id) = msg_id {
            self.seen_ids.insert(id.to_owned());
            self.current_id = Some(id.to_owned());
        }
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let input = n("input_tokens");
        let read = n("cache_read_input_tokens");
        let created = n("cache_creation_input_tokens");
        self.current_prompt = input + read + created;
        self.current_cached = read;
        self.current_cache_write = created;
        self.current_output = n("output_tokens");
        self.has_current = true;
    }

    fn on_message_delta(&mut self, u: &Value) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        if let Some(o) = n("output_tokens") {
            self.current_output = self.current_output.max(o);
            self.has_current = true;
        }
        if let Some(input) = n("input_tokens") {
            let read = n("cache_read_input_tokens").unwrap_or(self.current_cached);
            let created = n("cache_creation_input_tokens").unwrap_or(self.current_cache_write);
            self.current_prompt = self.current_prompt.max(input + read + created);
            self.current_cached = read;
            self.current_cache_write = created;
            self.has_current = true;
        }
    }

    fn on_assistant_message(&mut self, msg_id: Option<&str>, u: &Value) -> bool {
        if let Some(id) = msg_id
            && self.seen_ids.contains(id)
        {
            if self.current_id.as_deref() == Some(id) {
                self.on_message_delta(u);
                return true;
            }
            return false;
        }
        self.on_message_start(msg_id, u);
        true
    }

    fn max_prompt_tokens(&self) -> Tokens {
        self.completed.max_prompt_tokens.max(Tokens(self.current_prompt))
    }

    fn snapshot(&self, tool_calls: u32) -> Usage {
        let mut u = self.completed;
        if self.has_current {
            u.requests += 1;
            u.prompt_tokens += Tokens(self.current_prompt);
            u.cached_tokens += Tokens(self.current_cached);
            u.cache_write_tokens += Tokens(self.current_cache_write);
            u.completion_tokens += Tokens(self.current_output);
            u.max_prompt_tokens = u.max_prompt_tokens.max(Tokens(self.current_prompt));
        }
        u.tool_calls = tool_calls;
        u
    }
}

/// What two of Claude's replies in one turn cost together.
fn add_usage(a: Usage, b: Usage) -> Usage {
    Usage {
        prompt_tokens: a.prompt_tokens + b.prompt_tokens,
        cached_tokens: a.cached_tokens + b.cached_tokens,
        cache_write_tokens: a.cache_write_tokens + b.cache_write_tokens,
        completion_tokens: a.completion_tokens + b.completion_tokens,
        max_prompt_tokens: a.max_prompt_tokens.max(b.max_prompt_tokens),
        context_window: b.context_window.or(a.context_window),
        requests: a.requests + b.requests,
        // Counted over the whole turn already.
        tool_calls: a.tool_calls.max(b.tool_calls),
        llm_seconds: a.llm_seconds + b.llm_seconds,
    }
}

fn parse_claude_usage(u: &Value, result_msg: &Value, tool_calls: u32, observed_max_prompt: Tokens) -> Usage {
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    let input = n("input_tokens");
    let read = n("cache_read_input_tokens");
    let created = n("cache_creation_input_tokens");
    let output = n("output_tokens");
    let prompt = input + read + created;
    let requests = result_msg.get("num_turns").and_then(Value::as_u64).map(|x| x as u32).unwrap_or(1);
    let llm_seconds = result_msg
        .get("duration_api_ms")
        .or_else(|| result_msg.get("duration_ms"))
        .and_then(Value::as_f64)
        .map(|ms| (ms / 1000.0) as f32)
        .unwrap_or(0.0);
    let context_window = result_msg
        .get("modelUsage")
        .and_then(Value::as_object)
        .and_then(|mu| {
            mu.values().find_map(|entry| {
                entry
                    .get("contextWindow")
                    .or_else(|| entry.get("context_window"))
                    .and_then(Value::as_u64)
                    .filter(|&w| w > 0)
                    .map(Tokens)
            })
        });
    let max_prompt = if observed_max_prompt.0 > 0 { observed_max_prompt } else { Tokens(prompt) };
    Usage {
        prompt_tokens: Tokens(prompt),
        cached_tokens: Tokens(read),
        cache_write_tokens: Tokens(created),
        completion_tokens: Tokens(output),
        max_prompt_tokens: max_prompt,
        context_window,
        requests,
        tool_calls,
        llm_seconds,
    }
}

fn extract_result_error(msg: &Value) -> String {
    if let Some(errs) = msg.get("errors").and_then(Value::as_array) {
        let joined: Vec<&str> = errs.iter().filter_map(Value::as_str).filter(|s| !s.trim().is_empty()).collect();
        if !joined.is_empty() {
            return joined.join("; ");
        }
    }
    if let Some(res) = msg.get("result").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
        return res.to_owned();
    }
    msg.get("subtype").and_then(Value::as_str).unwrap_or("Claude Code turn failed").to_owned()
}

fn is_missing_session_error(raw: &str) -> bool {
    let low = raw.to_ascii_lowercase();
    low.contains("no conversation found") || low.contains("session not found") || low.contains("could not find session")
}

fn friendly_claude_error(raw: &str) -> String {
    let low = raw.to_ascii_lowercase();
    if low.contains("not logged in") || low.contains("authentication") || low.contains("please run /login") {
        return "Not signed in to Claude Code. Run `claude auth login` or `tasuke account login anthropic`.".into();
    }
    if low.contains("extra usage") || low.contains("third-party") || low.contains("overage") {
        return format!(
            "Claude Code reported a plan/usage credit limit ({raw}). Manage limits at {}.",
            cc_model::CLAUDE_USAGE_SETTINGS_URL
        );
    }
    format!("Claude Code error: {raw}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TurnTimeout {
    Idle,
    WallClock,
}

fn check_turn_timeout(
    now: Instant,
    idle_deadline: Option<Instant>,
    wall_deadline: Option<Instant>,
) -> Option<TurnTimeout> {
    if let Some(wall) = wall_deadline
        && now >= wall
    {
        return Some(TurnTimeout::WallClock);
    }
    if let Some(idle) = idle_deadline
        && now >= idle
    {
        return Some(TurnTimeout::Idle);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use crate::Agent;
    use crate::harness::TEST_ENV_LOCK as ENV_LOCK;
    use crate::options::DataDir;

    fn make_mock_claude(dir: &Path) -> PathBuf {
        let bin = dir.join("mock-claude");
        let log = dir.join("claude-seen.jsonl");
        let args_log = dir.join("claude-args.txt");
        let pid_log = dir.join("claude-pids.txt");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$$" >> "{pid_log}"
printf 'ARGS:%s|API_KEY:%s|EP:%s\n' "$*" "${{ANTHROPIC_API_KEY:-unset}}" "${{CLAUDE_CODE_ENTRYPOINT:-unset}}" >> "{args_log}"
sess="cc-sess-42"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{log}"
  req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"claude_code_version":"2.1.346"}}}}}}\n' "$req_id"
      ;;
    *'"subtype":"set_permission_mode"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"mode":"auto"}}}}}}\n' "$req_id"
      ;;
    *'"subtype":"set_model"'*)
      printf '{{"type":"control_response","response":{{"subtype":"success","request_id":"%s","response":{{"model":"claude-sonnet-5-5"}}}}}}\n' "$req_id"
      ;;
    *'"type":"user"'*)
      case "$line" in
        *'ASK_ME'*)
          printf '%s\n' '{{"type":"assistant","message":{{"id":"m1","content":[{{"type":"tool_use","id":"toolu_q","name":"AskUserQuestion","input":{{}}}}]}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"control_request","request_id":"q_1","request":{{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{{"questions":[{{"question":"Tea or coffee?","header":"Drink","multiSelect":false,"options":[{{"label":"Tea","description":"Hot"}},{{"label":"Coffee"}}]}}]}},"tool_use_id":"toolu_q","requires_user_interaction":true}}}}'
          IFS= read -r reply
          printf '%s\n' "$reply" >> "{log}"
          printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_q","content":"Answered"}}]}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","result":"Thanks","usage":{{"input_tokens":1,"output_tokens":1}}}}'
          ;;
        *'PLAN_IT'*)
          printf '%s\n' '{{"type":"control_request","request_id":"p_1","request":{{"subtype":"can_use_tool","tool_name":"ExitPlanMode","input":{{"plan":"1. Do it"}},"tool_use_id":"toolu_p"}}}}'
          IFS= read -r reply
          printf '%s\n' "$reply" >> "{log}"
          printf '%s\n' '{{"type":"system","subtype":"status","status":null,"permissionMode":"default"}}'
          printf '%s\n' '{{"type":"control_request","request_id":"p_2","request":{{"subtype":"can_use_tool","tool_name":"Write","input":{{"file_path":"/tmp/x","content":"x"}},"tool_use_id":"toolu_w"}}}}'
          IFS= read -r reply
          printf '%s\n' "$reply" >> "{log}"
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","result":"Did it","usage":{{"input_tokens":1,"output_tokens":1}}}}'
          ;;
        *'STEER_MID'*)
          printf '%s\n' '{{"type":"command_lifecycle","command_uuid":"first","state":"started"}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Starting."}}}},"parent_tool_use_id":null}}'
          IFS= read -r steer
          printf '%s\n' "$steer" >> "{log}"
          uuid=$(printf '%s' "$steer" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
          printf '{{"type":"user","message":{{"role":"user","content":"x"}},"isReplay":true,"uuid":"%s"}}\n' "$uuid"
          printf '{{"type":"command_lifecycle","command_uuid":"%s","state":"started"}}\n' "$uuid"
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Changed course."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          ;;
        *'STEER_LATE'*)
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"First answer."}}}},"parent_tool_use_id":null}}'
          IFS= read -r steer
          printf '%s\n' "$steer" >> "{log}"
          uuid=$(printf '%s' "$steer" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          printf '{{"type":"command_lifecycle","command_uuid":"%s","state":"started"}}\n' "$uuid"
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Second answer."}}}},"parent_tool_use_id":null}}'
          printf '{{"type":"user","message":{{"role":"user","content":"x"}},"isReplay":true,"uuid":"%s"}}\n' "$uuid"
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":20,"output_tokens":2}}}}'
          ;;
        *'STEER_UNREAD'*)
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Working."}}}},"parent_tool_use_id":null}}'
          IFS= read -r steer
          printf '%s\n' '{{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"cc-sess-42","result":"boom"}}'
          ;;
        *'SHELL_LATER'*)
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"Build it"}}]}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Building."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          sleep 1
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}'
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-opus-5-5"}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m2","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"It built."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":20,"output_tokens":1}}}}'
          ;;
        *'SHELL_AS_IT_ENDS'*)
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"Build it"}}]}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Building."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          sleep 1
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-opus-5-5"}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m2","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"It built."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":20,"output_tokens":1}}}}'
          ;;
        *'SHELL_BEFORE_REPLY'*)
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"Build it"}}]}}'
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Building."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          sleep 1
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-opus-5-5"}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m2","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"It built."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":20,"output_tokens":1}}}}'
          ;;
        *'SHELL_HEARD'*)
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"Build it"}}]}}'
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[]}}'
          printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_b","content":"ok"}}]}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"It built."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          ;;
        *'SHELL_FOREVER'*)
          printf '%s\n' '{{"type":"system","subtype":"background_tasks_changed","tasks":[{{"task_id":"b1","task_type":"local_bash","description":"Build it"}}]}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Serving."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          ;;
        *'IN_BACKGROUND'*)
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m1","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"assistant","message":{{"id":"m1","model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"toolu_a","name":"Agent","input":{{"description":"Review the parser","prompt":"p","run_in_background":true}}}}]}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"system","subtype":"task_started","task_id":"t1","tool_use_id":"toolu_a","description":"Review the parser","is_backgrounded":true,"spawn_depth":1,"task_type":"local_agent"}}'
          printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_a","content":"Async agent launched successfully."}}]}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Launched."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"output_tokens":1}}}}'
          printf '%s\n' '{{"type":"assistant","message":{{"id":"c1","model":"claude-haiku-5-5","content":[{{"type":"text","text":"CHILD TEXT"}},{{"type":"tool_use","id":"toolu_c","name":"Bash","input":{{"command":"ls","description":"List files"}}}}]}},"parent_tool_use_id":"toolu_a"}}'
          printf '%s\n' '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_c","content":"a b"}}]}},"parent_tool_use_id":"toolu_a"}}'
          printf '%s\n' '{{"type":"system","subtype":"task_notification","task_id":"t1","tool_use_id":"toolu_a","status":"completed","summary":"The parser is fine."}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"message_start","message":{{"id":"m2","model":"claude-opus-5-5"}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"It finished."}}}},"parent_tool_use_id":null}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":20,"output_tokens":2}}}}'
          ;;
        *'"OVERAGE"'*)
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-haiku-5-5"}}'
          printf '%s\n' '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","isUsingOverage":true}}}}'
          printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_2","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Overage reply."}}}}}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":5,"cache_read_input_tokens":10,"cache_creation_input_tokens":0,"output_tokens":3}}}}'
          ;;
        *'"SECOND"'*|*'HANDOFF_TURN'*)
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-sonnet-5-5"}}'
          printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_3","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Warm second turn."}}}}}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":3,"cache_read_input_tokens":20,"cache_creation_input_tokens":0,"output_tokens":4}}}}'
          ;;
        *'"TITLE"'*|*'Generate'*|*'short, descriptive title'*)
          printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_t","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Fix Sound Service"}}}}}}'
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-title","result":"Fix Sound Service"}}'
          ;;
        *)
          printf '%s\n' '{{"type":"system","subtype":"init","session_id":"cc-sess-42","model":"claude-opus-5-5"}}'
          printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_1","event":{{"type":"message_start","message":{{"id":"msg_1","model":"claude-opus-5-5"}}}}}}'
          printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_1","event":{{"type":"content_block_delta","delta":{{"type":"thinking_delta","thinking":"Thinking via Claude CLI"}}}}}}'
          printf '%s\n' '{{"type":"control_request","request_id":"perm_1","request":{{"subtype":"can_use_tool","tool_name":"Bash","input":{{"command":"touch /tmp/x","description":"Create file"}},"description":"Create file","tool_use_id":"toolu_1"}}}}'
          IFS= read -r perm_reply
          printf '%s\n' "$perm_reply" >> "{log}"
          case "$perm_reply" in
            *'"behavior":"allow"'*)
              printf '%s\n' '{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"ok","is_error":false}}]}}}}'
              printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_1","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Created it."}}}}}}'
              printf '%s\n' '{{"type":"assistant","message":{{"id":"msg_1","model":"claude-opus-5-5","content":[{{"type":"text","text":"Created it."}}]}}}}'
              ;;
            *)
              printf '%s\n' '{{"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"declined","is_error":true}}]}},"tool_result_meta":[{{"id":"toolu_1","non_execution_kind":"user-rejected"}}]}}'
              printf '%s\n' '{{"type":"stream_event","api_message_id":"msg_1","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Cancelled as asked."}}}}}}'
              ;;
          esac
          printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"cc-sess-42","usage":{{"input_tokens":10,"cache_read_input_tokens":40,"cache_creation_input_tokens":5,"output_tokens":7}}}}'
          ;;
      esac
      ;;
  esac
done
"#,
            log = log.display(),
            args_log = args_log.display(),
            pid_log = pid_log.display(),
        );
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    /// Run one turn against the mock, answering what asks with `decide`.
    /// Returns its events and what was written to Claude.
    fn mock_turn(name: &str, prompt: &str, act: bool, decide: impl Fn(&ToolCall) -> Decision) -> (Vec<Event>, String) {
        let (events, seen, _) = mock_steered(name, prompt, act, decide, None);
        (events, seen)
    }

    /// As [`mock_turn`], sending `steer` once Claude has said something, and
    /// returning the conversation as another model would continue it.
    fn mock_steered(
        name: &str,
        prompt: &str,
        act: bool,
        decide: impl Fn(&ToolCall) -> Decision,
        mut steer: Option<&str>,
    ) -> (Vec<Event>, String, Vec<Message>) {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-agent-claude-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = make_mock_claude(&root);
        let prev = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };
        let mut opts = Options::new("", "claude-opus-5-5");
        opts.data_dir = DataDir::new(root.join("data"));
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);
        opts.act = act;
        opts.set_permission_mode(if act { PermissionMode::Bypass } else { PermissionMode::Manual });
        let session = Session::create(&opts.data_dir).unwrap();
        let started = Instant::now();
        let handle = Agent::start(&session, prompt, opts);
        let mut events = Vec::new();
        for ev in handle.events() {
            if let Event::ToolCall { id, needs, call } = &ev
                && needs.asks()
            {
                handle.decide(id, decide(call));
            }
            if matches!(ev, Event::TextDelta { .. })
                && let Some(text) = steer.take()
            {
                assert!(handle.steer(crate::Steer { id: "s1".into(), text: text.into(), attachments: Vec::new() }));
            }
            events.push(ev);
        }
        assert!(started.elapsed() < WAKE_GRACE, "waited for Claude to wake when it wasn't going to: {events:?}");
        assert!(!handle.steer(crate::Steer { id: "late".into(), text: "late".into(), attachments: Vec::new() }));
        handle.join();
        shutdown_warm_claude();
        let (history, _) = session.history().unwrap();
        match prev {
            Some(v) => unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", v) },
            None => unsafe { std::env::remove_var("TASUKE_CLAUDE_BIN") },
        }
        let seen = fs::read_to_string(root.join("claude-seen.jsonl")).unwrap();
        let _ = fs::remove_dir_all(&root);
        (events, seen, history)
    }

    /// What was said by whom, in order, with the person's words in brackets.
    fn said(events: &[Event]) -> String {
        events
            .iter()
            .filter_map(|e| match e {
                Event::TextDelta { text } => Some(text.clone()),
                Event::Steered { id, text, .. } => Some(format!(" [{id}: {text}] ")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_message_sent_mid_turn_is_read_in_the_same_turn() {
        let (events, seen, history) =
            mock_steered("steer-mid", "STEER_MID", true, |c| panic!("{c:?}"), Some("go left"));
        assert!(seen.contains(r#""content":"go left""#), "{seen}");
        assert_eq!(said(&events), "Starting. [s1: go left] Changed course.");
        let Some(Event::TurnFinished { reason, usage, .. }) = events.last() else { panic!() };
        assert_eq!((*reason, usage.prompt_tokens.0), (FinishReason::Answered, 10));
        let history: Vec<String> = history.iter().map(|m| m.content.text()).collect();
        assert_eq!(history, ["STEER_MID", "Starting.", "go left", "Changed course."]);
    }

    #[test]
    fn a_message_that_arrives_as_claude_finishes_is_answered_before_the_turn_ends() {
        let (events, _, _) = mock_steered("steer-late", "STEER_LATE", true, |c| panic!("{c:?}"), Some("and?"));
        assert_eq!(said(&events), "First answer. [s1: and?] Second answer.");
        let Some(Event::TurnFinished { reason, usage, .. }) = events.last() else { panic!() };
        assert_eq!((*reason, usage.prompt_tokens.0), (FinishReason::Answered, 30), "both replies are counted");
    }

    #[test]
    fn a_message_claude_never_read_isnt_said_to_be_read() {
        let (events, _, _) = mock_steered("steer-unread", "STEER_UNREAD", true, |c| panic!("{c:?}"), Some("hey"));
        assert!(!events.iter().any(|e| matches!(e, Event::Steered { .. })), "{events:?}");
        assert!(matches!(events.last(), Some(Event::TurnFinished { reason: FinishReason::Failed, .. })));
    }

    #[test]
    fn uuids_are_well_formed() {
        let u = random_uuid();
        let lens: Vec<usize> = u.split('-').map(str::len).collect();
        assert_eq!(lens, [8, 4, 4, 4, 12], "{u}");
    }

    #[test]
    fn a_question_is_the_persons_even_in_bypass_and_their_answer_reaches_claude() {
        let (events, seen) = mock_turn("question", "ASK_ME", true, |call| {
            let ToolCall::AskUser { questions } = call else { panic!("{call:?}") };
            assert_eq!((questions[0].header.as_str(), questions[0].options.len()), ("Drink", 2));
            Decision::Answer { answers: [("Tea or coffee?".to_owned(), "Tea".to_owned())].into() }
        });
        assert!(seen.contains(r#""answers":{"Tea or coffee?":"Tea"}"#), "{seen}");
        assert!(events.iter().any(|e| matches!(e, Event::ToolOutput { output, .. } if output.text == "Answered")));

        let (events, seen) = mock_turn("skipped", "ASK_ME", false, |_| Decision::Deny { note: Some("neither".into()) });
        assert!(seen.contains(r#""behavior":"deny""#) && seen.contains("They said: neither"), "{seen}");
        assert_eq!(events.iter().filter(|e| matches!(e, Event::ToolOutput { .. })).count(), 1);
    }

    #[test]
    fn approving_a_plan_lets_the_turn_act_but_still_asks() {
        let (events, seen) = mock_turn("plan", "PLAN_IT", false, |_| Decision::Allow);
        let asked: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolCall { call, needs, .. } if needs.asks() => Some(call.tool_name()),
                _ => None,
            })
            .collect();
        assert_eq!(asked, ["review_plan", "acp_tool"], "{events:?}");
        assert_eq!(seen.matches(r#""behavior":"allow""#).count(), 2, "{seen}");

        let (events, seen) = mock_turn("no-plan", "PLAN_IT", false, |_| Decision::Deny { note: Some("smaller".into()) });
        assert!(seen.contains("wants the plan changed: smaller"), "{seen}");
        let refused = |e: &Event| matches!(e, Event::ToolCall { needs: Approval::Refused { .. }, .. });
        assert!(events.iter().any(refused), "Act stays off: {events:?}");
    }

    #[test]
    fn a_turn_lasts_until_claude_has_heard_from_its_background_commands() {
        for (name, prompt) in [
            ("shell-later", "SHELL_LATER"),
            ("shell-as-it-ends", "SHELL_AS_IT_ENDS"),
            ("shell-before-reply", "SHELL_BEFORE_REPLY"),
        ] {
            let (events, _) = mock_turn(name, prompt, true, |c| panic!("{c:?}"));
            assert_eq!(said(&events), "Building.\n\nIt built.", "{prompt}");
            let Some(Event::TurnFinished { reason, usage, .. }) = events.last() else { panic!() };
            assert_eq!((*reason, usage.prompt_tokens.0), (FinishReason::Answered, 30), "{prompt}");
        }
    }

    #[test]
    fn a_command_claude_already_heard_from_doesnt_hold_the_turn() {
        let (events, _) = mock_turn("shell-heard", "SHELL_HEARD", true, |c| panic!("{c:?}"));
        assert_eq!(said(&events), "It built.");
    }

    #[test]
    fn a_command_that_never_ends_is_given_up_on_and_said_so() {
        let (events, _) = mock_turn("shell-forever", "SHELL_FOREVER", true, |c| panic!("{c:?}"));
        assert_eq!(said(&events), "Serving.");
        assert!(
            events.iter().any(|e| matches!(e, Event::Notice { text, .. } if text.contains("Build it"))),
            "{events:?}"
        );
        let Some(Event::TurnFinished { reason, usage, .. }) = events.last() else { panic!() };
        assert_eq!((*reason, usage.prompt_tokens.0), (FinishReason::Answered, 10));
    }

    #[test]
    fn a_background_agent_is_followed_and_the_turn_lasts_until_claude_has_heard_from_it() {
        let (events, _) = mock_turn("background", "IN_BACKGROUND", true, |c| panic!("{c:?}"));
        let agents: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Subagent { agent: a } => Some((a.status, a.activity.as_str(), a.model.as_deref())),
                _ => None,
            })
            .collect();
        use crate::event::SubagentStatus::{Done, Running};
        assert_eq!(
            agents,
            [
                (Running, "", None),
                (Running, "Bash: List files", Some("claude-haiku-5-5")),
                (Done, "The parser is fine.", Some("claude-haiku-5-5")),
            ]
        );
        let text: String =
            events.iter().filter_map(|e| if let Event::TextDelta { text } = e { Some(text.as_str()) } else { None }).collect();
        assert_eq!(text, "Launched.\n\nIt finished.", "nothing the agent said is Claude's");
        let calls = events.iter().filter(|e| matches!(e, Event::ToolCall { .. })).count();
        assert_eq!(calls, 1, "the agent's own calls aren't the conversation's");
        assert!(
            events.iter().any(|e| matches!(e, Event::ToolOutput { output, .. } if output.text.is_empty())),
            "Claude Code's note that it launched isn't a result"
        );
        let Some(Event::TurnFinished { reason, usage, resolved_model, .. }) = events.last() else { panic!() };
        assert_eq!((*reason, usage.prompt_tokens.0), (FinishReason::Answered, 30));
        assert_eq!(resolved_model.as_deref(), Some("claude-opus-5-5"), "not the agent's model");
    }

    #[test]
    fn claude_turn_streams_handles_permission_allow_dedups_text_and_saves_session() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-agent-claude-ok-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = make_mock_claude(&root);
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        let prev_key = std::env::var_os("ANTHROPIC_API_KEY");
        // SAFETY: guarded by ENV_LOCK across tests in this module.
        unsafe {
            std::env::set_var("TASUKE_CLAUDE_BIN", &bin);
            std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-api03-must-strip");
            // Set when the tests themselves are run by Claude Code.
            std::env::remove_var("CLAUDE_CODE_ENTRYPOINT");
        }

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();
        let mut opts = Options::new("", "claude-opus-5-5");
        opts.data_dir = data_dir.clone();
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);
        opts.thinking_effort = Some(ThinkingEffort::High);
        opts.act = true;
        opts.set_permission_mode(PermissionMode::Manual);

        let handle = Agent::start(&session, "Please touch /tmp/x", opts);
        let mut events = Vec::new();
        for ev in handle.events() {
            if let Event::ToolCall { id, needs, .. } = &ev
                && needs.asks()
            {
                handle.decide(id, Decision::Allow);
            }
            events.push(ev);
        }
        handle.join();

        shutdown_warm_claude();
        match prev_bin {
            Some(v) => unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", v) },
            None => unsafe { std::env::remove_var("TASUKE_CLAUDE_BIN") },
        }
        match prev_key {
            Some(v) => unsafe { std::env::set_var("ANTHROPIC_API_KEY", v) },
            None => unsafe { std::env::remove_var("ANTHROPIC_API_KEY") },
        }

        let text: String = events
            .iter()
            .filter_map(|e| match e {
                Event::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "Created it.", "must deduplicate assistant block after stream_event");
        assert!(events.iter().any(|e| matches!(e, Event::ReasoningDelta { text } if text.contains("Claude CLI"))));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::TurnFinished { reason: FinishReason::Answered, usage, resolved_model: Some(m), .. }
                if usage.prompt_tokens.0 == 55 && usage.cached_tokens.0 == 40 && usage.completion_tokens.0 == 7 && m == "claude-opus-5-5"
        )), "{events:?}");

        let reloaded = Session::load(&data_dir, session.id()).unwrap();
        assert_eq!(reloaded.claude_session_id().as_deref(), Some("cc-sess-42"));

        let args = fs::read_to_string(root.join("claude-args.txt")).unwrap();
        assert!(args.contains("API_KEY:unset"), "{args}");
        assert!(args.contains("EP:unset"), "{args}");
        assert!(args.contains("--strict-mcp-config"), "{args}");
        assert!(args.contains("--permission-prompt-tool stdio"), "{args}");
        assert!(!args.contains("--bare"), "{args}");

        let seen = fs::read_to_string(root.join("claude-seen.jsonl")).unwrap();
        assert!(seen.contains(r#""behavior":"allow""#), "{seen}");
        assert!(seen.contains(r#""updatedInput""#), "{seen}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_act_off_refuses_mutations_and_warns_on_overage() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-agent-claude-ro-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = make_mock_claude(&root);
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();
        let mut opts = Options::new("", "claude-haiku-5-5");
        opts.data_dir = data_dir;
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);
        opts.act = false;
        opts.set_permission_mode(PermissionMode::Bypass);

        let handle = Agent::start(&session, "Run something", opts.clone());
        let events: Vec<_> = handle.events().into_iter().collect();
        handle.join();
        assert!(events.iter().any(|e| matches!(e, Event::ToolCall { needs: Approval::Refused { .. }, .. })));
        let args = fs::read_to_string(root.join("claude-args.txt")).unwrap();
        assert!(args.contains("--permission-mode plan"), "{args}");
        assert!(!args.contains("--allow-dangerously-skip-permissions"), "{args}");

        // Now verify overage rate_limit_event surfaces a visible warning notice.
        let session2 = Session::create(&opts.data_dir).unwrap();
        opts.act = true;
        let handle2 = Agent::start(&session2, "OVERAGE", opts);
        let events2: Vec<_> = handle2.events().into_iter().collect();
        handle2.join();
        assert!(
            events2.iter().any(|e| matches!(e, Event::Notice { level: Level::Warning, text } if text.contains("Extra Usage"))),
            "{events2:?}"
        );

        shutdown_warm_claude();
        match prev_bin {
            Some(v) => unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", v) },
            None => unsafe { std::env::remove_var("TASUKE_CLAUDE_BIN") },
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_warm_pool_reuses_same_session_and_title_passes_zero_tools() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-agent-claude-warm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = make_mock_claude(&root);
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();
        let mut opts = Options::new("", "claude-opus-5-5");
        opts.data_dir = data_dir;
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);
        opts.act = true;
        opts.set_permission_mode(PermissionMode::Bypass);

        let h1 = Agent::start(&session, "First", opts.clone());
        let _ev1: Vec<_> = h1.events().into_iter().collect();
        h1.join();

        opts.model = "claude-sonnet-5-5".into();
        let h2 = Agent::start(&session, "SECOND", opts.clone());
        let ev2: Vec<_> = h2.events().into_iter().collect();
        h2.join();
        assert!(ev2.iter().any(|e| matches!(e, Event::TextDelta { text } if text == "Warm second turn.")), "{ev2:?}");

        let pids: Vec<String> = fs::read_to_string(root.join("claude-pids.txt"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(pids.len(), 1, "consecutive turns in same session should reuse warm claude process: {pids:?}");

        let title = crate::title::generate_title(&opts, "why did sound break?", None);
        assert_eq!(title.as_deref(), Some("Fix Sound Service"));
        let args = fs::read_to_string(root.join("claude-args.txt")).unwrap();
        assert!(args.contains("--safe-mode --tools  --strict-mcp-config"), "title call must disable tools: {args}");

        shutdown_warm_claude();
        match prev_bin {
            Some(v) => unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", v) },
            None => unsafe { std::env::remove_var("TASUKE_CLAUDE_BIN") },
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_claude_tool_maps_mcp_and_builtin_tools_cleanly() {
        let home = PathBuf::from("/home/u");
        let (t, k, d, ro) = classify_claude_tool("mcp__tasuke__search_conversations", &json!({"query": "audio"}), &home);
        assert_eq!((t.as_str(), k.as_str(), d.as_str(), ro), ("mcp_tasuke_search_conversations", "other", "audio", true));

        let (t, k, _, ro) = classify_claude_tool("Read", &json!({"file_path": "/etc/hosts"}), &home);
        assert_eq!((t.as_str(), k.as_str(), ro), ("/etc/hosts", "read", true));

        let (t, k, _, ro) = classify_claude_tool("Edit", &json!({"file_path": "/tmp/a.rs"}), &home);
        assert_eq!((t.as_str(), k.as_str(), ro), ("/tmp/a.rs", "edit", false));

        let (t, k, _, ro) = classify_claude_tool("Bash", &json!({"command": "ls -la"}), &home);
        assert_eq!((t.as_str(), k.as_str(), ro), ("ls -la", "execute", true));

        let (t, _, d, ro) = classify_claude_tool(
            "mcp__tasuke__delegate_task",
            &json!({"target": "google/gemini-4-neon-high", "task": "Review diff"}),
            &home,
        );
        assert_eq!((t.as_str(), d.as_str(), ro), ("mcp_tasuke_delegate_task", "google/gemini-4-neon-high: Review diff", false));

        let (t, _, _, ro) = classify_claude_tool("mcp__tasuke__list_agents", &json!({}), &home);
        assert_eq!((t.as_str(), ro), ("mcp_tasuke_list_agents", true));
    }

    #[test]
    fn claude_mid_session_handoff_injects_only_unsynced_turns() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-agent-claude-handoff-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = make_mock_claude(&root);
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();
        // Turn 1: simulated prior native GPT/local turn.
        {
            let mut w = Writer::open(&session).unwrap();
            w.append(&Record::User {
                turn: TurnNumber(1),
                text: "ALPHA_PRIOR_QUESTION".into(),
                attachments: vec![],
                at: Timestamp::now(),
            })
            .unwrap();
            w.append(&Record::Event {
                turn: TurnNumber(1),
                event: Event::TextDelta { text: "ALPHA_PRIOR_ANSWER".into() },
            })
            .unwrap();
        }

        let mut opts = Options::new("", "claude-sonnet-5-5");
        opts.data_dir = data_dir;
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);
        opts.act = true;
        opts.set_permission_mode(PermissionMode::Bypass);

        // Turn 2: first Claude CLI turn must receive Turn 1 handoff.
        let h2 = Agent::start(&session, "HANDOFF_TURN_2", opts.clone());
        let _ev2: Vec<_> = h2.events().into_iter().collect();
        h2.join();

        // Turn 3: consecutive Claude CLI turn must NOT re-inject Turn 1 or Turn 2.
        let h3 = Agent::start(&session, "HANDOFF_TURN_3", opts.clone());
        let _ev3: Vec<_> = h3.events().into_iter().collect();
        h3.join();

        // Turn 4: simulate bouncing to another provider mid-session.
        {
            let mut w = Writer::open(&session).unwrap();
            w.append(&Record::User {
                turn: TurnNumber(4),
                text: "BETA_OTHER_PROVIDER_Q".into(),
                attachments: vec![],
                at: Timestamp::now(),
            })
            .unwrap();
            w.append(&Record::Event {
                turn: TurnNumber(4),
                event: Event::TextDelta { text: "BETA_OTHER_PROVIDER_A".into() },
            })
            .unwrap();
        }

        // Turn 5: returning to Claude CLI must inject ONLY Turn 4.
        let h5 = Agent::start(&session, "HANDOFF_TURN_5", opts);
        let _ev5: Vec<_> = h5.events().into_iter().collect();
        h5.join();

        let seen: Vec<String> = fs::read_to_string(root.join("claude-seen.jsonl"))
            .unwrap()
            .lines()
            .filter(|l| l.contains("\"type\":\"user\""))
            .map(str::to_owned)
            .collect();
        assert_eq!(seen.len(), 3, "expected 3 user turns sent to claude: {seen:?}");
        assert!(seen[0].contains("ALPHA_PRIOR_QUESTION") && seen[0].contains("ALPHA_PRIOR_ANSWER"), "turn 2 handoff: {}", seen[0]);
        assert!(!seen[1].contains("ALPHA_PRIOR_QUESTION") && !seen[1].contains("Prior conversation context"), "turn 3 must not re-inject: {}", seen[1]);
        assert!(seen[2].contains("BETA_OTHER_PROVIDER_Q") && seen[2].contains("BETA_OTHER_PROVIDER_A"), "turn 5 must inject missed turn 4: {}", seen[2]);
        assert!(!seen[2].contains("ALPHA_PRIOR_QUESTION"), "turn 5 must not re-inject old synced turn 1: {}", seen[2]);

        shutdown_warm_claude();
        match prev_bin {
            Some(v) => unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", v) },
            None => unsafe { std::env::remove_var("TASUKE_CLAUDE_BIN") },
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn live_claude_usage_tracks_per_step_peak_and_context_window() {
        let mut live = LiveClaudeUsage::default();
        live.on_message_start(
            Some("msg_1"),
            &json!({"input_tokens": 500, "cache_read_input_tokens": 4_000, "cache_creation_input_tokens": 300, "output_tokens": 2}),
        );
        live.on_message_delta(&json!({"output_tokens": 120}));
        let snap1 = live.snapshot(1);
        assert_eq!(snap1.prompt_tokens, Tokens(4_800));
        assert_eq!(snap1.cached_tokens, Tokens(4_000));
        assert_eq!(snap1.cache_write_tokens, Tokens(300));
        assert_eq!(snap1.completion_tokens, Tokens(120));
        assert_eq!(snap1.max_prompt_tokens, Tokens(4_800));

        // Second step in same turn grows context to 5_500.
        live.on_message_start(
            Some("msg_2"),
            &json!({"input_tokens": 700, "cache_read_input_tokens": 4_800, "cache_creation_input_tokens": 0, "output_tokens": 1}),
        );
        live.on_message_delta(&json!({"output_tokens": 90}));
        let snap2 = live.snapshot(1);
        assert_eq!(snap2.prompt_tokens, Tokens(10_300));
        assert_eq!(snap2.max_prompt_tokens, Tokens(5_500));
        assert_eq!(snap2.completion_tokens, Tokens(210));
        assert_eq!(snap2.requests, 2);

        // Final `result` keeps peak single-request prompt (`5_500`), not the sum (`10_300`), and captures contextWindow.
        let result_msg = json!({
            "num_turns": 2,
            "duration_api_ms": 2500,
            "modelUsage": {
                "claude-sonnet-5-5": {
                    "contextWindow": 1_000_000
                }
            }
        });
        let final_u = parse_claude_usage(
            &json!({"input_tokens": 1_200, "cache_read_input_tokens": 8_800, "cache_creation_input_tokens": 300, "output_tokens": 210}),
            &result_msg,
            1,
            live.max_prompt_tokens(),
        );
        assert_eq!(final_u.prompt_tokens, Tokens(10_300));
        assert_eq!(final_u.cached_tokens, Tokens(8_800));
        assert_eq!(final_u.cache_write_tokens, Tokens(300));
        assert_eq!(final_u.max_prompt_tokens, Tokens(5_500));
        assert_eq!(final_u.context_window, Some(Tokens(1_000_000)));
    }

    #[test]
    fn claude_cli_rate_limit_events_emit_live_snapshot_and_persist_merged_windows() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shutdown_warm_claude();
        let root = std::env::temp_dir().join(format!("tasuke-claude-rl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let bin = root.join("mock-claude-rl");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"models":[{"value":"claude-sonnet-5-5","displayName":"Claude Sonnet 5.5"}]}}}\n' "$req_id"
      ;;
    *'"type":"user"'*)
      printf '{"type":"system","subtype":"init","session_id":"cc-rl-1","model":"claude-sonnet-5-5"}\n'
      printf '{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"five_hour","status":"allowed_warning","utilization":0.84,"resetsAt":2000000000,"isUsingOverage":false}}\n'
      printf '{"type":"rate_limit_event","rate_limit_info":{"rateLimitType":"seven_day","status":"allowed","utilization":0.32,"resetsAt":2000500000,"isUsingOverage":false}}\n'
      printf '{"type":"assistant","message":{"id":"msg_rl","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Done."}]}}\n'
      printf '{"type":"result","subtype":"success","session_id":"cc-rl-1","is_error":false,"num_turns":1,"duration_api_ms":900,"usage":{"input_tokens":400,"cache_read_input_tokens":1200,"cache_creation_input_tokens":0,"output_tokens":20},"modelUsage":{"claude-sonnet-5-5":{"contextWindow":1000000}}}\n'
      ;;
  esac
done
"#;
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();
        let mut opts = Options::new("", "claude-sonnet-5-5");
        opts.data_dir = data_dir.clone();
        opts.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts.claude_cli_override = Some(true);

        let handle = Agent::start(&session, "check limits", opts);
        let events: Vec<Event> = handle.events().into_iter().collect();
        handle.join();

        let rl_events: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::RateLimitUpdated { snapshot } => Some(snapshot.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(rl_events.len(), 2, "{events:?}");
        let last = rl_events.last().unwrap();
        assert_eq!(last.provider, tasuke_models::CloudProvider::Anthropic);
        assert_eq!(last.auth_kind, tasuke_models::LimitAuthKind::ClaudeCli);
        assert_eq!(last.windows.len(), 2);
        assert_eq!(last.windows[0].id, "five_hour");
        assert_eq!(last.windows[1].id, "seven_day");

        let loaded = tasuke_models::RateLimitStore::load(&data_dir.path().join("limits.json"));
        assert_eq!(loaded.snapshots.len(), 1);
        assert_eq!(loaded.snapshots[0].windows.len(), 2);
        let raw_session = fs::read_to_string(session.path()).unwrap();
        assert!(!raw_session.contains("rate_limit_updated"), "{raw_session}");

        shutdown_warm_claude();
        // SAFETY: guarded by ENV_LOCK.
        unsafe {
            match prev_bin {
                Some(v) => std::env::set_var("TASUKE_CLAUDE_BIN", v),
                None => std::env::remove_var("TASUKE_CLAUDE_BIN"),
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn claude_cli_cwd_change_restarts_without_resume_and_replays_handoff() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        shutdown_warm_claude();
        let root = std::env::temp_dir().join(format!("tasuke-claude-cwd-restart-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir_a = root.join("checkout-a");
        let dir_b = root.join("checkout-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();

        let bin = make_mock_claude(&root);
        let prev_bin = std::env::var_os("TASUKE_CLAUDE_BIN");
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_CLAUDE_BIN", &bin) };

        let data_dir = DataDir::new(root.join("data"));
        let session = Session::create(&data_dir).unwrap();

        // Turn 1 in dir_a creates Claude session cc-sess-42.
        let mut opts1 = Options::new("", "claude-sonnet-5-5");
        opts1.data_dir = data_dir.clone();
        opts1.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts1.claude_cli_override = Some(true);
        opts1.working_dir = Some(dir_a.clone());
        let h1 = Agent::start(&session, "OVERAGE", opts1);
        for _ in h1.events() {}
        h1.join();

        let args_after_1 = fs::read_to_string(root.join("claude-args.txt")).unwrap();
        assert!(!args_after_1.contains("--resume"), "turn 1 should not resume: {args_after_1}");

        // Turn 2 switches cwd to dir_b: must NOT pass --resume and MUST replay turn 1 in handoff.
        let mut opts2 = Options::new("", "claude-sonnet-5-5");
        opts2.data_dir = data_dir.clone();
        opts2.provider = Some(tasuke_models::CloudProvider::Anthropic);
        opts2.claude_cli_override = Some(true);
        opts2.working_dir = Some(dir_b.clone());
        let h2 = Agent::start(&session, "HANDOFF_TURN", opts2);
        for _ in h2.events() {}
        h2.join();

        let args_after_2 = fs::read_to_string(root.join("claude-args.txt")).unwrap();
        assert!(
            !args_after_2.contains("--resume"),
            "cwd change must start a fresh Claude session without --resume: {args_after_2}"
        );
        let log = fs::read_to_string(root.join("claude-seen.jsonl")).unwrap();
        assert!(
            log.contains("OVERAGE"),
            "fresh session after cwd change should receive handoff transcript: {log}"
        );

        shutdown_warm_claude();
        // SAFETY: guarded by ENV_LOCK.
        unsafe {
            match prev_bin {
                Some(v) => std::env::set_var("TASUKE_CLAUDE_BIN", v),
                None => std::env::remove_var("TASUKE_CLAUDE_BIN"),
            }
        }
        let _ = fs::remove_dir_all(&root);
    }
}
