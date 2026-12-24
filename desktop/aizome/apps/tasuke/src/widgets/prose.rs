//! A paragraph of an answer: rich text that wraps at a reading line
//! height, whose links open with a click and whose words select with a
//! drag (a word with a double click, the paragraph with a triple) and
//! copy with ❖C. The kit's `rich_text` draws runs but takes no pointer;
//! Omperor's kit has links and selection of its own, this one not yet.

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use aizome_kit::element::MsgFn;
use aizome_kit::hash::PaintHasher;
use aizome_kit::layout::{Constraints, Point, Rect, Size};
use aizome_kit::menu::{ActionSpec, ItemSpec, MenuRole, MenuSpec};
use aizome_kit::sidestep_ui::{Cursor, Key, PointerButton, TextLayout, Wrap};
use aizome_kit::text::TextSpec;
use aizome_kit::widget::{
    EditCommand, Event, EventCx, FocusRing, Focusable, LayoutCx, PaintCx, SemanticRole, Semantics, StateView, Status,
    Widget,
};
use aizome_kit::{Element, FontSpec, Role, Span};

/// What a link click sends: its target.
pub type OnLink<Msg> = Rc<dyn Fn(String) -> Msg>;

pub struct Prose<Msg> {
    spans: Vec<Span>,
    links: Vec<(Range<usize>, String)>,
    highlights: Vec<(Range<usize>, bool)>,
    active_y: Option<Rc<Cell<Option<f64>>>>,
    font: Option<FontSpec>,
    role: Role,
    line_height: f64,
    hug: bool,
    hang: bool,
    on_link: Option<OnLink<Msg>>,
}

/// Runs of text; a run with a link opens it (`spans` with their links).
pub fn prose<Msg>(runs: impl IntoIterator<Item = (Span, Option<String>)>) -> Prose<Msg> {
    let mut spans = Vec::new();
    let mut links = Vec::new();
    let mut at = 0;
    for (span, link) in runs {
        let end = at + span.text.len();
        if let Some(l) = link {
            links.push((at..end, l));
        }
        at = end;
        spans.push(span);
    }
    Prose {
        spans,
        links,
        highlights: Vec::new(),
        active_y: None,
        font: None,
        role: Role::Text,
        line_height: 0.0,
        hug: false,
        hang: false,
        on_link: None,
    }
}

impl<Msg> Prose<Msg> {
    pub fn font(mut self, font: FontSpec) -> Self {
        self.font = Some(font);
        self
    }

    pub fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }

    pub fn line_height(mut self, multiple: f64) -> Self {
        self.line_height = multiple;
        self
    }

    /// As wide as its longest line, not all the room there is.
    pub fn hug(mut self) -> Self {
        self.hug = true;
        self
    }

    /// Plain text as it was typed, its list items' wrapped lines lined up
    /// after their markers. (Runs' own styles and links aren't kept.)
    pub fn hang(mut self) -> Self {
        self.hang = true;
        self
    }

    pub fn on_link(mut self, f: OnLink<Msg>) -> Self {
        self.on_link = Some(f);
        self
    }

    /// Highlight `(byte_range, is_active_match)` spans underneath the text.
    pub fn highlights(mut self, highlights: Vec<(Range<usize>, bool)>) -> Self {
        self.highlights = highlights;
        self
    }

    /// Record the active match's local Y coordinate during layout so the
    /// enclosing scroll view can center it in a single layout pass.
    pub fn report_active_y(mut self, slot: Rc<Cell<Option<f64>>>) -> Self {
        self.active_y = Some(slot);
        self
    }
}

impl<Msg: Clone + Send + 'static> From<Prose<Msg>> for Element<Msg> {
    fn from(p: Prose<Msg>) -> Element<Msg> {
        let text: String = p.spans.iter().map(|s| s.text.as_str()).collect();
        let on_link = p.on_link.map(|f| {
            let f: Rc<dyn Fn(String) -> MsgFn> = Rc::new(move |target: String| MsgFn::new(f(target)));
            f
        });
        let w = ProseWidget {
            spans: p.spans,
            links: p.links,
            highlights: p.highlights,
            active_y: p.active_y,
            text,
            font: p.font,
            role: p.role,
            line_height: p.line_height,
            hug: p.hug,
            hang: p.hang,
            on_link,
            laid: Vec::new(),
        };
        use aizome_kit::Layoutable;
        use aizome_kit::layout::Length;
        Element::new(w, Vec::new()).width(if p.hug { Length::Shrink } else { Length::Fill })
    }
}

