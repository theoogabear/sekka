//! Cross-session search palette (`Cmd+Shift+F`) and in-conversation find bar
//! (`Cmd+F`) for Tasuke.

use aizome_kit::prelude::*;
use aizome_kit::sidestep_ui::Cursor;
use aizome_kit::widgets::layout::{column as column_of, row as row_of, stack as stack_of};
use aizome_kit::{column, row};

use crate::app::{Conversation, Msg, Page, Tasuke};
use crate::search::{
    ActiveHighlights, FlatOccurrence, HitKind, ResultLayout, RoleFilter, SearchHit, SearchPalette, SearchScope,
    SessionResult, flatten_occurrences, search_sessions,
};

/// Build styled `rich_text` for a context snippet with `snippet_match` highlighted.
pub(super) fn highlighted_snippet(
    snippet: &str,
    range: std::ops::Range<usize>,
    size: f64,
    selected: bool,
) -> Element<Msg> {
    let base_role = if selected { Role::OnSelection } else { Role::Text2 };
    let match_role = if selected { Role::OnSelection } else { Role::Warning };
    let n = snippet.len();
    let s = range.start.min(n);
    let e = range.end.min(n).max(s);

    let mut spans: Vec<Span> = Vec::new();
    if s < e && snippet.is_char_boundary(s) && snippet.is_char_boundary(e) {
        if s > 0 {
            spans.push(Span::new(snippet[..s].to_owned()).role(base_role));
        }
        let mut hl = Span::new(snippet[s..e].to_owned()).weight(700.0).role(match_role);
        if selected {
            hl = hl.underline();
        }
        spans.push(hl);
        if e < n {
            spans.push(Span::new(snippet[e..].to_owned()).role(base_role));
        }
    } else {
        spans.push(Span::new(snippet.to_owned()).role(base_role));
    }

    rich_text(spans).font(FontSpec::ui(size)).role(base_role).wrap().width(Fill).into()
}

fn role_tag(kind: HitKind, selected: bool) -> Element<Msg> {
    let fg = if selected {
        Role::OnSelection
    } else {
        match kind {
            HitKind::User => Role::Accent,
            HitKind::Assistant => Role::Success,
            HitKind::Tool => Role::Warning,
            HitKind::Thought => Role::Text3,
            HitKind::Error => Role::Danger,
            HitKind::Title | HitKind::Notice => Role::Text2,
        }
    };
    let fill = if selected { Tone::Selection } else { Tone::Sunk };
    let pill = container(text(kind.label()).mono().size(10.0).weight(600.0).role(fg))
        .padding([1.0, 5.0])
        .fill(fill);
    if selected { pill.border(Edge::Line).into() } else { pill.into() }
}

fn chip_btn(label: &str, selected: bool, msg: Msg, id: String) -> Element<Msg> {
    let fg = if selected { Role::OnSelection } else { Role::Text2 };
    let body = container(text(label.to_owned()).size(11.5).weight(if selected { 600.0 } else { 500.0 }).role(fg))
        .padding([3.0, 8.0]);
    let styled = if selected {
        body.fill(Tone::Selection)
    } else {
        body.fill(Tone::Surface).border(Edge::Line)
    };
    mouse_area(styled).on_press(msg).cursor(Cursor::Pointer).id(id).into()
}

