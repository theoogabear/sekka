//! Messages written while a turn runs: they wait their turn above the
//! composer, and go one at a time as each turn ends well. A turn that was
//! stopped or failed holds the rest until the person says to go on, since
//! what they'd say next may have changed. "Send now" stops the turn first.

use aizome_kit::prelude::*;

use crate::agent::FinishReason;
use crate::app::{ConvId, Conversation, Msg, Tasuke};
use crate::attachments::Attachment;

/// How long to wait for the background service to say a finished turn's
/// conversation is free, when it never does.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    pub id: u64,
    pub text: String,
    pub attachments: Vec<Attachment>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Queue {
    pub items: Vec<Queued>,
    /// The last turn didn't end well: nothing goes until the person says.
    pub held: bool,
    /// The turn is being stopped to send the first one.
    pub sending_now: bool,
    /// The turn ended, but the background service hasn't let go of the
    /// conversation yet: it would refuse another.
    pub settling: bool,
    /// Which wait for it `settling` is, so an old timer ends only its own.
    settle: u64,
    next: u64,
}

impl Queue {
    pub fn push(&mut self, text: String, attachments: Vec<Attachment>) {
        self.next += 1;
        self.items.push(Queued { id: self.next, text, attachments });
    }

    fn take(&mut self, id: u64) -> Option<Queued> {
        let at = self.items.iter().position(|q| q.id == id)?;
        Some(self.items.remove(at))
    }

    /// The turn ended: whether the next message may follow.
    pub fn turn_ended(&mut self, reason: Option<FinishReason>) {
        let well = matches!(reason, Some(FinishReason::Done | FinishReason::Length));
        self.held = !self.items.is_empty() && !well && !self.sending_now;
        self.sending_now = false;
    }
}

impl Conversation {
    /// Whether a message sent now has to wait.
    pub fn must_wait(&self) -> bool {
        self.is_busy() || self.transcript.busy || self.queue.settling
    }
}

impl Tasuke {
    /// Send what the person wrote, or line it up behind the turn running.
    pub(crate) fn send_or_queue(&mut self, id: ConvId, text: String, attachments: Vec<Attachment>, cx: &mut Cx<Msg>) {
        let Some(c) = self.conversation_mut(id) else { return };
        if text.trim().is_empty() && attachments.is_empty() {
            return;
        }
        if !c.must_wait() {
            c.queue.held = false;
            self.send(id, text, attachments, cx);
            return;
        }
        c.queue.push(text.trim().to_owned(), attachments);
        c.clear_draft();
        self.save_queue(id);
    }

    /// Send each conversation's next message, where one can go.
    pub(crate) fn drain_queues(&mut self, cx: &mut Cx<Msg>) {
        let ready: Vec<ConvId> = self
            .conversations
            .iter()
            .filter(|c| !c.queue.items.is_empty() && !c.queue.held && !c.must_wait())
            .map(|c| c.id)
            .collect();
        for id in ready {
            let Some(c) = self.conversation_mut(id) else { continue };
            let next = c.queue.items.remove(0);
            self.send_keeping_draft(id, next, cx);
            // It couldn't start (no model): the rest would fail the same way.
            if let Some(c) = self.conversation_mut(id)
                && !c.must_wait()
            {
                c.queue.held = !c.queue.items.is_empty();
            }
            self.save_queue(id);
        }
    }

    /// Sending clears the composer; what's being written there now isn't
    /// what is sent.
    fn send_keeping_draft(&mut self, id: ConvId, q: Queued, cx: &mut Cx<Msg>) {
        let Some(c) = self.conversation_mut(id) else { return };
        let draft = c.take_draft();
        self.send(id, q.text, q.attachments, cx);
        if let Some(c) = self.conversation_mut(id) {
            c.put_draft(draft);
        }
    }

    pub(crate) fn queue_send_now(&mut self, id: ConvId, item: u64, cx: &mut Cx<Msg>) {
        let Some(c) = self.conversation_mut(id) else { return };
        let Some(q) = c.queue.take(item) else { return };
        c.queue.items.insert(0, q);
        c.queue.held = false;
        if c.is_busy() {
            c.queue.sending_now = true;
            self.stop(id, cx);
        }
        // Otherwise it goes as this message is done with.
    }

    pub(crate) fn queue_edit(&mut self, id: ConvId, item: u64, cx: &mut Cx<Msg>) {
        let Some(c) = self.conversation_mut(id) else { return };
        let Some(q) = c.queue.take(item) else { return };
        c.prepend_draft(&q.text, q.attachments);
        cx.focus("composer");
        self.save_queue(id);
    }

    pub(crate) fn queue_remove(&mut self, id: ConvId, item: u64) {
        if let Some(c) = self.conversation_mut(id) {
            c.queue.take(item);
            c.queue.held &= !c.queue.items.is_empty();
        }
        self.save_queue(id);
    }

    /// A background turn ended: wait for its conversation to be let go of.
    pub(crate) fn settle(&mut self, id: ConvId, cx: &mut Cx<Msg>) {
        if let Some(c) = self.conversation_mut(id) {
            c.queue.settling = true;
            c.queue.settle += 1;
            cx.after(SETTLE, Msg::QueueSettled(id, c.queue.settle));
        }
    }

    pub(crate) fn settled(&mut self, id: ConvId, wait: u64) {
        if let Some(c) = self.conversation_mut(id)
            && c.queue.settle == wait
        {
            c.queue.settling = false;
        }
    }

    fn save_queue(&self, id: ConvId) {
        #[cfg(feature = "live")]
        if let Some(c) = self.conversation(id)
            && let Some(s) = &c.session
        {
            crate::live::save_queue(s, &c.queue);
        }
        #[cfg(not(feature = "live"))]
        let _ = id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Queue {
        let mut q = Queue::default();
        q.push("one".into(), Vec::new());
        q.push("two".into(), Vec::new());
        q
    }

    #[test]
    fn only_a_turn_that_ended_well_lets_the_next_go() {
        for (reason, held) in [
            (Some(FinishReason::Done), false),
            (Some(FinishReason::Length), false),
            (Some(FinishReason::Cancelled), true),
            (Some(FinishReason::StepBudget), true),
            (Some(FinishReason::Failed), true),
            (None, true),
        ] {
            let mut q = queue();
            q.turn_ended(reason);
            assert_eq!(q.held, held, "{reason:?}");
        }
    }

    #[cfg(feature = "live")]
    #[test]
    fn a_closed_window_keeps_what_waited_and_sends_none_of_it_by_itself() {
        let root = std::env::temp_dir().join(format!("tasuke-queue-{}", std::process::id()));
        let session = tasuke_agent::Session::create_in_project(&tasuke_agent::DataDir::new(root.clone()), None).unwrap();
        crate::live::save_queue(&session, &queue());
        let back = crate::live::load_queue(&session, false);
        assert_eq!(back.items, queue().items);
        assert!(back.held);
        assert!(!crate::live::load_queue(&session, true).held, "its turn is still going in the background");
        crate::live::save_queue(&session, &Queue::default());
        assert_eq!(crate::live::load_queue(&session, false), Queue::default());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stopping_to_send_now_holds_nothing() {
        let mut q = queue();
        q.sending_now = true;
        q.turn_ended(Some(FinishReason::Cancelled));
        assert!(!q.held && !q.sending_now);
        // The next stop is an ordinary one again.
        q.turn_ended(Some(FinishReason::Cancelled));
        assert!(q.held);
    }
}