struct ProseWidget {
    spans: Vec<Span>,
    links: Vec<(Range<usize>, String)>,
    highlights: Vec<(Range<usize>, bool)>,
    active_y: Option<Rc<Cell<Option<f64>>>>,
    text: String,
    font: Option<FontSpec>,
    role: Role,
    line_height: f64,
    hug: bool,
    hang: bool,
    on_link: Option<Rc<dyn Fn(String) -> MsgFn>>,
    laid: Vec<Part>,
}

/// Some of the text, laid out by itself: all of it, or with `hang` a list
/// item's marker, its words, or the lines between items.
struct Part {
    laid: TextLayout,
    at: Point,
    range: Range<usize>,
}

impl Part {
    fn height(&self) -> f64 {
        self.laid.size().height
    }
}

#[derive(Default)]
struct ProseState {
    /// The selection, in bytes: where it began and where it is.
    anchor: usize,
    head: usize,
    dragging: bool,
    /// A link pressed and not yet dragged from.
    pressed_link: Option<usize>,
    down_at: Option<Point>,
}

impl ProseState {
    fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }
}

impl ProseWidget {
    fn offset(&self, p: Point) -> usize {
        let Some(part) = self.part_at(p) else { return 0 };
        (part.range.start + part.laid.hit_test(p - part.at.to_vec2()).offset).min(part.range.end)
    }

    /// Where some of the text is, over every part it's in. None of it for a
    /// range that doesn't fall between letters.
    fn rects(&self, r: Range<usize>) -> Vec<Rect> {
        let r = r.start..r.end.min(self.text.len());
        if r.is_empty() || !self.text.is_char_boundary(r.start) || !self.text.is_char_boundary(r.end) {
            return Vec::new();
        }
        let mut out = Vec::new();
        for p in &self.laid {
            let (from, to) = (r.start.max(p.range.start), r.end.min(p.range.end));
            if from < to {
                let rects = p.laid.selection_rects(from - p.range.start..to - p.range.start);
                out.extend(rects.into_iter().map(|s| s + p.at.to_vec2()));
            }
        }
        out
    }

    /// The part `p` is in or nearest: past a marker's right or below it,
    /// the item's words.
    fn part_at(&self, p: Point) -> Option<&Part> {
        let past = |part: &&Part| part.at.x == 0.0 || p.x >= part.at.x || p.y >= part.at.y + self.marker_height(part);
        self.laid.iter().rfind(|part| p.y >= part.at.y && past(part)).or(self.laid.first())
    }

    /// The height of the marker beside an item's words.
    fn marker_height(&self, words: &Part) -> f64 {
        self.laid.iter().find(|m| m.range.end == words.range.start).map_or(0.0, Part::height)
    }

    /// Lay the text out by lines, list items' words after their markers.
    fn lay_hanging(&self, cx: &mut LayoutCx, spec: &TextSpec, width: Option<f64>) -> Vec<Part> {
        let theme = cx.theme().clone();
        let mut lay = |range: Range<usize>, width: Option<f64>| {
            cx.text_cache().layout_spans(&theme, &[Span::new(&self.text[range])], spec, width)
        };
        let mut parts: Vec<Part> = Vec::new();
        let mut y = 0.0;
        for (range, marker) in hanging(&self.text) {
            let words = range.start + marker..range.end;
            let mut x = 0.0;
            if marker > 0 {
                // To where the words begin as typed: a trailing space alone
                // has no width, so measure with the first letter and without.
                let first = self.text[words.clone()].chars().next().map_or(0, char::len_utf8);
                let with = lay(range.start..words.start + first, None).size().width;
                x = with - lay(words.start..words.start + first, None).size().width;
                // In a very narrow window it wraps as it was typed.
                if width.is_some_and(|w| x > w / 2.0) {
                    x = 0.0;
                }
            }
            let words = if x > 0.0 {
                let laid = lay(range.start..words.start, None);
                parts.push(Part { laid, at: Point::new(0.0, y), range: range.start..words.start });
                words
            } else {
                range
            };
            let laid = lay(words.clone(), width.map(|w| w - x));
            let part = Part { laid, at: Point::new(x, y), range: words };
            y += part.height();
            parts.push(part);
        }
        parts
    }