/// Compact in-conversation find bar docked directly under the conversation header.
pub(super) fn find_bar(app: &Tasuke, c: &Conversation, hl: Option<&ActiveHighlights>) -> Element<Msg> {
    let find = &app.transcript_find;
    let has_query = !find.query.trim().is_empty();
    let total = hl.map_or(0, |h| h.hits.len());
    let current = if total == 0 { 0 } else { hl.map_or(0, |h| h.active_index) + 1 };

    let count_el: Element<Msg> = if !has_query {
        text("Find in thread").size(11.5).role(Role::Text3).into()
    } else if total == 0 {
        text("No matches").mono().size(11.5).role(Role::Warning).into()
    } else {
        text(format!("{current} / {total}")).mono().size(11.5).role(Role::Text2).into()
    };

    let mut top_row: Vec<Element<Msg>> = vec![
        icon(Icon::Search).size(14.0).role(Role::Text3).into(),
        container(
            search_field(&find.query)
                .placeholder("Find words in this conversation…")
                .on_change(Msg::FindQuery)
                .on_submit(Msg::FindNext)
                .on_arrow(|dir| if dir < 0 { Msg::FindPrev } else { Msg::FindNext })
                .width(Fill)
                .id("transcript-find-input"),
        )
        .width(Fill)
        .max_width(300.0)
        .into(),
        count_el,
        icon_button(Icon::ChevronUp)
            .compact()
            .on_press(Msg::FindPrev)
            .enabled(total > 0)
            .label("Previous match")
            .tooltip("Previous match (Shift+Enter)")
            .id("transcript-find-prev")
            .into(),
        icon_button(Icon::ChevronDown)
            .compact()
            .on_press(Msg::FindNext)
            .enabled(total > 0)
            .label("Next match")
            .tooltip("Next match (Enter)")
            .id("transcript-find-next")
            .into(),
    ];

    // Quick role filter pills.
    let mut role_chips: Vec<Element<Msg>> = Vec::with_capacity(RoleFilter::ALL.len());
    for rf in RoleFilter::ALL {
        role_chips.push(chip_btn(
            rf.label(),
            find.role == rf,
            Msg::FindRole(rf),
            format!("find-role-{}", rf.label().to_ascii_lowercase()),
        ));
    }
    top_row.push(row_of(role_chips).spacing(4.0).align(Align::Center).into());
    top_row.push(spacer().into());

    if !c.is_empty() {
        top_row.push(
            button("All sessions")
                .icon(Icon::Search)
                .compact()
                .plain()
                .on_press(Msg::FindPromoteGlobal)
                .tooltip("Search this query across all sessions (Cmd+Shift+F)")
                .id("transcript-find-all-sessions")
                .into(),
        );
    }
    top_row.push(
        icon_button(Icon::X)
            .cancel()
            .compact()
            .on_press(Msg::FindClose)
            .label("Close find bar")
            .tooltip("Close (Esc)")
            .id("transcript-find-close")
            .into(),
    );

    column![
        container(row_of(top_row).spacing(8.0).align(Align::Center).width(Fill))
            .padding([6.0, 20.0])
            .fill(Tone::Chrome)
            .width(Fill),
        divider().edge(Edge::Line),
    ]
    .width(Fill)
    .id("transcript-find-bar")
    .into()
}

