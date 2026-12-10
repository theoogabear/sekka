//! Official Google Antigravity Agent Client Protocol (ACP) integration.
//!
//! Runs the unmodified `antigravity` / `agy` CLI over stdio JSON-RPC (`acp --stdio`)
//! and identifies Tasuke honestly via `clientInfo: { name: "tasuke", ... }`.
//!
//! Compliance boundaries:
//! - Tasuke never reads, extracts, stores, or proxies Google OAuth tokens.
//! - Authentication is owned entirely by the unmodified `antigravity acp --login`
//!   command inside an isolated `--gemini-dir` under Tasuke's data directory.
//! - Never spoofs another client's `clientInfo.name` (e.g. `zed`, `xcode`, `t3code`).

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use crate::cloud::CloudModelInfo;
use crate::config::Paths;

/// Honest ACP client identifier sent in `initialize.params.clientInfo.name`.
pub const CLIENT_NAME: &str = "tasuke";
/// Human-readable ACP client title sent in `initialize.params.clientInfo.title`.
pub const CLIENT_TITLE: &str = "Tasuke";
/// ACP client version sent in `initialize.params.clientInfo.version`.
pub const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Relative `--app-data-dir` name passed to `antigravity acp` (must not be absolute).
pub const APP_DATA_DIR_NAME: &str = "tasuke-antigravity";
/// Default model slug used when a user selects `google/default` (Antigravity's own default).
pub const DEFAULT_MODEL_ID: &str = "default";

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of probing the official Antigravity ACP server on this computer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpStatus {
    /// Neither `antigravity` nor `agy` was found on `$PATH` (or `$TASUKE_ANTIGRAVITY_BIN`).
    BinaryMissing,
    /// The binary is installed and speaks ACP, but the user has not signed in yet.
    NotSignedIn { binary: PathBuf, agent_name: String },
    /// Signed in and ready; lists the models Antigravity exposes to `clientInfo.name = "tasuke"`.
    Ready {
        binary: PathBuf,
        agent_name: String,
        models: Vec<CloudModelInfo>,
        current_model: Option<String>,
    },
    /// The binary could not be initialized or returned an unexpected error.
    Error(String),
}

impl AcpStatus {
    pub fn is_ready(&self) -> bool {
        matches!(self, AcpStatus::Ready { .. })
    }
}

/// Locate the official `antigravity` or `agy` CLI binary.
///
/// Checks `$TASUKE_ANTIGRAVITY_BIN` first (explicit override / tests), then
/// searches `$PATH` for `antigravity` and `agy`. Never borrows another app's
/// private internal binaries (such as `~/.t3/tools/`).
pub fn find_binary() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("TASUKE_ANTIGRAVITY_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for name in ["antigravity", "agy"] {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Ensure Tasuke's isolated `--gemini-dir` exists with mode `0700`.
pub fn ensure_gemini_dir(paths: &Paths) -> io::Result<PathBuf> {
    let dir = paths.antigravity_gemini_dir();
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    fs::create_dir_all(&dir)?;
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    Ok(dir)
}

/// Build the honest ACP `initialize` JSON-RPC request.
pub fn initialize_request(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {
                "name": CLIENT_NAME,
                "title": CLIENT_TITLE,
                "version": CLIENT_VERSION,
            }
        }
    })
}

/// Standard arguments for spawning the unmodified `antigravity acp --stdio` server.
pub fn stdio_args(gemini_dir: &Path) -> Vec<String> {
    vec![
        "acp".into(),
        "--stdio".into(),
        "--gemini-dir".into(),
        gemini_dir.display().to_string(),
        "--app-data-dir".into(),
        APP_DATA_DIR_NAME.into(),
    ]
}

