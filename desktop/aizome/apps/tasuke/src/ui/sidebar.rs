//! Active threads stay visible across projects. Only conversation activity
//! orders the groups. Opening a thread changes the project picker's MRU.
use std::collections::HashMap;
use std::path::Path;

use aizome_kit::draw;
use aizome_kit::element::MsgFn;
use aizome_kit::hash::PaintHasher;
use aizome_kit::layout::{Constraints, Point, Rect, Size};
use aizome_kit::prelude::*;
use aizome_kit::sidestep_ui::kurbo::RoundedRect;
use aizome_kit::sidestep_ui::{Cursor, PointerButton};
use aizome_kit::widget::{
    Event, EventCx, FocusRing, Focusable, LayoutCx, PaintCx, SemanticAction, SemanticRole, Semantics, Status, Widget,
};
use aizome_kit::widgets::layout::{column as column_of, row as row_of, stack as stack_of};
use aizome_kit::{column, row};

use crate::app::{
    ConvId, Conversation, MachineEntry, Msg, Page, PrState, ProjectItem, ProjectPickerTarget, SidebarProjectFilter,
    Tasuke,
};
use crate::search::{SidebarMatch, sidebar_match};
use crate::issues::IssueState;
use crate::widgets::on_hover::over_on_hover;

/// Maximum project chips shown directly below Search before overflowing into `+N more`.
const MAX_VISIBLE_PROJECT_CHIPS: usize = 6;

fn matches_project_filter(c: &Conversation, filter: &SidebarProjectFilter) -> bool {
    match filter {
        SidebarProjectFilter::All => true,
        SidebarProjectFilter::Unassigned => !c.is_remote() && c.project.is_none(),
        SidebarProjectFilter::Project(pid) => !c.is_remote() && c.project.as_deref() == Some(pid.as_str()),
    }
}

/// Compact wrapped project filter chips anchored under Search whenever at least
/// one project exists. Keeps imported projects immediately visible without
/// adding stacked sections to the thread list.
pub(super) fn project_filter_bar(app: &Tasuke) -> Option<Element<Msg>> {
    if app.projects.is_empty() {
        return None;
    }
    let ordered = app.projects_mru("");
    let limit = MAX_VISIBLE_PROJECT_CHIPS.min(ordered.len());
    let mut visible: Vec<&ProjectItem> = Vec::with_capacity(limit);
    if let SidebarProjectFilter::Project(active_id) = &app.sidebar_project_filter
        && !ordered.iter().take(limit).any(|p| p.id == *active_id)
        && let Some(active_proj) = ordered.iter().copied().find(|p| p.id == *active_id)
    {
        visible.push(active_proj);
        visible.extend(ordered.iter().copied().filter(|p| p.id != active_proj.id).take(limit.saturating_sub(1)));
    } else {
        visible.extend(ordered.iter().copied().take(limit));
    }

    let mut counts: HashMap<&str, usize> = HashMap::new();
    let mut unassigned_count = 0usize;
    for c in app.recent() {
        if c.is_remote() {
            continue;
        }
        if let Some(pid) = c.project.as_deref() {
            *counts.entry(pid).or_insert(0) += 1;
        } else {
            unassigned_count += 1;
        }
    }

    let mut chips: Vec<Element<Msg>> = Vec::with_capacity(visible.len() + 3);
    let all_selected = app.sidebar_project_filter == SidebarProjectFilter::All;
    let all_tip = if app.projects.len() == 1 {
        "All projects (1 project)".to_owned()
    } else {
        format!("All projects ({} projects)", app.projects.len())
    };
    chips.push(filter_chip(
        None,
        "All projects".to_owned(),
        None,
        all_selected,
        Msg::SidebarProjectFilter(SidebarProjectFilter::All),
        all_tip,
        "sidebar-filter-all".to_owned(),
    ));

    for p in &visible {
        let selected = matches!(&app.sidebar_project_filter, SidebarProjectFilter::Project(pid) if pid == &p.id);
        let count = counts.get(p.id.as_str()).copied().unwrap_or(0);
        let mut tip = match count {
            0 => format!("{} · no conversations yet", p.name),
            1 => format!("{} · 1 conversation", p.name),
            n => format!("{} · {n} conversations", p.name),
        };
        super::projects::append_roots(&mut tip, p);
        let label = super::conversation::compact_name(&p.name, 18);
        chips.push(filter_chip(
            Some(project_dye(&p.id)),
            label,
            (count > 0).then_some(count),
            selected,
            Msg::SidebarProjectFilter(SidebarProjectFilter::Project(p.id.clone())),
            tip,
            format!("sidebar-filter-project-{}", p.id),
        ));
    }

    if unassigned_count > 0 || app.sidebar_project_filter == SidebarProjectFilter::Unassigned {
        let selected = app.sidebar_project_filter == SidebarProjectFilter::Unassigned;
        let tip = match unassigned_count {
            0 => "No project · no unassigned conversations".to_owned(),
            1 => "No project · 1 conversation".to_owned(),
            n => format!("No project · {n} conversations"),
        };
        chips.push(filter_chip(
            None,
            "No project".to_owned(),
            (unassigned_count > 0).then_some(unassigned_count),
            selected,
            Msg::SidebarProjectFilter(SidebarProjectFilter::Unassigned),
            tip,
            "sidebar-filter-unassigned".to_owned(),
        ));
    }

    let hidden = app.projects.len().saturating_sub(visible.len());
    if hidden > 0 {
        let open = app.project_picker.as_ref().is_some_and(|p| p.target == ProjectPickerTarget::SidebarFilter);
        chips.push(filter_chip(
            None,
            format!("+{hidden} more"),
            None,
            open,
            Msg::ProjectPickerOpen(ProjectPickerTarget::SidebarFilter),
            format!("Choose from all {} projects…", app.projects.len()),
            "sidebar-filter-more".to_owned(),
        ));
    }

    let top_pad = if app.recent().is_empty() { 2.0 } else { 0.0 };
    Some(
        container(crate::widgets::wrap::wrap(chips, 4.0, 4.0).width(Fill))
            .padding([top_pad, 10.0, 6.0, 10.0])
            .width(Fill)
            .id("sidebar-project-filter")
            .into(),
    )
}

