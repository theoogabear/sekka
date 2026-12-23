//! A conversation: its first page (a greeting on a piece of cloth, the
//! composer, things to ask) until something is sent, then its transcript
//! with the composer under it.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use aizome_kit::prelude::*;
use aizome_kit::widgets::layout::{column as column_of, row as row_of, stack as stack_of};
use aizome_kit::{column, row};

use super::cards;
use super::models::tag;
use super::projects::{compact_path, selector_trigger};
use super::{note, READING};
use crate::app::{ComposerMenu, ConvId, Conversation, ModelState, Msg, ProjectPickerTarget, Tasuke, WorktreePopoverState};
use crate::attachments::{self, Attachment};
use crate::fold::{self, Row};
use crate::markdown::view::{self as md, Look};
use crate::search::ActiveHighlights;
use crate::thumb::Thumb;
use crate::transcript::Body;
use crate::widgets::composer::{composer, paste_catch};
use crate::widgets::follow::{JumpAnchor, follow_scroll, jump_column};
use crate::widgets::prose::prose;

/// Answers' text size.
pub(crate) const ANSWER: f64 = 14.0;

pub(crate) fn look<'a>(app: &'a Tasuke, role: Role, size: f64) -> Look<'a, Msg> {
    Look {
        size,
        open: Rc::new(Msg::OpenLink),
        copy: Rc::new(Msg::Copy),
        image: Rc::new(move |path, alt, url| markdown_image(app, path, alt, url)),
        role,
    }
}

/// An inline local photo inside an assistant's Markdown answer.
fn markdown_image(app: &Tasuke, path: &Path, alt: &str, url: &str) -> Element<Msg> {
    let open_url = if url.starts_with("file://") { url.to_owned() } else { format!("file://{}", path.display()) };
    let path_str = path.display().to_string();
    let label = if !alt.trim().is_empty() {
        alt.trim().to_owned()
    } else {
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| url.to_owned())
    };
    let preview: Element<Msg> = match app.thumb(path) {
        Some(Thumb::Ready(img)) => {
            let s = img.size();
            let scale = (360.0 / s.height.max(1.0)).min(1.0);
            let w = (s.width * scale).max(24.0).round();
            let h = (s.height * scale).max(24.0).round();
            let framed = container(image(img.clone()).width(w).height(h)).border(Edge::Line).padding(1.0);
            let menu = Menu::new("Image")
                .item(MenuItem::new("Copy Image", Msg::CopyImage(path.to_path_buf())))
                .item(MenuItem::new("Copy File", Msg::CopyFile(path.to_path_buf())))
                .item(MenuItem::new("Copy Path", Msg::Copy(path_str)))
                .separator()
                .item(MenuItem::new("Open", Msg::OpenLink(open_url.clone())));
            let clickable = mouse_area(framed)
                .on_press(Msg::OpenLink(open_url))
                .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
                .tooltip(format!("{label} (click to open · right-click to copy)"));
            return context_menu(clickable, menu).into();
        }
        Some(Thumb::Missing(_)) => container(
            row![
                icon(Icon::FileImage).size(14.0).role(Role::Accent),
                text(compact_name(&label, 48)).size(12.5).role(Role::Accent),
            ]
            .spacing(6.0)
            .align(Align::Center),
        )
        .padding([5.0, 10.0])
        .fill(Tone::Sunk)
        .border(Edge::Line)
        .into(),
        _ => container(
            row![
                icon(Icon::FileImage).size(14.0).role(Role::Text3),
                text(format!("Loading {}…", compact_name(&label, 40))).size(12.0).role(Role::Text3),
            ]
            .spacing(6.0)
            .align(Align::Center),
        )
        .padding([5.0, 10.0])
        .fill(Tone::Sunk)
        .border(Edge::Line)
        .into(),
    };
    let menu = Menu::new("Image")
        .item(MenuItem::new("Copy Path", Msg::Copy(path_str)))
        .item(MenuItem::new("Open", Msg::OpenLink(open_url.clone())));
    let clickable = mouse_area(preview)
        .on_press(Msg::OpenLink(open_url))
        .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
        .tooltip(path.display().to_string());
    context_menu(clickable, menu).into()
}

pub fn view(app: &Tasuke, c: &Conversation) -> Element<Msg> {
    let id = c.id;
    let hl = (!c.is_empty()).then(|| ActiveHighlights::build(c, &app.transcript_find)).flatten();
    let body = if c.is_empty() { home(app, c) } else { transcript(app, c, hl.as_ref()) };
    let mut parts: Vec<Element<Msg>> = vec![header(app, c)];
    if app.transcript_find.open && !c.is_empty() {
        parts.push(super::search::find_bar(app, c, hl.as_ref()));
    }
    parts.push(container(body).width(Fill).height(Fill).into());
    parts.push(composer_bar(app, c));
    let content = column_of(parts).width(Fill).height(Fill);
    let droppable = mouse_area(content).on_drop(move |d| Msg::Drop(id, d)).width(Fill).height(Fill);
    paste_catch(droppable, move |plain| Msg::Paste(id, plain))
}

