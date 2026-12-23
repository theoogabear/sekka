//! What the model asks the person outright: questions with choices, and a
//! plan to read before it's carried out. Answered, each stays with what
//! was decided.

use aizome_kit::prelude::*;
use aizome_kit::widgets::layout::column as column_of;
use aizome_kit::{column, row};

use super::conversation::look;
use crate::agent::{Decision, Question};
use crate::app::{Conversation, Msg, Tasuke};
use crate::approval::Gate;
use crate::markdown::view as md;
use crate::transcript::Tool;

/// The room a radio button or checkbox takes before its label.
const UNDER_LABEL: f64 = 24.0;
/// A choice's height: its label's, so what it means sits right under it.
const LABEL: f64 = 20.0;

fn card(parts: Vec<Element<Msg>>, pending: bool) -> Element<Msg> {
    container(column_of(parts).spacing(12.0).width(Fill))
        .padding([14.0, 16.0])
        .fill(Tone::Chrome)
        .border(if pending { Edge::Focus } else { Edge::Line })
        .width(Fill)
        .into()
}

fn title(c: &Conversation, glyph: Icon, words: &str, pending: bool) -> Element<Msg> {
    let mut items: Vec<Element<Msg>> = vec![
        icon(glyph).size(16.0).role(if pending { Role::Accent } else { Role::Text3 }).into(),
        text(words.to_owned()).size(14.0).weight(650.0).into(),
    ];
    if let Some(r) = &c.remote {
        items.push(super::models::tag(&r.machine, Role::Accent));
    }
    aizome_kit::widgets::layout::row(items).spacing(8.0).align(Align::Center).into()
}

fn decided(glyph: Icon, role: Role, words: &str) -> Element<Msg> {
    row![icon(glyph).size(14.0).role(role), text(words.to_owned()).size(12.5).role(Role::Text2).width(Fill)]
        .spacing(8.0)
        .into()
}

pub(super) fn questions(c: &Conversation, t: &Tool, g: &Gate) -> Element<Msg> {
    let asked = t.call.questions();
    let pending = g.is_pending();
    let heading = if asked.len() == 1 { "A question for you".to_owned() } else { format!("{} questions for you", asked.len()) };
    let mut parts = vec![title(c, Icon::CircleQuestionMark, &heading, pending)];
    for (i, q) in asked.iter().enumerate() {
        parts.push(if pending { question(c, t, i, q) } else { answered(t, q) });
    }
    if pending {
        let (id, call) = (c.id, t.call_id.clone());
        parts.push(
            row![
                button("Answer")
                    .icon(Icon::Check)
                    .primary()
                    .enabled(c.answers(t).is_some())
                    .on_press(Msg::AskAnswer(id, call.clone()))
                    .id("ask-answer"),
                button("Skip")
                    .icon(Icon::X)
                    .on_press(Msg::Decide(id, call, Decision::Deny { note: None }))
                    .tooltip("Go on without an answer")
                    .id("ask-skip"),
            ]
            .spacing(8.0)
            .into(),
        );
    } else {
        parts.push(match g {
            Gate::Denied { .. } => decided(Icon::CircleMinus, Role::Text3, "You skipped this"),
            Gate::Withdrawn => decided(Icon::Square, Role::Text3, "The turn ended before you answered"),
            _ => decided(Icon::CircleCheck, Role::Success, "You answered"),
        });
    }
    card(parts, pending)
}

fn asks(q: &Question) -> Element<Msg> {
    let words = text(q.question.clone()).size(13.5).weight(600.0).wrap().line_height(1.4).width(Fill);
    if q.header.is_empty() {
        return words.into();
    }
    column![text(q.header.clone()).mono().size(10.5).letter_spacing(1.2).caps().role(Role::Text3), words]
        .spacing(2.0)
        .width(Fill)
        .into()
}

