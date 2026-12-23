// SPDX-License-Identifier: MIT OR Apache-2.0
//! `tasuke web`: manage the embedded mobile/web gateway and paired browser devices.

use tasuke_daemon::DaemonClient;
use tasuke_daemon::remote::{DEFAULT_WEB_PORT, RemoteSettings};
use tasuke_models::Paths;

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

const HELP: &str = "\
usage: tasuke web COMMAND [options]

  status [--json]                                  show web gateway status and URLs
  enable [--port PORT] [--loopback] [--no-pairing] enable web gateway and reload daemon
  disable                                          disable web gateway and reload daemon
  pair [--ttl SECS] [--json]                       mint a one-time pairing code
  devices [--json]                                 list paired browser/phone devices
  revoke ID                                        revoke a paired device
";

pub fn run(args: &[String]) -> i32 {
    if args.first().is_some_and(|a| matches!(a.as_str(), "help" | "--help" | "-h")) {
        print!("{HELP}");
        return 0;
    }
    let Some((sub, rest)) = args.split_first() else {
        return cmd_status(&[]);
    };
    match sub.as_str() {
        "status" => cmd_status(rest),
        "enable" => cmd_enable(rest),
        "disable" => cmd_disable(),
        "pair" => cmd_pair(rest),
        "devices" | "device" => cmd_devices(rest),
        "revoke" => cmd_revoke(rest),
        other => {
            eprintln!("tasuke web: unknown subcommand {other:?}");
            eprint!("{HELP}");
            2
        }
    }
}

fn flag_value(args: &[String], name: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == name {
            return args.get(i + 1).cloned();
        }
        if let Some(rest) = args[i].strip_prefix(name).and_then(|s| s.strip_prefix('=')) {
            return Some(rest.to_owned());
        }
        i += 1;
    }
    None
}