fn header(app: &Tasuke, c: &Conversation) -> Element<Msg> {
    let id = c.id;
    if let Some(r) = &c.remote {
        let mut badge = button(compact_name(&r.machine, 20))
            .icon(Icon::Server)
            .compact()
            .on_press(Msg::MachinePickerOpen(id))
            .tooltip(format!("Runs on {} ({}). Switch or manage machines…", r.machine, r.address))
            .id("machine-target-badge");
        if r.disconnected {
            badge = badge.destructive();
        }
        let target_control: Element<Msg> = badge.into();
        let title = if c.is_empty() {
            format!("New conversation on {}", r.machine)
        } else {
            c.title.clone()
        };
        let mut sub = vec![r.address.clone()];
        if let Some(model) = &r.model_label {
            sub.push(model.clone());
        }
        if r.disconnected {
            sub.push("disconnected".into());
        }
        let sub_role = if r.disconnected { Role::Warning } else { Role::Text3 };
        let details = column![
            text(title.clone()).size(13.5).weight(600.0).width(Fill),
            text(sub.join(" · ")).size(11.5).role(sub_role).width(Fill),
        ]
        .width(Fill)
        .spacing(1.0);
        let mut items: Vec<Element<Msg>> = vec![
            target_control,
            tooltip(details, format!("{title}\n{} · {}", r.machine, r.address)).width(Fill),
        ];
        if let Some(pid) = &c.project {
            items.push(tag(&format!("@{pid}"), Role::Text3));
        }
        return column![
            container(row_of(items).spacing(8.0).align(Align::Center).width(Fill))
                .padding([7.0, 20.0])
                .fill(Tone::Chrome)
                .width(Fill),
            divider().edge(Edge::Line),
        ]
        .width(Fill)
        .into();
    }
    let voice = voice_target_control(app, c);
    let target = ProjectPickerTarget::Conversation(id);
    let open = app.project_picker.as_ref().is_some_and(|p| p.target == target);
    let active_proj = c.project.as_deref().and_then(|pid| app.projects.iter().find(|p| p.id == pid));
    let has_git_root = active_proj
        .and_then(|p| p.paths.first())
        .is_some_and(|f| f.exists && f.git_branch.is_some());
    let label = match active_proj {
        Some(p) => p.name.clone(),
        None => match &c.project {
            Some(pid) => format!("@{pid}"),
            None => "No project".to_owned(),
        },
    };
    let mut items: Vec<Element<Msg>> = vec![selector_trigger(
        &compact_name(&label, if voice.is_some() { 16 } else { 23 }),
        c.project.is_some(),
        open,
        Msg::ProjectPickerOpen(target),
        "project-selector-trigger",
    )];
    if c.is_empty() && has_git_root && c.worktree.is_none() {
        let local_btn = button("Local")
            .compact()
            .plain()
            .selected(!c.pending_worktree)
            .enabled(!c.is_busy())
            .on_press(Msg::SetPendingWorktree(id, false))
            .tooltip("Run directly in the project's workspace root")
            .id("wt-mode-local");
        let wt_btn = button("Worktree")
            .icon(Icon::GitBranch)
            .compact()
            .plain()
            .selected(c.pending_worktree)
            .enabled(!c.is_busy())
            .on_press(Msg::SetPendingWorktree(id, true))
            .tooltip("Create a dedicated git worktree on first message")
            .id("wt-mode-worktree");
        items.push(
            container(row![local_btn, wt_btn].spacing(2.0).align(Align::Center))
                .padding([1.0, 2.0])
                .border(Edge::Line)
                .into(),
        );
    }
    let title = if c.is_empty() { "New conversation" } else { &c.title };
    let mut details = vec![text(title.to_owned()).size(13.5).weight(600.0).width(Fill).into()];
    let mut tip = title.to_owned();
    if let Some(wt) = &c.worktree {
        let proj_name = active_proj.map(|p| p.name.as_str()).unwrap_or("project");
        let sub = format!("⎇ {} · worktree of {}", wt.branch, proj_name);
        tip.push_str(&format!("\nWorktree: {}", wt.path.display()));
        if let Some(base) = &wt.base_branch {
            tip.push_str(&format!("\nBase: {base}"));
        }
        if let Some(proj) = active_proj {
            super::projects::append_roots(&mut tip, proj);
        }
        details.push(text(sub).size(11.5).role(Role::Accent).width(Fill).into());
    } else if let Some(proj) = active_proj
        && let Some(first) = proj.paths.first()
    {
        if !first.exists {
            let sub = format!("Workspace root missing · {}", compact_path(&first.path, 36));
            super::projects::append_roots(&mut tip, proj);
            details.push(text(sub).size(11.5).role(Role::Warning).width(Fill).into());
        } else {
            let mut path = compact_path(&first.path, 42);
            if let Some(branch) = &first.git_branch {
                path.push_str(&format!(" · {branch}"));
            }
            if proj.paths.len() > 1 {
                path.push_str(&format!(" +{} tracked", proj.paths.len() - 1));
            }
            super::projects::append_roots(&mut tip, proj);
            details.push(text(path).size(11.5).role(Role::Text3).width(Fill).into());
        }
    }
    items.push(tooltip(column_of(details).width(Fill).spacing(1.0), tip).width(Fill));
    let mut actions: Vec<Element<Msg>> = Vec::new();
    if !c.is_empty() && app.checkout(id).is_some() {
        actions.push(
            icon_button(Icon::FileDiff)
                .compact()
                .on_press(Msg::ChangesOpen(id))
                .id("review-changes-btn")
                .label("Review changes")
                .tooltip("Review changes (❖⇧D)")
                .into(),
        );
    }
    if !c.is_empty() && (c.worktree.is_some() || has_git_root) {
        let wt_open = app.worktree_popover.as_ref().is_some_and(|p| p.conv_id == id);
        let tip_label = if c.worktree.is_some() {
            "Worktree options…"
        } else if c.is_busy() {
            "Wait for the current turn to finish before moving to a worktree"
        } else {
            "Move to worktree…"
        };
        actions.push(
            icon_button(Icon::GitBranch)
                .compact()
                .selected(c.worktree.is_some() || wt_open)
                .enabled(c.worktree.is_some() || !c.is_busy())
                .on_press(Msg::WorktreePopoverOpen(id))
                .id("worktree-actions-btn")
                .label(tip_label)
                .tooltip(tip_label)
                .into(),
        );
    }
    if !c.is_empty() {
        if !c.completed {
            let pin_label = if c.pinned { "Unpin conversation" } else { "Pin conversation to top" };
            actions.push(
                icon_button(Icon::Pin)
                    .compact()
                    .selected(c.pinned)
                    .on_press(Msg::SetPinned(id, !c.pinned))
                    .id("pin-thread")
                    .label(pin_label)
                    .tooltip(pin_label)
                    .into(),
            );
        }
        if c.completed {
            actions.push(
                button("Completed")
                    .icon(Icon::CircleCheck)
                    .compact()
                    .on_press(Msg::SetCompleted(id, false))
                    .id("reopen-thread")
                    .tooltip("Completed · click to move back to active")
                    .into(),
            );
        } else if !c.is_busy() && !c.needs_you() {
            actions.push(
                icon_button(Icon::CircleCheck)
                    .compact()
                    .on_press(Msg::SetCompleted(id, true))
                    .id("complete-thread")
                    .label("Mark completed")
                    .tooltip("Mark completed")
                    .into(),
            );
        }
        actions.push(
            icon_button(Icon::Pencil)
                .compact()
                .on_press(Msg::Rename(id))
                .id("rename-thread")
                .label("Rename conversation")
                .tooltip("Rename conversation")
                .into(),
        );
    }
    let voice_shown = app.voice.daemon_running || app.voice.voice_session.is_some();
    if let Some(git_btn) = super::git_rail::header_toggle(app, c, active_proj, voice_shown) {
        if !voice_shown && active_proj.is_some_and(|p| app.git_rail.repo_for_project(p).is_some()) {
            actions.push(container(git_btn).padding([0.0, 0.0, 0.0, 4.0]).into());
        } else {
            actions.push(git_btn);
        }
        items.push(row_of(actions).spacing(2.0).align(Align::Center).into());
    } else {
        items.extend(actions);
    }
    items.extend(voice);
    let mut header_rows: Vec<Element<Msg>> = vec![
        container(row_of(items).spacing(8.0).align(Align::Center).width(Fill))
            .padding([7.0, 20.0])
            .fill(Tone::Chrome)
            .width(Fill)
            .into(),
    ];
    if c.is_empty() && has_git_root && c.pending_worktree && c.worktree.is_none() {
        let base_hint = active_proj
            .map(|p| app.default_base_branch_for_project(&p.id))
            .unwrap_or_else(|| "main".to_owned());
        header_rows.push(
            container(
                row![
                    icon(Icon::GitBranch).size(13.0).role(Role::Accent),
                    text("Branch").size(11.5).role(Role::Text2),
                    text_field(&c.pending_worktree_branch)
                        .placeholder("tasuke/<auto>")
                        .on_change(move |v| Msg::PendingWorktreeBranch(id, v))
                        .width(190.0)
                        .id("pending-wt-branch"),
                    text("Base").size(11.5).role(Role::Text2),
                    text_field(&c.pending_worktree_base)
                        .placeholder(base_hint.as_str())
                        .on_change(move |v| Msg::PendingWorktreeBase(id, v))
                        .width(130.0)
                        .id("pending-wt-base"),
                    text("Created when you send").size(11.0).role(Role::Text3).width(Fill),
                ]
                .spacing(8.0)
                .align(Align::Center)
                .width(Fill),
            )
            .padding([5.0, 20.0])
            .fill(Tone::Sunk)
            .width(Fill)
            .into(),
        );
    }
    header_rows.push(divider().edge(Edge::Line).into());
    column_of(header_rows)
    .width(Fill)
    .into()
}

/// What a suggestion is: the kind of help it shows.
struct Suggestion {
    icon: Icon,
    text: &'static str,
    kind: &'static str,
}

static SUGGESTIONS: [Suggestion; 6] = [
    Suggestion { icon: Icon::Activity, text: "Give my computer a check-up", kind: "Check-up" },
    Suggestion { icon: Icon::HardDrive, text: "Why is my disk filling up?", kind: "Find a problem" },
    Suggestion { icon: Icon::Sun, text: "Switch to the Day theme", kind: "Do it for me" },
    Suggestion { icon: Icon::ScreenShare, text: "How do I share my screen?", kind: "How to" },
    Suggestion { icon: Icon::Volume2, text: "My sound stopped working", kind: "Fix a problem" },
    Suggestion { icon: Icon::MessageSquare, text: "What's a swap file?", kind: "Just ask" },
];