fn question(c: &Conversation, t: &Tool, i: usize, q: &Question) -> Element<Msg> {
    let id = c.id;
    let so_far = c.asking.get(&(t.call_id.clone(), i));
    let mut parts = vec![asks(q)];
    for (n, (label, means)) in q.options.iter().enumerate() {
        let picked = so_far.is_some_and(|a| a.picked.contains(&n));
        let call = t.call_id.clone();
        let choice: Element<Msg> = if q.multi {
            checkbox(label.clone(), picked)
                .on_toggle(move |_| Msg::AskPick(id, call.clone(), i, n))
                .height(LABEL)
                .id(format!("ask-{i}-{n}"))
                .into()
        } else {
            radio(label.clone(), n, picked.then_some(n))
                .on_select(move |n| Msg::AskPick(id, call.clone(), i, n))
                .height(LABEL)
                .id(format!("ask-{i}-{n}"))
                .into()
        };
        parts.push(if means.is_empty() {
            choice
        } else {
            column![
                choice,
                container(text(means.clone()).size(12.0).role(Role::Text3).wrap().line_height(1.4).width(Fill))
                    .padding([0.0, 0.0, 0.0, UNDER_LABEL])
                    .width(Fill),
            ]
            .spacing(1.0)
            .width(Fill)
            .into()
        });
    }
    let call = t.call_id.clone();
    parts.push(
        text_field(so_far.map_or("", |a| a.words.as_str()))
            .placeholder(if q.options.is_empty() { "Your answer" } else { "Or in your own words" })
            .on_change(move |s| Msg::AskWords(id, call.clone(), i, s))
            .on_submit(Msg::AskAnswer(id, t.call_id.clone()))
            .width(Fill)
            .id(format!("ask-words-{i}"))
            .into(),
    );
    column_of(parts).spacing(7.0).width(Fill).into()
}

fn answered(t: &Tool, q: &Question) -> Element<Msg> {
    let mut parts = vec![asks(q)];
    if let Some(a) = t.answers.get(&q.question) {
        parts.push(text(a.clone()).size(13.0).role(Role::Text2).wrap().line_height(1.4).width(Fill).into());
    } else if let Some(o) = t.output.as_ref().filter(|o| !o.refused() && o.text.contains(&q.question)) {
        // Read back from disk: the answers are in what the call gave back.
        parts.push(text(o.text.clone()).size(12.0).role(Role::Text3).wrap().line_height(1.4).width(Fill).into());
    }
    column_of(parts).spacing(3.0).width(Fill).into()
}

pub(super) fn plan(app: &Tasuke, c: &Conversation, t: &Tool, g: &Gate) -> Element<Msg> {
    let pending = g.is_pending();
    let mut parts = vec![title(c, Icon::ListChecks, "Its plan", pending)];
    if let Some(plan) = &t.plan {
        parts.push(md::doc(plan, &look(app, Role::Text, 13.5)));
    }
    if !pending {
        parts.push(match g {
            Gate::Denied { note: Some(n) } => {
                decided(Icon::CircleMinus, Role::Text3, &format!("You asked it to keep planning: {n}"))
            }
            Gate::Denied { note: None } => decided(Icon::CircleMinus, Role::Text3, "You asked it to keep planning"),
            Gate::Withdrawn => decided(Icon::Square, Role::Text3, "The turn ended before you answered"),
            _ => decided(Icon::CircleCheck, Role::Success, "You told it to go ahead"),
        });
        return card(parts, false);
    }
    let (id, call) = (c.id, t.call_id.clone());
    let words = c.asking.get(&(call.clone(), 0)).map_or("", |a| a.words.as_str());
    let note = Some(words.trim().to_owned()).filter(|w| !w.is_empty());
    let keep = Msg::Decide(id, call.clone(), Decision::Deny { note });
    let field = {
        let call = call.clone();
        text_field(words)
            .placeholder("What should change? (sent with Keep planning)")
            .on_change(move |s| Msg::AskWords(id, call.clone(), 0, s))
            .width(Fill)
            .id("plan-note")
    };
    parts.push(field.into());
    if !c.act {
        parts.push(super::note(
            Icon::Info,
            Role::Text3,
            "Going ahead lets it act in this conversation. It still asks before each change.",
        ));
    }
    parts.push(
        row![
            button("Go ahead")
                .icon(Icon::Play)
                .on_press(Msg::Decide(id, call, Decision::Allow))
                .id("plan-go"),
            button("Keep planning").icon(Icon::Pencil).on_press(keep).id("plan-keep"),
        ]
        .spacing(8.0)
        .into(),
    );
    card(parts, true)
}