fn cmd_status(args: &[String]) -> i32 {
    let json = has_flag(args, "--json");
    let paths = Paths::from_env();
    let settings = RemoteSettings::load(&paths);
    let client = DaemonClient::default_user();
    let status = client.status().ok();
    let devices = client.list_web_devices().ok();
    let urls = status.as_ref().map(|s| s.web_urls.clone()).unwrap_or_default();
    let active_port = status.as_ref().and_then(|s| s.web_port);

    if json {
        let out = serde_json::json!({
            "enabled": settings.web_enabled,
            "configured_port": settings.web_port(),
            "active_port": active_port,
            "bind_loopback": settings.web_bind_loopback,
            "require_pairing": settings.web_require_pairing,
            "allow_bypass": settings.allow_bypass,
            "urls": urls,
            "paired_devices": devices.as_ref().map(|d| d.len()),
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }

    println!("web gateway:     {}", if settings.web_enabled { "enabled" } else { "disabled" });
    println!("port:            {}", active_port.unwrap_or_else(|| settings.web_port()));
    println!("bind:            {}", if settings.web_bind_loopback { "loopback (127.0.0.1)" } else { "tailnet" });
    println!("pairing:         {}", if settings.web_bind_loopback || settings.web_require_pairing { "required" } else { "tailnet whois only" });
    println!("remote bypass:   {}", if settings.allow_bypass { "allowed" } else { "clamped to auto" });
    if !urls.is_empty() {
        println!("urls:");
        for u in &urls {
            println!("  {u}");
        }
    }
    if let Some(devs) = devices {
        println!("paired devices:  {}", devs.len());
    } else {
        println!("daemon:          not running (start with `tasuke daemon start`)");
    }
    0
}

fn cmd_enable(args: &[String]) -> i32 {
    let port = match flag_value(args, "--port") {
        Some(raw) => match raw.parse::<u16>() {
            Ok(p) if p > 0 => Some(p),
            _ => {
                eprintln!("tasuke web enable: invalid port {raw:?}");
                return 2;
            }
        },
        None => None,
    };
    let loopback = has_flag(args, "--loopback");
    let no_pairing = has_flag(args, "--no-pairing");
    let paths = Paths::from_env();
    let updated = match RemoteSettings::set_web_enabled(
        &paths,
        true,
        !loopback,
        port,
        loopback.then_some(true),
        no_pairing.then_some(false),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tasuke web enable: {e}");
            return 1;
        }
    };
    let client = DaemonClient::default_user();
    if let Err(e) = client.reload_config() {
        eprintln!("Saved config, but couldn't reload running daemon: {e}");
        eprintln!("Run `tasuke daemon restart` to apply.");
        return 1;
    }
    let effective_port = updated.web_port.unwrap_or(DEFAULT_WEB_PORT);
    println!("Web gateway enabled on port {effective_port}.");
    if let Ok(st) = client.status() {
        for u in st.web_urls {
            println!("  {u}");
        }
    }
    if loopback {
        println!("\nFront with Tailscale HTTPS (pairing stays required):");
        println!("  tailscale serve --bg http://127.0.0.1:{effective_port}");
    }
    if no_pairing && loopback {
        println!("\nNote: loopback binds always require pairing even with --no-pairing.");
    }
    0
}

fn cmd_disable() -> i32 {
    let paths = Paths::from_env();
    if let Err(e) = RemoteSettings::set_web_enabled(&paths, false, false, None, None, None) {
        eprintln!("tasuke web disable: {e}");
        return 1;
    }
    if let Err(e) = DaemonClient::default_user().reload_config() {
        eprintln!("Saved config, but couldn't reload running daemon: {e}");
        return 1;
    }
    println!("Web gateway disabled.");
    0
}

fn cmd_pair(args: &[String]) -> i32 {
    let json = has_flag(args, "--json");
    let ttl = match flag_value(args, "--ttl") {
        Some(raw) => match raw.parse::<u64>() {
            Ok(secs) => Some(secs),
            Err(_) => {
                eprintln!("tasuke web pair: invalid --ttl {raw:?}");
                return 2;
            }
        },
        None => None,
    };
    let (code, expires_at, urls) = match DaemonClient::default_user().create_web_pair_code(ttl) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("tasuke web pair: {e}");
            return 1;
        }
    };
    let pair_urls: Vec<String> = urls.iter().map(|u| format!("{u}/#pair={code}")).collect();
    if json {
        let out = serde_json::json!({
            "code": code,
            "expires_at": expires_at.0,
            "urls": pair_urls,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return 0;
    }
    println!("Pairing code: {code}");
    println!("Expires at:   {} (unix)", expires_at.0);
    if !pair_urls.is_empty() {
        println!("Open on your phone or browser:");
        for u in &pair_urls {
            println!("  {u}");
        }
    } else {
        println!("Enable the web gateway first with `tasuke web enable`.");
    }
    0
}

fn cmd_devices(args: &[String]) -> i32 {
    let json = has_flag(args, "--json");
    let devices = match DaemonClient::default_user().list_web_devices() {
        Ok(list) => list,
        Err(e) => {
            eprintln!("tasuke web devices: {e}");
            return 1;
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&devices).unwrap_or_default());
        return 0;
    }
    if devices.is_empty() {
        println!("No paired web devices.");
        return 0;
    }
    for d in devices {
        let ip = d.last_ip.as_deref().unwrap_or("-");
        println!("{}  {}  last_ip={}  last_used={}", d.id, d.label, ip, d.last_used.0);
    }
    0
}

fn cmd_revoke(args: &[String]) -> i32 {
    let Some(id) = args.first().map(String::as_str) else {
        eprintln!("usage: tasuke web revoke DEVICE_ID");
        return 2;
    };
    match DaemonClient::default_user().revoke_web_device(id) {
        Ok(()) => {
            println!("Revoked paired device {id}.");
            0
        }
        Err(e) => {
            eprintln!("tasuke web revoke: {e}");
            1
        }
    }
}
