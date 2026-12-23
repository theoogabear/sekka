//! Tailnet / loopback mobile-first HTTP/1.1 + SSE gateway and embedded Web PWA.
//!
//! Serves `/api/v1/...` and static assets embedded from `src/web_ui/` without
//! adding external web-framework dependencies. Local actions are dispatched
//! through the daemon's existing [`Origin::Remote`] path so every remote
//! safety invariant (`permitted`, `restrict_overrides`, `restrict_options`,
//! `AskRoot` refusal, `PR_SET_NO_NEW_PRIVS`, and `allow_bypass`) applies
//! identically across tailnet peers and browser/phone clients.
//!
//! Security model:
//! - On tailnet binds, every TCP connection passes [`Gate::admit`] first.
//! - On loopback binds (`web_bind_loopback = true` for `tailscale serve`),
//!   every protected request ALWAYS requires a valid paired device cookie.
//! - Every request must carry an exact allowlisted `Host` header (`421` on mismatch).
//! - Non-GET/HEAD requests and `/api/v1/events` reject cross-site `Sec-Fetch-Site`
//!   or mismatched `Origin` headers (`403`), with no wildcard CORS headers.
//! - `:host` route segments resolve strictly against `"local"` / this hostname
//!   or discovered [`Fleet`] peers — never arbitrary addresses (zero SSRF).
//! - Uploaded non-image attachments (including SVG and HTML) download with
//!   `Content-Disposition: attachment` and `X-Content-Type-Options: nosniff`.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tasuke_agent::{DataDir, Decision, SessionId, Timestamp};
use tasuke_models::{CloudProvider, Paths, PermissionMode, ThinkingEffort, sha256_bytes, sha256_hex};

use crate::client::DaemonClient;
use crate::fleet::{Fleet, MachineInfo};
use crate::protocol::{
    AvailableModels, DaemonEvent, DaemonStatus, MAX_ATTACHMENT_UPLOAD_BYTES, Request, Response, ResponseData,
    SessionSummary, TurnOverrides, TurnSource, WebDeviceSummary,
};
use crate::remote::{Gate, Origin, Peer};

const MAX_HEADER_BYTES: usize = 32 * 1024;
const MAX_HEADER_COUNT: usize = 100;
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const SESSION_COOKIE: &str = "tasuke_web_session";
const DEFAULT_PAIR_TTL_SECS: u64 = 300;
const MIN_PAIR_TTL_SECS: u64 = 60;
const MAX_PAIR_TTL_SECS: u64 = 900;
const MAX_PAIR_ATTEMPTS: u8 = 5;
const PAIR_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const FLEET_CACHE_TTL: Duration = Duration::from_secs(5);
const SSE_KEEPALIVE: Duration = Duration::from_secs(15);
const LAST_USED_FLUSH_SECS: u64 = 60;

const ASSET_INDEX_HTML: &str = include_str!("web_ui/index.html");
const ASSET_APP_CSS: &str = include_str!("web_ui/app.css");
const ASSET_APP_JS: &str = include_str!("web_ui/app.js");
const ASSET_MANIFEST: &str = include_str!("web_ui/manifest.webmanifest");
const ASSET_ICON_SVG: &str = include_str!("web_ui/icon.svg");

const CSP_HEADER: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' blob: data:; connect-src 'self'; object-src 'none'; frame-ancestors 'none'";

/// Static callback for dispatching one daemon request locally.
pub type LocalDispatchFn = Arc<dyn Fn(Request, Origin) -> Response + Send + Sync>;
/// Static callback registering a global daemon event subscriber.
pub type LocalSubscribeFn = Arc<dyn Fn() -> Receiver<DaemonEvent> + Send + Sync>;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct StoredWebDevice {
    id: String,
    label: String,
    token_sha256_hex: String,
    created: Timestamp,
    last_used: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_ip: Option<String>,
}

struct ActivePairCode {
    code_norm: String,
    expires_at: Instant,
    attempts: u8,
}

struct AuthInner {
    devices: Vec<StoredWebDevice>,
    active_code: Option<ActivePairCode>,
}

/// Manages one-time pairing codes and SHA-256-hashed paired browser cookies.
pub struct WebAuth {
    path: PathBuf,
    inner: Mutex<AuthInner>,
    seq: AtomicU64,
}

impl WebAuth {
    pub fn load(data_dir: &DataDir) -> WebAuth {
        let path = data_dir.path().join("web-devices.json");
        let devices = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<StoredWebDevice>>(&raw).ok())
            .unwrap_or_default();
        WebAuth {
            path,
            inner: Mutex::new(AuthInner { devices, active_code: None }),
            seq: AtomicU64::new(1),
        }
    }

    /// Generate a single-use `XXXX-XXXX` pairing code (TTL clamped to `60..=900` s).
    pub fn create_pair_code(&self, ttl_seconds: Option<u64>) -> (String, Timestamp) {
        let ttl = ttl_seconds.unwrap_or(DEFAULT_PAIR_TTL_SECS).clamp(MIN_PAIR_TTL_SECS, MAX_PAIR_TTL_SECS);
        let mut raw = [0u8; 8];
        fill_random(&mut raw, self.seq.fetch_add(1, Ordering::Relaxed));
        let chars: Vec<char> = raw.iter().map(|b| PAIR_ALPHABET[(*b as usize) % PAIR_ALPHABET.len()] as char).collect();
        let code_norm: String = chars.iter().collect();
        let code_display = format!("{}-{}", &code_norm[..4], &code_norm[4..]);
        let now_unix = Timestamp::now();
        let expires_unix = Timestamp(now_unix.0.saturating_add(ttl));
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.active_code = Some(ActivePairCode {
            code_norm,
            expires_at: Instant::now() + Duration::from_secs(ttl),
            attempts: 0,
        });
        (code_display, expires_unix)
    }

    /// Redeem an active pairing code, returning `(raw_cookie_token, device_summary)`.
    pub fn redeem_pair_code(
        &self,
        raw_code: &str,
        label: &str,
        remote_ip: IpAddr,
    ) -> Result<(String, WebDeviceSummary), String> {
        let normalized = normalize_pair_code(raw_code);
        if normalized.len() != 8 {
            return Err("Invalid pairing code.".into());
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = inner.active_code.as_mut() else {
            return Err("No active pairing code. Generate a new code in Tasuke.".into());
        };
        if Instant::now() >= active.expires_at {
            inner.active_code = None;
            return Err("That pairing code expired. Generate a new code in Tasuke.".into());
        }
        if !constant_time_eq(active.code_norm.as_bytes(), normalized.as_bytes()) {
            active.attempts = active.attempts.saturating_add(1);
            if active.attempts >= MAX_PAIR_ATTEMPTS {
                inner.active_code = None;
                return Err("Too many wrong pairing attempts. Generate a new code.".into());
            }
            return Err("Wrong pairing code.".into());
        }
        inner.active_code = None;

        let mut token_bytes = [0u8; 32];
        fill_random(&mut token_bytes, self.seq.fetch_add(1, Ordering::Relaxed));
        let token = hex_encode(&token_bytes);
        let token_hash = sha256_hex(token.as_bytes());
        let mut id_bytes = [0u8; 8];
        fill_random(&mut id_bytes, self.seq.fetch_add(1, Ordering::Relaxed));
        let id = format!("wd_{}", hex_encode(&id_bytes));
        let now = Timestamp::now();
        let clean_label = sanitize_device_label(label);
        let stored = StoredWebDevice {
            id: id.clone(),
            label: clean_label.clone(),
            token_sha256_hex: token_hash,
            created: now,
            last_used: now,
            last_ip: Some(remote_ip.to_string()),
        };
        inner.devices.push(stored);
        if let Err(e) = save_devices_atomic(&self.path, &inner.devices) {
            inner.devices.pop();
            return Err(format!("Could not save paired device: {e}"));
        }
        let summary = WebDeviceSummary {
            id,
            label: clean_label,
            created: now,
            last_used: now,
            last_ip: Some(remote_ip.to_string()),
        };
        Ok((token, summary))
    }

    /// Authenticate a `Cookie` header against stored SHA-256 device hashes.
    pub fn authenticate_cookie(&self, cookie_header: Option<&str>, remote_ip: IpAddr) -> Option<WebDeviceSummary> {
        let token = extract_cookie(cookie_header?, SESSION_COOKIE)?;
        if token.len() < 32 {
            return None;
        }
        let presented_hash = sha256_hex(token.as_bytes());
        let now = Timestamp::now();
        let ip_str = remote_ip.to_string();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut matched_idx = None;
        for (idx, dev) in inner.devices.iter().enumerate() {
            if constant_time_eq(dev.token_sha256_hex.as_bytes(), presented_hash.as_bytes()) {
                matched_idx = Some(idx);
            }
        }
        let idx = matched_idx?;
        let should_persist = now.0.saturating_sub(inner.devices[idx].last_used.0) >= LAST_USED_FLUSH_SECS
            || inner.devices[idx].last_ip.as_deref() != Some(ip_str.as_str());
        let summary = {
            let dev = &mut inner.devices[idx];
            if should_persist {
                dev.last_used = now;
                dev.last_ip = Some(ip_str);
            }
            WebDeviceSummary {
                id: dev.id.clone(),
                label: dev.label.clone(),
                created: dev.created,
                last_used: dev.last_used,
                last_ip: dev.last_ip.clone(),
            }
        };
        if should_persist {
            let _ = save_devices_atomic(&self.path, &inner.devices);
        }
        Some(summary)
    }

    /// Revoke the device matching the presented cookie token (used by logout).
    pub fn revoke_by_cookie(&self, cookie_header: Option<&str>) -> bool {
        let Some(raw) = cookie_header else { return false };
        let Some(token) = extract_cookie(raw, SESSION_COOKIE) else { return false };
        let presented_hash = sha256_hex(token.as_bytes());
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.devices.len();
        inner.devices.retain(|d| !constant_time_eq(d.token_sha256_hex.as_bytes(), presented_hash.as_bytes()));
        let removed = inner.devices.len() < before;
        if removed {
            let _ = save_devices_atomic(&self.path, &inner.devices);
        }
        removed
    }

    pub fn list_devices(&self) -> Vec<WebDeviceSummary> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<WebDeviceSummary> = inner
            .devices
            .iter()
            .map(|d| WebDeviceSummary {
                id: d.id.clone(),
                label: d.label.clone(),
                created: d.created,
                last_used: d.last_used,
                last_ip: d.last_ip.clone(),
            })
            .collect();
        out.sort_by_key(|d| Reverse(d.last_used));
        out
    }

    pub fn revoke_device(&self, device_id: &str) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = inner.devices.len();
        inner.devices.retain(|d| d.id != device_id);
        let removed = inner.devices.len() < before;
        if removed {
            let _ = save_devices_atomic(&self.path, &inner.devices);
        }
        removed
    }

    pub fn has_active_code(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.active_code.as_ref().is_some_and(|c| Instant::now() >= c.expires_at) {
            inner.active_code = None;
        }
        inner.active_code.is_some()
    }
}

