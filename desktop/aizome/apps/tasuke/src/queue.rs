//! Messages written while a turn runs.
//!
//! One is *steered*: given to the turn, whose model reads it at its next
//! step. Or it is *queued*: they wait above the composer, and go one at a
//! time as each turn ends well. A turn that was stopped or failed holds the
//! rest until the person says to go on, since what they'd say next may have
//! changed.
//!
//! A steered message stays in the queue until the transcript shows it was
//! read ([`crate::agent::Event::Steered`]), so one the turn never read is
//! simply next in line. "Send now" steers, or stops the turn first where it
//! can't be steered.

use aizome_kit::prelude::*;

use crate::agent::FinishReason;
use crate::app::{ConvId, Conversation, Msg, Tasuke, Turn};
use crate::attachments::Attachment;

/// How long to wait for the background service to say a finished turn's
/// conversation is free, when it never does.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq)]
pub struct Queued {
    pub id: u64,
    pub text: String,
    pub attachments: Vec<Attachment>,
    pub steer: Option<Steering>,
}

impl Queued {
    /// Given to the running turn, and not to be changed any more.
    pub fn on_its_way(&self) -> bool {
        self.steer.as_ref().is_some_and(|s| s.state != Steer::Unread)
    }
}

/// A message given to a running turn, under a name no other window uses.
#[derive(Clone, Debug, PartialEq)]
pub struct Steering {
    pub id: String,
    pub state: Steer,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Steer {
    /// The turn hasn't said whether it takes it.
    Asking,
    Taken,
    /// It wasn't taken, or the turn ended first: queued like any other.
    Unread,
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
        self.items.push(Queued { id: self.next, text, attachments, steer: None });
    }

    /// Whether a message may already be with a turn that hasn't answered:
    /// sending it again now could send it twice.
    fn asking(&self) -> bool {
        self.items.iter().any(|q| q.steer.as_ref().is_some_and(|s| s.state == Steer::Asking))
    }

    fn steered(&mut self, id: &str, state: Steer) {
        if let Some(s) = self.items.iter_mut().filter_map(|q| q.steer.as_mut()).find(|s| s.id == id) {
            s.state = state;
        }
    }

    /// Drop the messages `transcript` shows were read. Whether there were any.
    fn forget_read(&mut self, transcript: &crate::transcript::Transcript) -> bool {
        if self.items.iter().all(|q| q.steer.is_none()) {
            return false;
        }
        let before = self.items.len();
        self.items.retain(|q| q.steer.as_ref().is_none_or(|s| !transcript.has_read(&s.id)));
        self.held &= !self.items.is_empty();
        self.items.len() < before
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
        for s in self.items.iter_mut().filter_map(|q| q.steer.as_mut()).filter(|s| s.state == Steer::Taken) {
            s.state = Steer::Unread;
        }
    }
}

impl Conversation {
    /// Whether a message sent now has to wait.
    pub fn must_wait(&self) -> bool {
        self.is_busy() || self.transcript.busy || self.queue.settling
    }

    /// Whether the running turn may be given messages. It can still say no.
    pub fn can_steer(&self) -> bool {
        use crate::app::ModelChoice;
        // Antigravity takes one prompt at a time.
        let one_at_a_time =
            matches!(&self.turn_model, Some(ModelChoice::Cloud(r)) if r.provider == tasuke_models::CloudProvider::Google);
        let reachable = match &self.remote {
            Some(r) => r.session_id.is_some(),
            #[cfg(feature = "live")]
            None => self.session.is_some(),
            #[cfg(not(feature = "live"))]
            None => false,
        };
        !one_at_a_time && !self.queue.settling && (self.turn.is_some() || self.daemon_running && reachable)
    }

    /// Whether "Send now" gives this message to the turn. One the turn has
    /// already declined has to stop it instead.
    pub fn steers_now(&self, item: u64) -> bool {
        self.can_steer() && self.queue.items.iter().any(|q| q.id == item && q.steer.is_none())
    }
}

impl Tasuke {
    /// Send what the person wrote: into the turn running, or in line behind it.
    pub(crate) fn send_or_queue(
        &mut self,
        id: ConvId,
        text: String,
        attachments: Vec<Attachment>,
        steer: bool,
        cx: &mut Cx<Msg>,
    ) {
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
        if steer && c.can_steer() {
            let item = c.queue.next;
            self.steer(id, item, cx);
        }
        self.save_queue(id);
    }

