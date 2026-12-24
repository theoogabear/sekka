//! `tasuke secret`: run a command with a key or password the person types in
//! Tasuke's window. Also sudo's askpass program, under its own name.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::Duration;

use tasuke_agent::SessionId;
use tasuke_agent::askpass::SESSION_VAR;
use tasuke_daemon::{DaemonClient, Secret, format_daemon_error};

const USAGE: &str = "\
usage: tasuke secret --env NAME [--prompt TEXT] -- COMMAND [ARGS...]

  Asks for a secret in Tasuke's window, then runs COMMAND with it in the
  environment variable NAME. The secret is removed from what COMMAND prints.";

/// Longer than the daemon waits for the person.
const WAIT: Duration = Duration::from_secs(320);

fn ask(prompt: &str) -> Result<Secret, String> {
    let session = std::env::var(SESSION_VAR).ok().and_then(|s| SessionId::parse(&s));
    DaemonClient::default_user().with_timeout(WAIT).ask_secret(prompt, session).map_err(|e| format_daemon_error(&e))
}

/// As sudo starts it: the prompt is the argument, the answer goes to stdout.
pub fn askpass(args: &[String]) -> i32 {
    match ask(args.first().map_or("Password", String::as_str)) {
        Ok(secret) => i32::from(writeln!(std::io::stdout(), "{}", secret.expose()).is_err()),
        Err(e) => {
            eprintln!("tasuke: {e}");
            1
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let (mut name, mut prompt) = (None, None);
    let mut it = args.iter();
    let command: Vec<&String> = loop {
        match it.next().map(String::as_str) {
            Some("--env") => name = it.next(),
            Some("--prompt") => prompt = it.next(),
            Some("--") => break it.collect(),
            Some("-h" | "--help") => {
                println!("{USAGE}");
                return 0;
            }
            _ => break Vec::new(),
        }
    };
    let valid = |n: &&String| {
        !n.is_empty()
            && !n.starts_with(|c: char| c.is_ascii_digit())
            && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let (Some(name), Some((program, rest))) = (name.filter(valid), command.split_first()) else {
        eprintln!("{USAGE}");
        return 2;
    };
    let secret = match ask(prompt.unwrap_or(name)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("tasuke secret: {e}");
            return 1;
        }
    };
    let child = Command::new(program)
        .args(rest)
        .env(name, secret.expose())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tasuke secret: starting {program}: {e}");
            return 127;
        }
    };
    let (out, err) = (child.stdout.take(), child.stderr.take());
    let hidden = secret.expose().as_bytes();
    std::thread::scope(|s| {
        if let Some(out) = out {
            s.spawn(move || copy_without(hidden, out, std::io::stdout()));
        }
        if let Some(err) = err {
            s.spawn(move || copy_without(hidden, err, std::io::stderr()));
        }
    });
    child.wait().ok().and_then(|s| s.code()).unwrap_or(1)
}

/// Copy `from` as it comes, with `hidden` replaced wherever it appears, even
/// split between two reads.
fn copy_without(hidden: &[u8], mut from: impl Read, mut to: impl Write) {
    let mut held: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match from.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        held.extend_from_slice(&chunk[..n]);
        let mut out = Vec::with_capacity(held.len());
        let mut i = 0;
        while i < held.len() {
            let rest = &held[i..];
            if !hidden.is_empty() && rest.starts_with(hidden) {
                out.extend_from_slice(b"[hidden]");
                i += hidden.len();
            } else if n > 0 && hidden.starts_with(rest) {
                break; // It may go on in the next read.
            } else {
                out.push(held[i]);
                i += 1;
            }
        }
        held.drain(..i);
        if to.write_all(&out).and_then(|()| to.flush()).is_err() || n == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Gives one byte at a time.
    struct Slow<'a>(&'a [u8]);
    impl Read for Slow<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let Some((first, rest)) = self.0.split_first() else { return Ok(0) };
            buf[0] = *first;
            self.0 = rest;
            Ok(1)
        }
    }

    #[test]
    fn the_secret_never_reaches_the_output() {
        let clean = |text: &str| {
            let (mut whole, mut slow) = (Vec::new(), Vec::new());
            copy_without(b"sk-sk-1", text.as_bytes(), &mut whole);
            copy_without(b"sk-sk-1", Slow(text.as_bytes()), &mut slow);
            assert_eq!(whole, slow);
            String::from_utf8(whole).unwrap()
        };
        assert_eq!(clean("key=sk-sk-1;"), "key=[hidden];");
        assert_eq!(clean("sk-sk-sk-1sk-sk-1"), "sk-[hidden][hidden]");
        assert_eq!(clean("ends like sk-sk"), "ends like sk-sk");
    }
}