/// Terminate an ACP child process and its entire process group (spawned with
/// `.process_group(0)`): send `SIGTERM` first so it can flush state, wait up
/// to `grace` for both the child and its group to exit, then escalate to
/// `SIGKILL` and reap the child.
pub fn terminate_process_group(child: &mut Child, grace: Duration) {
    let pgid = child.id() as libc::pid_t;
    let mut reaped = false;
    if pgid > 1 {
        // SAFETY: `pgid` came from `Command::process_group(0)` on this unreaped child.
        unsafe {
            libc::kill(-pgid, libc::SIGTERM);
        }
        let deadline = std::time::Instant::now() + grace;
        while std::time::Instant::now() < deadline {
            if !reaped && matches!(child.try_wait(), Ok(Some(_))) {
                reaped = true;
            }
            // SAFETY: signal 0 only checks whether any process remains in the group.
            let group_gone = unsafe { libc::kill(-pgid, 0) } != 0;
            if reaped && group_gone {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // SAFETY: as above.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
    if !reaped {
        let _ = child.wait();
    }
}

/// Probe the installed Antigravity ACP binary: run `initialize` + `session/new`
/// to check auth status and discover available models without reading any token files.
pub fn probe(paths: &Paths) -> AcpStatus {
    let Some(binary) = find_binary() else {
        return AcpStatus::BinaryMissing;
    };
    let gemini_dir = match ensure_gemini_dir(paths) {
        Ok(d) => d,
        Err(e) => return AcpStatus::Error(format!("preparing Antigravity data dir: {e}")),
    };
    let cwd = std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));

    let mut child = match Command::new(&binary)
        .args(stdio_args(&gemini_dir))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return AcpStatus::Error(format!("starting {}: {e}", binary.display())),
    };

    let Some(mut stdin) = child.stdin.take() else {
        terminate_process_group(&mut child, Duration::from_millis(200));
        return AcpStatus::Error("missing stdin pipe".into());
    };
    let Some(stdout) = child.stdout.take() else {
        terminate_process_group(&mut child, Duration::from_millis(200));
        return AcpStatus::Error("missing stdout pipe".into());
    };

    let init_line = format!("{}\n", initialize_request(1));
    let new_session_line = format!(
        "{}\n",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {
                "cwd": cwd.display().to_string(),
                "mcpServers": [],
            }
        })
    );
    if let Err(e) = stdin.write_all(init_line.as_bytes()).and_then(|_| stdin.write_all(new_session_line.as_bytes())) {
        drop(stdin);
        terminate_process_group(&mut child, Duration::from_millis(200));
        return AcpStatus::Error(format!("writing ACP handshake: {e}"));
    }
    let _ = stdin.flush();
    // Close stdin after sending the two probe requests so the server exits cleanly after answering.
    drop(stdin);

    let (tx, rx) = mpsc::channel::<Value>();
    let reader_thread = std::thread::spawn(move || {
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
    });

    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    let mut agent_name = "Antigravity".to_owned();
    let mut init_ok = false;
    let mut result = None;

    while result.is_none() {
        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
            break;
        };
        let msg = match rx.recv_timeout(rem) {
            Ok(v) => v,
            Err(_) => break,
        };
        match msg.get("id").and_then(Value::as_u64) {
            Some(1) => {
                if let Some(err) = msg.get("error") {
                    let m = err.get("message").and_then(Value::as_str).unwrap_or("initialize failed");
                    result = Some(AcpStatus::Error(m.to_owned()));
                } else {
                    init_ok = true;
                    if let Some(n) = msg.pointer("/result/agentInfo/name").and_then(Value::as_str)
                        && !n.is_empty()
                    {
                        agent_name = n.to_owned();
                    }
                }
            }
            Some(2) => {
                if let Some(err) = msg.get("error") {
                    let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
                    let m = err.get("message").and_then(Value::as_str).unwrap_or("session/new failed");
                    if code == -32000 || m.to_ascii_lowercase().contains("auth") {
                        result = Some(AcpStatus::NotSignedIn { binary: binary.clone(), agent_name: agent_name.clone() });
                    } else {
                        result = Some(AcpStatus::Error(m.to_owned()));
                    }
                } else if let Some(res) = msg.get("result") {
                    let (models, current_model) = parse_session_models(res);
                    result = Some(AcpStatus::Ready {
                        binary: binary.clone(),
                        agent_name: agent_name.clone(),
                        models,
                        current_model,
                    });
                }
            }
            _ => {}
        }
    }

    terminate_process_group(&mut child, Duration::from_millis(300));
    let _ = reader_thread.join();

    result.unwrap_or_else(|| {
        if init_ok {
            AcpStatus::Error("Antigravity ACP server timed out answering session/new".into())
        } else {
            AcpStatus::Error("Antigravity ACP server did not respond to initialize".into())
        }
    })
}