fn filter_chip(
    dye: Option<Role>,
    label: String,
    count: Option<usize>,
    selected: bool,
    msg: Msg,
    tip: String,
    id: String,
) -> Element<Msg> {
    let label_role = if selected { Role::OnSelection } else { Role::Text2 };
    let count_role = if selected { Role::OnSelection } else { Role::Text3 };
    let mut parts: Vec<Element<Msg>> = Vec::new();
    if let Some(role) = dye {
        let swatch_role = if selected { Role::OnSelection } else { role };
        parts.push(
            canvas(swatch_role, |canvas, rect, &r, theme| {
                canvas.fill_rect(rect, theme.role(r));
            })
            .width(6.0)
            .height(6.0)
            .into(),
        );
    }
    parts.push(text(label.clone()).size(11.5).weight(if selected { 600.0 } else { 500.0 }).role(label_role).into());
    if let Some(n) = count {
        parts.push(text(n.to_string()).mono().size(10.5).role(count_role).into());
    }
    let body = row_of(parts).align(Align::Center).spacing(4.0).padding([3.0, 7.0]);
    let chip = Element::new(
        FilterChip { message: MsgFn::new(msg), label, selected },
        vec![body.into()],
    )
    .id(id);
    tooltip(chip, tip)
}


pub(super) fn conversations(app: &Tasuke, current: Option<ConvId>) -> Element<Msg> {
    let mut waiting = Vec::new();
    let mut working = Vec::new();
    let mut pinned = Vec::new();
    let drafts: Vec<&Conversation> = app
        .drafts()
        .into_iter()
        .filter(|c| matches_project_filter(c, &app.sidebar_project_filter))
        .filter(|c| app.conversation_search.trim().is_empty() || c.draft_has(&app.conversation_search))
        .collect();
    let mut groups: Vec<(String, Vec<&Conversation>)> = Vec::new();
    let mut indices: HashMap<String, usize> = HashMap::new();
    let mut unassigned = Vec::new();
    let mut completed = Vec::new();
    let searching = !app.conversation_search.trim().is_empty();
    let mut search_hits: HashMap<ConvId, SidebarMatch> = HashMap::new();
    let filtering = app.sidebar_project_filter != SidebarProjectFilter::All;
    for c in app.recent().into_iter().filter(|c| matches_project_filter(c, &app.sidebar_project_filter)) {
        if searching {
            match sidebar_match(app, c, &app.conversation_search) {
                Some(m) => {
                    search_hits.insert(c.id, m);
                }
                None if c.draft_has(&app.conversation_search) => {}
                None => continue,
            }
        }
        if c.needs_you() {
            waiting.push(c);
        } else if c.is_busy() {
            working.push(c);
        } else if c.pinned {
            pinned.push(c);
        } else if c.completed {
            completed.push(c);
        } else if let Some(r) = &c.remote {
            let key = format!("machine:{}", r.machine);
            let i = *indices.entry(key.clone()).or_insert_with(|| {
                groups.push((key, Vec::new()));
                groups.len() - 1
            });
            groups[i].1.push(c);
        } else if let Some(key) = c.project.as_deref() {
            let i = *indices.entry(key.to_owned()).or_insert_with(|| {
                groups.push((key.to_owned(), Vec::new()));
                groups.len() - 1
            });
            groups[i].1.push(c);
        } else {
            unassigned.push(c);
        }
    }
    working.sort_by(|a, b| b.working_since().cmp(&a.working_since()).then(b.id.cmp(&a.id)));
    if !unassigned.is_empty() {
        groups.push((String::new(), unassigned));
    }
    let mut list = Vec::new();
    if let Some(error) = &app.sidebar_error {
        list.push(text(error.clone()).size(11.5).role(Role::Warning).wrap().into());
    }
    if searching && !search_hits.is_empty() {
        let total: usize = search_hits.values().map(|m| m.total_hits).sum();
        let label = if total == 1 { "Sort 1 match…".to_owned() } else { format!("Sort all {total} matches…") };
        list.push(
            container(
                button(label)
                    .icon(Icon::Search)
                    .compact()
                    .on_press(Msg::SearchPaletteOpenFromSidebar)
                    .tooltip("Open cross-session occurrence search (Enter / Cmd+Shift+F)")
                    .width(Fill)
                    .id("sidebar-open-search-palette"),
            )
            .padding([0.0, 4.0, 4.0, 4.0])
            .width(Fill)
            .into(),
        );
    }
    let projects: HashMap<_, _> = app.projects.iter().map(|p| (p.id.as_str(), p)).collect();
    let add_rows = |list: &mut Vec<Element<Msg>>, threads: Vec<&Conversation>| {
        for c in threads {
            let project = (!c.is_remote()).then(|| c.project.as_deref().and_then(|id| projects.get(id).copied())).flatten();
            let hit = search_hits.get(&c.id);
            list.push(thread(app, c, project, current == Some(c.id), hit).key(c.id.0));
        }
    };
    for (label, threads) in [("Waiting for you", waiting), ("Working", working), ("Drafts", drafts), ("Pinned", pinned)] {
        if !threads.is_empty() {
            list.push(aizome_kit::caption(label).key(label));
            add_rows(&mut list, threads);
        }
    }
    if !groups.is_empty() && !list.is_empty() {
        list.push(container(divider().edge(Edge::Line)).padding([6.0, 4.0]).width(Fill).into());
    }
    for (key, threads) in groups {
        let open = searching || filtering || !app.collapsed_projects.contains(&key);
        let project = (!key.starts_with("machine:")).then(|| projects.get(key.as_str()).copied()).flatten();
        list.push(group_header(app, &key, project, open, &threads).key(("group", key.clone())));
        if open {
            add_rows(&mut list, threads);
        }
    }
    if !completed.is_empty() {
        if !list.is_empty() {
            list.push(container(divider().edge(Edge::Line)).padding([6.0, 4.0]).width(Fill).into());
        }
        let open = searching || app.completed_open || (filtering && list.is_empty());
        list.push(completed_header(open, &completed).key("group-completed"));
        if open {
            add_rows(&mut list, completed);
        }
    }
    if list.is_empty() {
        if app.loading {
            list.push(
                container(text("Reading your conversations…").size(12.0).role(Role::Text3).wrap().line_height(1.4))
                    .padding([8.0, 6.0])
                    .into(),
            );
        } else if searching {
            let words = match &app.sidebar_project_filter {
                SidebarProjectFilter::All => "No conversation has those words.".to_owned(),
                SidebarProjectFilter::Unassigned => "No unassigned conversation has those words.".to_owned(),
                SidebarProjectFilter::Project(pid) => {
                    format!("No conversation in {} has those words.", app.project_name(pid))
                }
            };
            list.push(
                container(text(words).size(12.0).role(Role::Text3).wrap().line_height(1.4)).padding([8.0, 6.0]).into(),
            );
        } else {
            match &app.sidebar_project_filter {
                SidebarProjectFilter::Project(pid) => {
                    let project = projects.get(pid.as_str()).copied();
                    let name = project.map(|p| p.name.as_str()).unwrap_or(pid.as_str());
                    let mut empty_col: Vec<Element<Msg>> = vec![
                        text(format!("No conversations in {name} yet."))
                            .size(12.0)
                            .role(Role::Text2)
                            .wrap()
                            .line_height(1.4)
                            .into(),
                    ];
                    if let Some(first) = project.and_then(|p| p.paths.first()) {
                        let mut detail = super::projects::compact_path(&first.path, 34);
                        if let Some(br) = &first.git_branch {
                            detail.push_str(&format!(" · {br}"));
                        }
                        empty_col.push(
                            text(detail).mono().size(10.5).role(Role::Text3).wrap().line_height(1.35).into(),
                        );
                    }
                    empty_col.push(
                        button("New conversation")
                            .icon(Icon::SquarePen)
                            .compact()
                            .on_press(Msg::NewProjectConversation(pid.clone()))
                            .id("sidebar-filter-empty-new")
                            .into(),
                    );
                    list.push(
                        container(column_of(empty_col).spacing(6.0).width(Fill))
                            .padding([10.0, 6.0])
                            .width(Fill)
                            .into(),
                    );
                }
                SidebarProjectFilter::Unassigned => {
                    list.push(
                        container(
                            column![
                                text("No unassigned conversations yet.")
                                    .size(12.0)
                                    .role(Role::Text2)
                                    .wrap()
                                    .line_height(1.4),
                                button("New conversation")
                                    .icon(Icon::SquarePen)
                                    .compact()
                                    .on_press(Msg::NewUnassignedConversation)
                                    .id("sidebar-filter-empty-new"),
                            ]
                            .spacing(6.0)
                            .width(Fill),
                        )
                        .padding([10.0, 6.0])
                        .width(Fill)
                        .into(),
                    );
                }
                SidebarProjectFilter::All => {
                    list.push(
                        container(
                            text("Your conversations will be listed here.")
                                .size(12.0)
                                .role(Role::Text3)
                                .wrap()
                                .line_height(1.4),
                        )
                        .padding([8.0, 6.0])
                        .into(),
                    );
                }
            }
        }
    }
    scroll(column_of(list).spacing(1.0).padding([0.0, 6.0, 6.0, 6.0]).width(Fill))
        .height(Fill)
        .key("thread-list")
        .into()
}