/// Floating cross-session search palette overlay (`Cmd+Shift+F`).
pub(super) fn palette_overlay(app: &Tasuke, palette: &SearchPalette) -> Element<Msg> {
    let query = palette.query.trim();
    let sessions: Vec<SessionResult> = if query.is_empty() {
        Vec::new()
    } else {
        search_sessions(
            app,
            query,
            palette.scope,
            palette.role,
            palette.sort,
            &palette.remote_results,
            if palette.layout == ResultLayout::Occurrences { 16 } else { 5 },
        )
    };
    let flat = flatten_occurrences(&sessions);
    let selected_idx = if flat.is_empty() { 0 } else { palette.selected.min(flat.len() - 1) };

    let total_hits: usize = sessions.iter().map(|s| s.total_hits).sum();
    let summary_text = if query.is_empty() {
        let count = app.recent().iter().filter(|c| !c.is_empty()).count();
        if count == 1 { "1 conversation".to_owned() } else { format!("{count} conversations") }
    } else if sessions.is_empty() && palette.remote_loading {
        "Searching peer machines…".to_owned()
    } else if sessions.is_empty() {
        "No matches".to_owned()
    } else {
        let s_word = if sessions.len() == 1 { "session" } else { "sessions" };
        let m_word = if total_hits == 1 { "match" } else { "matches" };
        let mut s = format!("{total_hits} {m_word} in {} {s_word}", sessions.len());
        if palette.remote_loading {
            s.push_str(" · searching peers…");
        }
        s
    };

    // Scope chips.
    let has_remote = app.machines.machines.iter().any(|m| m.reachable) || app.conversations.iter().any(|c| c.is_remote());
    let has_project = app
        .active_conversation_id()
        .and_then(|id| app.conversation(id))
        .and_then(|c| c.project.as_deref())
        .or(app.last_project.as_deref())
        .is_some();
    let mut scope_chips: Vec<Element<Msg>> = Vec::new();
    for sc in SearchScope::ALL {
        if sc == SearchScope::Remote && !has_remote {
            continue;
        }
        if sc == SearchScope::Project && !has_project {
            continue;
        }
        scope_chips.push(chip_btn(
            sc.label(),
            palette.scope == sc,
            Msg::SearchPaletteScope(sc),
            format!("search-scope-{}", sc.label().to_ascii_lowercase().replace(' ', "-")),
        ));
    }

    // Role chips.
    let mut role_chips: Vec<Element<Msg>> = Vec::new();
    for rf in RoleFilter::ALL {
        role_chips.push(chip_btn(
            rf.label(),
            palette.role == rf,
            Msg::SearchPaletteRole(rf),
            format!("search-role-{}", rf.label().to_ascii_lowercase()),
        ));
    }

    let controls_row = row![
        row_of(scope_chips).spacing(4.0).align(Align::Center),
        spacer(),
        button(palette.sort.label())
            .icon(Icon::ChevronsUpDown)
            .compact()
            .plain()
            .on_press(Msg::SearchPaletteToggleSort)
            .tooltip("Switch between Best match and Most recent")
            .id("search-palette-sort"),
        button(palette.layout.label())
            .icon(Icon::ListChecks)
            .compact()
            .plain()
            .on_press(Msg::SearchPaletteToggleLayout)
            .tooltip("Group by session or show all occurrences flat")
            .id("search-palette-layout"),
    ]
    .spacing(8.0)
    .align(Align::Center)
    .width(Fill);

    let role_row = row![
        text("In:").size(11.0).role(Role::Text3),
        row_of(role_chips).spacing(4.0).align(Align::Center),
    ]
    .spacing(6.0)
    .align(Align::Center)
    .width(Fill);

    // Build scrollable result rows.
    let mut body_rows: Vec<Element<Msg>> = Vec::new();
    if query.is_empty() {
        let recent: Vec<&Conversation> = app.recent().into_iter().filter(|c| !c.is_empty()).take(10).collect();
        if recent.is_empty() {
            body_rows.push(
                container(text("No conversations to search yet.").size(13.0).role(Role::Text3))
                    .center()
                    .padding([28.0, 14.0])
                    .width(Fill)
                    .into(),
            );
        } else {
            body_rows.push(
                container(text("Recent conversations · type to search every turn, reply, and tool").size(11.5).role(Role::Text3))
                    .padding([4.0, 14.0, 4.0, 14.0])
                    .into(),
            );
            let clock = app.clock();
            for (idx, c) in recent.iter().enumerate() {
                let selected = palette.selected.min(recent.len().saturating_sub(1)) == idx;
                let hovered = palette.hovered == Some(idx);
                let title = if c.title.is_empty() { "Untitled conversation" } else { &c.title };
                let when = clock.brief(c.updated);
                let fg = if selected { Role::OnSelection } else { Role::Text };
                let quiet = if selected { Role::OnSelection } else { Role::Text3 };
                let mut meta: Vec<Element<Msg>> = Vec::new();
                if let Some(pid) = &c.project {
                    meta.push(text(app.project_name(pid).to_owned()).size(11.0).role(quiet).into());
                }
                if let Some(r) = &c.remote {
                    meta.push(text(format!("on {}", r.machine)).size(11.0).role(quiet).into());
                }
                meta.push(text(when).mono().size(10.5).role(quiet).into());

                let inner = row![
                    icon(if c.is_remote() { Icon::Server } else { Icon::MessageSquare }).size(14.0).role(quiet),
                    text(title.to_owned()).size(13.0).weight(if selected { 600.0 } else { 500.0 }).role(fg).width(Fill),
                    row_of(meta).spacing(8.0).align(Align::Center),
                ]
                .spacing(10.0)
                .align(Align::Center)
                .padding([8.0, 14.0])
                .width(Fill);
                let styled = if selected {
                    container(inner).fill(Tone::Selection).width(Fill)
                } else if hovered {
                    container(inner).fill(Tone::Raised).width(Fill)
                } else {
                    container(inner).width(Fill)
                };
                body_rows.push(
                    mouse_area(styled)
                        .on_press(Msg::Show(Page::Conversation(c.id)))
                        .on_hover(move |inside| Msg::SearchPaletteHover(inside.then_some(idx)))
                        .cursor(Cursor::Pointer)
                        .width(Fill)
                        .key(("recent", c.id.0))
                        .into(),
                );
            }
        }
    } else if flat.is_empty() {
        let msg = if palette.remote_loading {
            format!("Searching peer machines for “{query}”…")
        } else {
            format!("No conversation matches “{query}”.")
        };
        body_rows.push(
            container(text(msg).size(13.0).role(Role::Text3))
                .center()
                .padding([28.0, 14.0])
                .width(Fill)
                .into(),
        );
    } else {
        let clock = app.clock();
        match palette.layout {
            ResultLayout::BySession => {
                let mut flat_cursor = 0usize;
                for (si, sess) in sessions.iter().enumerate() {
                    if si > 0 {
                        body_rows.push(container(divider().edge(Edge::Line)).padding([4.0, 12.0]).width(Fill).into());
                    }
                    body_rows.push(session_header_row(app, sess, &clock).key(("sess-head", si)));
                    for hit in &sess.hits {
                        let idx = flat_cursor;
                        flat_cursor += 1;
                        let is_selected = idx == selected_idx;
                        let is_hovered = palette.hovered == Some(idx);
                        body_rows.push(
                            occurrence_row_grouped(hit, idx, is_selected, is_hovered)
                                .key(("hit", si, idx)),
                        );
                    }
                    if sess.total_hits > sess.hits.len() {
                        let more = sess.total_hits - sess.hits.len();
                        let first_idx = flat_cursor.saturating_sub(sess.hits.len());
                        body_rows.push(
                            mouse_area(
                                container(
                                    text(format!("+{more} more in this session · open to step through all {}", sess.total_hits))
                                        .size(11.0)
                                        .role(Role::Accent),
                                )
                                .padding([3.0, 14.0, 6.0, 26.0])
                                .width(Fill),
                            )
                            .on_press(Msg::SearchPaletteJump(first_idx))
                            .cursor(Cursor::Pointer)
                            .width(Fill)
                            .into(),
                        );
                    }
                }
            }
            ResultLayout::Occurrences => {
                for (idx, occ) in flat.iter().enumerate() {
                    let is_selected = idx == selected_idx;
                    let is_hovered = palette.hovered == Some(idx);
                    body_rows.push(
                        occurrence_row_flat(app, occ, &clock, idx, is_selected, is_hovered)
                            .key(("flat-hit", idx)),
                    );
                }
            }
        }
    }

    let palette_box = container(
        column![
            row![
                icon(Icon::Search).size(15.0).role(Role::Accent),
                text("Search sessions").size(13.5).weight(650.0).width(Fill),
                text(summary_text).mono().size(11.0).role(Role::Text3),
                icon_button(Icon::X)
                    .cancel()
                    .compact()
                    .on_press(Msg::SearchPaletteClose)
                    .tooltip("Close (Esc)")
                    .id("session-search-close"),
            ]
            .spacing(8.0)
            .align(Align::Center)
            .padding([8.0, 8.0, 6.0, 14.0])
            .width(Fill),
            container(
                search_field(&palette.query)
                    .placeholder("Search across conversations, replies, tools, and thoughts…")
                    .on_change(Msg::SearchPaletteQuery)
                    .on_arrow(Msg::SearchPaletteMove)
                    .on_submit(Msg::SearchPaletteSubmit)
                    .width(Fill)
                    .id("session-search-input"),
            )
            .padding([0.0, 12.0, 8.0, 12.0])
            .width(Fill),
            container(column![controls_row, role_row].spacing(6.0).width(Fill))
                .padding([0.0, 12.0, 8.0, 12.0])
                .width(Fill),
            divider().edge(Edge::Line),
            scroll(column_of(body_rows).padding([6.0, 0.0]).width(Fill))
                .height(Shrink)
                .max_height(420.0)
                .width(Fill)
                .key("session-search-list"),
            divider().edge(Edge::Line),
            row![
                text("↑↓ step occurrences · ↵ jump to match · Esc close")
                    .size(11.0)
                    .role(Role::Text3)
                    .width(Fill),
                text("Cmd+F in thread").mono().size(10.5).role(Role::Text3),
            ]
            .align(Align::Center)
            .padding([6.0, 14.0])
            .width(Fill),
        ]
        .width(Fill),
    )
    .floating()
    .width(640.0)
    .id("session-search-palette");

    let away = mouse_area(container(space(0.0)).width(Fill).height(Fill))
        .on_press(Msg::SearchPaletteClose)
        .width(Fill)
        .height(Fill);
    let placed = container(palette_box)
        .padding([52.0, 24.0, 24.0, 24.0])
        .align_x(Align::Center)
        .width(Fill)
        .height(Fill);
    stack_of(vec![away.into(), placed.into()]).width(Fill).height(Fill).into()
}