/// Extract `models.availableModels` and `models.currentModelId` from an ACP
/// `session/new` or `session/load` result.
pub fn parse_session_models(result: &Value) -> (Vec<CloudModelInfo>, Option<String>) {
    let current = result
        .pointer("/models/currentModelId")
        .or_else(|| result.pointer("/models/current_model_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let arr = result
        .pointer("/models/availableModels")
        .or_else(|| result.pointer("/models/available_models"))
        .and_then(Value::as_array);
    let mut models: Vec<CloudModelInfo> = arr
        .map(|items| {
            items
                .iter()
                .filter_map(|m| {
                    let id = m
                        .get("modelId")
                        .or_else(|| m.get("model_id"))
                        .or_else(|| m.get("id"))
                        .and_then(Value::as_str)?
                        .trim()
                        .to_owned();
                    if id.is_empty() {
                        return None;
                    }
                    let name = m
                        .get("name")
                        .or_else(|| m.get("displayName"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.trim().to_owned())
                        .unwrap_or_else(|| id.clone());
                    Some(CloudModelInfo { id, name, context: None })
                })
                .collect()
        })
        .unwrap_or_default();
    if models.is_empty()
        && let Some(ref cur) = current
    {
        models.push(CloudModelInfo { id: cur.clone(), name: cur.clone(), context: None });
    }
    (models, current)
}

/// Launch the official interactive `antigravity acp --login` command (for CLI use).
pub fn login_interactive(paths: &Paths) -> Result<AcpStatus, String> {
    let binary = find_binary().ok_or_else(|| {
        "Antigravity CLI (`antigravity` or `agy`) wasn't found on PATH. Install Antigravity from Sekka's catalog first."
            .to_owned()
    })?;
    let gemini_dir = ensure_gemini_dir(paths).map_err(|e| format!("preparing Antigravity data dir: {e}"))?;
    let status = Command::new(&binary)
        .args([
            "acp",
            "--login",
            "--gemini-dir",
            &gemini_dir.display().to_string(),
            "--app-data-dir",
            APP_DATA_DIR_NAME,
        ])
        .status()
        .map_err(|e| format!("running `{} acp --login`: {e}", binary.display()))?;
    if !status.success() {
        return Err(format!("Antigravity login exited with status {}", status.code().unwrap_or(1)));
    }
    Ok(probe(paths))
}

/// Launch `antigravity acp --login` non-interactively for the GUI, surfacing any
/// Google sign-in URL printed by the binary so the user can open/copy it.
pub fn login_with_url_callback(
    paths: &Paths,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_url: impl FnMut(&str),
) -> Result<AcpStatus, String> {
    use std::sync::atomic::Ordering;

    let binary = find_binary().ok_or_else(|| {
        "Antigravity CLI (`antigravity` or `agy`) wasn't found on PATH. Install Antigravity from Sekka's catalog first."
            .to_owned()
    })?;
    let gemini_dir = ensure_gemini_dir(paths).map_err(|e| format!("preparing Antigravity data dir: {e}"))?;
    let mut child = Command::new(&binary)
        .args([
            "acp",
            "--login",
            "--gemini-dir",
            &gemini_dir.display().to_string(),
            "--app-data-dir",
            APP_DATA_DIR_NAME,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running `{} acp --login`: {e}", binary.display()))?;

    let (tx, rx) = mpsc::channel::<String>();
    let pipe_lines = |stream: Box<dyn io::Read + Send>, tx: mpsc::Sender<String>| {
        std::thread::spawn(move || {
            for line in BufReader::new(stream).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        })
    };
    let t_out = child.stdout.take().map(|s| pipe_lines(Box::new(s), tx.clone()));
    let t_err = child.stderr.take().map(|s| pipe_lines(Box::new(s), tx.clone()));
    drop(tx);

    let mut seen_url = false;
    let mut last_lines: Vec<String> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(300);

    loop {
        while let Ok(line) = rx.try_recv() {
            if !seen_url
                && let Some(url) = extract_https_url(&line)
            {
                seen_url = true;
                on_url(&url);
            }
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                if last_lines.len() >= 8 {
                    last_lines.remove(0);
                }
                last_lines.push(trimmed.to_owned());
            }
        }
        if cancel.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Sign-in cancelled.".into());
        }
        if let Some(status) = child.try_wait().map_err(|e| format!("waiting on login: {e}"))? {
            if let Some(t) = t_out {
                let _ = t.join();
            }
            if let Some(t) = t_err {
                let _ = t.join();
            }
            if !status.success() {
                let tail = last_lines.join(" · ");
                return Err(if tail.is_empty() {
                    format!("Antigravity login exited with status {}", status.code().unwrap_or(1))
                } else {
                    format!("Antigravity login failed: {tail}")
                });
            }
            return Ok(probe(paths));
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Timed out waiting for Google sign-in to complete.".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Sign out of Tasuke's isolated Antigravity ACP session and remove its local data dir.
pub fn logout(paths: &Paths) -> io::Result<()> {
    if let Some(binary) = find_binary() {
        let gemini_dir = paths.antigravity_gemini_dir();
        if gemini_dir.exists()
            && let Ok(mut child) = Command::new(&binary)
                .args(stdio_args(&gemini_dir))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = writeln!(stdin, "{}", initialize_request(1));
                let _ = writeln!(stdin, "{}", json!({"jsonrpc": "2.0", "id": 2, "method": "logout", "params": {}}));
                let _ = stdin.flush();
            }
            std::thread::sleep(Duration::from_millis(300));
            let _ = child.kill();
            let _ = child.wait();
        }
    }
    let dir = paths.data_dir.join("antigravity");
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn extract_https_url(line: &str) -> Option<String> {
    let idx = line.find("https://")?;
    let rest = &line[idx..];
    let url: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && !matches!(c, '"' | '\'' | '<' | '>' | ')' | ']'))
        .collect();
    (url.len() > "https://".len()).then_some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn fake_acp_script(dir: &Path, session_response: &str) -> PathBuf {
        let p = dir.join("fake-antigravity");
        let log = dir.join("seen-requests.jsonl");
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{log}"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentInfo":{{"name":"Fake Antigravity ACP","version":"1.0.0"}}}}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{session_response}'
      ;;
  esac
done
"#,
            log = log.display(),
            session_response = session_response,
        );
        fs::write(&p, script).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn probe_sends_honest_client_info_and_detects_unauthenticated() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-acp-unauth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = Paths::under(&root);
        let bin = fake_acp_script(&root, r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}"#);
        // SAFETY: guarded by ENV_LOCK across tests in this module.
        unsafe { std::env::set_var("TASUKE_ANTIGRAVITY_BIN", &bin) };

        let status = probe(&paths);
        assert!(matches!(status, AcpStatus::NotSignedIn { ref agent_name, .. } if agent_name == "Fake Antigravity ACP"), "{status:?}");

        let seen = fs::read_to_string(root.join("seen-requests.jsonl")).unwrap();
        assert!(seen.contains(r#""name":"tasuke""#), "must send honest clientInfo.name: {seen}");
        assert!(seen.contains(r#""title":"Tasuke""#), "{seen}");

        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::remove_var("TASUKE_ANTIGRAVITY_BIN") };
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_parses_ready_models_from_session_new() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("tasuke-acp-ready-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let paths = Paths::under(&root);
        let bin = fake_acp_script(
            &root,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s-1","models":{"currentModelId":"gemini-3-pro","availableModels":[{"modelId":"gemini-3-pro","name":"Gemini 3 Pro"},{"modelId":"gemini-3-flash","name":"Gemini 3 Flash"}]}}}"#,
        );
        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::set_var("TASUKE_ANTIGRAVITY_BIN", &bin) };

        let status = probe(&paths);
        match status {
            AcpStatus::Ready { agent_name, models, current_model, .. } => {
                assert_eq!(agent_name, "Fake Antigravity ACP");
                assert_eq!(current_model.as_deref(), Some("gemini-3-pro"));
                assert_eq!(models.len(), 2);
                assert_eq!(models[0].id, "gemini-3-pro");
                assert_eq!(models[1].name, "Gemini 3 Flash");
            }
            other => panic!("expected Ready, got {other:?}"),
        }

        // SAFETY: guarded by ENV_LOCK.
        unsafe { std::env::remove_var("TASUKE_ANTIGRAVITY_BIN") };
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extract_url_finds_google_oauth_link() {
        assert_eq!(
            extract_https_url("Open https://accounts.google.com/o/oauth2/auth?foo=1 to sign in.").as_deref(),
            Some("https://accounts.google.com/o/oauth2/auth?foo=1")
        );
    }
}
