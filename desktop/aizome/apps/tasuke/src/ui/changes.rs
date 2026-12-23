//! What a conversation's checkout has changed, every file's diff in one
//! page (`Page::Changes`).

use aizome_kit::prelude::*;
use aizome_kit::widgets::layout::{column as column_of, row as row_of};
use aizome_kit::{column, row};

use super::cards;
use super::conversation::compact_name;
use super::models::tag;
use crate::app::{Msg, Tasuke};
use crate::review::{FileChange, Kind, Scope};

const PAGE_W: f64 = 980.0;

fn counts(added: usize, removed: usize) -> Element<Msg> {
    row![
        text(format!("+{added}")).mono().size(11.5).weight(600.0).role(Role::Success),
        text(format!("−{removed}")).mono().size(11.5).weight(600.0).role(Role::Danger),
    ]
    .spacing(6.0)
    .into()
}

pub(super) fn view(app: &Tasuke) -> Element<Msg> {
    let r = &app.review;
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if let Some(e) = &r.error {
        parts.push(super::note(Icon::CircleAlert, Role::Danger, format!("The changes couldn't be read: {e}")));
    } else if let Some(c) = &r.changes {
        if c.files.is_empty() {
            parts.push(super::para(match r.scope {
                Scope::Uncommitted => "Nothing has changed since the last commit.",
                Scope::Branch => "This branch hasn't changed anything.",
            }));
        }
        parts.extend(c.files.iter().map(|f| file(app, f)));
        if c.more > 0 {
            parts.push(super::para(format!("{} more changed files aren't shown.", c.more)));
        }
    } else {
        parts.push(super::para("Reading the changes…"));
    }
    let body = scroll(
        container(column_of(parts).spacing(8.0).max_width(PAGE_W))
            .align_x(Align::Center)
            .padding([16.0, 24.0, 28.0, 24.0])
            .width(Fill),
    );
    column![header(app), divider().edge(Edge::Line), body].width(Fill).height(Fill).into()
}

fn header(app: &Tasuke) -> Element<Msg> {
    let r = &app.review;
    let title = r.conversation.and_then(|id| app.conversation(id)).map(|c| c.title.clone()).unwrap_or_default();
    let mut left: Vec<Element<Msg>> = vec![
        icon(Icon::FileDiff).size(15.0).role(Role::Accent).into(),
        text("Changes").size(13.5).weight(650.0).into(),
        text(title).size(12.0).role(Role::Text3).width(Fill).into(),
    ];
    let mut right: Vec<Element<Msg>> = Vec::new();
    if let Some(c) = &r.changes {
        if let Some(b) = &c.branch {
            left.insert(2, tag(&compact_name(b, 32), Role::Text3));
        }
        let (added, removed) = c.totals();
        let files = c.files.len() + c.more;
        right.push(
            text(if files == 1 { "1 file".to_owned() } else { format!("{files} files") })
                .size(12.0)
                .role(Role::Text3)
                .into(),
        );
        right.push(counts(added, removed));
        if let Some(base) = &c.base {
            right.push(
                segmented(
                    ["Uncommitted".to_owned(), format!("Since {}", compact_name(base, 20))],
                    Some(usize::from(r.scope == Scope::Branch)),
                )
                .on_select(|i| Msg::ChangesScope(if i == 1 { Scope::Branch } else { Scope::Uncommitted }))
                .id("changes-scope")
                .into(),
            );
        }
        if !c.files.is_empty() {
            let all = c.files.iter().all(|f| r.open.contains(&f.path));
            right.push(
                button(if all { "Close all" } else { "Open all" })
                    .compact()
                    .on_press(Msg::ChangesToggle(None))
                    .id("changes-all")
                    .into(),
            );
        }
    }
    right.push(
        icon_button(Icon::RefreshCw)
            .compact()
            .enabled(!r.loading)
            .on_press(Msg::ChangesRefresh)
            .label("Read the changes again")
            .tooltip("Read the changes again")
            .id("changes-refresh")
            .into(),
    );
    container(
        row![
            row_of(left).spacing(8.0).align(Align::Center).width(Fill),
            row_of(right).spacing(8.0).align(Align::Center)
        ]
        .spacing(12.0)
        .align(Align::Center)
        .width(Fill),
    )
    .align_y(Align::Center)
    .padding([0.0, 12.0])
    .height(40.0)
    .width(Fill)
    .into()
}

fn file(app: &Tasuke, f: &FileChange) -> Element<Msg> {
    let open = app.review.open.contains(&f.path);
    let (glyph, role, words) = match f.kind {
        Kind::Added => (Icon::FilePlus, Role::Success, "Added"),
        Kind::Modified => (Icon::Pencil, Role::Accent, "Changed"),
        Kind::Deleted => (Icon::Trash, Role::Danger, "Deleted"),
        Kind::Renamed => (Icon::FileSymlink, Role::Cyan, "Moved"),
    };
    let path = match &f.from {
        Some(from) => format!("{from} → {}", f.path),
        None => f.path.clone(),
    };
    let line = row![
        icon(glyph).size(14.0).role(role),
        text(path).mono().size(12.5).weight(600.0).role(Role::Text).width(Fill),
        text(words).size(11.5).role(Role::Text3),
        counts(f.added, f.removed),
        cards::chevron(open),
    ]
    .spacing(8.0)
    .align(Align::Center)
    .width(Fill);
    let head = container(crate::widgets::tap::tap(line, Msg::ChangesToggle(Some(f.path.clone()))).bleed(6.0))
        .padding([6.0, 12.0])
        .width(Fill);
    let mut parts: Vec<Element<Msg>> = vec![head.into()];
    if open {
        if f.binary {
            parts.push(aside("Not a text file: there's no diff to show."));
        } else if f.diff.is_empty() {
            parts.push(aside(if f.kind == Kind::Renamed { "Moved, with nothing else changed." } else { "It's empty." }));
        } else {
            parts.push(cards::diff_box(&f.diff));
        }
        if f.cut > 0 {
            parts.push(aside(&format!("{} more lines aren't shown.", f.cut)));
        }
    }
    container(column_of(parts).width(Fill))
        .fill(Tone::Chrome)
        .border(Edge::Line)
        .width(Fill)
        .key(("change", f.path.clone()))
        .into()
}

fn aside(words: &str) -> Element<Msg> {
    container(text(words.to_owned()).size(12.0).role(Role::Text3)).padding([2.0, 12.0, 8.0, 12.0]).width(Fill).into()
}