fn group_header(
    app: &Tasuke,
    key: &str,
    project: Option<&ProjectItem>,
    open: bool,
    threads: &[&Conversation],
) -> Element<Msg> {
    let mut plus: Option<(Msg, String)> = None;
    let (name, mut tip, subline): (String, String, Option<(Icon, Role, String)>) =
        if let Some(machine) = key.strip_prefix("machine:") {
            let entry = app.machines.by_name(machine);
            let sub = entry.and_then(MachineEntry::model_display).unwrap_or_else(|| {
                if entry.is_some_and(|m| m.reachable) {
                    "Remote machine".into()
                } else if entry.is_some_and(|m| m.online) {
                    "Unreachable".into()
                } else {
                    "Offline".into()
                }
            });
            let role = if entry.is_some_and(MachineEntry::can_host_chat) { Role::Text3 } else { Role::Warning };
            if entry.is_some_and(MachineEntry::can_host_chat) {
                plus = Some((Msg::NewRemoteConversation(machine.to_owned()), format!("New conversation on {machine}")));
            }
            (machine.to_owned(), format!("{machine} · {sub}"), Some((Icon::Server, role, sub)))
        } else {
            let name = match project {
                Some(p) => p.name.clone(),
                None if key.is_empty() => "No project".into(),
                None => format!("@{key} · unavailable"),
            };
            let mut sub = None;
            let tip = name.clone();
            if let Some(p) = project
                && let Some(first) = p.paths.first()
            {
                let repo = Path::new(&first.path).file_name().and_then(|n| n.to_str()).unwrap_or(&first.path);
                let mut detail = repo.to_owned();
                if let Some(branch) = &first.git_branch {
                    detail.push_str(&format!(" · {branch}"));
                }
                if !first.exists {
                    detail.push_str(" · missing");
                }
                if p.paths.len() > 1 {
                    detail.push_str(&format!(" +{}", p.paths.len() - 1));
                }
                let role = if first.exists { Role::Text3 } else { Role::Warning };
                let glyph = if first.git_branch.is_some() { Icon::GitBranch } else { Icon::FolderGit };
                sub = Some((glyph, role, detail));
            }
            if project.is_some() || key.is_empty() {
                let msg = if key.is_empty() { Msg::NewUnassignedConversation } else { Msg::NewProjectConversation(key.into()) };
                let label = if key.is_empty() {
                    "New conversation without a project".to_owned()
                } else {
                    format!("New conversation in {name}")
                };
                plus = Some((msg, label));
            }
            (name, tip, sub)
        };
    if let Some(p) = project {
        super::projects::append_roots(&mut tip, p);
    }
    let mut lines = vec![text(name).size(12.5).weight(650.0).role(Role::Text2).width(Fill).into()];
    if let Some((glyph, role, detail)) = subline {
        lines.push(
            row![icon(glyph).size(11.0).role(role), text(detail).size(11.0).role(role).width(Fill)]
                .align(Align::Center)
                .spacing(4.0)
                .width(Fill)
                .into(),
        );
    }
    let mut content = vec![
        icon(if open { Icon::ChevronDown } else { Icon::ChevronRight }).size(13.0).role(Role::Text3).into(),
        column_of(lines).width(Fill).spacing(1.0).into(),
    ];
    if !open && threads.iter().any(|c| c.unseen_reply) {
        content.push(icon(Icon::Dot).role(Role::Accent).size(16.0).into());
    }
    if !open && threads.iter().any(|c| c.has_draft()) {
        content.push(icon(Icon::Pencil).role(Role::Accent).size(11.0).into());
    }
    content.push(text(threads.len().to_string()).size(11.0).role(Role::Text3).into());
    let toggle = action(
        row_of(content).align(Align::Center).padding([5.0, 6.0]).spacing(5.0).width(Fill).into(),
        Msg::ToggleProjectGroup(key.to_owned()),
        tip,
        false,
        Some(open),
    )
    .id(format!("group-{key}"))
    .width(Fill);
    let mut header = vec![toggle];
    if let Some((msg, label)) = plus {
        header.push(
            icon_button(Icon::Plus)
                .compact()
                .on_press(msg)
                .id(format!("new-in-{key}"))
                .label(label.clone())
                .tooltip(label)
                .into(),
        );
    }
    row_of(header).align(Align::Center).padding([5.0, 0.0, 0.0, 0.0]).width(Fill).into()
}