fn fill_random(buf: &mut [u8], seq: u64) {
    if fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).is_ok() {
        return;
    }
    let mut seed = Vec::with_capacity(24);
    seed.extend_from_slice(&std::process::id().to_le_bytes());
    seed.extend_from_slice(&seq.to_le_bytes());
    seed.extend_from_slice(&Timestamp::now().0.to_le_bytes());
    let digest = sha256_bytes(&seed);
    for (i, b) in buf.iter_mut().enumerate() {
        *b = digest[i % digest.len()];
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn normalize_pair_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn sanitize_device_label(raw: &str) -> String {
    let clean: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(48)
        .collect();
    if clean.is_empty() { "Browser".into() } else { clean }
}

fn save_devices_atomic(path: &Path, devices: &[StoredWebDevice]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let body = serde_json::to_vec_pretty(devices)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).open(&tmp)?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    file.write_all(&body)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

fn extract_cookie<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == name
        {
            return Some(v.trim());
        }
    }
    None
}

/// One event tagged with the machine name that emitted it.
#[derive(Clone, Debug)]
struct HubEvent {
    machine: String,
    event: DaemonEvent,
}

/// Shares one TCP subscription per reachable peer daemon across all connected SSE clients.
pub struct PeerHub {
    listeners: Mutex<Vec<Sender<HubEvent>>>,
    active_listeners: std::sync::atomic::AtomicUsize,
    active_peers: Mutex<HashMap<String, (String, Arc<AtomicBool>)>>,
    running: AtomicBool,
}

struct PeerHubSubscription {
    rx: Receiver<HubEvent>,
    hub: Arc<PeerHub>,
}

