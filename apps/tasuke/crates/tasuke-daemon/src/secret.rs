//! Passwords and keys typed in the window for a program that waits for them:
//! sudo through its askpass program, or `tasuke secret`.
//!
//! The model can run any program, the askpass one included, and read what it
//! prints. So who gets the secret is worked out here from what the kernel says
//! about the asker, and only a `sudo` running as root counts as sudo.

use std::fs;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;

/// The longest command shown whole.
const SHOWN: usize = 4000;

/// Who gets what's typed.
pub(crate) struct Asker {
    pub command: String,
    /// The waiting sudo's process, when it is one.
    pub sudo: Option<i32>,
}

/// The process at the other end of `stream`.
pub(crate) fn asker(stream: &UnixStream) -> Option<Asker> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `cred` and `len` are valid for what SO_PEERCRED writes.
    let ok = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &raw mut len,
        )
    };
    (ok == 0 && cred.pid > 0).then(|| describe(cred.pid))
}

fn describe(pid: i32) -> Asker {
    let parent = status(pid).and_then(|s| field(&s, "PPid:", 0)?.parse::<i32>().ok());
    let sudo = parent.filter(|p| status(*p).is_some_and(|s| is_sudo(&s)));
    // Its first argument is a long store path; that it is sudo is known.
    let command = command_line(sudo.unwrap_or(pid), sudo.map(|_| "sudo"));
    Asker { command, sudo }
}

fn status(pid: i32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/status")).ok()
}

fn field<'a>(status: &'a str, name: &str, n: usize) -> Option<&'a str> {
    status.lines().find_map(|l| l.strip_prefix(name))?.split_whitespace().nth(n)
}

/// Anyone can name a program sudo; only root's runs as root.
fn is_sudo(status: &str) -> bool {
    field(status, "Name:", 0) == Some("sudo") && field(status, "Uid:", 1) == Some("0")
}

fn command_line(pid: i32, name: Option<&str>) -> String {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let text = String::from_utf8_lossy(&raw);
    let args = text.strip_suffix('\0').unwrap_or(&text).split('\0');
    show(args.enumerate().map(|(i, a)| name.filter(|_| i == 0).unwrap_or(a)))
}

/// One line that says where each argument ends and hides nothing.
fn show<'a>(args: impl Iterator<Item = &'a str>) -> String {
    let line = args
        .map(|a| {
            let plain = !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_./:=@%+,#~".contains(c));
            if plain {
                a.to_owned()
            } else {
                let mut quoted = String::from("'");
                for c in a.chars() {
                    match c {
                        '\'' => quoted.push_str("'\\''"),
                        // Also the marks that reorder or hide text.
                        c if c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') => {
                            quoted.extend(c.escape_unicode());
                        }
                        c => quoted.push(c),
                    }
                }
                quoted.push('\'');
                quoted
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    let count = line.chars().count();
    if count <= SHOWN {
        return line;
    }
    let start: String = line.chars().take(SHOWN).collect();
    format!("{start}… and {} more characters not shown", count - SHOWN)
}

/// Whether the asker has gone away, as when its command was stopped.
pub(crate) fn hung_up(fd: RawFd) -> bool {
    let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
    // SAFETY: one valid pollfd, and no waiting.
    let n = unsafe { libc::poll(&raw mut p, 1, 0) };
    n > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_sudo_running_as_root_is_sudo() {
        assert!(is_sudo("Name:\tsudo\nPPid:\t9\nUid:\t1000\t0\t0\t0\n"));
        // A script the model named sudo, and another program run as root.
        assert!(!is_sudo("Name:\tsudo\nPPid:\t9\nUid:\t1000\t1000\t1000\t1000\n"));
        assert!(!is_sudo("Name:\tbash\nPPid:\t9\nUid:\t0\t0\t0\t0\n"));
        assert!(describe(std::process::id() as i32).sudo.is_none());
    }

    #[test]
    fn the_command_shown_hides_nothing() {
        assert_eq!(show(["sudo", "-A", "nixos-rebuild", "switch"].into_iter()), "sudo -A nixos-rebuild switch");
        assert_eq!(show(["sh", "-c", "a b\nrm it's"].into_iter()), "sh -c 'a b\\u{a}rm it'\\''s'");
        assert!(show(["x", "a\u{202e}b"].into_iter()).contains("\\u{202e}"));
        let long = "y".repeat(SHOWN + 10);
        assert!(show([long.as_str()].into_iter()).ends_with("10 more characters not shown"));
    }
}