static PROJECT_SUGGESTIONS: [Suggestion; 6] = [
    Suggestion { icon: Icon::FolderOpen, text: "Walk me through this project's layout", kind: "Explore" },
    Suggestion { icon: Icon::GitBranch, text: "Summarize recent changes and open branches", kind: "Git status" },
    Suggestion { icon: Icon::ListChecks, text: "Run the test suite and report any failures", kind: "Tests" },
    Suggestion { icon: Icon::Wrench, text: "Review my uncommitted changes for bugs", kind: "Code review" },
    Suggestion { icon: Icon::CircleAlert, text: "Find TODOs and rough edges worth cleaning up", kind: "Find issues" },
    Suggestion { icon: Icon::FileText, text: "Help me plan a new feature in this project", kind: "Plan" },
];

static REMOTE_SUGGESTIONS: [Suggestion; 4] = [
    Suggestion { icon: Icon::Activity, text: "Check system load, memory, and thermals", kind: "Check-up" },
    Suggestion { icon: Icon::HardDrive, text: "Why is the disk filling up?", kind: "Find a problem" },
    Suggestion { icon: Icon::Server, text: "Check failing systemd units", kind: "Services" },
    Suggestion { icon: Icon::Terminal, text: "Show recent system errors in the journal", kind: "Logs" },
];

fn suggestion(id: ConvId, s: &'static Suggestion, hovered: bool) -> Element<Msg> {
    let card = container(
        row![
            icon(s.icon).size(16.0).role(Role::Accent),
            column![text(s.text).size(13.5), text(s.kind).size(11.0).role(Role::Text3)].spacing(2.0).width(Fill),
        ]
        .spacing(12.0),
    )
    .padding([10.0, 14.0])
    .fill(if hovered { Tone::Raised } else { Tone::Chrome })
    .border(if hovered { Edge::Line2 } else { Edge::Color(Color::TRANSPARENT) })
    .width(Fill);
    let which = s.text;
    mouse_area(card)
        .on_press(Msg::Suggest(id, s.text.to_owned()))
        .on_hover(move |inside| Msg::Hover(inside.then_some(which)))
        .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
        .width(Fill)
        .key(s.text)
        .into()
}

/// The model as a line: "Gemma 4 31B runs on this computer · asleep".
fn model_line(app: &Tasuke) -> Element<Msg> {
    let (glyph, role) = state_glyph(app.chip.state);
    let name = &app.chip.name;
    let words = match app.chip.state {
        _ if name.is_empty() => "No model is downloaded yet. Choose one in Models.".to_owned(),
        ModelState::Ready => format!("{name} is ready, here on this computer."),
        ModelState::Asleep => format!("{name} is asleep here on this computer. It wakes when you send something."),
        ModelState::Loading => format!("{name} is waking up…"),
        ModelState::Missing => format!("{name} isn't downloaded yet. Models has it."),
        ModelState::Off => {
            format!("{name} is here, but the model server isn't running. It starts when you send something.")
        }
        ModelState::Failed => format!("{name} couldn't be loaded last time. Models says more."),
        ModelState::Cloud(p) => format!("{name} runs in {}'s cloud, through your account.", p.company()),
        ModelState::NoAccount(p) => {
            format!("{name} needs your {} account, which isn't connected. Models connects it.", p.company())
        }
        ModelState::Peer => match app.models.peer_host.as_deref() {
            Some(host) => format!("{name} runs on {host}'s GPU over your tailnet. Files and tools stay on this computer."),
            None => format!("{name} runs on a peer GPU over your tailnet. Files and tools stay on this computer."),
        },
    };
    row![icon(glyph).size(13.0).role(role), text(words).size(12.0).role(Role::Text3)].spacing(6.0).into()
}

fn active_project_name<'a>(app: &'a Tasuke, c: &'a Conversation) -> Option<&'a str> {
    let pid = c.project.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
    app.projects
        .iter()
        .find(|p| p.id == pid)
        .map(|p| p.name.trim())
        .filter(|name| !name.is_empty())
        .or(Some(pid))
}

fn home_greeting(base_greeting: &str, project_name: Option<&str>) -> String {
    match project_name {
        Some(name) => format!("{base_greeting}, what do you want to build in {name}?"),
        None => format!("{base_greeting}."),
    }
}

fn home_intro(act: bool, mode: tasuke_models::PermissionMode, project_name: Option<&str>) -> String {
    match project_name {
        Some(name) => {
            if !act {
                format!(
                    "Ask about {name}. Look only is on, so I'll only look around and explain without changing anything."
                )
            } else {
                match mode {
                    tasuke_models::PermissionMode::Manual => format!(
                        "Work on {name}, or ask about the codebase. I look around freely, and change nothing until you say Run."
                    ),
                    tasuke_models::PermissionMode::Auto => format!(
                        "Work on {name}, or ask about the codebase. Auto is on: I'll handle edits and safe commands automatically, while irreversible and administrator actions still ask."
                    ),
                    tasuke_models::PermissionMode::Bypass => format!(
                        "Work on {name}, or ask about the codebase. Bypass permissions is on: user-level actions run without asking, while administrator prompts and hard safety limits still apply."
                    ),
                }
            }
        }
        None => {
            if !act {
                "Ask about your computer. Look only is on, so I'll only look around and explain without changing anything."
            } else {
                match mode {
                    tasuke_models::PermissionMode::Manual => {
                        "Ask about your computer, or ask me to do something. I look around freely, and change nothing until you say Run."
                    }
                    tasuke_models::PermissionMode::Auto => {
                        "Ask about your computer, or ask me to do something. Auto is on: I'll handle edits and safe commands automatically, while irreversible and administrator actions still ask."
                    }
                    tasuke_models::PermissionMode::Bypass => {
                        "Ask about your computer, or ask me to do something. Bypass permissions is on: user-level actions run without asking, while administrator prompts and hard safety limits still apply."
                    }
                }
            }
            .to_owned()
        }
    }
}

fn home_suggestions(project_name: Option<&str>) -> &'static [Suggestion] {
    if project_name.is_some() { &PROJECT_SUGGESTIONS } else { &SUGGESTIONS }
}