fn completed_header(open: bool, threads: &[&Conversation]) -> Element<Msg> {
    let count = threads.len();
    let tip = if count == 1 {
        "Completed · 1 conversation".to_owned()
    } else {
        format!("Completed · {count} conversations")
    };
    let mut content = vec![
        icon(if open { Icon::ChevronDown } else { Icon::ChevronRight }).size(13.0).role(Role::Text3).into(),
        icon(Icon::CircleCheck).size(12.5).role(Role::Text3).into(),
        text("Completed").size(12.5).weight(650.0).role(Role::Text2).width(Fill).into(),
    ];
    if !open && threads.iter().any(|c| c.has_draft()) {
        content.push(icon(Icon::Pencil).role(Role::Accent).size(11.0).into());
    }
    content.push(text(count.to_string()).size(11.0).role(Role::Text3).into());
    let toggle = action(
        row_of(content).align(Align::Center).padding([5.0, 6.0]).spacing(5.0).width(Fill).into(),
        Msg::ToggleCompletedSection,
        tip,
        false,
        Some(open),
    )
    .id("group-completed")
    .width(Fill);
    row_of(vec![toggle]).align(Align::Center).padding([5.0, 0.0, 0.0, 0.0]).width(Fill).into()
}

pub(super) fn project_monogram(raw: &str) -> String {
    let trimmed = raw.trim().trim_start_matches('@');
    let words: Vec<&str> = trimmed.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if words.len() >= 2 {
        let a = words[0].chars().next().unwrap_or(' ');
        let b = words[1].chars().next().unwrap_or(' ');
        format!("{a}{b}").to_uppercase()
    } else if let Some(first) = words.first() {
        let chars: String = first.chars().take(2).collect();
        chars.to_uppercase()
    } else {
        "—".to_owned()
    }
}

pub(super) fn project_dye(seed: &str) -> Role {
    const DYES: [Role; 5] = [Role::Danger, Role::Accent, Role::Success, Role::Violet, Role::Warning];
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in seed.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    DYES[(hash as usize) % DYES.len()]
}