    /// The link under `p`, if the press is on its text.
    fn link_at(&self, p: Point) -> Option<usize> {
        // Only text laid out whole has links.
        let l = &self.laid.first()?.laid;
        let hit = l.hit_test(p);
        let c = hit.character;
        // Only on the line's text, not the room after its end.
        let on_text =
            l.lines().iter().any(|line| p.y >= line.top && p.y < line.top + line.height && p.x <= line.x + line.width);
        if !on_text {
            return None;
        }
        self.links.iter().position(|(r, _)| r.start <= c && c < r.end)
    }

    /// The word around byte `at`.
    fn word(&self, at: usize) -> Range<usize> {
        let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-' || c == '.' || c == '/';
        let mut start = at.min(self.text.len());
        while start > 0 && !self.text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = start;
        for (i, c) in self.text[..start].char_indices().rev() {
            if !is_word(c) {
                break;
            }
            start = i;
        }
        for (i, c) in self.text[end..].char_indices() {
            if !is_word(c) {
                end += i;
                return start..end;
            }
        }
        end = self.text.len();
        start..end
    }
}

impl Widget for ProseWidget {
    fn name(&self) -> &'static str {
        "prose"
    }

    fn layout(&mut self, cx: &mut LayoutCx, bc: Constraints) -> Size {
        let theme = cx.theme().clone();
        let font = self.font.unwrap_or(FontSpec::ui(theme.metrics.body));
        let mut spec = TextSpec::new(font, theme.role(self.role));
        spec.wrap = Wrap::Words;
        spec.line_height = self.line_height;
        let width = bc.max.width.is_finite().then_some(bc.max.width.max(1.0));
        self.laid = if self.hang {
            self.lay_hanging(cx, &spec, width)
        } else {
            let laid = cx.text_cache().layout_spans(&theme, &self.spans, &spec, width);
            vec![Part { laid, at: Point::ZERO, range: 0..self.text.len() }]
        };
        if let Some(slot) = &self.active_y
            && let Some((active, _)) = self.highlights.iter().find(|(_, active)| *active)
            && let Some(rect) = self.rects(active.clone()).first()
        {
            slot.set(Some(rect.y0));
        }
        let s = self.laid.iter().fold(Size::ZERO, |s, p| {
            let l = p.laid.size();
            Size::new(s.width.max(p.at.x + l.width), s.height.max(p.at.y + l.height))
        });
        let st = cx.state::<ProseState>();
        let n = self.text.len();
        st.anchor = st.anchor.min(n);
        st.head = st.head.min(n);
        let across = if self.hug { s.width } else { width.unwrap_or(s.width) };
        bc.constrain(Size::new(across.ceil(), s.height.ceil()))
    }

    fn paint(&self, cx: &mut PaintCx) {
        if !self.highlights.is_empty() {
            let t = cx.theme();
            let warn = t.role(Role::Warning);
            let passive = warn.with_alpha(0.24);
            let active_fill = warn.with_alpha(0.58);
            let active_edge = warn;
            for (r, active) in &self.highlights {
                let fill = if *active { active_fill } else { passive };
                for s in self.rects(r.clone()) {
                    cx.canvas.fill_rect(s, fill);
                    if *active {
                        let underline = Rect::new(s.x0, (s.y1 - 1.5).max(s.y0), s.x1, s.y1);
                        cx.canvas.fill_rect(underline, active_edge);
                    }
                }
            }
        }
        if let Some(st) = cx.state::<ProseState>() {
            let r = st.range();
            if !r.is_empty() {
                let t = cx.theme();
                let fill = if cx.is_focused() { t.selection().with_alpha(0.38) } else { t.line2() };
                for s in self.rects(r) {
                    cx.canvas.fill_rect(s, fill);
                }
            }
        }
        for p in &self.laid {
            cx.canvas.draw_text(&p.laid, p.at);
        }
    }

    fn hash(&self, h: &mut PaintHasher) {
        h.str(&self.text).add(&self.hang);
        for s in &self.spans {
            h.add(&(s.role, s.weight.map(f32::to_bits), s.italic, s.mono, s.underline, s.strikethrough));
            h.add(&s.size.map(f64::to_bits));
            h.add(&s.color.map(|c| [c.r, c.g, c.b, c.a].map(f32::to_bits)));
        }
        h.add(&(self.role, self.line_height.to_bits(), self.font.map(|f| (f.size.to_bits(), f.weight.to_bits()))));
        for (r, active) in &self.highlights {
            h.add(&(r.start, r.end, *active));
        }
    }

    fn hit(&self) -> bool {
        true
    }

    fn hover_paints(&self) -> bool {
        false
    }

    fn focusable(&self) -> Focusable {
        Focusable::Pointer
    }

    fn focus_ring(&self) -> FocusRing {
        FocusRing::Never
    }

    fn cursor(&self) -> Option<Cursor> {
        Some(Cursor::Text)
    }

    fn event(&mut self, cx: &mut EventCx, event: &Event) -> Status {
        match event {
            Event::PointerDown { pos, button: PointerButton::Right, .. } => {
                cx.request_focus();
                let has_sel = !cx.state::<ProseState>().range().is_empty();
                let role = |label: &str, role: MenuRole, enabled: bool| {
                    ItemSpec::Action(ActionSpec {
                        label: label.to_owned(),
                        msg: None,
                        shortcut: None,
                        enabled,
                        checked: false,
                        role: Some(role),
                        key: None,
                        id: None,
                        icon: None,
                        swatch: None,
                        yields_to_text: false,
                    })
                };
                let spec = MenuSpec {
                    title: String::new(),
                    items: vec![
                        role("Copy", MenuRole::Copy, has_sel),
                        role("Select All", MenuRole::SelectAll, !self.text.is_empty()),
                    ],
                    icon: None,
                };
                cx.open_context_menu(spec, *pos);
                Status::Handled
            }
            Event::PointerDown { pos, button: PointerButton::Left, clicks, mods } => {
                cx.request_focus();
                cx.capture_pointer();
                let at = self.offset(*pos);
                let link = (*clicks == 1 && !mods.shift()).then(|| self.link_at(*pos)).flatten();
                let word = (*clicks == 2).then(|| self.word(at));
                let all = *clicks >= 3;
                let n = self.text.len();
                let st = cx.state::<ProseState>();
                st.pressed_link = link;
                st.down_at = Some(*pos);
                st.dragging = true;
                if all {
                    (st.anchor, st.head) = (0, n);
                } else if let Some(w) = word {
                    (st.anchor, st.head) = (w.start, w.end);
                } else if mods.shift() {
                    st.head = at;
                } else {
                    (st.anchor, st.head) = (at, at);
                }
                cx.invalidate();
                Status::Handled
            }
            Event::PointerMove { pos, .. } => {
                let over_link = self.link_at(*pos).is_some() && self.on_link.is_some();
                cx.set_cursor(if over_link { Cursor::Pointer } else { Cursor::Text });
                let at = self.offset(*pos);
                let st = cx.state::<ProseState>();
                if !st.dragging {
                    return Status::Ignored;
                }
                if st.down_at.is_some_and(|d| (d.x - pos.x).abs() + (d.y - pos.y).abs() > 4.0) {
                    st.pressed_link = None;
                }
                if st.pressed_link.is_none() && st.head != at {
                    st.head = at;
                    cx.invalidate();
                }
                Status::Handled
            }
            Event::PointerUp { button: PointerButton::Left, .. } => {
                cx.release_pointer();
                let st = cx.state::<ProseState>();
                st.dragging = false;
                if let Some(i) = st.pressed_link.take() {
                    let at = st.anchor;
                    st.head = at;
                    if let (Some(f), Some((_, target))) = (&self.on_link, self.links.get(i)) {
                        let m = f(target.clone());
                        cx.emit(&m);
                    }
                }
                Status::Handled
            }
            Event::Key(k) if k.pressed => {
                let m = k.modifiers;
                if (m.super_key() ^ m.control()) && !m.alt()
                    && let Key::Character(c) = &k.key
                {
                    let done = match c.to_lowercase().as_str() {
                        "c" => self.command(cx, EditCommand::Copy),
                        "a" => self.command(cx, EditCommand::SelectAll),
                        _ => false,
                    };
                    if done {
                        return Status::Handled;
                    }
                }
                Status::Ignored
            }
            Event::Focus(false) => {
                let st = cx.state::<ProseState>();
                st.head = st.anchor;
                cx.invalidate();
                Status::Ignored
            }
            _ => Status::Ignored,
        }
    }

    fn command(&mut self, cx: &mut EventCx, command: EditCommand) -> bool {
        match command {
            EditCommand::Copy => {
                let r = cx.state::<ProseState>().range();
                if r.is_empty() {
                    return false;
                }
                let s = self.text[r].to_owned();
                cx.set_clipboard_text(&s);
                true
            }
            EditCommand::SelectAll => {
                let n = self.text.len();
                let st = cx.state::<ProseState>();
                (st.anchor, st.head) = (0, n);
                cx.invalidate();
                true
            }
            _ => false,
        }
    }

    fn can(&self, state: StateView, command: EditCommand) -> bool {
        match command {
            EditCommand::Copy => state.get::<ProseState>().is_some_and(|s| !s.range().is_empty()),
            EditCommand::SelectAll => true,
            _ => false,
        }
    }

    fn selection(&self, state: StateView) -> Option<String> {
        let r = state.get::<ProseState>()?.range();
        (!r.is_empty()).then(|| self.text[r].to_owned())
    }

    fn semantics(&self) -> Option<Semantics> {
        Some(Semantics { role: SemanticRole::Label, label: Some(self.text.clone()), ..Default::default() })
    }

    fn text(&self) -> Option<&str> {
        Some(&self.text)
    }
}