fn session_header_row(app: &Tasuke, sess: &SessionResult, clock: &crate::time::Clock) -> Element<Msg> {
    let title = if sess.title.is_empty() { "Untitled conversation" } else { &sess.title };
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if let Some(r) = &sess.remote {
        parts.push(icon(Icon::Server).size(12.5).role(Role::Accent).into());
        parts.push(
            container(text(r.machine.clone()).mono().size(10.0).role(Role::Accent))
                .padding([1.0, 5.0])
                .fill(Tone::Sunk)
                .into(),
        );
    } else if let Some(pid) = &sess.project {
        parts.push(
            container(text(app.project_name(pid).to_owned()).size(10.5).weight(600.0).role(Role::Text2))
                .padding([1.0, 6.0])
                .fill(Tone::Sunk)
                .into(),
        );
    }
    parts.push(text(title.to_owned()).size(12.5).weight(650.0).role(Role::Text).width(Fill).into());
    let m_word = if sess.total_hits == 1 { "1 match".to_owned() } else { format!("{} matches", sess.total_hits) };
    parts.push(
        container(text(m_word).mono().size(10.5).weight(600.0).role(Role::Warning))
            .padding([1.0, 6.0])
            .fill(Tone::Sunk)
            .into(),
    );
    parts.push(text(clock.brief(sess.updated)).mono().size(10.5).role(Role::Text3).into());

    container(row_of(parts).spacing(7.0).align(Align::Center).width(Fill))
        .padding([6.0, 14.0, 3.0, 14.0])
        .width(Fill)
        .into()
}

