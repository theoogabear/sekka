//! A password or key a command waits for, typed in the window. It lives here
//! only until it's sent, and is never part of the conversation.

use crate::app::Conversation;

/// A program on this computer waiting for a secret.
#[derive(Clone)]
pub struct SecretAsk {
    pub id: u64,
    /// The conversation whose command it is, when known.
    pub session: Option<String>,
    pub prompt: String,
    pub command: String,
    /// The real sudo, wanting the person's password.
    pub sudo: bool,
    /// The last password was wrong.
    pub again: bool,
    pub typed: String,
}

impl std::fmt::Debug for SecretAsk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretAsk").field("id", &self.id).field("command", &self.command).finish_non_exhaustive()
    }
}

/// Typed letters on their way to a [`SecretAsk`], kept out of logs.
#[derive(Clone)]
pub struct Typed(pub String);

impl std::fmt::Debug for Typed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Typed(…)")
    }
}

fn owns(c: &Conversation, ask: &SecretAsk) -> bool {
    c.remote.is_none() && c.session_id().is_some_and(|s| ask.session.as_deref() == Some(s))
}

/// The secret to ask for in `c`: its own command's, or one no conversation
/// here owns, which would otherwise wait unseen.
pub fn asked_in<'a>(asks: &'a [SecretAsk], all: &[Conversation], c: &Conversation) -> Option<&'a SecretAsk> {
    asks.iter().find(|a| owns(c, a)).or_else(|| asks.iter().find(|a| !all.iter().any(|c| owns(c, a))))
}

/// Mark the conversations whose commands wait.
pub fn mark(asks: &[SecretAsk], all: &mut [Conversation]) {
    for c in all {
        c.secret_waiting = asks.iter().any(|a| owns(c, a));
    }
}