/// 16×16 Aizome dye-tinted monogram stamp ("hanko") for a project.
pub(super) fn hanko_badge(monogram: String, dye: Option<Role>, selected: bool) -> Element<Msg> {
    let fg_role = if selected { Role::OnSelection } else { dye.unwrap_or(Role::Text3) };
    let bg = canvas((dye, selected), |canvas, rect, &(dye, selected), theme| {
        let fill = if selected {
            theme.role(Role::OnSelection).with_alpha(0.18)
        } else if let Some(role) = dye {
            theme.role(role).with_alpha(0.16)
        } else {
            theme.role(Role::Text3).with_alpha(0.12)
        };
        canvas.fill(&RoundedRect::from_rect(rect, 2.0), fill);
    })
    .width(16.0)
    .height(16.0);
    let label = container(text(monogram).mono().size(8.5).weight(700.0).role(fg_role))
        .center()
        .width(16.0)
        .height(16.0);
    stack_of(vec![bg.into(), label.into()]).width(16.0).height(16.0).into()
}

fn thread(
    app: &Tasuke,
    c: &Conversation,
    project: Option<&ProjectItem>,
    selected: bool,
    search_hit: Option<&SidebarMatch>,
) -> Element<Msg> {
    if app.renaming == Some(c.id) {
        let mut editor = column![
            text_field(&app.rename_draft)
                .id("rename-session")
                .on_change(Msg::RenameDraft)
                .on_submit(Msg::RenameSave)
                .width(Fill),
            row![button("Save").on_press(Msg::RenameSave), button("Cancel").on_press(Msg::RenameCancel)].spacing(4.0),
        ]
        .spacing(4.0)
        .width(Fill);
        if let Some(error) = &app.rename_error {
            editor = editor.push(text(error.clone()).size(12.0).wrap());
        }
        return editor.into();
    }
    let normal = if selected {
        Role::OnSelection
    } else if c.completed {
        Role::Text2
    } else {
        Role::Text
    };
    let quiet = if selected { Role::OnSelection } else { Role::Text3 };
    let accent = if selected { Role::OnSelection } else { Role::Accent };
    // Nothing sent yet: it goes by its first words.
    let unsent = c.is_draft();
    let title = if unsent && c.title.is_empty() { c.draft_line() } else { c.title.clone() };
    let mut tip = title.clone();
    if unsent {
        tip.push_str(" · Not sent yet");
    } else if c.has_draft() {
        tip.push_str(&format!(" · Draft: {}", c.draft_line()));
    }
    if c.pinned {
        tip.push_str(" · Pinned");
    }
    if c.completed {
        tip.push_str(" · Completed");
    }
    if c.unseen_reply {
        tip.push_str(" · New reply");
    }
    let (machine_full, machine_icon, machine_role) = if let Some(r) = &c.remote {
        (r.machine.as_str(), Icon::Server, accent)
    } else {
        (app.machines.local_label(), Icon::Laptop, quiet)
    };
    tip.push_str(&format!(" · On {machine_full}"));
    let voice_target = !c.is_remote() && app.is_voice_target(c);
    if voice_target {
        tip.push_str(" · Pinned for voice");
    }
    let waits = c.needs_you();
    let working = c.is_busy() && !waits;
    if waits {
        tip.push_str(" · Waiting for your approval");
    }

    // Row 1: Hanko dye monogram + optional pin/voice + repo/project label + right-aligned time.
    let (monogram, dye, repo_label) = if let Some(p) = project {
        let repo = p.paths.first().and_then(|r| r.git_repo.clone()).unwrap_or_else(|| p.name.clone());
        (project_monogram(&p.name), Some(project_dye(&p.id)), repo)
    } else if let Some(key) = &c.project {
        (project_monogram(key), Some(project_dye(key)), format!("@{key}"))
    } else {
        ("—".to_owned(), None, "No project".to_owned())
    };
    let time = app.clock().brief(c.updated);
    let mut row1: Vec<Element<Msg>> = vec![hanko_badge(monogram, dye, selected)];
    if c.pinned {
        row1.push(icon(Icon::Pin).size(11.0).role(quiet).into());
    }
    if voice_target {
        row1.push(icon(Icon::Mic).size(11.0).role(accent).into());
    }
    row1.push(text(repo_label.clone()).size(11.0).weight(500.0).role(quiet).width(Fill).into());
    if let Some(hit) = search_hit
        && hit.total_hits > 0
    {
        let badge_role = if selected { Role::OnSelection } else { Role::Warning };
        let count_text = if hit.total_hits == 1 { "1 hit".to_owned() } else { format!("{} hits", hit.total_hits) };
        row1.push(text(count_text).mono().size(10.0).weight(600.0).role(badge_role).into());
    }
    if c.has_draft() && !unsent {
        row1.push(
            row![icon(Icon::Pencil).size(10.5).role(accent), text("Draft").size(11.0).weight(600.0).role(accent)]
                .align(Align::Center)
                .spacing(3.0)
                .into(),
        );
    }
    row1.push(text(time).mono().size(10.5).role(quiet).into());

    // Row 2: Waiting/Working square mark + uncluttered session title + unread dot.
    let mut row2: Vec<Element<Msg>> = Vec::new();
    if waits || working {
        let mark_role = if selected {
            Role::OnSelection
        } else if waits {
            Role::Focus
        } else {
            Role::Accent
        };
        row2.push(
            canvas(mark_role, |canvas, rect, &role, theme| {
                canvas.fill_rect(rect, theme.role(role));
            })
            .width(6.0)
            .height(6.0)
            .into(),
        );
    }
    row2.push(
        text(title)
            .size(13.0)
            .weight(if selected || c.unseen_reply { 600.0 } else { 450.0 })
            .role(normal)
            .width(Fill)
            .into(),
    );
    if c.unseen_reply {
        row2.push(icon(Icon::Dot).size(14.0).role(accent).into());
    }

    // Row 3: Machine badge on left + clickable Git PR/issue (or branch) + provider brand mark on right.
    let pr = c.effective_pr(project);
    let issue = app.effective_issue(c, project, pr.as_ref());
    let pr_action = pr.as_ref().and_then(|p| app.pr_click_action(c, project, p));
    let issue_action = issue.as_ref().and_then(|i| app.issue_click_action(c, project, i));
    let branch = (!c.is_remote())
        .then(|| project.and_then(|p| p.paths.first()).and_then(|r| r.git_branch.as_deref()))
        .flatten();
    let model_choice = c.latest_model();
    let model_text = if let Some(choice) = model_choice {
        Some(app.models.choice_name(choice))
    } else {
        c.remote.as_ref().and_then(|r| r.model_label.clone())
    };
    let mut tip_parts = Vec::new();
    if project.is_some() || c.project.is_some() {
        tip_parts.push(repo_label);
    }
    if let Some(pr) = &pr {
        let state = match pr.state {
            PrState::Open => "open",
            PrState::Merged => "merged",
            PrState::Draft => "draft",
            PrState::Closed => "closed",
        };
        tip_parts.push(format!("PR #{} ({state})", pr.number));
    }
    if let Some(issue) = &issue {
        let state = match issue.state {
            IssueState::Open => "open",
            IssueState::Closed => "closed",
        };
        tip_parts.push(format!("Issue #{} ({state})", issue.number));
    }
    if pr.is_none() && issue.is_none()
        && let Some(br) = branch
    {
        tip_parts.push(br.to_owned());
    }
    if let Some(choice) = model_choice {
        tip_parts.push(app.models.choice_label(choice));
    } else if let Some(model) = &model_text {
        tip_parts.push(model.clone());
    }
    if !tip_parts.is_empty() {
        tip.push_str(&format!("\n{}", tip_parts.join(" · ")));
    }

    let machine_short = super::conversation::compact_name(machine_full, 16);
    let row3_left: Element<Msg> = row![
        icon(machine_icon).size(11.0).role(machine_role),
        text(machine_short)
            .size(11.0)
            .weight(if c.is_remote() { 550.0 } else { 450.0 })
            .role(machine_role)
            .width(Fill),
    ]
    .align(Align::Center)
    .spacing(4.0)
    .width(Fill)
    .into();

    let mut row3_right: Vec<Element<Msg>> = Vec::new();
    if let Some(pr) = &pr {
        let (glyph, pr_role, state_label) = match pr.state {
            PrState::Open => (Icon::GitPullRequest, if selected { Role::OnSelection } else { Role::Success }, "open"),
            PrState::Merged => (Icon::GitMerge, if selected { Role::OnSelection } else { Role::Violet }, "merged"),
            PrState::Draft => (Icon::GitPullRequest, quiet, "draft"),
            PrState::Closed => (Icon::GitPullRequest, quiet, "closed"),
        };
        let badge_row: Element<Msg> = row![
            icon(glyph).size(11.0).role(pr_role),
            text(pr.number.to_string()).mono().size(10.5).weight(550.0).role(pr_role),
        ]
        .align(Align::Center)
        .spacing(3.0)
        .into();
        if let Some(msg) = pr_action.clone() {
            let label = format!("Open PR #{} ({state_label})", pr.number);
            row3_right.push(link_badge(badge_row, msg, label, selected, format!("thread-pr-{}", c.id.0)));
        } else {
            row3_right.push(badge_row);
        }
    }
    if let Some(issue) = &issue {
        let (glyph, issue_role, state_label) = match issue.state {
            IssueState::Open => (Icon::CircleDot, if selected { Role::OnSelection } else { Role::Success }, "open"),
            IssueState::Closed => (Icon::CircleCheck, if selected { Role::OnSelection } else { Role::Violet }, "closed"),
        };
        let badge_row: Element<Msg> = row![
            icon(glyph).size(11.0).role(issue_role),
            text(issue.number.to_string()).mono().size(10.5).weight(550.0).role(issue_role),
        ]
        .align(Align::Center)
        .spacing(3.0)
        .into();
        if let Some(msg) = issue_action.clone() {
            let label = format!("Open issue #{} ({state_label})", issue.number);
            row3_right.push(link_badge(badge_row, msg, label, selected, format!("thread-issue-{}", c.id.0)));
        } else {
            row3_right.push(badge_row);
        }
    }
    if pr.is_none() && issue.is_none()
        && let Some(br) = branch
    {
        let short_br = super::conversation::compact_name(br, 14);
        row3_right.push(
            row![icon(Icon::GitBranch).size(11.0).role(quiet), text(short_br).mono().size(10.5).role(quiet)]
                .align(Align::Center)
                .spacing(3.0)
                .into(),
        );
    }
    if let Some(choice) = model_choice {
        let brand = super::brand_icons::Brand::from_choice(Some(choice));
        row3_right.push(super::brand_icons::brand_icon_inline(brand, 13.0, selected));
    } else if model_text.is_some() {
        row3_right.push(super::brand_icons::brand_icon_inline(super::brand_icons::Brand::Local, 13.0, selected));
    }

    let mut row3: Vec<Element<Msg>> = vec![row3_left];
    if !row3_right.is_empty() {
        row3.push(row_of(row3_right).align(Align::Center).spacing(7.0).into());
    }

    let mut rows_col: Vec<Element<Msg>> = vec![
        row_of(row1).align(Align::Center).spacing(5.0).width(Fill).into(),
        row_of(row2).align(Align::Center).spacing(5.0).width(Fill).into(),
    ];
    if let Some(hit) = search_hit
        && !hit.snippet.is_empty()
        && hit.snippet_match.start < hit.snippet_match.end
    {
        rows_col.push(
            container(super::search::highlighted_snippet(&hit.snippet, hit.snippet_match.clone(), 11.0, selected))
                .padding([1.0, 0.0, 1.0, 0.0])
                .width(Fill)
                .into(),
        );
    }
    rows_col.push(row_of(row3).align(Align::Center).spacing(6.0).width(Fill).into());

    let body = column_of(rows_col).padding([6.0, 9.0, 6.0, 9.0]).spacing(2.5).width(Fill);
    let click_msg = if search_hit.is_some() {
        Msg::SidebarOpenSearchHit(c.id)
    } else {
        Msg::Show(Page::Conversation(c.id))
    };
    let can_complete = !c.completed
        && !c.is_busy()
        && !waits
        && match &c.remote {
            Some(r) => r.session_id.is_some(),
            None => !c.is_empty(),
        };
    let body: Element<Msg> =
        if can_complete { over_on_hover(body, complete_tick(c.id, selected)).width(Fill) } else { body.into() };
    let item = action(body, click_msg, tip, selected, None).id(format!("thread-{}", c.id.0));
    if unsent {
        let menu = Menu::new("Draft").item(MenuItem::new("Discard Draft", Msg::DiscardDraft(c.id)));
        context_menu(item, menu).width(Fill).into()
    } else if c.remote.as_ref().is_some_and(|r| r.session_id.is_none()) {
        item.into()
    } else {
        let mut menu = Menu::new("Conversation");
        let has_link_menu = (pr.is_some() && pr_action.is_some()) || (issue.is_some() && issue_action.is_some());
        if let (Some(pr), Some(msg)) = (&pr, pr_action) {
            menu = menu.item(MenuItem::new(format!("Open PR #{}", pr.number), msg));
        }
        if let (Some(issue), Some(msg)) = (&issue, issue_action) {
            menu = menu.item(MenuItem::new(format!("Open issue #{}", issue.number), msg));
        }
        if has_link_menu {
            menu = menu.separator();
        }
        if c.pinned {
            menu = menu.item(MenuItem::new("Unpin", Msg::SetPinned(c.id, false)));
        } else if !c.completed {
            menu = menu.item(MenuItem::new("Pin to top", Msg::SetPinned(c.id, true)));
        }
        if c.completed {
            menu = menu.item(MenuItem::new("Reopen", Msg::SetCompleted(c.id, false)));
        } else if !c.is_busy() && !c.needs_you() {
            menu = menu.item(MenuItem::new("Mark completed", Msg::SetCompleted(c.id, true)));
        }
        menu = menu.separator().item(MenuItem::new("Rename…", Msg::Rename(c.id)));
        if !c.is_remote() {
            menu = menu.item(MenuItem::new("Regenerate title", Msg::RegenerateTitle(c.id)));
        }
        context_menu(item, menu).width(Fill).into()
    }
}