/// `text` in runs of whole lines (without the newline that ends each), and
/// how much of each is a list item's marker: an item is a run of its own.
fn hanging(text: &str) -> Vec<(Range<usize>, usize)> {
    let mut out: Vec<(Range<usize>, usize)> = Vec::new();
    let mut at = 0;
    for line in text.split('\n') {
        let range = at..at + line.len();
        at = range.end + 1;
        match (super::lists::item_marker(line), out.last_mut()) {
            (0, Some((plain, 0))) => plain.end = range.end,
            (marker, _) => out.push((range, marker)),
        }
    }
    out
}

/// The rectangle a wrapped layout's line takes, to find lines by.
#[allow(dead_code)]
fn line_rect(l: &TextLayout, i: usize) -> Option<Rect> {
    l.lines().get(i).map(|m| Rect::new(m.x, m.top, m.x + m.width, m.top + m.height))
}

#[cfg(test)]
mod tests {
    use super::hanging;

    #[test]
    fn list_items_hang_and_nothing_typed_is_lost() {
        let text = "two things:\nfirst\n\n1. one\n  - deeper\n\n10) ten\n- [ ] task\n3.14 isn't an item\n4. \n";
        let runs = hanging(text);
        let as_typed: Vec<&str> = runs.iter().map(|(r, _)| &text[r.clone()]).collect();
        assert_eq!(as_typed.join("\n"), text);
        let markers: Vec<&str> = runs.iter().filter(|(_, m)| *m > 0).map(|(r, m)| &text[r.start..r.start + m]).collect();
        assert_eq!(markers, ["1. ", "  - ", "10) ", "- [ ] "]);
    }
}