fn home(app: &Tasuke, c: &Conversation) -> Element<Msg> {
    let id = c.id;
    let project_name = active_project_name(app, c);
    let greeting = home_greeting(app.clock().greeting(), project_name);
    if let Some(r) = &c.remote {
        let pairs: Vec<Element<Msg>> = REMOTE_SUGGESTIONS
            .chunks(2)
            .map(|pair| {
                row_of(pair.iter().map(|s| suggestion(id, s, app.hovered == Some(s.text))).collect())
                    .spacing(10.0)
                    .width(Fill)
                    .into()
            })
            .collect();
        let intro = if !c.act {
            format!(
                "Ask about {}. Look only is on, so it inspects without changing files.",
                r.machine
            )
        } else {
            format!(
                "This conversation runs on {}. It inspects freely there, asks here before making changes, and \
                 never runs as root or touches the desktop remotely.",
                r.machine
            )
        };
        let model_note = match &r.model_label {
            Some(m) => format!(" Sent directly over your tailnet to {} ({} · {}).", r.machine, r.address, m),
            None => format!(" Sent directly over your tailnet to {} ({}).", r.machine, r.address),
        };
        let privacy_line = row![
            super::lead(icon(Icon::Server).size(13.0).role(Role::Text3)),
            text(model_note.trim_start().to_owned()).size(12.0).role(Role::Text3).wrap().line_height(1.4),
        ]
        .spacing(6.0)
        .align(Align::Start);
        let content = column![
            text(greeting).size(28.0).weight(700.0).wrap(),
            text(intro).size(14.0).role(Role::Text2).wrap().line_height(1.4),
            space(6.0),
            column_of(pairs).spacing(10.0).width(Fill),
            container(privacy_line).padding([10.0, 0.0, 0.0, 0.0]),
        ]
        .spacing(8.0)
        .max_width(READING);
        return scroll(container(content).center().padding([8.0, 32.0]).width(Fill)).height(Fill).into();
    }
    let pairs: Vec<Element<Msg>> = home_suggestions(project_name)
        .chunks(2)
        .map(|pair| {
            row_of(pair.iter().map(|s| suggestion(id, s, app.hovered == Some(s.text))).collect())
                .spacing(10.0)
                .width(Fill)
                .into()
        })
        .collect();
    let intro = home_intro(c.act, c.permission_mode, project_name);
    let show_model_problem = app.chip.name.is_empty()
        || matches!(
            app.chip.state,
            ModelState::Missing | ModelState::Off | ModelState::Failed | ModelState::NoAccount(_)
        );
    let mut hero_items: Vec<Element<Msg>> = vec![
        text(greeting).size(28.0).weight(700.0).wrap().into(),
        text(intro).size(14.0).role(Role::Text2).wrap().line_height(1.4).into(),
    ];
    if show_model_problem {
        hero_items.push(container(model_line(app)).padding([2.0, 0.0, 10.0, 0.0]).into());
    } else {
        hero_items.push(space(6.0));
    }
    hero_items.push(column_of(pairs).spacing(10.0).width(Fill).into());
    hero_items.push(container(privacy(app)).padding([10.0, 0.0, 0.0, 0.0]).into());
    let content = column_of(hero_items).spacing(8.0).max_width(READING);
    // A tall draft, long permission summary or larger type can squeeze the greeting.
    // Keep the privacy line reachable at the minimum window size.
    scroll(container(content).center().padding([8.0, 32.0]).width(Fill)).height(Fill).into()
}

/// Where what's asked goes: nowhere, or to the cloud model's or speech provider's company.
fn privacy(app: &Tasuke) -> Element<Msg> {
    let cloud_tts = app.voice.tts_backend == 6 && !app.voice.openai_custom_url;
    let (glyph, words) = match app.chip.state {
        ModelState::Cloud(p) | ModelState::NoAccount(p) => {
            let company = p.company();
            let mut s = format!("What you ask, and what Tasuke sees while it works, goes to {company}.");
            if cloud_tts && p != tasuke_models::CloudProvider::OpenAi {
                s.push_str(" Spoken replies go to OpenAI.");
            }
            (Icon::Cloud, s)
        }
        _ if cloud_tts => (Icon::Cloud, "It thinks on this computer. Only its spoken replies go to OpenAI.".to_owned()),
        _ => (Icon::Lock, "It runs on this computer. Nothing you ask leaves it.".to_owned()),
    };
    super::note(glyph, Role::Text3, words)
}

pub(crate) fn state_glyph(s: ModelState) -> (Icon, Role) {
    match s {
        ModelState::Ready => (Icon::CircleCheck, Role::Success),
        ModelState::Asleep => (Icon::Moon, Role::Text3),
        ModelState::Loading => (Icon::Hourglass, Role::Accent),
        ModelState::Missing => (Icon::CircleAlert, Role::Warning),
        ModelState::Off => (Icon::CircleMinus, Role::Text3),
        ModelState::Failed => (Icon::CircleX, Role::Danger),
        ModelState::Cloud(_) => (Icon::Cloud, Role::Accent),
        ModelState::NoAccount(_) => (Icon::CircleAlert, Role::Warning),
        ModelState::Peer => (Icon::Server, Role::Accent),
    }
}

// The transcript.

/// Room above a row: messages apart, steps together.
fn gap(prev: Option<&Body>, this: &Body) -> f64 {
    // A card (a call that asked) and a picture stand apart; steps don't.
    let step = |b: &Body| match b {
        Body::Tool(t) => t.gate.is_none() && t.call.name != "screenshot",
        Body::Reasoning(_) | Body::Notice { .. } => true,
        _ => false,
    };
    match (prev, this) {
        (None, _) => 0.0,
        (_, Body::User { .. }) => 28.0,
        (Some(Body::User { .. }), _) => 18.0,
        (Some(p), t) if step(p) && step(t) => 4.0,
        _ => 14.0,
    }
}

fn transcript(app: &Tasuke, c: &Conversation, hl: Option<&ActiveHighlights>) -> Element<Msg> {
    let items = &c.transcript.items;
    let rows = fold::rows(items);
    let answer = look(app, Role::Text, ANSWER);
    let active_item_id = hl.and_then(ActiveHighlights::active_item_id);
    let jump_seq = hl.map_or(0, |h| h.jump_seq);
    let anchor = (jump_seq > 0 && active_item_id.is_some()).then(JumpAnchor::new);

    let mut children: Vec<Element<Msg>> = Vec::with_capacity(rows.len() + 1);
    let mut prev: Option<&Body> = None;
    let mut target_row_index: Option<usize> = None;

    for r in &rows {
        let row_idx = children.len();
        let is_target_row = active_item_id.is_some_and(|aid| match r {
            Row::Item(i) => items[*i].id == aid,
            Row::Looked(run) => run.items.iter().any(|&i| items[i].id == aid),
        });
        if is_target_row {
            target_row_index = Some(row_idx);
        }
        let active_y = is_target_row.then(|| anchor.as_ref().map(JumpAnchor::inner_slot)).flatten();
        let (first, el, key) = match r {
            Row::Item(i) => {
                let item = &items[*i];
                (&item.body, item_view(app, c, *i, &answer, hl, active_y), item.id)
            }
            Row::Looked(run) => {
                let first = &items[run.items[0]].body;
                (first, cards::looked(app, c, run, hl, active_y), run.key)
            }
        };
        let g = gap(prev, first);
        prev = Some(match r {
            Row::Item(i) => &items[*i].body,
            Row::Looked(run) => &items[*run.items.last().expect("a run has items")].body,
        });
        children.push(container(el).padding([g, 0.0, 0.0, 0.0]).width(Fill).key(key).into());
    }
    if let Some(w) = working(app, c) {
        children.push(container(w).padding([12.0, 0.0, 0.0, 0.0]).key("working").into());
    }
    let id = c.id;
    let list_el = if let Some(ref a) = anchor {
        jump_column(children, target_row_index, 24.0, Some(a.clone()), READING)
    } else {
        column_of(children).max_width(READING).into()
    };
    let content = container(list_el)
        .align_x(Align::Center)
        .padding([24.0, 32.0, 28.0, 32.0])
        .width(Fill);
    let mut scroller =
        follow_scroll(content).scroll_to_end(c.sent).restore(c.reading).on_read(move |r| Msg::Read(id, r));
    if let Some(a) = anchor {
        scroller = scroller.jump_to(jump_seq, a);
    }
    Element::from(scroller).key(("transcript", id.0))
}

/// While a turn runs with nothing showing it yet: what it's doing.
fn working(app: &Tasuke, c: &Conversation) -> Option<Element<Msg>> {
    if let Some(r) = &c.remote
        && r.loading
    {
        return Some(
            row![
                icon(Icon::Hourglass).size(14.0).role(Role::Accent),
                text(format!("Loading conversation from {}…", r.machine)).size(12.5).role(Role::Text3),
            ]
            .spacing(8.0)
            .into(),
        );
    }
    if !c.is_busy() || c.needs_you() {
        return None;
    }
    let last = c.transcript.items.last().map(|i| &i.body);
    let streaming = match last {
        Some(Body::Answer(a)) => a.open,
        Some(Body::Reasoning(r)) => r.ended.is_none(),
        Some(Body::Tool(t)) => t.state.is_open(),
        // A notice of something under way says it itself.
        Some(Body::Notice { text, .. }) => text.ends_with('…'),
        _ => false,
    };
    if streaming {
        return None;
    }
    let words = if let Some(r) = &c.remote {
        format!("Running on {}…", r.machine)
    } else if app.chip.state == ModelState::Loading {
        "Waking the model…".to_owned()
    } else {
        "Working…".to_owned()
    };
    Some(
        row![icon(Icon::Hourglass).size(14.0).role(Role::Accent), text(words).size(12.5).role(Role::Text3)]
            .spacing(8.0)
            .into(),
    )
}

