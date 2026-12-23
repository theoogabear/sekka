//! The agents a turn has working for it: a row each where its call stands
//! in the transcript, opening to what it did, and while any works, a line
//! above the composer that counts them wherever the transcript is scrolled.
//! Also the messages waiting for the turn to end.

use std::cell::Cell;
use std::rc::Rc;

use aizome_kit::prelude::*;
use aizome_kit::widgets::layout::{column as column_of, row as row_of};
use aizome_kit::{column, row};

use super::brand_icons::{Brand, brand_icon_inline};
use super::cards;
use crate::agent::AgentStatus;
use crate::app::{Conversation, Msg, Tasuke};
use crate::fold::brief_line;
use crate::queue::Queued;
use crate::search::ActiveHighlights;
use crate::transcript::{Millis, Tool, Worker};

/// Agents listed above the composer before "and N more".
const LISTED: usize = 5;

/// "41s", "11m 37s", "1h 4m".
fn took(seconds: i64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m {}s", s / 60, s % 60),
        s => format!("{}h {}m", s / 3600, s % 3600 / 60),
    }
}

fn state(s: AgentStatus) -> (Icon, Role, &'static str) {
    match s {
        AgentStatus::Running => (Icon::CircleDot, Role::Accent, "Working"),
        AgentStatus::Done => (Icon::CircleCheck, Role::Success, "Finished"),
        AgentStatus::Failed => (Icon::CircleX, Role::Danger, "Failed"),
        AgentStatus::Stopped => (Icon::Square, Role::Text3, "Stopped"),
    }
}

/// Its title over what it's doing (or what came of it), with its maker's
/// mark before and how long it has worked after.
fn line(app: &Tasuke, a: &Worker, now: Millis) -> Element<Msg> {
    let (glyph, role, words) = state(a.now.status);
    let seconds = a.seconds(now);
    let time = if a.is_running() || seconds > 0 { took(seconds) } else { words.to_owned() };
    let doing = match a.now.activity.trim() {
        "" if a.is_running() => "Starting…",
        "" => words,
        s => s,
    };
    let mut tip = words.to_owned();
    if let Some(end) = a.now.ended.filter(|_| seconds > 0) {
        tip = format!("{words} · {}", app.clock().when(end));
    }
    if let Some(model) = &a.now.model {
        tip = format!("{tip} · {model}");
    }
    let right = row![
        text(time).mono().size(11.5).role(if a.is_running() { Role::Text2 } else { Role::Text3 }),
        icon(glyph).size(14.0).role(role),
    ]
    .spacing(6.0)
    .align(Align::Center);
    row![
        super::lead(brand_icon_inline(Brand::from_provider(a.now.provider), 14.0, false)),
        column![
            text(a.now.title.clone()).size(12.5).weight(600.0).role(Role::Text).width(Fill),
            text(brief_line(doing, 240)).size(12.0).role(Role::Text3).width(Fill),
        ]
        .spacing(1.0)
        .width(Fill),
        tooltip(right, tip),
    ]
    .spacing(8.0)
    .align(Align::Start)
    .padding([3.0, 0.0])
    .width(Fill)
    .into()
}

/// What opens agent `i` of the call `key`.
pub(crate) fn row_key(key: u64, i: usize) -> u64 {
    key | (i as u64 + 1) << 40
}

/// A call that started agents: they stand for it.
pub(super) fn rows(
    app: &Tasuke,
    c: &Conversation,
    key: u64,
    t: &Tool,
    hl: Option<&ActiveHighlights>,
    active_y: Option<Rc<Cell<Option<f64>>>>,
) -> Element<Msg> {
    let call = key;
    let now = app.now();
    let mut out: Vec<Element<Msg>> = Vec::new();
    for (i, a) in t.agents.iter().enumerate() {
        let key = row_key(call, i);
        let open = c.open.contains(&key);
        let head = row![line(app, a, now), super::lead(cards::chevron(open))].spacing(6.0).align(Align::Start).width(Fill);
        out.push(cards::opener(head, c.id, key).key(("agent", key)));
        if !open {
            continue;
        }
        let steps: Vec<Element<Msg>> = a
            .log
            .iter()
            .map(|l| text(brief_line(l, 400)).size(12.0).role(Role::Text2).wrap().line_height(1.4).width(Fill).into())
            .collect();
        if steps.is_empty() && a.is_running() {
            out.push(
                container(text("It hasn't said what it's doing yet.").size(12.0).role(Role::Text3))
                    .padding([2.0, 0.0, 6.0, cards::INDENT])
                    .into(),
            );
        } else if !steps.is_empty() {
            out.push(
                container(
                    container(column_of(steps).spacing(3.0).width(Fill))
                        .edges(Edge::Line2, Sides::LEFT)
                        .padding([2.0, 0.0, 2.0, 12.0])
                        .width(Fill),
                )
                .padding([2.0, 0.0, 6.0, cards::INDENT])
                .width(Fill)
                .into(),
            );
        }
        // Its report is the call's output, unless the call came back at once
        // with the agent left working: then it's what the agent ended with.
        if t.output.as_ref().is_some_and(|o| !o.text.trim().is_empty()) {
            out.push(cards::details(call, t, hl, active_y.clone()));
        } else if !a.is_running() && !a.now.activity.is_empty() {
            out.push(
                container(text(a.now.activity.clone()).size(12.5).role(Role::Text2).wrap().line_height(1.45).width(Fill))
                    .padding([0.0, 0.0, 6.0, cards::INDENT])
                    .width(Fill)
                    .into(),
            );
        }
    }
    column_of(out).width(Fill).into()
}