fn occurrence_row_grouped(hit: &SearchHit, idx: usize, selected: bool, hovered: bool) -> Element<Msg> {
    let inner = row![
        role_tag(hit.kind, selected),
        highlighted_snippet(&hit.snippet, hit.snippet_match.clone(), 12.5, selected),
    ]
    .spacing(8.0)
    .align(Align::Start)
    .padding([6.0, 14.0, 6.0, 24.0])
    .width(Fill);
    let styled = if selected {
        container(inner).fill(Tone::Selection).width(Fill)
    } else if hovered {
        container(inner).fill(Tone::Raised).width(Fill)
    } else {
        container(inner).width(Fill)
    };
    mouse_area(styled)
        .on_press(Msg::SearchPaletteJump(idx))
        .on_hover(move |inside| Msg::SearchPaletteHover(inside.then_some(idx)))
        .cursor(Cursor::Pointer)
        .width(Fill)
        .id(format!("search-hit-{idx}"))
        .into()
}

fn occurrence_row_flat(
    app: &Tasuke,
    occ: &FlatOccurrence,
    clock: &crate::time::Clock,
    idx: usize,
    selected: bool,
    hovered: bool,
) -> Element<Msg> {
    let quiet = if selected { Role::OnSelection } else { Role::Text3 };
    let title = if occ.session_title.is_empty() { "Untitled conversation" } else { &occ.session_title };
    let mut meta: Vec<Element<Msg>> = vec![
        role_tag(occ.hit.kind, selected),
        text(title.to_owned()).size(11.5).weight(600.0).role(quiet).width(Fill).into(),
    ];
    if let Some(machine) = &occ.remote_machine {
        meta.push(text(format!("on {machine}")).mono().size(10.5).role(quiet).into());
    } else if let Some(pid) = &occ.project {
        meta.push(text(app.project_name(pid).to_owned()).size(10.5).role(quiet).into());
    }
    meta.push(text(clock.brief(occ.updated)).mono().size(10.5).role(quiet).into());

    let inner = column![
        highlighted_snippet(&occ.hit.snippet, occ.hit.snippet_match.clone(), 12.5, selected),
        row_of(meta).spacing(7.0).align(Align::Center).width(Fill),
    ]
    .spacing(3.0)
    .padding([7.0, 14.0])
    .width(Fill);

    let styled = if selected {
        container(inner).fill(Tone::Selection).width(Fill)
    } else if hovered {
        container(inner).fill(Tone::Raised).width(Fill)
    } else {
        container(inner).width(Fill)
    };
    mouse_area(styled)
        .on_press(Msg::SearchPaletteJump(idx))
        .on_hover(move |inside| Msg::SearchPaletteHover(inside.then_some(idx)))
        .cursor(Cursor::Pointer)
        .width(Fill)
        .id(format!("search-hit-{idx}"))
        .into()
}