fn item_view(
    app: &Tasuke,
    c: &Conversation,
    index: usize,
    answer: &Look<'_, Msg>,
    hl: Option<&ActiveHighlights>,
    active_y: Option<Rc<Cell<Option<f64>>>>,
) -> Element<Msg> {
    let items = &c.transcript.items;
    let item = &items[index];
    match &item.body {
        Body::User { text, attachments, .. } => {
            let mut parts: Vec<Element<Msg>> = Vec::new();
            if !text.is_empty() {
                let ranges = hl.map_or_else(Vec::new, |h| h.for_block(item.id, 0));
                let report = if ranges.iter().any(|(_, active)| *active) { active_y } else { None };
                let mut p = prose([(Span::new(text.clone()).weight(600.0), None)])
                    .font(FontSpec::ui(ANSWER))
                    .line_height(1.4);
                if !ranges.is_empty() {
                    p = p.highlights(ranges);
                }
                if let Some(slot) = report {
                    p = p.report_active_y(slot);
                }
                parts.push(p.into());
            }
            if !attachments.is_empty() {
                parts.push(sent_attachments_view(app, attachments));
            }
            container(column_of(parts).spacing(8.0).width(Fill))
                .edges(Edge::Line2, Sides::LEFT)
                .padding([2.0, 0.0, 2.0, 12.0])
                .width(Fill)
                .into()
        }
        // Copy is offered on a turn's last answer, once the turn is over:
        // what the model says between steps is narration.
        Body::Answer(a)
            if a.open
                || c.is_busy() && index + 1 == items.len()
                || items.get(index + 1).is_some_and(|n| !matches!(n.body, Body::User { .. })) =>
        {
            md::doc_with_highlights(&a.doc, answer, item.id, hl, active_y)
        }
        Body::Answer(a) => {
            let copy =
                icon_button(Icon::Copy).on_press(Msg::Copy(a.text.clone())).tooltip("Copy the answer as Markdown");
            let footer = match &a.model {
                Some(choice) => {
                    let brand = super::brand_icons::Brand::from_choice(Some(choice));
                    row![
                        row![
                            super::brand_icons::brand_icon_inline(brand, 12.0, false),
                            text(app.models.choice_name(choice)).size(11.5).role(Role::Text3).width(Fill),
                        ]
                        .align(Align::Center)
                        .spacing(5.0)
                        .width(Fill),
                        copy,
                    ]
                    .align(Align::Center)
                }
                None => row![spacer(), copy],
            };
            column![md::doc_with_highlights(&a.doc, answer, item.id, hl, active_y), footer]
                .spacing(2.0)
                .width(Fill)
                .into()
        }
        Body::Reasoning(r) => cards::reasoning(c, item.id, r, hl, active_y),
        Body::Tool(t) => cards::tool(app, c, item.id, t, hl, active_y),
        Body::Notice { level, text } => {
            let now = match items.get(index + 1).map(|i| &i.body) {
                Some(Body::Error { .. }) => cards::NoticeNow::Failed,
                None if c.is_busy() => cards::NoticeNow::Going,
                _ => cards::NoticeNow::Over,
            };
            cards::notice(*level, text, now)
        }
        // Retry is offered on the last thing said, while nothing runs.
        Body::Error { text, retryable } => {
            cards::error(c.id, text, *retryable && index + 1 == items.len() && !c.is_busy())
        }
    }
}

/// Route voice turns independently of the composer's chat permissions.
fn voice_target_control(app: &Tasuke, c: &Conversation) -> Option<Element<Msg>> {
    if !app.voice.daemon_running && app.voice.voice_session.is_none() {
        return None;
    }
    let id = c.id;
    if app.is_voice_target(c) {
        let badge = container(
            row![
                icon(Icon::Mic).size(12.0).role(Role::Accent),
                text("Voice continues here").size(11.5).role(Role::Text2),
            ]
            .spacing(5.0)
            .align(Align::Center),
        )
        .padding([3.0, 8.0])
        .fill(Tone::Sunk);
        let reset = icon_button(Icon::X)
            .label("Unpin voice")
            .compact()
            .on_press(Msg::VoiceNewSession)
            .tooltip("Unpin so your next voice turn starts a fresh conversation")
            .id("voice-new-session");
        Some(row![badge, reset].spacing(6.0).align(Align::Center).into())
    } else if app.can_pin_for_voice(c) {
        Some(
            button("Use for voice")
                .icon(Icon::Mic)
                .compact()
                .on_press(Msg::VoicePinConversation(id))
                .tooltip("Pin Jarvis voice turns to continue this conversation")
                .id("voice-pin-conversation")
                .into(),
        )
    } else if app.voice.voice_session.is_some() {
        Some(
            button("Unpin voice")
                .icon(Icon::Mic)
                .compact()
                .on_press(Msg::VoiceNewSession)
                .tooltip("Unpin the active voice conversation so your next voice turn starts fresh")
                .id("voice-new-session")
                .into(),
        )
    } else {
        Some(
            row![
                icon(Icon::Mic).size(12.0).role(Role::Text3),
                text("Voice turns start a new conversation").size(11.5).role(Role::Text3),
            ]
            .spacing(5.0)
            .align(Align::Center)
            .into(),
        )
    }
}

/// A popover's heading.
fn heading(words: &str) -> Element<Msg> {
    container(text(words.to_owned()).mono().size(10.5).letter_spacing(1.2).caps().role(Role::Text3))
        .padding([10.0, 14.0, 6.0, 14.0])
        .into()
}

fn menu(which: ComposerMenu, open: bool) -> Msg {
    Msg::ComposerMenu((!open).then_some(which))
}

/// What it may use besides commands: the screen, the clipboard, the mouse
/// and keys, each with what turning it on means.
fn reach_control(app: &Tasuke, c: &Conversation) -> Element<Msg> {
    let id = c.id;
    let open = app.composer_menu == Some(ComposerMenu::Reach);
    let on: Vec<&str> = [(c.screen_vision, "Screen"), (c.clipboard, "Clipboard"), (c.desktop, "Desktop")]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect();
    let (label, tip) = match on.as_slice() {
        [] => ("Commands only ▾".to_owned(), "What Tasuke can see or control besides commands".to_owned()),
        [one] => (format!("{one} ▾"), format!("Active: {one} — click to change")),
        [first, ..] => (
            format!("{first} +{} ▾", on.len() - 1),
            format!("Active: {} — click to change", on.join(", ")),
        ),
    };
    let content = column![
        heading("Besides commands, it can use"),
        form_row("Your screen", toggle(c.screen_vision).on_toggle(move |on| Msg::ScreenVision(id, on)))
            .description("It sees the window you're in when you send.")
            .icon(Icon::Monitor),
        form_row("Your clipboard", toggle(c.clipboard).on_toggle(move |on| Msg::Clipboard(id, on)))
            .description("It can read the text you last copied.")
            .icon(Icon::Clipboard),
        form_row("Mouse and keys", toggle(c.desktop).on_toggle(move |on| Msg::Desktop(id, on)))
            .description("It can click and type in your windows.")
            .icon(Icon::MousePointer),
        space(8.0),
    ]
    .width(340.0);
    let trigger = button(label)
        .icon(if on.is_empty() { Icon::Terminal } else { Icon::Monitor })
        .toolbar()
        .selected(open)
        .on_press(menu(ComposerMenu::Reach, open))
        .tooltip(tip)
        .id("composer-reach");
    popover(trigger, content, open).on_dismiss(Msg::ComposerMenu(None)).above().into()
}