/// Moves a conversation to Completed from its row, over the end of its title
/// while the pointer is there.
fn complete_tick(id: ConvId, selected: bool) -> Element<Msg> {
    let back = canvas(selected, |canvas, rect, &selected, theme| {
        canvas.fill_rect(rect, if selected { theme.selection() } else { theme.hover(theme.sunk()) });
    })
    .width(30.0)
    .height(22.0);
    let glyph = icon(Icon::CircleCheck).size(15.0).role(if selected { Role::OnSelection } else { Role::Text2 });
    let tick = link_badge(
        glyph.into(),
        Msg::SetCompleted(id, true),
        "Mark completed".to_owned(),
        selected,
        format!("thread-complete-{}", id.0),
    );
    stack_of(vec![back.into(), container(tick).center().width(30.0).height(22.0).into()]).width(30.0).height(22.0).into()
}

struct LinkBadge {
    message: MsgFn,
    label: String,
    selected: bool,
}

fn link_badge(body: Element<Msg>, msg: Msg, label: String, selected: bool, id: String) -> Element<Msg> {
    let widget = LinkBadge { message: MsgFn::new(msg), label: label.clone(), selected };
    tooltip(Element::new(widget, vec![body]).id(id), label)
}

impl LinkBadge {
    fn face(&self, size: Size) -> Rect {
        Rect::new(-3.5, -1.5, size.width + 3.5, size.height + 1.5)
    }
}