/// How many work now, over the composer, opening to a list of them.
pub(super) fn dock(app: &Tasuke, c: &Conversation) -> Option<Element<Msg>> {
    if !c.is_busy() {
        return None;
    }
    let running: Vec<&Worker> = c.transcript.running_agents().collect();
    let count = running.len();
    if count == 0 {
        return None;
    }
    let now = app.now();
    let words = if count == 1 { "1 active agent".to_owned() } else { format!("{count} active agents") };
    let titles = running.iter().map(|a| a.now.title.as_str()).collect::<Vec<_>>().join(", ");
    let longest = running.iter().map(|a| a.seconds(now)).max().unwrap_or(0);
    let head = row![
        icon(Icon::Users).size(14.0).role(Role::Accent),
        text(words).size(12.5).weight(600.0).role(Role::Text2),
        text(if c.agents_open { String::new() } else { titles }).size(12.0).role(Role::Text3).width(Fill),
        text(took(longest)).mono().size(11.5).role(Role::Text3),
        cards::chevron(c.agents_open),
    ]
    .spacing(8.0)
    .align(Align::Center)
    .width(Fill);
    let head = container(crate::widgets::tap::tap(head, Msg::AgentsToggle(c.id)).bleed(6.0)).id("agents-dock").width(Fill);
    let mut parts: Vec<Element<Msg>> = vec![head.into()];
    if c.agents_open {
        parts.extend(running.iter().take(LISTED).map(|a| line(app, a, now)));
        if count > LISTED {
            parts.push(text(format!("and {} more", count - LISTED)).size(12.0).role(Role::Text3).into());
        }
    }
    Some(
        container(column_of(parts).spacing(4.0).width(Fill))
            .padding([6.0, 12.0])
            .fill(Tone::Sunk)
            .border(Edge::Line)
            .width(Fill)
            .into(),
    )
}

/// The messages on their way into the turn, and those waiting for it to end.
pub(super) fn queue(c: &Conversation) -> Option<Element<Msg>> {
    let q = &c.queue;
    if q.items.is_empty() {
        return None;
    }
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if q.held {
        parts.push(
            row![
                text("On hold: the last turn didn't finish").size(12.0).role(Role::Text2).width(Fill),
                button("Resume")
                    .compact()
                    .on_press(Msg::QueueResume(c.id))
                    .tooltip("Send these one after another")
                    .id("queue-resume"),
            ]
            .spacing(8.0)
            .align(Align::Center)
            .width(Fill)
            .into(),
        );
    }
    // What the turn reads next, then what follows it.
    let (going, waiting): (Vec<_>, Vec<_>) = q.items.iter().partition(|m| m.on_its_way());
    parts.extend(going.into_iter().chain(waiting).map(|m| queued(c, m)));
    Some(
        container(column_of(parts).spacing(2.0).width(Fill))
            .padding([5.0, 6.0, 5.0, 12.0])
            .fill(Tone::Sunk)
            .border(Edge::Line)
            .width(Fill)
            .into(),
    )
}

fn queued(c: &Conversation, m: &Queued) -> Element<Msg> {
    let (id, item) = (c.id, m.id);
    let files = match m.attachments.len() {
        0 => String::new(),
        1 => "1 file".to_owned(),
        n => format!("{n} files"),
    };
    let now_tip = if c.steers_now(item) {
        "Send now: this turn reads it at its next step"
    } else if c.transcript.running_agents().next().is_some() {
        "Send now: stops this turn and its agents first"
    } else if c.is_busy() {
        "Send now: stops this turn first"
    } else {
        "Send now"
    };
    let words = if m.text.is_empty() { files.clone() } else { m.text.split_whitespace().collect::<Vec<_>>().join(" ") };
    let mut items: Vec<Element<Msg>> = vec![
        icon(if m.on_its_way() { Icon::ArrowUp } else { Icon::Clock }).size(13.0).role(Role::Text3).into(),
        text(brief_line(&words, 240)).size(12.5).role(Role::Text2).width(Fill).into(),
    ];
    if !m.text.is_empty() && !files.is_empty() {
        items.push(text(files).size(11.5).role(Role::Text3).into());
    }
    if m.on_its_way() {
        // The turn has it: it can't be changed or taken back.
        let when = if c.needs_you() { "Read once you've answered" } else { "Read at its next step" };
        items.push(text(when).size(11.5).role(Role::Text3).id(format!("steering-{item}")).into());
        return container(row_of(items).spacing(6.0).align(Align::Center).width(Fill))
            .padding([5.0, 6.0, 5.0, 0.0])
            .width(Fill)
            .key(("queued", item))
            .into();
    }
    items.push(
        icon_button(Icon::ArrowUp)
            .compact()
            .enabled(!q_stopping(c))
            .on_press(Msg::QueueSendNow(id, item))
            .label("Send now")
            .tooltip(now_tip)
            .id(format!("queue-send-{item}"))
            .into(),
    );
    items.push(
        icon_button(Icon::Pencil)
            .compact()
            .on_press(Msg::QueueEdit(id, item))
            .label("Edit")
            .tooltip("Put it back in the composer")
            .id(format!("queue-edit-{item}"))
            .into(),
    );
    items.push(
        icon_button(Icon::X)
            .compact()
            .on_press(Msg::QueueRemove(id, item))
            .label("Remove")
            .tooltip("Don't send it")
            .id(format!("queue-remove-{item}"))
            .into(),
    );
    row_of(items).spacing(6.0).align(Align::Center).width(Fill).key(("queued", item)).into()
}

fn q_stopping(c: &Conversation) -> bool {
    c.queue.sending_now
}

#[cfg(test)]
mod tests {
    #[test]
    fn times_read_at_each_size() {
        assert_eq!([41, 697, 3_840].map(super::took), ["41s", "11m 37s", "1h 4m"]);
    }
}