pub(super) fn compact_name(name: &str, max_chars: usize) -> String {
    if name.chars().count() <= max_chars {
        return name.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let cut: String = name.chars().take(keep).collect();
    format!("{cut}…")
}

/// Photos and file chips rendered inside a sent user message in the transcript.
fn sent_attachments_view(app: &Tasuke, items: &[Attachment]) -> Element<Msg> {
    let mut rows: Vec<Element<Msg>> = Vec::new();
    for chunk in items.chunks(3) {
        let mut cells: Vec<Element<Msg>> = Vec::new();
        for att in chunk {
            let url = format!("file://{}", att.path.display());
            let path_str = att.path.display().to_string();
            if att.is_image() {
                let preview: Element<Msg> = match app.thumb(&att.path) {
                    Some(Thumb::Ready(img)) => {
                        let s = img.size();
                        let scale = (180.0 / s.width.max(1.0)).min(140.0 / s.height.max(1.0)).min(1.0);
                        let w = (s.width * scale).max(40.0).round();
                        let h = (s.height * scale).max(30.0).round();
                        container(image(img.clone()).width(w).height(h)).border(Edge::Line).padding(1.0).into()
                    }
                    Some(Thumb::Missing(_)) => container(
                        row![
                            icon(Icon::FileImage).size(14.0).role(Role::Text3),
                            text(compact_name(&att.name, 26)).size(12.0).role(Role::Text2),
                        ]
                        .spacing(6.0)
                        .align(Align::Center),
                    )
                    .padding([6.0, 10.0])
                    .fill(Tone::Sunk)
                    .border(Edge::Line)
                    .into(),
                    _ => container(
                        row![
                            icon(Icon::FileImage).size(14.0).role(Role::Text3),
                            text(compact_name(&att.name, 26)).size(12.0).role(Role::Text3),
                        ]
                        .spacing(6.0)
                        .align(Align::Center),
                    )
                    .padding([6.0, 10.0])
                    .fill(Tone::Sunk)
                    .border(Edge::Line)
                    .into(),
                };
                let menu = Menu::new("Image")
                    .item(MenuItem::new("Copy File", Msg::CopyFile(att.path.clone())))
                    .item(MenuItem::new("Copy Image", Msg::CopyImage(att.path.clone())))
                    .item(MenuItem::new("Copy Path", Msg::Copy(path_str)))
                    .separator()
                    .item(MenuItem::new("Open", Msg::OpenLink(url.clone())));
                let clickable = mouse_area(preview)
                    .on_press(Msg::OpenLink(url))
                    .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
                    .tooltip(format!("{} · {} (right-click to copy)", att.name, attachments::format_bytes(att.bytes)));
                cells.push(context_menu(clickable, menu).into());
            } else {
                let chip = container(
                    row![
                        icon(attachments::icon_for(&att.mime, &att.name)).size(14.0).role(Role::Accent),
                        text(compact_name(&att.name, 28)).size(12.0).weight(550.0),
                        text(attachments::format_bytes(att.bytes)).size(11.0).role(Role::Text3),
                    ]
                    .spacing(6.0)
                    .align(Align::Center),
                )
                .padding([5.0, 10.0])
                .fill(Tone::Sunk)
                .border(Edge::Line);
                let menu = Menu::new("Attachment")
                    .item(MenuItem::new("Copy File", Msg::CopyFile(att.path.clone())))
                    .item(MenuItem::new("Open", Msg::OpenLink(url.clone())))
                    .item(MenuItem::new("Copy Path", Msg::Copy(path_str)));
                let clickable = mouse_area(chip)
                    .on_press(Msg::OpenLink(url))
                    .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
                    .tooltip(format!("{} ({})", att.path.display(), att.mime));
                cells.push(context_menu(clickable, menu).into());
            }
        }
        rows.push(row_of(cells).spacing(8.0).align(Align::End).into());
    }
    column_of(rows).spacing(8.0).width(Fill).into()
}

/// Staged photos and files shown above the composer text field before sending.
fn draft_attachments_strip(app: &Tasuke, id: ConvId, items: &[Attachment]) -> Element<Msg> {
    let mut rows: Vec<Element<Msg>> = Vec::new();
    for (row_idx, chunk) in items.chunks(3).enumerate() {
        let mut cells: Vec<Element<Msg>> = Vec::new();
        for (offset, att) in chunk.iter().enumerate() {
            let idx = row_idx * 3 + offset;
            let url = format!("file://{}", att.path.display());
            let path_str = att.path.display().to_string();
            let remove = icon_button(Icon::X)
                .on_press(Msg::AttachRemove(id, idx))
                .tooltip("Remove attachment");
            let card: Element<Msg> = if att.is_image() {
                let thumb_el: Element<Msg> = match app.thumb(&att.path) {
                    Some(Thumb::Ready(img)) => {
                        let s = img.size();
                        let scale = (44.0 / s.width.max(1.0)).min(34.0 / s.height.max(1.0)).min(1.0);
                        let w = (s.width * scale).max(20.0).round();
                        let h = (s.height * scale).max(20.0).round();
                        container(image(img.clone()).width(w).height(h)).border(Edge::Line).into()
                    }
                    _ => icon(Icon::FileImage).size(16.0).role(Role::Accent).into(),
                };
                let label_col = column![
                    text(compact_name(&att.name, 20)).size(11.5).weight(550.0),
                    text(attachments::format_bytes(att.bytes)).size(10.5).role(Role::Text3),
                ]
                .spacing(1.0);
                let body = mouse_area(row![thumb_el, label_col].spacing(8.0).align(Align::Center))
                    .on_press(Msg::OpenLink(url.clone()))
                    .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
                    .tooltip(format!("{} · {}", att.name, attachments::format_bytes(att.bytes)));
                let menu = Menu::new("Photo")
                    .item(MenuItem::new("Copy File", Msg::CopyFile(att.path.clone())))
                    .item(MenuItem::new("Copy Image", Msg::CopyImage(att.path.clone())))
                    .item(MenuItem::new("Open", Msg::OpenLink(url)))
                    .separator()
                    .item(MenuItem::new("Remove", Msg::AttachRemove(id, idx)));
                container(row![context_menu(body, menu), remove].spacing(4.0).align(Align::Center))
                    .padding([4.0, 4.0, 4.0, 6.0])
                    .fill(Tone::Sunk)
                    .border(Edge::Line)
                    .into()
            } else {
                let label_col = column![
                    text(compact_name(&att.name, 22)).size(11.5).weight(550.0),
                    text(attachments::format_bytes(att.bytes)).size(10.5).role(Role::Text3),
                ]
                .spacing(1.0);
                let body = mouse_area(
                    row![icon(attachments::icon_for(&att.mime, &att.name)).size(15.0).role(Role::Accent), label_col]
                        .spacing(7.0)
                        .align(Align::Center),
                )
                .on_press(Msg::OpenLink(url.clone()))
                .cursor(aizome_kit::sidestep_ui::Cursor::Pointer)
                .tooltip(format!("{} ({})", att.path.display(), att.mime));
                let menu = Menu::new("Attachment")
                    .item(MenuItem::new("Copy File", Msg::CopyFile(att.path.clone())))
                    .item(MenuItem::new("Open", Msg::OpenLink(url)))
                    .item(MenuItem::new("Copy Path", Msg::Copy(path_str)))
                    .separator()
                    .item(MenuItem::new("Remove", Msg::AttachRemove(id, idx)));
                container(row![context_menu(body, menu), remove].spacing(4.0).align(Align::Center))
                    .padding([4.0, 4.0, 4.0, 8.0])
                    .fill(Tone::Sunk)
                    .border(Edge::Line)
                    .into()
            };
            cells.push(card.key(("draft-att", idx)));
        }
        rows.push(row_of(cells).spacing(6.0).align(Align::Center).into());
    }
    container(column_of(rows).spacing(6.0).width(Fill))
        .padding([10.0, 12.0, 2.0, 12.0])
        .width(Fill)
        .into()
}

fn composer_bar(app: &Tasuke, c: &Conversation) -> Element<Msg> {
    let id = c.id;
    let busy = c.is_busy();
    let has_content = !c.draft.text().trim().is_empty() || !c.draft_attachments.is_empty();
    let placeholder = if let Some(r) = &c.remote {
        if c.is_empty() { format!("Ask {} anything…", r.machine) } else { "Reply…".to_owned() }
    } else if c.is_empty() {
        match active_project_name(app, c) {
            Some(name) => format!("Ask about {name}, or describe what you want to build…"),
            None => "Ask anything, or describe what's wrong…".to_owned(),
        }
    } else {
        "Reply…".to_owned()
    };
    let field = composer(&c.draft)
        .placeholder(placeholder)
        .font(FontSpec::ui(ANSWER))
        .lines(2, 10)
        .padding(14.0, 12.0)
        .on_action(move |a| Msg::Edit(id, a))
        .on_paste(move |plain| Msg::Paste(id, plain))
        .on_attach(Some(Msg::AttachPick(id)))
        .on_send(has_content.then_some(Msg::Send(id)))
        .accessible_label("Message");
    let action: Element<Msg> = if busy && has_content {
        let steers = c.can_steer();
        let send = if steers && !app.queue_follow_ups {
            button("Send")
                .icon(Icon::ArrowUp)
                .tooltip("Return sends it into this turn, which reads it at its next step · ❖↩ waits for the turn to end")
                .id("composer-steer")
        } else {
            button("Queue")
                .icon(Icon::Clock)
                .tooltip(if steers {
                    "Return sends it when this turn ends · ❖↩ sends it into this turn"
                } else {
                    "Return sends it when this turn ends"
                })
                .id("composer-queue")
        };
        row![
            icon_button(Icon::Square).on_press(Msg::Stop(id)).label("Stop").tooltip("Stop this turn (❖.)"),
            send.primary().on_press(Msg::Send(id)),
        ]
        .spacing(6.0)
        .align(Align::Center)
        .into()
    } else if busy {
        button("Stop").icon(Icon::Square).on_press(Msg::Stop(id)).tooltip("Stop this turn (❖.)").into()
    } else {
        button("Send")
            .icon(Icon::ArrowUp)
            .primary()
            .enabled(has_content)
            .on_press(Msg::Send(id))
            .tooltip("Return sends · Shift+Return starts a new line or continues a list")
            .id("composer-send")
            .into()
    };
    let attach_btn: Element<Msg> = icon_button(Icon::FilePlus)
        .on_press(Msg::AttachPick(id))
        .tooltip("Attach photos or files… (❖O, or paste with ❖V)")
        .id("attach-files")
        .into();
    let mut row_items: Vec<Element<Msg>> = if let Some(r) = &c.remote {
        let label = match &r.model_label {
            Some(m) => format!("{} · {} ▾", compact_name(&r.machine, 16), compact_name(m, 22)),
            None => format!("{} ▾", compact_name(&r.machine, 24)),
        };
        let remote_machine_btn: Element<Msg> = button(label)
            .icon(Icon::Server)
            .toolbar()
            .weight(600.0)
            .on_press(Msg::MachinePickerOpen(id))
            .tooltip(format!(
                "Runs on {}. Switch machine, model, or effort… (❖⇧E)",
                r.machine
            ))
            .id("composer-machine")
            .into();
        let mut items = vec![attach_btn, container(remote_machine_btn).width(Fill).into()];
        if let Some(ctx) = super::context::trigger(app, c) {
            items.push(ctx);
        }
        items.push(super::permissions::trigger(c));
        items
    } else {
        let machine_btn: Element<Msg> = if !app.machines.machines.is_empty() {
            button("Local ▾")
                .icon(Icon::Laptop)
                .toolbar()
                .on_press(Msg::MachinePickerOpen(id))
                .label("Switch machine · Local")
                .tooltip("Running on this computer · Switch machine (❖⇧E)")
                .id("composer-machine")
                .into()
        } else {
            icon_button(Icon::Server)
                .toolbar()
                .on_press(Msg::MachinePickerOpen(id))
                .label("Machines")
                .tooltip("Running on this computer · Machines (❖⇧E)")
                .id("composer-machine")
                .into()
        };
        let mut items = vec![
            attach_btn,
            machine_btn,
            container(super::model_picker::trigger(app)).width(Fill).into(),
            reach_control(app, c),
        ];
        if let Some(ctx) = super::context::trigger(app, c) {
            items.push(ctx);
        }
        items.push(super::permissions::trigger(c));
        items
    };
    if !c.is_remote() && app.voice.daemon_running {
        let listening = app.voice.voice_state == "Listening";
        row_items.push(
            icon_button(Icon::Mic)
                .selected(listening)
                .on_press(Msg::VoiceTalk(id))
                .tooltip(if listening { "Stop listening" } else { "Say it instead" })
                .id("composer-talk")
                .into(),
        );
    }
    row_items.push(action);
    let controls = row_of(row_items).spacing(6.0).align(Align::Center).padding([2.0, 10.0, 10.0, 10.0]);
    let field: Element<Msg> = Element::from(field).id("composer");
    let mut box_items: Vec<Element<Msg>> = Vec::new();
    if !c.draft_attachments.is_empty() {
        box_items.push(draft_attachments_strip(app, id, &c.draft_attachments));
    }
    box_items.push(field);
    if let Some(notice) = &c.draft_notice {
        box_items.push(
            container(
                row![
                    icon(Icon::Info).size(12.5).role(Role::Warning),
                    text(notice.clone()).size(11.5).role(Role::Text2).wrap().width(Fill),
                    icon_button(Icon::X).on_press(Msg::DismissDraftNotice(id)).tooltip("Dismiss"),
                ]
                .spacing(6.0)
                .align(Align::Center),
            )
            .padding([0.0, 10.0, 4.0, 14.0])
            .width(Fill)
            .into(),
        );
    }
    box_items.push(controls.into());
    let boxed = container(column_of(box_items).width(Fill)).fill(Tone::Chrome).border(Edge::Line2).bevel().width(Fill);
    let mut stack: Vec<Element<Msg>> = Vec::new();
    stack.extend(super::agents::dock(app, c).map(|e| e.key("agents")));
    stack.extend(super::agents::queue(c).map(|e| e.key("queue")));
    stack.push(Element::from(boxed).key("composer-box"));
    container(column_of(stack).spacing(6.0).max_width(READING))
        .align_x(Align::Center)
        .padding([4.0, 32.0, 14.0, 32.0])
        .width(Fill)
        .into()
}

/// Floating header popover for moving an existing project conversation into a
/// dedicated git worktree, or managing an active worktree (open folder, switch
/// back to local checkout, or remove when clean).
pub(super) fn worktree_popover_overlay(app: &Tasuke, pop: &WorktreePopoverState) -> Element<Msg> {
    let backdrop = mouse_area(container(space(0.0)).width(Fill).height(Fill))
        .on_press(Msg::WorktreePopoverClose)
        .width(Fill)
        .height(Fill);
    let Some(c) = app.conversation(pop.conv_id) else {
        return backdrop.into();
    };
    let id = pop.conv_id;
    let busy = pop.busy || c.is_busy();
    let mut body: Vec<Element<Msg>> = Vec::new();

    if let Some(wt) = &c.worktree {
        body.push(
            row![
                icon(Icon::GitBranch).size(15.0).role(Role::Accent),
                text("Active worktree").size(13.5).weight(650.0).width(Fill),
                icon_button(Icon::X).cancel().on_press(Msg::WorktreePopoverClose).tooltip("Close (Esc)"),
            ]
            .spacing(8.0)
            .align(Align::Center)
            .width(Fill)
            .into(),
        );
        body.push(
            column![
                text(wt.branch.clone()).mono().size(12.5).role(Role::Accent),
                text(compact_path(&wt.path.display().to_string(), 46)).mono().size(11.5).role(Role::Text2),
            ]
            .spacing(2.0)
            .width(Fill)
            .into(),
        );
        if let Some(base) = &wt.base_branch {
            body.push(text(format!("Based on {base}")).size(11.5).role(Role::Text3).into());
        }
        if let Some(err) = &pop.error {
            body.push(note(Icon::TriangleAlert, Role::Warning, err.clone()));
        }
        let clean_state = pop.clean;
        let remove_tip = match clean_state {
            Some(true) => "Remove this clean worktree from disk and switch back to the local checkout",
            Some(false) => "Worktree has uncommitted changes — commit or stash before removing",
            None => "Checking whether the worktree is clean…",
        };
        if clean_state == Some(false) {
            body.push(
                text("Uncommitted changes present; removal is disabled until clean.")
                    .size(11.5)
                    .role(Role::Warning)
                    .wrap()
                    .into(),
            );
        }
        body.push(divider().edge(Edge::Line).into());
        body.push(
            column![
                button("Open folder")
                    .icon(Icon::FolderOpen)
                    .plain()
                    .on_press(Msg::ProjectOpenInHako(wt.path.display().to_string()))
                    .width(Fill)
                    .id("worktree-open-folder"),
                button("Back to local checkout")
                    .icon(Icon::FolderGit)
                    .plain()
                    .enabled(!busy)
                    .on_press(Msg::WorktreeSwitchLocal(id))
                    .tooltip("Keep the worktree on disk and restart the agent in the project's local checkout")
                    .width(Fill)
                    .id("worktree-switch-local"),
                button(if pop.busy { "Removing…" } else { "Remove worktree…" })
                    .icon(Icon::Trash)
                    .destructive()
                    .enabled(!busy && clean_state == Some(true))
                    .on_press(Msg::WorktreeRemove(id))
                    .tooltip(remove_tip)
                    .width(Fill)
                    .id("worktree-remove-btn"),
            ]
            .spacing(4.0)
            .width(Fill)
            .into(),
        );
    } else {
        body.push(
            row![
                icon(Icon::GitBranch).size(15.0).role(Role::Accent),
                text("Move to worktree").size(13.5).weight(650.0).width(Fill),
                icon_button(Icon::X).cancel().on_press(Msg::WorktreePopoverClose).tooltip("Close (Esc)"),
            ]
            .spacing(8.0)
            .align(Align::Center)
            .width(Fill)
            .into(),
        );
        body.push(
            text("Creates a persistent git worktree under Tasuke's data folder and restarts the agent session there with history replayed.")
                .size(12.0)
                .role(Role::Text2)
                .wrap()
                .into(),
        );
        body.push(
            column![
                text("Branch").size(11.5).role(Role::Text2),
                text_field(&pop.branch)
                    .placeholder("tasuke/<slug>")
                    .on_change(Msg::WorktreePopoverBranch)
                    .on_submit(Msg::WorktreeMoveSubmit(id))
                    .width(Fill)
                    .id("worktree-popover-branch"),
            ]
            .spacing(4.0)
            .width(Fill)
            .into(),
        );
        body.push(
            column![
                text("Base branch").size(11.5).role(Role::Text2),
                text_field(&pop.base)
                    .placeholder("main")
                    .on_change(Msg::WorktreePopoverBase)
                    .on_submit(Msg::WorktreeMoveSubmit(id))
                    .width(Fill)
                    .id("worktree-popover-base"),
            ]
            .spacing(4.0)
            .width(Fill)
            .into(),
        );
        body.push(
            checkbox("Carry uncommitted changes", pop.carry_changes)
                .on_toggle(Msg::WorktreePopoverCarry)
                .tooltip("Stash dirty/untracked files from the local checkout and apply them in the new worktree")
                .id("worktree-popover-carry")
                .into(),
        );
        if let Some(err) = &pop.error {
            body.push(note(Icon::TriangleAlert, Role::Warning, err.clone()));
        }
        body.push(
            row![
                spacer(),
                button("Cancel").cancel().enabled(!pop.busy).on_press(Msg::WorktreePopoverClose),
                button(if pop.busy { "Creating…" } else { "Move to worktree" })
                    .primary()
                    .enabled(!busy)
                    .on_press(Msg::WorktreeMoveSubmit(id))
                    .id("worktree-popover-submit"),
            ]
            .spacing(8.0)
            .align(Align::Center)
            .width(Fill)
            .into(),
        );
    }

    let card = container(column_of(body).spacing(10.0).width(Fill))
        .padding(14.0)
        .floating()
        .width(380.0);
    let positioned = container(card)
        .padding([48.0, 20.0, 20.0, 20.0])
        .align_x(Align::End)
        .align_y(Align::Start)
        .width(Fill)
        .height(Fill);
    stack_of(vec![backdrop.into(), positioned.into()]).width(Fill).height(Fill).into()
}

#[cfg(test)]
mod tests {
    use tasuke_models::PermissionMode;

    use super::*;
    use crate::app::{Page, ProjectItem};

    #[test]
    fn greeting_reflects_project_when_present() {
        assert_eq!(home_greeting("Good morning", None), "Good morning.");
        assert_eq!(
            home_greeting("Good morning", Some("Sekka")),
            "Good morning, what do you want to build in Sekka?"
        );
        assert_eq!(
            home_greeting("Good evening", Some("WoW Quest Pilot")),
            "Good evening, what do you want to build in WoW Quest Pilot?"
        );
    }

    #[test]
    fn intro_and_suggestions_adapt_to_project() {
        assert!(home_intro(false, PermissionMode::Manual, None).starts_with("Ask about your computer."));
        assert!(home_intro(false, PermissionMode::Manual, Some("Sekka")).starts_with("Ask about Sekka."));
        assert!(home_intro(true, PermissionMode::Manual, Some("Sekka")).contains("Work on Sekka"));
        assert!(home_intro(true, PermissionMode::Auto, Some("Sekka")).contains("Auto is on"));
        assert!(home_intro(true, PermissionMode::Bypass, Some("Sekka")).contains("Bypass permissions is on"));

        assert_eq!(home_suggestions(None).len(), SUGGESTIONS.len());
        assert_eq!(home_suggestions(None)[0].text, SUGGESTIONS[0].text);
        assert_eq!(home_suggestions(Some("Sekka")).len(), PROJECT_SUGGESTIONS.len());
        assert_eq!(home_suggestions(Some("Sekka"))[0].text, PROJECT_SUGGESTIONS[0].text);
    }

    #[test]
    fn active_project_name_resolves_display_name_and_fallbacks() {
        let mut app = Tasuke::fixture("home").expect("home fixture");
        let now = app.now();
        app.projects.push(ProjectItem {
            id: "sekka".into(),
            name: "Sekka OS".into(),
            paths: Vec::new(),
            description: String::new(),
            last_used: now,
        });
        let Page::Conversation(id) = app.page else { panic!("expected conversation") };
        assert_eq!(active_project_name(&app, app.conversation(id).unwrap()), None);

        app.conversation_mut(id).unwrap().project = Some("sekka".into());
        assert_eq!(active_project_name(&app, app.conversation(id).unwrap()), Some("Sekka OS"));

        app.conversation_mut(id).unwrap().project = Some("unknown-slug".into());
        assert_eq!(active_project_name(&app, app.conversation(id).unwrap()), Some("unknown-slug"));

        app.conversation_mut(id).unwrap().project = Some("   ".into());
        assert_eq!(active_project_name(&app, app.conversation(id).unwrap()), None);
    }
}