impl Drop for PeerHubSubscription {
    fn drop(&mut self) {
        self.hub.active_listeners.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Default for PeerHub {
    fn default() -> PeerHub {
        PeerHub::new()
    }
}

impl PeerHub {
    pub fn new() -> PeerHub {
        PeerHub {
            listeners: Mutex::new(Vec::new()),
            active_listeners: std::sync::atomic::AtomicUsize::new(0),
            active_peers: Mutex::new(HashMap::new()),
            running: AtomicBool::new(false),
        }
    }

    fn subscribe(self: &Arc<Self>, ctx: &Arc<WebContext>) -> PeerHubSubscription {
        let (tx, rx) = mpsc::channel();
        self.active_listeners.fetch_add(1, Ordering::SeqCst);
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).push(tx);
        self.ensure_manager(ctx);
        PeerHubSubscription { rx, hub: self.clone() }
    }

    fn broadcast(&self, ev: HubEvent) {
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        listeners.retain(|tx| tx.send(ev.clone()).is_ok());
    }

    fn ensure_manager(&self, ctx: &Arc<WebContext>) {
        if self.running.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return;
        }
        let ctx = ctx.clone();
        let hub = ctx.peer_hub.clone();
        let _ = thread::Builder::new().name("tasuke-web-peer-hub".into()).spawn(move || {
            while !ctx.shutdown.load(Ordering::SeqCst) && !ctx.stop.load(Ordering::SeqCst) {
                if hub.active_listeners.load(Ordering::SeqCst) == 0 {
                    break;
                }
                let peers = ctx.discovered_peers(false);
                hub.reconcile(&peers, &ctx);
                for _ in 0..20 {
                    if ctx.shutdown.load(Ordering::SeqCst)
                        || ctx.stop.load(Ordering::SeqCst)
                        || hub.active_listeners.load(Ordering::SeqCst) == 0
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(250));
                }
            }
            let mut active = hub.active_peers.lock().unwrap_or_else(|e| e.into_inner());
            for (_, (_, stop)) in active.drain() {
                stop.store(true, Ordering::SeqCst);
            }
            hub.running.store(false, Ordering::SeqCst);
        });
    }

    fn reconcile(&self, peers: &[MachineInfo], ctx: &Arc<WebContext>) {
        let mut desired: HashMap<String, (String, String)> = HashMap::new();
        for p in peers {
            if p.reachable {
                desired.insert(p.name.to_ascii_lowercase(), (p.name.clone(), p.address.clone()));
            }
        }
        let mut active = self.active_peers.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|key, (addr, stop)| {
            let keep = desired.get(key).is_some_and(|(_, wanted)| wanted == addr);
            if !keep {
                stop.store(true, Ordering::SeqCst);
            }
            keep
        });
        for (key, (name, addr)) in desired {
            if active.contains_key(&key) {
                continue;
            }
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = stop.clone();
            let hub = ctx.peer_hub.clone();
            let shutdown = ctx.shutdown.clone();
            let server_stop = ctx.stop.clone();
            let addr_clone = addr.clone();
            let _ = thread::Builder::new().name(format!("tasuke-web-peer-{name}")).spawn(move || {
                while !thread_stop.load(Ordering::Relaxed)
                    && !shutdown.load(Ordering::SeqCst)
                    && !server_stop.load(Ordering::SeqCst)
                {
                    let client = DaemonClient::machine(&addr_clone).with_timeout(Duration::from_secs(5));
                    if let Ok(mut sub) = client.subscribe(None) {
                        let _ = sub.set_read_timeout(Some(Duration::from_secs(2)));
                        while !thread_stop.load(Ordering::Relaxed)
                            && !shutdown.load(Ordering::SeqCst)
                            && !server_stop.load(Ordering::SeqCst)
                        {
                            match sub.next_event() {
                                Ok(Some(event)) => hub.broadcast(HubEvent { machine: name.clone(), event }),
                                Ok(None) => break,
                                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                                    continue;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                    for _ in 0..12 {
                        if thread_stop.load(Ordering::Relaxed)
                            || shutdown.load(Ordering::SeqCst)
                            || server_stop.load(Ordering::SeqCst)
                        {
                            return;
                        }
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            });
            active.insert(key, (addr, stop));
        }
    }

    pub fn stop_all(&self) {
        let mut active = self.active_peers.lock().unwrap_or_else(|e| e.into_inner());
        for (_, (_, stop)) in active.drain() {
            stop.store(true, Ordering::SeqCst);
        }
        self.listeners.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// Configuration passed to [`accept_loop`].
#[derive(Clone)]
pub struct WebConfig {
    pub gate: Option<Arc<Gate>>,
    pub allowed_hosts: Vec<String>,
    pub require_pairing: bool,
    pub auth: Arc<WebAuth>,
    pub paths: Paths,
    pub fleet_override: Option<Fleet>,
    pub local_hostname: String,
    pub allow_bypass: bool,
    pub peer_hub: Arc<PeerHub>,
    pub dispatch_local: LocalDispatchFn,
    pub subscribe_local: LocalSubscribeFn,
}

struct WebContext {
    gate: Option<Arc<Gate>>,
    allowed_hosts: Vec<String>,
    require_pairing: bool,
    auth: Arc<WebAuth>,
    paths: Paths,
    fleet_override: Option<Fleet>,
    fleet_cache: Mutex<Option<(Instant, Vec<MachineInfo>)>>,
    local_hostname: String,
    allow_bypass: bool,
    peer_hub: Arc<PeerHub>,
    dispatch_local: LocalDispatchFn,
    subscribe_local: LocalSubscribeFn,
    shutdown: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

enum Target {
    Local,
    Peer(MachineInfo),
}

impl WebContext {
    fn host_allowed(&self, raw_host: &str, is_loopback: bool) -> bool {
        let Some(host) = extract_authority_host(raw_host) else {
            return false;
        };
        if is_loopback && matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") {
            return true;
        }
        self.allowed_hosts.iter().any(|allowed| allowed == &host)
    }

    fn discovered_peers(&self, force: bool) -> Vec<MachineInfo> {
        let now = Instant::now();
        if !force {
            let guard = self.fleet_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, list)) = guard.as_ref()
                && now.duration_since(*at) < FLEET_CACHE_TTL
            {
                return list.clone();
            }
        }
        let fleet = self
            .fleet_override
            .clone()
            .unwrap_or_else(|| Fleet::from_paths(&self.paths));
        let peers = fleet.with_probe_timeout(Duration::from_secs(2)).discover().unwrap_or_default();
        let mut guard = self.fleet_cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((now, peers.clone()));
        peers
    }

    fn resolve_target(&self, host_seg: &str) -> Result<Target, HttpErr> {
        let decoded = decode_path_segment(host_seg)?;
        if decoded.eq_ignore_ascii_case("local") || decoded.eq_ignore_ascii_case(&self.local_hostname) {
            return Ok(Target::Local);
        }
        let peers = self.discovered_peers(false);
        if let Some(p) = peers.into_iter().find(|m| m.name.eq_ignore_ascii_case(&decoded)) {
            if !p.reachable {
                return Err(HttpErr::new(503, "Service Unavailable", format!("{} is currently unreachable.", p.name)));
            }
            return Ok(Target::Peer(p));
        }
        // Retry fresh discovery once in case a peer just came online.
        let peers = self.discovered_peers(true);
        if let Some(p) = peers.into_iter().find(|m| m.name.eq_ignore_ascii_case(&decoded)) {
            if !p.reachable {
                return Err(HttpErr::new(503, "Service Unavailable", format!("{} is currently unreachable.", p.name)));
            }
            return Ok(Target::Peer(p));
        }
        Err(HttpErr::new(404, "Not Found", format!("Unknown machine {decoded:?}.")))
    }

    fn local_dispatch(&self, req: Request, caller: &AuthCaller) -> Response {
        let origin = Origin::Remote(Peer {
            login: caller.login.clone(),
            machine: caller.machine.clone(),
            addr: caller.addr,
        });
        (self.dispatch_local)(req, origin)
    }

    fn call_target(&self, target: &Target, req: Request, caller: &AuthCaller, timeout: Duration) -> Result<ResponseData, HttpErr> {
        match target {
            Target::Local => {
                let resp = self.local_dispatch(req, caller);
                if resp.ok {
                    resp.data.ok_or_else(|| HttpErr::new(502, "Bad Gateway", "Empty daemon response."))
                } else {
                    Err(HttpErr::new(400, "Bad Request", resp.error.unwrap_or_else(|| "Request rejected.".into())))
                }
            }
            Target::Peer(peer) => DaemonClient::machine(&peer.address)
                .with_timeout(timeout)
                .exchange(req)
                .map_err(|e| HttpErr::new(502, "Bad Gateway", format!("{}: {e}", peer.name))),
        }
    }
}

/// Accept connections on `(listener, is_loopback)` pairs until shutdown or reload.
pub fn accept_loop(
    listeners: Vec<(TcpListener, bool)>,
    cfg: WebConfig,
    shutdown: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    let ctx = Arc::new(WebContext {
        gate: cfg.gate,
        allowed_hosts: cfg
            .allowed_hosts
            .into_iter()
            .filter_map(|h| extract_authority_host(&h))
            .collect(),
        require_pairing: cfg.require_pairing,
        auth: cfg.auth,
        paths: cfg.paths,
        fleet_override: cfg.fleet_override,
        fleet_cache: Mutex::new(None),
        local_hostname: cfg.local_hostname,
        allow_bypass: cfg.allow_bypass,
        peer_hub: cfg.peer_hub,
        dispatch_local: cfg.dispatch_local,
        subscribe_local: cfg.subscribe_local,
        shutdown: shutdown.clone(),
        stop: stop.clone(),
    });
    while !shutdown.load(Ordering::SeqCst) && !stop.load(Ordering::SeqCst) {
        let mut accepted = false;
        for (listener, is_loopback) in &listeners {
            match listener.accept() {
                Ok((stream, addr)) => {
                    accepted = true;
                    let c = ctx.clone();
                    let loopback = *is_loopback;
                    let _ = thread::Builder::new().name("tasuke-web-conn".into()).spawn(move || {
                        handle_connection(stream, addr, loopback, c);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => log::warn!("tasuke-daemon web accept error: {e}"),
            }
        }
        if !accepted {
            thread::sleep(Duration::from_millis(25));
        }
    }
    ctx.peer_hub.stop_all();
}

/// Build the default `Host` allowlist for a tailnet/local web gateway.
pub fn build_allowed_hosts(own_ips: &[IpAddr], hostname: &str, dns_name: Option<&str>) -> Vec<String> {
    let mut hosts = Vec::new();
    for ip in own_ips {
        hosts.push(ip.to_string());
    }
    let clean_host = hostname.trim().to_ascii_lowercase();
    if !clean_host.is_empty() {
        hosts.push(clean_host.clone());
        hosts.push(format!("{clean_host}.local"));
    }
    if let Some(dns) = dns_name.map(str::trim).filter(|s| !s.is_empty()) {
        let clean = dns.trim_end_matches('.').to_ascii_lowercase();
        if !clean.is_empty() {
            hosts.push(clean);
        }
    }
    hosts
}

/// Best-effort MagicDNS name query for the local machine (`tailscale status --json`).
pub fn detect_self_dns_name(configured_tailscale: Option<&Path>) -> Option<String> {
    let prog = if let Some(p) = configured_tailscale {
        p.is_file().then(|| p.to_path_buf())
    } else {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
            .map(|dir| dir.join("tailscale"))
            .chain([PathBuf::from("/run/current-system/sw/bin/tailscale")])
            .find(|p| p.is_file())
    }?;
    let out = std::process::Command::new(prog).args(["status", "--json"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.pointer("/Self/DNSName")
        .and_then(|s| s.as_str())
        .map(|s| s.trim().trim_end_matches('.').to_owned())
        .filter(|s| !s.is_empty())
}

struct ParsedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct HttpErr {
    status: u16,
    reason: &'static str,
    message: String,
}

impl HttpErr {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> HttpErr {
        HttpErr { status, reason, message: message.into() }
    }
}

struct AuthCaller {
    login: String,
    machine: String,
    addr: SocketAddr,
}

fn handle_connection(mut stream: TcpStream, peer_addr: SocketAddr, is_loopback: bool, ctx: Arc<WebContext>) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let admitted_peer = if is_loopback {
        None
    } else {
        let Some(gate) = &ctx.gate else {
            write_json_err(&mut stream, 403, "Forbidden", "Tailnet gate is unavailable.");
            return;
        };
        match gate.admit(peer_addr) {
            Ok(p) => Some(p),
            Err(why) => {
                write_json_err(&mut stream, 403, "Forbidden", &format!("not allowed: {why}"));
                return;
            }
        }
    };

    let req = match read_http_request(&mut stream) {
        Ok(r) => r,
        Err(e) => {
            write_json_err(&mut stream, e.status, e.reason, &e.message);
            return;
        }
    };

    let Some(host_hdr) = req.headers.get("host").map(String::as_str) else {
        write_json_err(&mut stream, 400, "Bad Request", "Missing Host header.");
        return;
    };
    if !ctx.host_allowed(host_hdr, is_loopback) {
        write_json_err(&mut stream, 421, "Misdirected Request", "Host header is not allowed.");
        return;
    }

    let is_safe_method = matches!(req.method.as_str(), "GET" | "HEAD");
    if (!is_safe_method || req.path == "/api/v1/events")
        && let Err(e) = check_same_origin(&req.headers, host_hdr)
    {
        write_json_err(&mut stream, e.status, e.reason, &e.message);
        return;
    }

    // Static embedded PWA assets (unauthenticated so the pairing page loads).
    if is_safe_method {
        if let Some((ctype, body, csp)) = match req.path.as_str() {
            "/" | "/index.html" => Some(("text/html; charset=utf-8", ASSET_INDEX_HTML.as_bytes(), true)),
            "/app.css" => Some(("text/css; charset=utf-8", ASSET_APP_CSS.as_bytes(), false)),
            "/app.js" => Some(("application/javascript; charset=utf-8", ASSET_APP_JS.as_bytes(), false)),
            "/manifest.webmanifest" => Some(("application/manifest+json; charset=utf-8", ASSET_MANIFEST.as_bytes(), false)),
            "/icon.svg" => Some(("image/svg+xml", ASSET_ICON_SVG.as_bytes(), false)),
            _ => None,
        } {
            let mut extra = Vec::new();
            if csp {
                extra.push(("Content-Security-Policy", CSP_HEADER.to_owned()));
            }
            if req.method == "HEAD" {
                write_bytes_response(&mut stream, 200, "OK", ctype, &[], Some(body.len()), &extra);
            } else {
                write_bytes_response(&mut stream, 200, "OK", ctype, body, None, &extra);
            }
            return;
        }
    }

    let cookie_hdr = req.headers.get("cookie").map(String::as_str);
    let device = ctx.auth.authenticate_cookie(cookie_hdr, peer_addr.ip());
    let needs_pairing = is_loopback || ctx.require_pairing;
    let is_secure = req
        .headers
        .get("x-forwarded-proto")
        .is_some_and(|v| v.eq_ignore_ascii_case("https"));

    // Public auth endpoints.
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/v1/auth/status") => {
            let authenticated = device.is_some() || (!is_loopback && !ctx.require_pairing);
            let payload = serde_json::json!({
                "authenticated": authenticated,
                "pairing_required": needs_pairing,
                "local_name": ctx.local_hostname,
                "allow_bypass": ctx.allow_bypass,
                "device": device,
                "peer": admitted_peer.as_ref().map(|p| serde_json::json!({ "login": p.login, "machine": p.machine })),
            });
            write_json_ok(&mut stream, &payload, &[]);
            return;
        }
        ("POST", "/api/v1/auth/pair") => {
            #[derive(Deserialize)]
            struct PairBody {
                code: String,
                #[serde(default)]
                label: String,
            }
            let body: PairBody = match serde_json::from_slice(&req.body) {
                Ok(b) => b,
                Err(_) => {
                    write_json_err(&mut stream, 400, "Bad Request", "Expected JSON with code.");
                    return;
                }
            };
            match ctx.auth.redeem_pair_code(&body.code, &body.label, peer_addr.ip()) {
                Ok((token, summary)) => {
                    let secure_attr = if is_secure { "; Secure" } else { "" };
                    let cookie = format!(
                        "{SESSION_COOKIE}={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=31536000{secure_attr}"
                    );
                    let payload = serde_json::json!({ "authenticated": true, "device": summary });
                    write_json_ok(&mut stream, &payload, &[("Set-Cookie", cookie)]);
                }
                Err(msg) => write_json_err(&mut stream, 403, "Forbidden", &msg),
            }
            return;
        }
        ("POST", "/api/v1/auth/logout") => {
            ctx.auth.revoke_by_cookie(cookie_hdr);
            let secure_attr = if is_secure { "; Secure" } else { "" };
            let clear = format!(
                "{SESSION_COOKIE}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{secure_attr}"
            );
            write_json_ok(&mut stream, &serde_json::json!({ "ok": true }), &[("Set-Cookie", clear)]);
            return;
        }
        _ => {}
    }

    // All remaining `/api/v1/...` routes require authentication.
    let caller = if let Some(dev) = device {
        let (login, machine) = match &admitted_peer {
            Some(p) => (p.login.clone(), format!("web:{}:{}", p.machine, dev.label)),
            None => ("paired-web".to_owned(), format!("web:{}", dev.label)),
        };
        AuthCaller { login, machine, addr: peer_addr }
    } else if !is_loopback && !ctx.require_pairing {
        let p = admitted_peer.expect("tailnet listener always runs gate");
        AuthCaller { login: p.login, machine: format!("web:{}", p.machine), addr: peer_addr }
    } else {
        write_json_err(&mut stream, 401, "Unauthorized", "Pairing required.");
        return;
    };

    if req.method == "GET" && req.path == "/api/v1/events" {
        handle_sse(stream, ctx, &caller);
        return;
    }

    match route_api(&req, &ctx, &caller) {
        Ok(ApiReply::Json(value)) => write_json_ok(&mut stream, &value, &[]),
        Ok(ApiReply::Bytes { ctype, body, disposition }) => {
            let mut extra = Vec::new();
            if let Some(d) = disposition {
                extra.push(("Content-Disposition", d));
            }
            write_bytes_response(&mut stream, 200, "OK", &ctype, &body, None, &extra);
        }
        Err(e) => write_json_err(&mut stream, e.status, e.reason, &e.message),
    }
}

enum ApiReply {
    Json(serde_json::Value),
    Bytes {
        ctype: String,
        body: Vec<u8>,
        disposition: Option<String>,
    },
}

fn route_api(req: &ParsedRequest, ctx: &WebContext, caller: &AuthCaller) -> Result<ApiReply, HttpErr> {
    let parts: Vec<&str> = req.path.trim_matches('/').split('/').collect();
    if parts.len() < 3 || parts[0] != "api" || parts[1] != "v1" {
        return Err(HttpErr::new(404, "Not Found", "Unknown endpoint."));
    }
    match (req.method.as_str(), &parts[2..]) {
        ("GET", ["fleet"]) => {
            let local_status = match ctx.local_dispatch(Request::Status, caller).data {
                Some(ResponseData::Status(s)) => Some(s),
                _ => None,
            };
            let local_models = match ctx.local_dispatch(Request::ListModels, caller).data {
                Some(ResponseData::Models(m)) => Some(m),
                _ => None,
            };
            let peers = ctx.discovered_peers(true);
            let mut machines = Vec::with_capacity(1 + peers.len());
            machines.push(fleet_json_local(&ctx.local_hostname, local_status, local_models));
            let peer_models: Vec<Option<AvailableModels>> = std::thread::scope(|scope| {
                let handles: Vec<_> = peers
                    .iter()
                    .map(|p| {
                        let addr = p.address.clone();
                        let reachable = p.reachable;
                        scope.spawn(move || {
                            if !reachable {
                                return None;
                            }
                            DaemonClient::machine(&addr)
                                .with_timeout(Duration::from_secs(2))
                                .list_models()
                                .ok()
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap_or(None)).collect()
            });
            for (p, avail) in peers.into_iter().zip(peer_models) {
                machines.push(fleet_json_peer(p, avail));
            }
            Ok(ApiReply::Json(serde_json::json!({
                "local_name": ctx.local_hostname,
                "allow_bypass": ctx.allow_bypass,
                "machines": machines,
            })))
        }
        ("GET", ["sessions"]) => {
            let mut all = Vec::new();
            if let Some(ResponseData::Sessions { sessions }) =
                ctx.local_dispatch(Request::ListSessions, caller).data
            {
                for s in sessions {
                    all.push(session_json(&ctx.local_hostname, true, &s));
                }
            }
            let peers = ctx.discovered_peers(false);
            let peer_lists: Vec<(String, Vec<SessionSummary>)> = std::thread::scope(|scope| {
                let handles: Vec<_> = peers
                    .into_iter()
                    .filter(|p| p.reachable)
                    .map(|p| {
                        let name = p.name;
                        let addr = p.address;
                        scope.spawn(move || {
                            let list = DaemonClient::machine(&addr)
                                .with_timeout(Duration::from_secs(2))
                                .list_sessions()
                                .unwrap_or_default();
                            (name, list)
                        })
                    })
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });
            for (name, sessions) in peer_lists {
                for s in sessions {
                    all.push(session_json(&name, false, &s));
                }
            }
            all.sort_by_key(|v| {
                let running = v["running"].as_bool().unwrap_or(false);
                let pinned = v["pinned"].as_bool().unwrap_or(false);
                let updated = v["updated"].as_u64().unwrap_or(0);
                (!running, !pinned, Reverse(updated))
            });
            Ok(ApiReply::Json(serde_json::json!({ "sessions": all })))
        }
        ("POST", ["machines", host, "sessions"]) => {
            let target = ctx.resolve_target(host)?;
            #[derive(Default, Deserialize)]
            struct CreateBody {
                #[serde(default)]
                project: Option<String>,
            }
            let body: CreateBody = if req.body.is_empty() {
                CreateBody::default()
            } else {
                serde_json::from_slice(&req.body)
                    .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?
            };
            let sid = match ctx.call_target(&target, Request::CreateSession, caller, Duration::from_secs(5))? {
                ResponseData::SessionCreated { session_id } => session_id,
                other => return Err(HttpErr::new(502, "Bad Gateway", format!("unexpected response: {other:?}"))),
            };
            if let Some(proj) = body.project.filter(|p| !p.trim().is_empty()) {
                let _ = ctx.call_target(
                    &target,
                    Request::SetSessionProject { session_id: sid.clone(), project_id: Some(proj) },
                    caller,
                    Duration::from_secs(5),
                );
            }
            Ok(ApiReply::Json(serde_json::json!({
                "machine": target_name(&target, &ctx.local_hostname),
                "session_id": sid,
            })))
        }
        ("GET", ["machines", host, "sessions", sid_raw]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            let entries = match ctx.call_target(
                &target,
                Request::GetTranscript { session_id: sid.clone() },
                caller,
                Duration::from_secs(10),
            )? {
                ResponseData::Transcript { entries, .. } => entries,
                other => return Err(HttpErr::new(502, "Bad Gateway", format!("unexpected response: {other:?}"))),
            };
            let meta = match ctx.call_target(&target, Request::ListSessions, caller, Duration::from_secs(5)) {
                Ok(ResponseData::Sessions { sessions }) => sessions.into_iter().find(|s| s.id == sid),
                _ => None,
            };
            let name = target_name(&target, &ctx.local_hostname);
            let is_local = matches!(target, Target::Local);
            Ok(ApiReply::Json(serde_json::json!({
                "machine": name,
                "is_local": is_local,
                "session": meta.as_ref().map(|s| session_json(&name, is_local, s)),
                "entries": entries,
            })))
        }
        ("PATCH", ["machines", host, "sessions", sid_raw]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Default, Deserialize)]
            struct PatchBody {
                title: Option<String>,
                pinned: Option<bool>,
                completed: Option<bool>,
                project: Option<Option<String>>,
            }
            let body: PatchBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            if let Some(title) = body.title {
                ctx.call_target(&target, Request::RenameSession { session_id: sid.clone(), title }, caller, Duration::from_secs(5))?;
            }
            if let Some(pinned) = body.pinned {
                ctx.call_target(&target, Request::SetSessionPinned { session_id: sid.clone(), pinned }, caller, Duration::from_secs(5))?;
            }
            if let Some(completed) = body.completed {
                ctx.call_target(&target, Request::SetSessionCompleted { session_id: sid.clone(), completed }, caller, Duration::from_secs(5))?;
            }
            if let Some(project_id) = body.project {
                ctx.call_target(&target, Request::SetSessionProject { session_id: sid, project_id }, caller, Duration::from_secs(5))?;
            }
            Ok(ApiReply::Json(serde_json::json!({ "ok": true })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "turns"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Default, Deserialize)]
            struct TurnBody {
                #[serde(default)]
                text: String,
                act: Option<bool>,
                permission_mode: Option<PermissionMode>,
                model: Option<String>,
                provider: Option<CloudProvider>,
                thinking_effort: Option<ThinkingEffort>,
                project: Option<String>,
                #[serde(default)]
                attachments: Vec<tasuke_agent::Attachment>,
            }
            let body: TurnBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            let overrides = TurnOverrides {
                act: body.act,
                permission_mode: body.permission_mode,
                model: body.model,
                provider: body.provider,
                thinking_effort: body.thinking_effort,
                project: body.project,
                attachments: body.attachments,
                ..TurnOverrides::default()
            };
            let (out_sid, turn_id) = match ctx.call_target(
                &target,
                Request::StartTurn {
                    session_id: Some(sid),
                    text: body.text,
                    source: TurnSource::Chat,
                    overrides,
                    preflight_frame_id: None,
                },
                caller,
                Duration::from_secs(15),
            )? {
                ResponseData::TurnStarted { session_id, turn_id } => (session_id, turn_id),
                other => return Err(HttpErr::new(502, "Bad Gateway", format!("unexpected response: {other:?}"))),
            };
            Ok(ApiReply::Json(serde_json::json!({ "session_id": out_sid, "turn_id": turn_id })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "decide"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Deserialize)]
            struct DecideBody {
                call_id: String,
                decision: Decision,
            }
            let body: DecideBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            ctx.call_target(
                &target,
                Request::Decide {
                    session_id: sid,
                    call_id: tasuke_agent::CallId::new(body.call_id),
                    decision: body.decision,
                },
                caller,
                Duration::from_secs(5),
            )?;
            Ok(ApiReply::Json(serde_json::json!({ "ok": true })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "mode"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Deserialize)]
            struct ModeBody {
                act: bool,
                permission_mode: PermissionMode,
            }
            let body: ModeBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            ctx.call_target(
                &target,
                Request::SetTurnMode {
                    session_id: sid,
                    act: body.act,
                    permission_mode: body.permission_mode,
                },
                caller,
                Duration::from_secs(5),
            )?;
            Ok(ApiReply::Json(serde_json::json!({ "ok": true })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "steer"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Deserialize)]
            struct SteerBody {
                id: String,
                #[serde(default)]
                text: String,
                #[serde(default)]
                attachments: Vec<tasuke_agent::Attachment>,
            }
            let body: SteerBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            ctx.call_target(
                &target,
                Request::Steer { session_id: sid, id: body.id, text: body.text, attachments: body.attachments },
                caller,
                Duration::from_secs(5),
            )?;
            Ok(ApiReply::Json(serde_json::json!({ "ok": true })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "cancel"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            ctx.call_target(&target, Request::Cancel { session_id: sid }, caller, Duration::from_secs(5))?;
            Ok(ApiReply::Json(serde_json::json!({ "ok": true })))
        }
        ("POST", ["machines", host, "sessions", sid_raw, "attachments"]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            #[derive(Deserialize)]
            struct UploadBody {
                name: String,
                #[serde(default)]
                mime: String,
                data_b64: String,
            }
            let body: UploadBody = serde_json::from_slice(&req.body)
                .map_err(|e| HttpErr::new(400, "Bad Request", format!("invalid JSON: {e}")))?;
            let att = match ctx.call_target(
                &target,
                Request::UploadAttachment {
                    session_id: sid,
                    name: body.name,
                    mime: body.mime,
                    data_b64: body.data_b64,
                },
                caller,
                Duration::from_secs(30),
            )? {
                ResponseData::AttachmentUploaded(a) => a,
                other => return Err(HttpErr::new(502, "Bad Gateway", format!("unexpected response: {other:?}"))),
            };
            Ok(ApiReply::Json(serde_json::to_value(att).unwrap_or(serde_json::Value::Null)))
        }
        ("GET", ["machines", host, "sessions", sid_raw, "attachments", file_raw]) => {
            let target = ctx.resolve_target(host)?;
            let sid = parse_session_id(sid_raw)?;
            let filename = decode_path_segment(file_raw)?;
            if !is_single_normal_filename(&filename) {
                return Err(HttpErr::new(400, "Bad Request", "Invalid attachment filename."));
            }
            let (name, mime, data_b64) = match ctx.call_target(
                &target,
                Request::ReadAttachment { session_id: sid, filename },
                caller,
                Duration::from_secs(30),
            )? {
                ResponseData::AttachmentData { name, mime, data_b64 } => (name, mime, data_b64),
                other => return Err(HttpErr::new(502, "Bad Gateway", format!("unexpected response: {other:?}"))),
            };
            let bytes = tasuke_agent::decode_base64(&data_b64)
                .map_err(|e| HttpErr::new(502, "Bad Gateway", format!("invalid attachment data: {e}")))?;
            if bytes.len() > MAX_ATTACHMENT_UPLOAD_BYTES {
                return Err(HttpErr::new(413, "Payload Too Large", "Attachment exceeds limit."));
            }
            // Only safe raster images render inline; SVG, HTML, PDF, and everything
            // else force download so uploaded content can never execute in this origin.
            let is_safe_raster = matches!(
                mime.to_ascii_lowercase().as_str(),
                "image/png" | "image/jpeg" | "image/webp" | "image/gif"
            );
            let (ctype, disposition) = if is_safe_raster {
                (mime, None)
            } else {
                let safe_name = sanitize_download_name(&name);
                (
                    "application/octet-stream".to_owned(),
                    Some(format!("attachment; filename=\"{safe_name}\"")),
                )
            };
            Ok(ApiReply::Bytes { ctype, body: bytes, disposition })
        }
        _ => Err(HttpErr::new(404, "Not Found", "Unknown endpoint.")),
    }
}

fn handle_sse(mut stream: TcpStream, ctx: Arc<WebContext>, caller: &AuthCaller) {
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n";
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    if stream.write_all(head.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }
    let local_rx = (ctx.subscribe_local)();
    let peer_rx = ctx.peer_hub.subscribe(&ctx);

    let snapshot = build_sse_snapshot(&ctx, caller);
    if write_sse_event(&mut stream, "snapshot", &snapshot).is_err() {
        return;
    }

    let mut last_ping = Instant::now();
    while !ctx.shutdown.load(Ordering::SeqCst) && !ctx.stop.load(Ordering::SeqCst) {
        let mut sent = false;
        while let Ok(ev) = local_rx.try_recv() {
            let payload = serde_json::json!({ "machine": ctx.local_hostname, "event": ev });
            if write_sse_event(&mut stream, "daemon", &payload).is_err() {
                return;
            }
            sent = true;
            last_ping = Instant::now();
        }
        match peer_rx.rx.recv_timeout(Duration::from_millis(120)) {
            Ok(hub_ev) => {
                let payload = serde_json::json!({ "machine": hub_ev.machine, "event": hub_ev.event });
                if write_sse_event(&mut stream, "daemon", &payload).is_err() {
                    return;
                }
                last_ping = Instant::now();
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        if !sent && last_ping.elapsed() >= SSE_KEEPALIVE {
            if stream.write_all(b": keepalive\n\n").is_err() || stream.flush().is_err() {
                return;
            }
            last_ping = Instant::now();
        }
    }
}

fn build_sse_snapshot(ctx: &WebContext, caller: &AuthCaller) -> serde_json::Value {
    let local_sessions = match ctx.local_dispatch(Request::ListSessions, caller).data {
        Some(ResponseData::Sessions { sessions }) => sessions
            .into_iter()
            .map(|s| session_json(&ctx.local_hostname, true, &s))
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let peers = ctx.discovered_peers(false);
    let peer_sessions: Vec<serde_json::Value> = std::thread::scope(|scope| {
        let handles: Vec<_> = peers
            .iter()
            .filter(|p| p.reachable)
            .map(|p| {
                let name = p.name.clone();
                let addr = p.address.clone();
                scope.spawn(move || {
                    DaemonClient::machine(&addr)
                        .with_timeout(Duration::from_secs(2))
                        .list_sessions()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|s| session_json(&name, false, &s))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).flatten().collect()
    });
    let mut sessions = local_sessions;
    sessions.extend(peer_sessions);
    sessions.sort_by_key(|v| {
        let running = v["running"].as_bool().unwrap_or(false);
        let pinned = v["pinned"].as_bool().unwrap_or(false);
        let updated = v["updated"].as_u64().unwrap_or(0);
        (!running, !pinned, Reverse(updated))
    });
    serde_json::json!({
        "local_name": ctx.local_hostname,
        "allow_bypass": ctx.allow_bypass,
        "sessions": sessions,
    })
}

fn write_sse_event(stream: &mut TcpStream, event_name: &str, payload: &serde_json::Value) -> io::Result<()> {
    let data = serde_json::to_string(payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let frame = format!("event: {event_name}\ndata: {data}\n\n");
    stream.write_all(frame.as_bytes())?;
    stream.flush()
}

fn target_name(target: &Target, local_hostname: &str) -> String {
    match target {
        Target::Local => local_hostname.to_owned(),
        Target::Peer(p) => p.name.clone(),
    }
}

fn fleet_json_local(
    name: &str,
    status: Option<DaemonStatus>,
    models: Option<AvailableModels>,
) -> serde_json::Value {
    let caps = status.as_ref().and_then(|s| s.capabilities.as_ref());
    let model = status.as_ref().and_then(|s| s.model.clone());
    let provider = status.as_ref().and_then(|s| s.provider);
    let has_model = caps.map(|c| c.has_model).unwrap_or_else(|| model.as_deref().is_some_and(|m| !m.is_empty()));
    serde_json::json!({
        "name": name,
        "is_local": true,
        "online": true,
        "reachable": true,
        "has_model": has_model,
        "model": model,
        "provider": provider,
        "active_turns": status.as_ref().map_or(0, |s| s.active_turns),
        "hardware": caps.and_then(|c| c.hardware.clone()),
        "projects": caps.map(|c| c.projects.clone()).unwrap_or_default(),
        "available_models": models,
    })
}

fn fleet_json_peer(p: MachineInfo, models: Option<AvailableModels>) -> serde_json::Value {
    let status = p.status.as_ref();
    let caps = status.and_then(|s| s.capabilities.as_ref());
    let model = status.and_then(|s| s.model.clone());
    let provider = status.and_then(|s| s.provider);
    let has_model = caps.map(|c| c.has_model).unwrap_or_else(|| model.as_deref().is_some_and(|m| !m.is_empty()));
    serde_json::json!({
        "name": p.name,
        "is_local": false,
        "online": p.online,
        "reachable": p.reachable,
        "has_model": has_model,
        "model": model,
        "provider": provider,
        "active_turns": status.map_or(0, |s| s.active_turns),
        "hardware": caps.and_then(|c| c.hardware.clone()),
        "projects": caps.map(|c| c.projects.clone()).unwrap_or_default(),
        "error": p.error,
        "available_models": models,
    })
}

fn session_json(machine: &str, is_local: bool, s: &SessionSummary) -> serde_json::Value {
    serde_json::json!({
        "machine": machine,
        "is_local": is_local,
        "id": s.id.as_str(),
        "title": s.title,
        "project": s.project,
        "created": s.created.0,
        "updated": s.updated.0,
        "running": s.running,
        "pinned": s.pinned,
        "completed": s.completed,
    })
}

fn parse_session_id(raw: &str) -> Result<SessionId, HttpErr> {
    let decoded = decode_path_segment(raw)?;
    SessionId::parse(&decoded).ok_or_else(|| HttpErr::new(400, "Bad Request", "Invalid session ID."))
}

fn decode_path_segment(raw: &str) -> Result<String, HttpErr> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(HttpErr::new(400, "Bad Request", "Malformed percent-encoding."));
            }
            let hi = hex_val(bytes[i + 1]).ok_or_else(|| HttpErr::new(400, "Bad Request", "Malformed percent-encoding."))?;
            let lo = hex_val(bytes[i + 2]).ok_or_else(|| HttpErr::new(400, "Bad Request", "Malformed percent-encoding."))?;
            let b = (hi << 4) | lo;
            if b == 0 || b == b'/' || b == b'\\' {
                return Err(HttpErr::new(400, "Bad Request", "Forbidden character in path segment."));
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| HttpErr::new(400, "Bad Request", "Invalid UTF-8 path segment."))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_single_normal_filename(name: &str) -> bool {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return false;
    }
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn sanitize_download_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') { c } else { '_' })
        .take(120)
        .collect();
    let trimmed = clean.trim().trim_matches('.');
    if trimmed.is_empty() { "attachment".into() } else { trimmed.to_owned() }
}

fn extract_authority_host(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '@' | '\\')) {
        return None;
    }
    if let Some(rest) = s.strip_prefix('[') {
        let (ip, after) = rest.split_once(']')?;
        if !after.is_empty() {
            let port = after.strip_prefix(':')?;
            port.parse::<u16>().ok()?;
        }
        return (!ip.is_empty()).then(|| ip.to_ascii_lowercase());
    }
    match s.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (!h.is_empty()).then(|| h.to_ascii_lowercase()),
        Some(_) => None,
        None => Some(s.to_ascii_lowercase()),
    }
}

fn check_same_origin(headers: &HashMap<String, String>, host_hdr: &str) -> Result<(), HttpErr> {
    if let Some(fetch_site) = headers.get("sec-fetch-site") {
        let v = fetch_site.trim().to_ascii_lowercase();
        if !matches!(v.as_str(), "same-origin" | "none") {
            return Err(HttpErr::new(403, "Forbidden", "Cross-site request blocked."));
        }
    }
    if let Some(origin) = headers.get("origin") {
        let trimmed = origin.trim();
        let rest = trimmed
            .strip_prefix("http://")
            .or_else(|| trimmed.strip_prefix("https://"))
            .ok_or_else(|| HttpErr::new(403, "Forbidden", "Invalid Origin header."))?;
        if rest.contains('/') || !rest.eq_ignore_ascii_case(host_hdr.trim()) {
            return Err(HttpErr::new(403, "Forbidden", "Origin does not match Host."));
        }
    }
    Ok(())
}

fn read_http_request(stream: &mut TcpStream) -> Result<ParsedRequest, HttpErr> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|_| HttpErr::new(500, "Internal Server Error", "clone failed"))?);
    let mut total_head = 0usize;
    let mut req_line = String::new();
    let n = read_limited_line(&mut reader, &mut req_line, MAX_HEADER_BYTES)?;
    if n == 0 {
        return Err(HttpErr::new(400, "Bad Request", "Empty request."));
    }
    total_head += n;
    let mut tokens = req_line.trim_end_matches(&['\r', '\n'][..]).split(' ');
    let method = tokens.next().unwrap_or_default().to_owned();
    let target = tokens.next().unwrap_or_default().to_owned();
    let version = tokens.next().unwrap_or_default();
    if method.is_empty() || target.is_empty() || !matches!(version, "HTTP/1.1" | "HTTP/1.0") || tokens.next().is_some() {
        return Err(HttpErr::new(400, "Bad Request", "Malformed HTTP request line."));
    }
    let path = target.split_once('?').map_or(target.as_str(), |(p, _)| p).to_owned();
    if !path.starts_with('/') {
        return Err(HttpErr::new(400, "Bad Request", "Request target must be an absolute path."));
    }

    let mut headers: HashMap<String, String> = HashMap::new();
    let mut count = 0usize;
    loop {
        let mut line = String::new();
        let read = read_limited_line(&mut reader, &mut line, MAX_HEADER_BYTES.saturating_sub(total_head))?;
        if read == 0 {
            return Err(HttpErr::new(400, "Bad Request", "Truncated HTTP headers."));
        }
        total_head += read;
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        count += 1;
        if count > MAX_HEADER_COUNT {
            return Err(HttpErr::new(431, "Request Header Fields Too Large", "Too many headers."));
        }
        let (name, val) = trimmed
            .split_once(':')
            .ok_or_else(|| HttpErr::new(400, "Bad Request", "Malformed header line."))?;
        let key = name.trim().to_ascii_lowercase();
        let val = val.trim().to_owned();
        if let Some(existing) = headers.get_mut(&key) {
            if key == "cookie" {
                existing.push_str("; ");
                existing.push_str(&val);
            } else {
                return Err(HttpErr::new(400, "Bad Request", "Duplicate header rejected."));
            }
        } else {
            headers.insert(key, val);
        }
    }

    if headers.contains_key("transfer-encoding") {
        return Err(HttpErr::new(501, "Not Implemented", "Chunked request bodies are not supported."));
    }
    let content_len = match headers.get("content-length") {
        None => 0usize,
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| HttpErr::new(400, "Bad Request", "Invalid Content-Length."))?,
    };
    if content_len > MAX_BODY_BYTES {
        return Err(HttpErr::new(413, "Payload Too Large", "Request body exceeds limit."));
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 {
        reader
            .read_exact(&mut body)
            .map_err(|_| HttpErr::new(400, "Bad Request", "Truncated request body."))?;
    }
    Ok(ParsedRequest { method, path, headers, body })
}

fn read_limited_line(reader: &mut BufReader<TcpStream>, buf: &mut String, max_bytes: usize) -> Result<usize, HttpErr> {
    if max_bytes == 0 {
        return Err(HttpErr::new(431, "Request Header Fields Too Large", "Headers exceed limit."));
    }
    let mut raw = Vec::new();
    let n = reader
        .take((max_bytes + 1) as u64)
        .read_until(b'\n', &mut raw)
        .map_err(|_| HttpErr::new(400, "Bad Request", "Error reading request headers."))?;
    if n > max_bytes {
        return Err(HttpErr::new(431, "Request Header Fields Too Large", "Headers exceed limit."));
    }
    let s = String::from_utf8(raw).map_err(|_| HttpErr::new(400, "Bad Request", "Non-UTF-8 headers."))?;
    buf.push_str(&s);
    Ok(n)
}

fn write_json_ok(stream: &mut TcpStream, value: &serde_json::Value, extra: &[(&str, String)]) {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    write_bytes_response(stream, 200, "OK", "application/json; charset=utf-8", &body, None, extra);
}

fn write_json_err(stream: &mut TcpStream, status: u16, reason: &str, message: &str) {
    let body = serde_json::json!({ "error": message }).to_string();
    write_bytes_response(stream, status, reason, "application/json; charset=utf-8", body.as_bytes(), None, &[]);
    // Half-close gracefully so clients receive the error status instead of TCP RST.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
    let mut sink = [0u8; 512];
    let mut drained = 0usize;
    while drained < 4096 {
        match stream.read(&mut sink) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained += n,
        }
    }
}

fn write_bytes_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    head_len_override: Option<usize>,
    extra: &[(&str, String)],
) {
    let len = head_len_override.unwrap_or(body.len());
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {len}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Referrer-Policy: no-referrer\r\n\
         X-Frame-Options: DENY\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n"
    );
    for (k, v) in extra {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    if !body.is_empty() {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::tests::FakeTailnet;
    use crate::remote::{Identity, RemoteListen, RemoteSettings};
    use crate::{DaemonConfig, DaemonHandle, TtsBackend, VoiceConfig};
    use std::collections::VecDeque;
    use tasuke_agent::Options;

    fn temp_root(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tasuke-web-{prefix}-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn http_raw(addr: SocketAddr, req: &str) -> (u16, HashMap<String, String>, Vec<u8>) {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").expect("http header end");
        let head = String::from_utf8_lossy(&buf[..split]);
        let body = buf[split + 4..].to_vec();
        let mut lines = head.lines();
        let status: u16 = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let mut headers: HashMap<String, String> = HashMap::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        (status, headers, body)
    }

    fn http_json(
        addr: SocketAddr,
        method: &str,
        path: &str,
        host: &str,
        cookie: Option<&str>,
        body: Option<&str>,
    ) -> (u16, HashMap<String, String>, serde_json::Value) {
        let body_str = body.unwrap_or("");
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n");
        if let Some(c) = cookie {
            req.push_str(&format!("Cookie: {c}\r\n"));
        }
        if !body_str.is_empty() {
            req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body_str.len()));
        }
        req.push_str("\r\n");
        req.push_str(body_str);
        let (st, hdrs, raw) = http_raw(addr, &req);
        let json = serde_json::from_slice(&raw).unwrap_or(serde_json::Value::Null);
        (st, hdrs, json)
    }

    fn spawn_mock_llm(replies: Vec<serde_json::Value>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let q = Arc::new(Mutex::new(VecDeque::from(replies)));
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut r = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = r.read_line(&mut line);
                let mut cl = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        cl = v.trim().parse().unwrap_or(0);
                    }
                }
                if cl > 0 {
                    let mut b = vec![0u8; cl];
                    let _ = r.read_exact(&mut b);
                }
                if line.starts_with("GET /health") {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                    continue;
                }
                if line.starts_with("GET /props") {
                    let props = r#"{"default_generation_settings":{"n_ctx":32768}}"#;
                    let resp = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{props}", props.len());
                    let _ = stream.write_all(resp.as_bytes());
                    continue;
                }
                let next = q.lock().unwrap().pop_front().unwrap_or_else(|| serde_json::json!({"text": "ok"}));
                let sse = if let Some(t) = next.get("text").and_then(|v| v.as_str()) {
                    let c = serde_json::json!({"choices":[{"delta":{"content": t},"finish_reason": null}]});
                    let e = serde_json::json!({"choices":[{"delta":{},"finish_reason": "stop"}]});
                    format!("data: {c}\n\ndata: {e}\n\ndata: [DONE]\n\n")
                } else {
                    let c = serde_json::json!({"choices":[{"delta":{},"finish_reason": "stop"}]});
                    format!("data: {c}\n\ndata: [DONE]\n\n")
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        format!("http://{addr}/v1")
    }

    #[test]
    fn web_auth_pairs_hashes_and_locks_out_after_five_failures() {
        let root = temp_root("auth");
        let auth = WebAuth::load(&DataDir::new(root.join("data")));
        let (code, _exp) = auth.create_pair_code(Some(120));
        let ip: IpAddr = "100.64.0.2".parse().unwrap();

        for _ in 0..4 {
            assert!(auth.redeem_pair_code("ZZZZ-ZZZZ", "Phone", ip).is_err());
        }
        let err = auth.redeem_pair_code("ZZZZ-ZZZZ", "Phone", ip).unwrap_err();
        assert!(err.contains("Too many"), "{err}");
        // Even the real code is invalidated after 5 bad guesses.
        assert!(auth.redeem_pair_code(&code, "Phone", ip).is_err());

        let (code2, _) = auth.create_pair_code(Some(120));
        let (tok, dev) = auth.redeem_pair_code(&code2.to_lowercase(), "Scott iPhone", ip).unwrap();
        // Raw token must never appear on disk.
        let disk = fs::read_to_string(root.join("data").join("web-devices.json")).unwrap();
        assert!(!disk.contains(&tok));
        assert!(disk.contains(&sha256_hex(tok.as_bytes())));

        // Single use.
        assert!(auth.redeem_pair_code(&code2, "Replay", ip).is_err());

        let cookie = format!("{SESSION_COOKIE}={tok}");
        assert_eq!(auth.authenticate_cookie(Some(&cookie), ip).unwrap().id, dev.id);
        assert!(auth.revoke_device(&dev.id));
        assert!(auth.authenticate_cookie(Some(&cookie), ip).is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn web_gateway_enforces_host_csrf_pairing_attachment_safety_and_sse() {
        let root = temp_root("gateway");
        let llm_url = spawn_mock_llm(vec![serde_json::json!({"text": "Hello from web"})]);
        let mut opts = Options::new(llm_url, "mock-model");
        opts.data_dir = DataDir::new(root.join("data"));
        opts.act = true;
        opts.set_permission_mode(PermissionMode::Manual);
        let mut voice = VoiceConfig::default();
        voice.tts.backend = TtsBackend::Disabled;
        let tailnet = FakeTailnet {
            own: vec!["100.64.0.1".parse().unwrap()],
            owner: "me@example.com".into(),
            peers: vec![(
                "127.0.0.1".parse().unwrap(),
                Identity { login: "me@example.com".into(), machine: "phone".into(), tagged: false },
            )],
        };
        let cfg = DaemonConfig {
            socket: root.join("agent.sock"),
            paths: Paths::under(&root),
            data_dir: DataDir::new(root.join("data")),
            default_options: Some(opts),
            voice: Some(voice),
            enable_voice_monitor: false,
            remote: Some(RemoteListen {
                settings: RemoteSettings {
                    enabled: true,
                    web_enabled: true,
                    web_require_pairing: true,
                    ..RemoteSettings::default()
                },
                tailnet: Arc::new(tailnet),
                bind: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                bind_models: None,
                bind_web: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                models_upstream: None,
            }),
        };
        let daemon = DaemonHandle::start(cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon.web_addrs().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let web_addr = daemon.web_addrs()[0];
        let host = format!("100.64.0.1:{}", web_addr.port());

        // 1. DNS rebinding Host rejected with 421.
        let (st, _, _) = http_json(web_addr, "GET", "/", "evil.example", None, None);
        assert_eq!(st, 421);

        // 2. Unauthenticated index serves CSP and security headers; protected API returns 401.
        let (st, hdrs, body) = http_raw(web_addr, &format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n"));
        assert_eq!(st, 200);
        assert!(hdrs.contains_key("content-security-policy"));
        assert_eq!(hdrs.get("x-content-type-options").map(String::as_str), Some("nosniff"));
        assert!(!hdrs.contains_key("access-control-allow-origin"));
        assert!(String::from_utf8_lossy(&body).contains("Tasuke"));

        let (st, _, _) = http_json(web_addr, "GET", "/api/v1/sessions", &host, None, None);
        assert_eq!(st, 401);

        // 3. Cross-site Origin rejected with 403.
        let (st, _, _) = http_raw(
            web_addr,
            &format!(
                "POST /api/v1/auth/pair HTTP/1.1\r\nHost: {host}\r\nOrigin: https://attacker.example\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        assert_eq!(st, 403);

        // 4. Pair via local Unix socket code.
        let (code, _, _) = daemon.client().create_web_pair_code(Some(120)).unwrap();
        let (st, hdrs, _) = http_json(
            web_addr,
            "POST",
            "/api/v1/auth/pair",
            &host,
            None,
            Some(&serde_json::json!({"code": code, "label": "Test Phone"}).to_string()),
        );
        assert_eq!(st, 200);
        let set_cookie = hdrs.get("set-cookie").expect("session cookie");
        assert!(set_cookie.contains("HttpOnly") && set_cookie.contains("SameSite=Strict"), "{set_cookie}");
        let cookie = set_cookie.split(';').next().unwrap().to_owned();

        // 5. Unknown machine segment returns 404 (no SSRF).
        let (st, _, _) = http_json(web_addr, "POST", "/api/v1/machines/169.254.169.254/sessions", &host, Some(&cookie), None);
        assert_eq!(st, 404);

        // 6. Create session, upload SVG attachment, verify download forces attachment disposition.
        let (st, _, created) = http_json(web_addr, "POST", "/api/v1/machines/local/sessions", &host, Some(&cookie), None);
        assert_eq!(st, 200);
        let sid = created["session_id"].as_str().unwrap().to_owned();

        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
        let (st, _, uploaded) = http_json(
            web_addr,
            "POST",
            &format!("/api/v1/machines/local/sessions/{sid}/attachments"),
            &host,
            Some(&cookie),
            Some(
                &serde_json::json!({
                    "name": "xss.svg",
                    "mime": "image/svg+xml",
                    "data_b64": tasuke_agent::encode_base64(svg),
                })
                .to_string(),
            ),
        );
        assert_eq!(st, 200);
        let stored_path = PathBuf::from(uploaded["path"].as_str().unwrap());
        let stored_name = stored_path.file_name().unwrap().to_string_lossy().to_string();

        let (st, hdrs, raw) = http_raw(
            web_addr,
            &format!(
                "GET /api/v1/machines/local/sessions/{sid}/attachments/{stored_name} HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n"
            ),
        );
        assert_eq!(st, 200);
        assert_eq!(raw, svg);
        assert!(hdrs.get("content-disposition").is_some_and(|v| v.starts_with("attachment;")), "{hdrs:?}");
        assert_eq!(hdrs.get("content-type").map(String::as_str), Some("application/octet-stream"));

        // 7. SSE stream receives initial snapshot + live turn events.
        let mut sse = TcpStream::connect(web_addr).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        sse.write_all(
            format!("GET /api/v1/events HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut reader = BufReader::new(sse);
        let mut saw_snapshot = false;
        while !saw_snapshot {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap_or(0) > 0, "SSE closed before snapshot");
            if line.starts_with("event: snapshot") {
                saw_snapshot = true;
            }
        }
        let (st, _, _) = http_json(
            web_addr,
            "POST",
            &format!("/api/v1/machines/local/sessions/{sid}/turns"),
            &host,
            Some(&cookie),
            Some(&serde_json::json!({"text": "say hi"}).to_string()),
        );
        assert_eq!(st, 200);
        let mut saw_reply = false;
        let mut seen_lines = Vec::new();
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end && !saw_reply {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if line.contains("Hello from web") {
                saw_reply = true;
            }
            seen_lines.push(line);
        }
        assert!(saw_snapshot && saw_reply, "snapshot={saw_snapshot}, reply={saw_reply}, seen={seen_lines:?}");

        daemon.client().shutdown().unwrap();
        daemon.join();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn web_gateway_loopback_always_requires_pairing_even_when_disabled() {
        let root = temp_root("loopback-pair");
        let paths = Paths::under(&root);
        fs::create_dir_all(&paths.config_dir).unwrap();
        let mut voice = VoiceConfig::default();
        voice.tts.backend = TtsBackend::Disabled;
        let cfg = DaemonConfig {
            socket: root.join("agent.sock"),
            paths,
            data_dir: DataDir::new(root.join("data")),
            default_options: Some(Options::new("", "")),
            voice: Some(voice),
            enable_voice_monitor: false,
            remote: Some(RemoteListen {
                settings: RemoteSettings {
                    enabled: false,
                    web_enabled: true,
                    web_bind_loopback: true,
                    web_require_pairing: false,
                    ..RemoteSettings::default()
                },
                tailnet: Arc::new(FakeTailnet { own: Vec::new(), owner: "me@example.com".into(), peers: Vec::new() }),
                bind: None,
                bind_models: None,
                bind_web: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                models_upstream: None,
            }),
        };
        let daemon = DaemonHandle::start(cfg).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon.web_addrs().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let web_addr = daemon.web_addrs()[0];
        let host = format!("127.0.0.1:{}", web_addr.port());

        // Loopback MUST still demand pairing cookie even with web_require_pairing = false.
        let (st, _, status_json) = http_json(web_addr, "GET", "/api/v1/auth/status", &host, None, None);
        assert_eq!(st, 200);
        assert_eq!(status_json["authenticated"], false);
        assert_eq!(status_json["pairing_required"], true);
        let (st, _, _) = http_json(web_addr, "GET", "/api/v1/sessions", &host, None, None);
        assert_eq!(st, 401);

        let (code, _, _) = daemon.client().create_web_pair_code(Some(120)).unwrap();
        let (st, hdrs, _) = http_json(
            web_addr,
            "POST",
            "/api/v1/auth/pair",
            &host,
            None,
            Some(&serde_json::json!({"code": code, "label": "Serve Browser"}).to_string()),
        );
        assert_eq!(st, 200);
        let cookie = hdrs.get("set-cookie").unwrap().split(';').next().unwrap().to_owned();
        let (st, _, _) = http_json(web_addr, "GET", "/api/v1/sessions", &host, Some(&cookie), None);
        assert_eq!(st, 200);

        daemon.client().shutdown().unwrap();
        daemon.join();
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn web_gateway_proxies_peer_sessions_turns_and_sse_events() {
        let root = temp_root("hub-peer");
        let hub_root = root.join("hub");
        let peer_root = root.join("peer");
        fs::create_dir_all(&hub_root).unwrap();
        fs::create_dir_all(&peer_root).unwrap();

        let peer_llm_url = spawn_mock_llm(vec![serde_json::json!({"text": "Reply from peer-b"})]);
        let mut peer_opts = Options::new(peer_llm_url, "peer-model");
        peer_opts.data_dir = DataDir::new(peer_root.join("data"));
        let mut peer_voice = VoiceConfig::default();
        peer_voice.tts.backend = TtsBackend::Disabled;
        let peer_tailnet = FakeTailnet {
            own: vec!["100.64.0.2".parse().unwrap()],
            owner: "me@example.com".into(),
            peers: vec![(
                "127.0.0.1".parse().unwrap(),
                Identity { login: "me@example.com".into(), machine: "hub".into(), tagged: false },
            )],
        };
        let peer_daemon = DaemonHandle::start(DaemonConfig {
            socket: peer_root.join("agent.sock"),
            paths: Paths::under(&peer_root),
            data_dir: DataDir::new(peer_root.join("data")),
            default_options: Some(peer_opts),
            voice: Some(peer_voice),
            enable_voice_monitor: false,
            remote: Some(RemoteListen {
                settings: RemoteSettings { enabled: true, ..RemoteSettings::default() },
                tailnet: Arc::new(peer_tailnet),
                bind: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                bind_models: None,
                bind_web: None,
                models_upstream: None,
            }),
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while peer_daemon.remote_addrs().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let peer_addr = peer_daemon.remote_addrs()[0];

        let hub_paths = Paths::under(&hub_root);
        fs::create_dir_all(hub_paths.config_dir.join("tasuke")).unwrap();
        fs::create_dir_all(&hub_paths.config_dir).unwrap();
        fs::write(
            hub_paths.config_file(),
            format!("[remote]\nenabled = true\nweb_enabled = true\n[remote.machines]\npeer-b = \"{peer_addr}\"\n"),
        )
        .unwrap();
        let mut hub_voice = VoiceConfig::default();
        hub_voice.tts.backend = TtsBackend::Disabled;
        let hub_tailnet = FakeTailnet {
            own: vec!["100.64.0.1".parse().unwrap()],
            owner: "me@example.com".into(),
            peers: vec![(
                "127.0.0.1".parse().unwrap(),
                Identity { login: "me@example.com".into(), machine: "phone".into(), tagged: false },
            )],
        };
        let hub_daemon = DaemonHandle::start(DaemonConfig {
            socket: hub_root.join("agent.sock"),
            paths: hub_paths,
            data_dir: DataDir::new(hub_root.join("data")),
            default_options: Some(Options::new("", "")),
            voice: Some(hub_voice),
            enable_voice_monitor: false,
            remote: Some(RemoteListen {
                settings: RemoteSettings {
                    enabled: true,
                    web_enabled: true,
                    web_require_pairing: true,
                    ..RemoteSettings::default()
                },
                tailnet: Arc::new(hub_tailnet),
                bind: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                bind_models: None,
                bind_web: Some(vec!["127.0.0.1:0".parse().unwrap()]),
                models_upstream: None,
            }),
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while hub_daemon.web_addrs().is_empty() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let web_addr = hub_daemon.web_addrs()[0];
        let host = format!("100.64.0.1:{}", web_addr.port());

        let (code, _, _) = hub_daemon.client().create_web_pair_code(Some(120)).unwrap();
        let (st, hdrs, _) = http_json(
            web_addr,
            "POST",
            "/api/v1/auth/pair",
            &host,
            None,
            Some(&serde_json::json!({"code": code, "label": "Phone"}).to_string()),
        );
        assert_eq!(st, 200);
        let cookie = hdrs.get("set-cookie").unwrap().split(';').next().unwrap().to_owned();

        // Fleet discovers peer-b via [remote.machines].
        let (st, _, fleet_json) = http_json(web_addr, "GET", "/api/v1/fleet", &host, Some(&cookie), None);
        assert_eq!(st, 200);
        assert!(
            fleet_json["machines"].as_array().unwrap().iter().any(|m| m["name"] == "peer-b" && m["reachable"] == true),
            "{fleet_json}"
        );

        // Open SSE stream, wait for snapshot, create & run turn on peer-b, observe peer-b reply live!
        let mut sse = TcpStream::connect(web_addr).unwrap();
        sse.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        sse.write_all(
            format!("GET /api/v1/events HTTP/1.1\r\nHost: {host}\r\nCookie: {cookie}\r\n\r\n").as_bytes(),
        )
        .unwrap();
        let mut reader = BufReader::new(sse);
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap_or(0) > 0, "SSE closed before snapshot");
            if line.starts_with("event: snapshot") {
                break;
            }
        }
        // Allow PeerHub manager to open subscription to peer-b.
        thread::sleep(Duration::from_millis(250));

        let (st, _, created) = http_json(web_addr, "POST", "/api/v1/machines/peer-b/sessions", &host, Some(&cookie), None);
        assert_eq!(st, 200);
        let sid = created["session_id"].as_str().unwrap().to_owned();
        let (st, _, _) = http_json(
            web_addr,
            "POST",
            &format!("/api/v1/machines/peer-b/sessions/{sid}/turns"),
            &host,
            Some(&cookie),
            Some(&serde_json::json!({"text": "ping peer-b"}).to_string()),
        );
        assert_eq!(st, 200);

        let mut saw_peer_reply = false;
        let mut seen_lines = Vec::new();
        let end = Instant::now() + Duration::from_secs(8);
        while Instant::now() < end && !saw_peer_reply {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if line.contains("peer-b") && line.contains("Reply from peer-b") {
                saw_peer_reply = true;
            }
            seen_lines.push(line);
        }
        assert!(saw_peer_reply, "did not observe peer-b reply over hub SSE; seen={seen_lines:?}");

        hub_daemon.client().shutdown().unwrap();
        peer_daemon.client().shutdown().unwrap();
        hub_daemon.join();
        peer_daemon.join();
        let _ = fs::remove_dir_all(root);
    }
}