impl Widget for LinkBadge {
    fn name(&self) -> &'static str {
        "sidebar-link-badge"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = cx.layout_child(0, bc);
        cx.place_child(0, Point::ZERO);
        bc.constrain(s)
    }

    fn overflow(&self) -> f64 {
        4.0
    }

    fn hit(&self) -> bool {
        true
    }

    fn cursor(&self) -> Option<Cursor> {
        Some(Cursor::Pointer)
    }

    fn focusable(&self) -> Focusable {
        Focusable::Tab
    }

    fn focus_ring(&self) -> FocusRing {
        FocusRing::Never
    }

    fn paint(&self, cx: &mut PaintCx) {
        let t = cx.theme();
        let pill = RoundedRect::from_rect(self.face(cx.size()), 3.0);
        if cx.is_pressed() {
            let fill = if self.selected {
                t.role(Role::OnSelection).with_alpha(0.28)
            } else {
                t.selection().with_alpha(0.24)
            };
            cx.canvas.fill(&pill, fill);
        } else if cx.is_hovered() {
            let fill = if self.selected {
                t.role(Role::OnSelection).with_alpha(0.18)
            } else {
                t.selection().with_alpha(0.14)
            };
            cx.canvas.fill(&pill, fill);
        }
    }

    fn paint_over(&self, cx: &mut PaintCx) {
        if cx.focus_visible() {
            let ring = if self.selected { cx.theme().role(Role::OnSelection) } else { cx.theme().focus() };
            draw::border(cx.canvas, self.face(cx.size()), ring, 1.5);
        }
    }

    fn hash(&self, h: &mut PaintHasher) {
        h.add(&self.selected);
    }

    fn event(&mut self, cx: &mut EventCx, event: &Event) -> Status {
        match event {
            Event::PointerDown { button: PointerButton::Left, .. } => {
                cx.invalidate();
                Status::Handled
            }
            Event::PointerUp { pos, button: PointerButton::Left, .. } => {
                cx.invalidate();
                if self.face(cx.size()).contains(*pos) {
                    cx.emit(&self.message);
                }
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn activate(&mut self, cx: &mut EventCx) -> bool {
        cx.emit(&self.message);
        true
    }

    fn semantics(&self) -> Option<Semantics> {
        Some(Semantics {
            role: SemanticRole::Button,
            label: Some(self.label.clone()),
            actions: vec![SemanticAction::Click, SemanticAction::Focus],
            ..Default::default()
        })
    }
}

// Like the kit's sidebar_item, with a composed two-line child and disclosure semantics.
struct Action {
    message: MsgFn,
    label: String,
    selected: bool,
    expanded: Option<bool>,
}

fn action(body: Element<Msg>, msg: Msg, label: String, selected: bool, expanded: Option<bool>) -> Element<Msg> {
    let widget = Action { message: MsgFn::new(msg), label: label.clone(), selected, expanded };
    tooltip(Element::new(widget, vec![body]).width(Fill), label).width(Fill)
}

impl Widget for Action {
    fn name(&self) -> &'static str {
        "thread-action"
    }
    fn hit(&self) -> bool {
        true
    }
    fn focusable(&self) -> Focusable {
        Focusable::Tab
    }
    fn paint(&self, cx: &mut PaintCx) {
        let t = cx.theme();
        if self.selected {
            cx.canvas.fill_rect(cx.bounds(), t.selection());
        } else if cx.is_hovered() {
            cx.canvas.fill_rect(cx.bounds(), t.hover(t.sunk()));
        }
    }
    fn hash(&self, h: &mut PaintHasher) {
        h.add(&(self.selected, self.expanded));
    }
    fn event(&mut self, cx: &mut EventCx, event: &Event) -> Status {
        if matches!(event, Event::PointerDown { button: PointerButton::Left, .. }) {
            cx.emit(&self.message);
            Status::Handled
        } else {
            Status::Ignored
        }
    }
    fn activate(&mut self, cx: &mut EventCx) -> bool {
        cx.emit(&self.message);
        true
    }
    fn semantics(&self) -> Option<Semantics> {
        Some(Semantics {
            role: if self.expanded.is_some() { SemanticRole::Button } else { SemanticRole::Tab },
            label: Some(self.label.clone()),
            selected: self.expanded.is_none().then_some(self.selected),
            expanded: self.expanded,
            actions: vec![SemanticAction::Click],
            ..Default::default()
        })
    }
}

struct FilterChip {
    message: MsgFn,
    label: String,
    selected: bool,
}

impl Widget for FilterChip {
    fn name(&self) -> &'static str {
        "sidebar-filter-chip"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let s = cx.layout_child(0, bc);
        cx.place_child(0, Point::ZERO);
        bc.constrain(s)
    }

    fn hit(&self) -> bool {
        true
    }

    fn cursor(&self) -> Option<Cursor> {
        Some(Cursor::Pointer)
    }

    fn focusable(&self) -> Focusable {
        Focusable::Tab
    }

    fn focus_ring(&self) -> FocusRing {
        FocusRing::Never
    }

    fn paint(&self, cx: &mut PaintCx) {
        let t = cx.theme();
        let r = cx.bounds();
        if self.selected {
            cx.canvas.fill_rect(r, t.selection());
        } else if cx.is_pressed() {
            cx.canvas.fill_rect(r, t.sunk());
            draw::border(cx.canvas, r, t.line2(), 1.0);
        } else if cx.is_hovered() {
            cx.canvas.fill_rect(r, t.hover(t.surface()));
            draw::border(cx.canvas, r, t.line2(), 1.0);
        } else {
            cx.canvas.fill_rect(r, t.surface());
            draw::border(cx.canvas, r, t.line(), 1.0);
        }
    }

    fn paint_over(&self, cx: &mut PaintCx) {
        if cx.focus_visible() {
            draw::border(cx.canvas, cx.bounds(), cx.theme().focus(), 2.0);
        }
    }

    fn hash(&self, h: &mut PaintHasher) {
        h.add(&self.selected);
    }

    fn event(&mut self, cx: &mut EventCx, event: &Event) -> Status {
        match event {
            Event::PointerDown { button: PointerButton::Left, .. } => {
                cx.invalidate();
                Status::Handled
            }
            Event::PointerUp { pos, button: PointerButton::Left, .. } => {
                cx.invalidate();
                if cx.bounds().contains(*pos) {
                    cx.emit(&self.message);
                }
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn activate(&mut self, cx: &mut EventCx) -> bool {
        cx.emit(&self.message);
        true
    }

    fn semantics(&self) -> Option<Semantics> {
        Some(Semantics {
            role: SemanticRole::Button,
            label: Some(self.label.clone()),
            selected: Some(self.selected),
            actions: vec![SemanticAction::Click, SemanticAction::Focus],
            ..Default::default()
        })
    }
}