    /// Give the running turn a message from the queue.
    fn steer(&mut self, id: ConvId, item: u64, cx: &mut Cx<Msg>) {
        let Some(c) = self.conversation_mut(id) else { return };
        let Some(q) = c.queue.items.iter_mut().find(|q| q.id == item) else { return };
        let nanos = std::time::SystemTime::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_nanos());
        let name = format!("w{}-{nanos:x}-{item}", std::process::id());
        let (text, attachments) = (q.text.clone(), q.attachments.clone());
        q.steer = Some(Steering { id: name.clone(), state: Steer::Asking });
        match c.turn.as_mut() {
            Some(Turn::Script(p)) => {
                p.steer(name.clone(), text, attachments);
                c.queue.steered(&name, Steer::Taken);
            }
            #[cfg(feature = "live")]
            Some(Turn::Live(l)) => {
                let taken = l.steer(name.clone(), text, &attachments);
                c.queue.steered(&name, if taken { Steer::Taken } else { Steer::Unread });
            }
            None => {
                #[cfg(feature = "live")]
                {
                    let to = match &c.remote {
                        Some(r) => r.session_id.clone().map(|s| (Some(r.address.clone()), s)),
                        None => c.session.as_ref().map(|s| (None, s.id().as_str().to_owned())),
                    };
                    let Some((machine, session)) = to else {
                        c.queue.steered(&name, Steer::Unread);
                        return;
                    };
                    cx.spawn(move || {
                        let taken = crate::live::background_steer(machine, &session, name.clone(), text, &attachments);
                        if let Err(e) = &taken {
                            log::info!("a message waits for the turn to end: {e}");
                        }
                        Msg::SteerAnswered(id, name.clone(), taken.is_ok())
                    });
                }
            }
        }
        let _ = cx;
    }

    pub(crate) fn steer_answered(&mut self, id: ConvId, name: &str, taken: bool) {
        if let Some(c) = self.conversation_mut(id) {
            // The turn it was taken by may have ended meanwhile.
            let state = if taken && c.is_busy() { Steer::Taken } else { Steer::Unread };
            c.queue.steered(name, state);
        }
    }

    /// Send each conversation's next message, where one can go.
    pub(crate) fn drain_queues(&mut self, cx: &mut Cx<Msg>) {
        let read: Vec<ConvId> = self
            .conversations
            .iter_mut()
            .filter_map(|c| c.queue.forget_read(&c.transcript).then_some(c.id))
            .collect();
        for id in read {
            self.save_queue(id);
        }
        let ready: Vec<ConvId> = self
            .conversations
            .iter()
            .filter(|c| !c.queue.items.is_empty() && !c.queue.held && !c.must_wait() && !c.queue.asking())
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
        if c.steers_now(item) {
            self.steer(id, item, cx);
            self.save_queue(id);
            return;
        }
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
        // One given to a turn is still known by its name, so it isn't sent twice.
        let mut q = queue();
        q.items[0].steer = Some(Steering { id: "w1".into(), state: Steer::Taken });
        crate::live::save_queue(&session, &q);
        let mut back = crate::live::load_queue(&session, false);
        assert!(!back.items[0].on_its_way() && !back.asking());
        let mut t = crate::transcript::Transcript::new();
        assert!(!back.forget_read(&t));
        t.apply(crate::agent::Event::Steered { id: "w1".into(), text: "one".into(), attachments: Vec::new(), at: 1 }, 1);
        assert!(back.forget_read(&t));
        assert_eq!(back.items.iter().map(|q| q.text.as_str()).collect::<Vec<_>>(), ["two"]);
        assert!(crate::live::load_queue(&session, true).items[0].on_its_way());
        assert!(!crate::live::load_queue(&session, true).held, "its turn is still going in the background");
        crate::live::save_queue(&session, &Queue::default());
        assert_eq!(crate::live::load_queue(&session, false), Queue::default());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_message_the_turn_never_read_is_next_in_line() {
        let mut q = queue();
        q.items[0].steer = Some(Steering { id: "a".into(), state: Steer::Taken });
        q.items[1].steer = Some(Steering { id: "b".into(), state: Steer::Asking });
        q.turn_ended(Some(FinishReason::Done));
        assert!(!q.items[0].on_its_way());
        assert!(q.asking(), "the other may have been taken: it has to be known first");
        q.steered("b", Steer::Unread);
        assert!(!q.asking() && q.items.len() == 2);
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
