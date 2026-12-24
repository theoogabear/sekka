//! How commands an outside agent runs (Claude Code, Antigravity) can ask the
//! person for a password: `sudo -A` starts the program `SUDO_ASKPASS` names,
//! which is `tasuke` under another name, and the daemon has the window ask.
//! What's typed goes to sudo and never to the model.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use tasuke_models::Paths;

/// The name `tasuke` is started under to be sudo's askpass program.
pub const ASKPASS_NAME: &str = "tasuke-askpass";
/// Which conversation a command belongs to.
pub const SESSION_VAR: &str = "TASUKE_SESSION_ID";
/// Where NixOS keeps programs that may raise privileges. Elsewhere on the
/// PATH `sudo` is a plain copy that refuses to run.
const WRAPPERS: &str = "/run/wrappers/bin";

fn link(paths: &Paths) -> PathBuf {
    paths.runtime_dir.join(ASKPASS_NAME)
}

/// Point the askpass program at this version's `tasuke`.
pub fn install(paths: &Paths) -> io::Result<()> {
    let tasuke = crate::mcp_bridge::find_tasuke_binary()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the tasuke command isn't installed"))?;
    std::fs::create_dir_all(&paths.runtime_dir)?;
    let new = paths.runtime_dir.join(format!(".{ASKPASS_NAME}.{}", std::process::id()));
    let _ = std::fs::remove_file(&new);
    std::os::unix::fs::symlink(tasuke, &new)?;
    std::fs::rename(&new, link(paths))
}

/// Let what `cmd` runs ask for a password, for the conversation `session`.
pub(crate) fn offer(cmd: &mut Command, session: Option<&str>) {
    let link = link(&Paths::from_env());
    if link.exists() {
        cmd.env("SUDO_ASKPASS", link);
    }
    if Path::new(WRAPPERS).is_dir() {
        cmd.env("PATH", wrappers_first(std::env::var_os("PATH")));
    }
    match session {
        Some(id) => cmd.env(SESSION_VAR, id),
        None => cmd.env_remove(SESSION_VAR),
    };
}

fn wrappers_first(path: Option<OsString>) -> OsString {
    let rest = path.unwrap_or_default();
    let dirs = std::iter::once(PathBuf::from(WRAPPERS))
        .chain(std::env::split_paths(&rest).filter(|d| d != Path::new(WRAPPERS) && !d.as_os_str().is_empty()));
    std::env::join_paths(dirs).unwrap_or(rest.clone())
}

/// What an agent is told about it.
pub(crate) const NOTE: &str = "Passwords and keys: when a command needs root, run it as `sudo -A CMD` with a generous timeout. Tasuke shows the person the command and a password box in this conversation, and what they type goes to sudo, never to you. When a command needs an API key or another secret you don't have, run `tasuke secret --env NAME --prompt \"what it is\" -- CMD ARGS`: they type it in the same kind of box, CMD gets it as $NAME, and it's removed from the output. Never ask them to paste a password or key into the chat, and don't print or decode one.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sudo_that_works_comes_first() {
        let path = |s: &str| wrappers_first(Some(s.into())).into_string().unwrap();
        assert_eq!(path("/a:/b"), "/run/wrappers/bin:/a:/b");
        assert_eq!(path("/a:/run/wrappers/bin:/b"), "/run/wrappers/bin:/a:/b");
        assert_eq!(wrappers_first(None), "/run/wrappers/bin");
    }
}
