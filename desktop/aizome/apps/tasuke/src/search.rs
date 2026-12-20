//! Fast cross-session and in-conversation full-text search for Tasuke's GUI.
//!
//! Indexes rendered text blocks of every loaded conversation (cached per
//! `(ConvId, transcript.revision)`) so keystroke-by-keystroke queries stay
//! instant across titles, user prompts, assistant Markdown answers, reasoning,
//! tool calls/outputs, notices, and errors.
//!
//! Block IDs within `Body::Answer` follow the exact `prose(...)` traversal order
//! of [`crate::markdown::view`], so byte ranges returned in [`SearchHit`] map
//! 1:1 to `TextLayout::selection_rects` for inline highlighting and exact
//! scroll-to-match positioning.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;

use crate::app::{ConvId, Conversation, Tasuke};
use crate::markdown::{self, Block, Doc};
use crate::transcript::{Body, Item, Millis};

/// Which kind of transcript content produced a search hit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HitKind {
    Title,
    User,
    Assistant,
    Thought,
    Tool,
    Notice,
    Error,
}

impl HitKind {
    pub fn label(self) -> &'static str {
        match self {
            HitKind::Title => "Title",
            HitKind::User => "You",
            HitKind::Assistant => "Assistant",
            HitKind::Thought => "Thought",
            HitKind::Tool => "Tool",
            HitKind::Notice => "Notice",
            HitKind::Error => "Error",
        }
    }

    pub fn matches_filter(self, filter: RoleFilter) -> bool {
        match filter {
            RoleFilter::All => true,
            RoleFilter::User => matches!(self, HitKind::User | HitKind::Title),
            RoleFilter::Assistant => matches!(self, HitKind::Assistant | HitKind::Notice | HitKind::Error),
            RoleFilter::Tools => self == HitKind::Tool,
            RoleFilter::Thoughts => self == HitKind::Thought,
        }
    }
}

/// Scope chip in the global session search palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SearchScope {
    #[default]
    All,
    Project,
    Current,
    Remote,
}

impl SearchScope {
    pub const ALL: [SearchScope; 4] = [Self::All, Self::Project, Self::Current, Self::Remote];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All sessions",
            Self::Project => "This project",
            Self::Current => "This thread",
            Self::Remote => "Remote",
        }
    }
}

/// Content-role filter chip shared by the search palette and in-thread find bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RoleFilter {
    #[default]
    All,
    User,
    Assistant,
    Tools,
    Thoughts,
}

impl RoleFilter {
    pub const ALL: [RoleFilter; 5] = [Self::All, Self::User, Self::Assistant, Self::Tools, Self::Thoughts];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::User => "You",
            Self::Assistant => "Assistant",
            Self::Tools => "Tools",
            Self::Thoughts => "Thoughts",
        }
    }
}

/// Result ordering in the global session search palette.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SortOrder {
    #[default]
    Relevance,
    Recent,
}

impl SortOrder {
    pub fn label(self) -> &'static str {
        match self {
            Self::Relevance => "Best match",
            Self::Recent => "Most recent",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Relevance => Self::Recent,
            Self::Recent => Self::Relevance,
        }
    }
}

/// Whether the global palette groups snippets under each session or lists every
/// occurrence flat for rapid sorting/stepping.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ResultLayout {
    #[default]
    BySession,
    Occurrences,
}

impl ResultLayout {
    pub fn label(self) -> &'static str {
        match self {
            Self::BySession => "By session",
            Self::Occurrences => "All occurrences",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::BySession => Self::Occurrences,
            Self::Occurrences => Self::BySession,
        }
    }
}

/// Peer session metadata attached to a remote FTS5 hit that may not be loaded
/// locally in the sidebar yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteHitTarget {
    pub machine: String,
    pub address: String,
    pub session_id: String,
    pub title: String,
    pub project: Option<String>,
    pub updated: Millis,
}

/// One occurrence inside a conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub conv: Option<ConvId>,
    pub remote: Option<RemoteHitTarget>,
    pub item_id: Option<u64>,
    pub kind: HitKind,
    /// Block index within `item_id` matching `markdown::view`'s `prose(...)` order
    /// (0 for single-block items like User/Reasoning/Notice/Error; 0 = target/summary,
    /// 1 = output for Tool items; `usize::MAX` for non-Prose table cells).
    pub block_id: usize,
    /// Byte range inside the target `Prose` block's rendered text.
    pub byte_range: Range<usize>,
    /// 0-based index among all hits in this conversation (for stepping in-thread).
    pub occurrence_in_conv: usize,
    pub snippet: String,
    pub snippet_match: Range<usize>,
}

/// Grouped hits for one session in the cross-session palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionResult {
    pub conv: Option<ConvId>,
    pub remote: Option<RemoteHitTarget>,
    pub title: String,
    pub project: Option<String>,
    pub updated: Millis,
    pub total_hits: usize,
    pub score: i64,
    pub hits: Vec<SearchHit>,
}

/// Flattened navigable entry in the global search palette (one occurrence with
/// its owning session metadata so arrow keys step cleanly across occurrences).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlatOccurrence {
    pub session_idx: usize,
    pub hit_idx: usize,
    pub session_title: String,
    pub project: Option<String>,
    pub remote_machine: Option<String>,
    pub updated: Millis,
    pub hit: SearchHit,
}

/// Compact summary shown on a filtered sidebar conversation card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarMatch {
    pub total_hits: usize,
    pub kind: HitKind,
    pub snippet: String,
    pub snippet_match: Range<usize>,
}

/// Open state of the floating global session search palette (`Cmd+Shift+F`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchPalette {
    pub query: String,
    pub scope: SearchScope,
    pub role: RoleFilter,
    pub sort: SortOrder,
    pub layout: ResultLayout,
    pub selected: usize,
    pub hovered: Option<usize>,
    pub remote_loading: bool,
    pub remote_generation: u64,
    pub remote_results: Vec<SessionResult>,
}

impl SearchPalette {
    pub fn open_with(query: String, scope: SearchScope) -> SearchPalette {
        SearchPalette {
            query,
            scope,
            role: RoleFilter::All,
            sort: SortOrder::Relevance,
            layout: ResultLayout::BySession,
            selected: 0,
            hovered: None,
            remote_loading: false,
            remote_generation: 0,
            remote_results: Vec::new(),
        }
    }
}

/// State of the in-conversation find bar (`Cmd+F`) and active transcript highlights.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TranscriptFind {
    pub open: bool,
    pub query: String,
    pub role: RoleFilter,
    pub active_conv: Option<ConvId>,
    pub active_hit: usize,
    /// Monotonically incremented each time the user explicitly jumps to a match.
    pub jump_seq: u64,
    /// Pending jump waiting for a remote peer transcript to finish loading.
    pub pending_remote_jump: Option<(ConvId, String)>,
}

impl TranscriptFind {
    pub fn is_highlighting(&self, conv: ConvId) -> bool {
        self.open && !self.query.trim().is_empty() && (self.active_conv.is_none() || self.active_conv == Some(conv))
    }

    pub fn bump_jump(&mut self) {
        self.jump_seq = self.jump_seq.wrapping_add(1).max(1);
    }
}

/// Precomputed highlight lookup for the currently viewed conversation.
#[derive(Clone, Debug, Default)]
pub struct ActiveHighlights {
    pub hits: Vec<SearchHit>,
    pub active_index: usize,
    pub jump_seq: u64,
    by_block: HashMap<(u64, usize), Vec<(Range<usize>, bool)>>,
    counts_by_item: HashMap<u64, usize>,
    active_item_id: Option<u64>,
    active_block_id: Option<usize>,
}

impl ActiveHighlights {
    pub fn build(conv: &Conversation, find: &TranscriptFind) -> Option<ActiveHighlights> {
        if !find.is_highlighting(conv.id) {
            return None;
        }
        let hits = search_conversation(conv, &find.query, find.role);
        let active_index = if hits.is_empty() { 0 } else { find.active_hit.min(hits.len() - 1) };
        let mut by_block: HashMap<(u64, usize), Vec<(Range<usize>, bool)>> = HashMap::new();
        let mut counts_by_item: HashMap<u64, usize> = HashMap::new();
        let mut active_item_id = None;
        let mut active_block_id = None;

        for (idx, h) in hits.iter().enumerate() {
            let Some(item_id) = h.item_id else { continue };
            let is_active = idx == active_index;
            if is_active {
                active_item_id = Some(item_id);
                active_block_id = Some(h.block_id);
            }
            *counts_by_item.entry(item_id).or_insert(0) += 1;
            if h.block_id != usize::MAX && !h.byte_range.is_empty() {
                by_block.entry((item_id, h.block_id)).or_default().push((h.byte_range.clone(), is_active));
            }
        }

        Some(ActiveHighlights {
            hits,
            active_index,
            jump_seq: find.jump_seq,
            by_block,
            counts_by_item,
            active_item_id,
            active_block_id,
        })
    }

    pub fn active_hit(&self) -> Option<&SearchHit> {
        self.hits.get(self.active_index)
    }

    pub fn active_item_id(&self) -> Option<u64> {
        self.active_item_id
    }

    pub fn active_block_id(&self) -> Option<usize> {
        self.active_block_id
    }

    pub fn for_block(&self, item_id: u64, block_id: usize) -> Vec<(Range<usize>, bool)> {
        self.by_block.get(&(item_id, block_id)).cloned().unwrap_or_default()
    }

    pub fn item_count(&self, item_id: u64) -> usize {
        self.counts_by_item.get(&item_id).copied().unwrap_or(0)
    }

    pub fn run_count(&self, items: &[Item], indices: &[usize]) -> usize {
        indices.iter().filter_map(|&i| items.get(i)).map(|item| self.item_count(item.id)).sum()
    }
}

#[derive(Clone, Debug)]
struct IndexedBlock {
    item_id: Option<u64>,
    kind: HitKind,
    block_id: usize,
    text: String,
}

#[derive(Clone, Debug)]
struct ConvIndex {
    revision: u64,
    title: String,
    blocks: Vec<IndexedBlock>,
}

thread_local! {
    static INDEX_CACHE: RefCell<HashMap<ConvId, ConvIndex>> = RefCell::new(HashMap::new());
}

/// Build (or return cached) rendered text blocks for `conv`.
fn with_conv_index<R>(conv: &Conversation, f: impl FnOnce(&ConvIndex) -> R) -> R {
    INDEX_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        let needs_rebuild = cache
            .get(&conv.id)
            .is_none_or(|idx| idx.revision != conv.transcript.revision || idx.title != conv.title);
        if needs_rebuild {
            let built = build_conv_index(conv);
            cache.insert(conv.id, built);
        }
        f(cache.get(&conv.id).expect("inserted above"))
    })
}

fn build_conv_index(conv: &Conversation) -> ConvIndex {
    let mut blocks = Vec::new();
    if !conv.title.trim().is_empty() {
        blocks.push(IndexedBlock {
            item_id: None,
            kind: HitKind::Title,
            block_id: 0,
            text: conv.title.clone(),
        });
    }
    for item in &conv.transcript.items {
        collect_item_blocks(item, &mut blocks);
    }
    ConvIndex { revision: conv.transcript.revision, title: conv.title.clone(), blocks }
}

fn collect_item_blocks(item: &Item, out: &mut Vec<IndexedBlock>) {
    match &item.body {
        Body::User { text, .. } => {
            if !text.is_empty() {
                out.push(IndexedBlock { item_id: Some(item.id), kind: HitKind::User, block_id: 0, text: text.clone() });
            }
        }
        Body::Answer(a) => {
            let mut next_block = 0usize;
            collect_doc_blocks(item.id, &a.doc, &mut next_block, out);
        }
        Body::Reasoning(r) => {
            let trimmed = r.text.trim();
            if !trimmed.is_empty() {
                out.push(IndexedBlock {
                    item_id: Some(item.id),
                    kind: HitKind::Thought,
                    block_id: 0,
                    text: trimmed.to_owned(),
                });
            }
        }
        Body::Tool(t) => {
            let summary = format!("{} {}", t.described.done, t.described.target);
            if !summary.trim().is_empty() {
                out.push(IndexedBlock { item_id: Some(item.id), kind: HitKind::Tool, block_id: 0, text: summary });
            }
            if let Some(output) = &t.output {
                let text = output.text.trim();
                if !text.is_empty() {
                    out.push(IndexedBlock {
                        item_id: Some(item.id),
                        kind: HitKind::Tool,
                        block_id: 1,
                        text: text.to_owned(),
                    });
                }
            }
        }
        Body::Notice { text, .. } => {
            if !text.is_empty() {
                out.push(IndexedBlock {
                    item_id: Some(item.id),
                    kind: HitKind::Notice,
                    block_id: 0,
                    text: text.clone(),
                });
            }
        }
        Body::Error { text, .. } => {
            if !text.is_empty() {
                out.push(IndexedBlock {
                    item_id: Some(item.id),
                    kind: HitKind::Error,
                    block_id: 0,
                    text: text.clone(),
                });
            }
        }
    }
}

/// Walk `Doc.blocks` in the exact `prose(...)` order of [`crate::markdown::view::doc`].
#[cfg(test)]
pub(crate) fn collect_doc_prose_texts(doc: &Doc) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut next_block = 0usize;
    collect_doc_blocks(0, doc, &mut next_block, &mut blocks);
    blocks.into_iter().filter(|b| b.block_id != usize::MAX).map(|b| b.text).collect()
}

fn collect_doc_blocks(item_id: u64, doc: &Doc, next_block: &mut usize, out: &mut Vec<IndexedBlock>) {
    collect_md_blocks(item_id, &doc.blocks, next_block, out);
}

fn collect_md_blocks(item_id: u64, blocks: &[Block], next_block: &mut usize, out: &mut Vec<IndexedBlock>) {
    for block in blocks {
        match block {
            Block::Paragraph(runs) | Block::Heading { runs, .. } => {
                let id = *next_block;
                *next_block += 1;
                let text = markdown::runs_text(runs);
                if !text.is_empty() {
                    out.push(IndexedBlock { item_id: Some(item_id), kind: HitKind::Assistant, block_id: id, text });
                }
            }
            Block::Code { lines, .. } => {
                let id = *next_block;
                *next_block += 1;
                let mut text = String::new();
                for (i, line) in lines.iter().enumerate() {
                    if i > 0 {
                        text.push('\n');
                    }
                    for run in line {
                        text.push_str(&run.text);
                    }
                }
                if !text.is_empty() {
                    out.push(IndexedBlock { item_id: Some(item_id), kind: HitKind::Assistant, block_id: id, text });
                }
            }
            Block::Quote(inner) | Block::Callout { blocks: inner, .. } => {
                collect_md_blocks(item_id, inner, next_block, out);
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_md_blocks(item_id, &item.blocks, next_block, out);
                }
            }
            Block::Table { head, rows, .. } => {
                // Table cells render via `rich_text` (not `prose`), so assign `usize::MAX`
                // while still indexing their text for search & item-level jump.
                let mut combined = String::new();
                for cell in head {
                    let t = markdown::runs_text(cell);
                    if !t.is_empty() {
                        if !combined.is_empty() {
                            combined.push_str(" | ");
                        }
                        combined.push_str(&t);
                    }
                }
                for row in rows {
                    for cell in row {
                        let t = markdown::runs_text(cell);
                        if !t.is_empty() {
                            if !combined.is_empty() {
                                combined.push_str(" | ");
                            }
                            combined.push_str(&t);
                        }
                    }
                }
                if !combined.is_empty() {
                    out.push(IndexedBlock {
                        item_id: Some(item_id),
                        kind: HitKind::Assistant,
                        block_id: usize::MAX,
                        text: combined,
                    });
                }
            }
            Block::Image { .. } | Block::Rule => {}
        }
    }
}

/// Split `raw` into quoted phrases and whitespace-delimited search terms.
pub fn parse_terms(raw: &str) -> Vec<String> {
    let mut terms = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        if ch == '"' {
            let t = cur.trim().to_owned();
            if !t.is_empty() {
                terms.push(t);
            }
            cur.clear();
            in_quotes = !in_quotes;
        } else if ch.is_whitespace() && !in_quotes {
            let t = cur.trim().to_owned();
            if !t.is_empty() {
                terms.push(t);
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    let tail = cur.trim().to_owned();
    if !tail.is_empty() {
        terms.push(tail);
    }
    terms
}

/// Find every match inside one loaded conversation (ordered chronologically for
/// `Cmd+F` prev/next stepping and inline highlights).
pub fn search_conversation(conv: &Conversation, query: &str, role: RoleFilter) -> Vec<SearchHit> {
    let trimmed = query.trim();
    let terms = parse_terms(trimmed);
    if terms.is_empty() {
        return Vec::new();
    }

    with_conv_index(conv, |idx| {
        let mut hits = Vec::new();
        for block in &idx.blocks {
            // In-conversation find steps through transcript items (skip Title).
            if block.kind == HitKind::Title || !block.kind.matches_filter(role) {
                continue;
            }
            let ranges = match_block_ranges(&block.text, trimmed, &terms);
            for range in ranges {
                let (snippet, s, e) = build_snippet(&block.text, range.clone(), 44, 72);
                let occ = hits.len();
                hits.push(SearchHit {
                    conv: Some(conv.id),
                    remote: None,
                    item_id: block.item_id,
                    kind: block.kind,
                    block_id: block.block_id,
                    byte_range: range,
                    occurrence_in_conv: occ,
                    snippet,
                    snippet_match: s..e,
                });
            }
        }
        hits
    })
}

/// Check if `conv` matches `query` for the sidebar filter (title, project/repo,
/// or full transcript content) and return total match count + best preview snippet.
pub fn sidebar_match(app: &Tasuke, conv: &Conversation, query: &str) -> Option<SidebarMatch> {
    let trimmed = query.trim();
    let terms = parse_terms(trimmed);
    if terms.is_empty() {
        return None;
    }

    // Metadata text (project id/name/repo) satisfies project-tag searches like `@sekka`.
    let meta_blob = conv.project.as_deref().map(|p| {
        let repo = app
            .projects
            .iter()
            .find(|proj| proj.id == p)
            .and_then(|proj| proj.paths.first())
            .and_then(|root| root.git_repo.as_deref())
            .unwrap_or("");
        format!("@{p} {} {repo}", app.project_name(p))
    });

    with_conv_index(conv, |idx| {
        let mut covered = vec![false; terms.len()];
        let mut total_hits = 0usize;
        let mut best: Option<(HitKind, String, Range<usize>)> = None;

        if let Some(ref meta) = meta_blob {
            for (ti, term) in terms.iter().enumerate() {
                if !find_all_case_insensitive(meta, term).is_empty() {
                    covered[ti] = true;
                }
            }
        }

        for block in &idx.blocks {
            let mut block_hits = Vec::new();
            if terms.len() > 1 {
                let phrase = find_all_case_insensitive(&block.text, trimmed);
                if !phrase.is_empty() {
                    for f in &mut covered {
                        *f = true;
                    }
                    block_hits.extend(phrase);
                }
            }
            for (ti, term) in terms.iter().enumerate() {
                let found = find_all_case_insensitive(&block.text, term);
                if !found.is_empty() {
                    covered[ti] = true;
                    for r in found {
                        if !block_hits.iter().any(|e| ranges_overlap(e, &r)) {
                            block_hits.push(r);
                        }
                    }
                }
            }
            if block_hits.is_empty() {
                continue;
            }
            block_hits.sort_by_key(|r| r.start);
            if block.kind != HitKind::Title {
                total_hits += block_hits.len();
            } else if total_hits == 0 {
                total_hits = block_hits.len();
            }
            // Prefer showing a transcript body snippet over repeating the title.
            let prefer = best.is_none() || (best.as_ref().is_some_and(|(k, _, _)| *k == HitKind::Title) && block.kind != HitKind::Title);
            if prefer {
                let (snip, s, e) = build_snippet(&block.text, block_hits[0].clone(), 28, 56);
                best = Some((block.kind, snip, s..e));
            }
        }

        if !covered.iter().all(|&ok| ok) {
            return None;
        }
        let (kind, snippet, snippet_match) = best.unwrap_or_else(|| (HitKind::Title, conv.title.clone(), 0..0));
        Some(SidebarMatch { total_hits, kind, snippet, snippet_match })
    })
}

/// Cross-session search powering the floating `Cmd+Shift+F` palette.
pub fn search_sessions(
    app: &Tasuke,
    query: &str,
    scope: SearchScope,
    role: RoleFilter,
    sort: SortOrder,
    remote_results: &[SessionResult],
    max_hits_per_session: usize,
) -> Vec<SessionResult> {
    let trimmed = query.trim();
    let terms = parse_terms(trimmed);
    if terms.is_empty() {
        return Vec::new();
    }

    let current_conv = app.active_conversation_id();
    let active_project = current_conv
        .and_then(|id| app.conversation(id))
        .and_then(|c| c.project.as_deref())
        .or(app.last_project.as_deref());

    let mut results: Vec<SessionResult> = Vec::new();
    let mut seen_remote_sessions: HashMap<(String, String), usize> = HashMap::new();

    for c in app.recent() {
        if c.is_empty() {
            continue;
        }
        match scope {
            SearchScope::All => {}
            SearchScope::Project => {
                if let Some(pid) = active_project
                    && c.project.as_deref() != Some(pid)
                {
                    continue;
                }
            }
            SearchScope::Current => {
                if Some(c.id) != current_conv {
                    continue;
                }
            }
            SearchScope::Remote => {
                if !c.is_remote() {
                    continue;
                }
            }
        }

        if let Some(res) = match_session(c, trimmed, &terms, role, max_hits_per_session) {
            if let Some(r) = &c.remote
                && let Some(sid) = &r.session_id
            {
                seen_remote_sessions.insert((r.address.clone(), sid.clone()), results.len());
            }
            results.push(res);
        }
    }

    // Merge remote FTS5 results from reachable peer daemons when scope includes remote.
    if matches!(scope, SearchScope::All | SearchScope::Remote | SearchScope::Project) {
        for r in remote_results {
            if scope == SearchScope::Project
                && let Some(pid) = active_project
                && r.project.as_deref() != Some(pid)
            {
                continue;
            }
            if let Some(target) = &r.remote
                && seen_remote_sessions.contains_key(&(target.address.clone(), target.session_id.clone()))
            {
                continue;
            }
            let filtered_hits: Vec<SearchHit> =
                r.hits.iter().filter(|h| h.kind.matches_filter(role)).take(max_hits_per_session).cloned().collect();
            if filtered_hits.is_empty() {
                continue;
            }
            let mut merged = r.clone();
            merged.hits = filtered_hits;
            results.push(merged);
        }
    }

    match sort {
        SortOrder::Relevance => results.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then(b.updated.cmp(&a.updated))
                .then(a.title.cmp(&b.title))
        }),
        SortOrder::Recent => results.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then(b.score.cmp(&a.score))
                .then(a.title.cmp(&b.title))
        }),
    }

    results
}

/// Flatten `SessionResult`s into an ordered navigable occurrence list for `↑`/`↓`.
pub fn flatten_occurrences(sessions: &[SessionResult]) -> Vec<FlatOccurrence> {
    let mut out = Vec::new();
    for (si, s) in sessions.iter().enumerate() {
        let remote_machine = s.remote.as_ref().map(|r| r.machine.clone());
        for (hi, h) in s.hits.iter().enumerate() {
            out.push(FlatOccurrence {
                session_idx: si,
                hit_idx: hi,
                session_title: s.title.clone(),
                project: s.project.clone(),
                remote_machine: remote_machine.clone(),
                updated: s.updated,
                hit: h.clone(),
            });
        }
    }
    out
}

fn match_session(
    conv: &Conversation,
    trimmed: &str,
    terms: &[String],
    role: RoleFilter,
    max_hits: usize,
) -> Option<SessionResult> {
    with_conv_index(conv, |idx| {
        let mut covered = vec![false; terms.len()];
        let mut all_hits: Vec<SearchHit> = Vec::new();
        let mut score: i64 = 0;
        let mut conv_occ = 0usize;

        for block in &idx.blocks {
            if !block.kind.matches_filter(role) {
                continue;
            }
            let mut block_ranges: Vec<Range<usize>> = Vec::new();
            if terms.len() > 1 {
                let phrase = find_all_case_insensitive(&block.text, trimmed);
                if !phrase.is_empty() {
                    for f in &mut covered {
                        *f = true;
                    }
                    score += 4000;
                    block_ranges.extend(phrase);
                }
            }
            for (ti, term) in terms.iter().enumerate() {
                let found = find_all_case_insensitive(&block.text, term);
                if !found.is_empty() {
                    covered[ti] = true;
                    for r in found {
                        if !block_ranges.iter().any(|e| ranges_overlap(e, &r)) {
                            block_ranges.push(r);
                        }
                    }
                }
            }
            if block_ranges.is_empty() {
                continue;
            }
            block_ranges.sort_by_key(|r| r.start);
            score += match block.kind {
                HitKind::Title => 2500,
                HitKind::User => 1200,
                HitKind::Assistant => 1000,
                HitKind::Tool => 700,
                HitKind::Thought => 600,
                HitKind::Notice | HitKind::Error => 800,
            };

            let remote_target = conv.remote.as_ref().and_then(|r| {
                r.session_id.as_ref().map(|sid| RemoteHitTarget {
                    machine: r.machine.clone(),
                    address: r.address.clone(),
                    session_id: sid.clone(),
                    title: conv.title.clone(),
                    project: conv.project.clone(),
                    updated: conv.updated,
                })
            });

            for range in block_ranges {
                let occ = if block.kind == HitKind::Title {
                    0
                } else {
                    let cur = conv_occ;
                    conv_occ += 1;
                    cur
                };
                let (snippet, s, e) = build_snippet(&block.text, range.clone(), 44, 72);
                all_hits.push(SearchHit {
                    conv: Some(conv.id),
                    remote: remote_target.clone(),
                    item_id: block.item_id,
                    kind: block.kind,
                    block_id: block.block_id,
                    byte_range: range,
                    occurrence_in_conv: occ,
                    snippet,
                    snippet_match: s..e,
                });
            }
        }

        if !covered.iter().all(|&ok| ok) || all_hits.is_empty() {
            return None;
        }

        let total_hits = all_hits.len();
        score += (total_hits as i64).min(50) * 60;
        if conv.pinned {
            score += 150;
        }
        all_hits.truncate(max_hits.max(1));

        Some(SessionResult {
            conv: Some(conv.id),
            remote: conv.remote.as_ref().and_then(|r| {
                r.session_id.as_ref().map(|sid| RemoteHitTarget {
                    machine: r.machine.clone(),
                    address: r.address.clone(),
                    session_id: sid.clone(),
                    title: conv.title.clone(),
                    project: conv.project.clone(),
                    updated: conv.updated,
                })
            }),
            title: conv.title.clone(),
            project: conv.project.clone(),
            updated: conv.updated,
            total_hits,
            score,
            hits: all_hits,
        })
    })
}

fn match_block_ranges(text: &str, full_trimmed: &str, terms: &[String]) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    if terms.len() > 1 {
        ranges.extend(find_all_case_insensitive(text, full_trimmed));
    }
    for term in terms {
        for r in find_all_case_insensitive(text, term) {
            if !ranges.iter().any(|e| ranges_overlap(e, &r)) {
                ranges.push(r);
            }
        }
    }
    ranges.sort_by_key(|r| r.start);
    ranges
}

fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Panic-free UTF-8 case-insensitive substring matcher returning byte ranges in `haystack`.
pub fn find_all_case_insensitive(haystack: &str, needle: &str) -> Vec<Range<usize>> {
    if haystack.is_empty() || needle.is_empty() {
        return Vec::new();
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let h = haystack.to_ascii_lowercase();
        let n = needle.to_ascii_lowercase();
        let mut out = Vec::new();
        let mut pos = 0;
        while let Some(rel) = h[pos..].find(&n) {
            let start = pos + rel;
            let end = start + n.len();
            out.push(start..end);
            pos = end;
        }
        return out;
    }

    let mut lowered = String::with_capacity(haystack.len());
    let mut starts: Vec<usize> = Vec::with_capacity(haystack.len() + 1);
    let mut ends: Vec<usize> = Vec::with_capacity(haystack.len() + 1);
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lch in ch.to_lowercase() {
            let mut buf = [0u8; 4];
            let s = lch.encode_utf8(&mut buf);
            for _ in 0..s.len() {
                starts.push(orig_start);
                ends.push(orig_end);
            }
            lowered.push(lch);
        }
    }

    let needle_lower = needle.to_lowercase();
    if needle_lower.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lowered[pos..].find(&needle_lower) {
        let l_start = pos + rel;
        let l_end = l_start + needle_lower.len();
        if l_start < starts.len() && l_end > 0 && l_end <= ends.len() {
            let orig_start = starts[l_start];
            let orig_end = ends[l_end - 1];
            if orig_start < orig_end
                && haystack.is_char_boundary(orig_start)
                && haystack.is_char_boundary(orig_end)
            {
                out.push(orig_start..orig_end);
            }
        }
        pos = l_end;
    }
    out
}

/// Extract a single-line context snippet around `match_range` in `text`,
/// returning `(snippet, match_start_in_snippet, match_end_in_snippet)`.
pub fn build_snippet(
    text: &str,
    match_range: Range<usize>,
    before_chars: usize,
    after_chars: usize,
) -> (String, usize, usize) {
    let m_start = match_range.start.min(text.len());
    let m_end = match_range.end.min(text.len()).max(m_start);

    let mut win_start = m_start;
    let mut count = 0;
    for (idx, _) in text[..m_start].char_indices().rev() {
        win_start = idx;
        count += 1;
        if count >= before_chars {
            break;
        }
    }
    if win_start > 0
        && let Some(ws) = text[win_start..m_start].find(char::is_whitespace)
        && ws < 14
    {
        win_start += ws;
        while win_start < m_start
            && text[win_start..].chars().next().is_some_and(char::is_whitespace)
        {
            win_start += text[win_start..].chars().next().map_or(1, char::len_utf8);
        }
    }

    let mut win_end = m_end;
    count = 0;
    for (rel, ch) in text[m_end..].char_indices() {
        win_end = m_end + rel + ch.len_utf8();
        count += 1;
        if count >= after_chars {
            break;
        }
    }

    let prefix_ellipsis = win_start > 0;
    let suffix_ellipsis = win_end < text.len();

    let mut out = String::new();
    if prefix_ellipsis {
        out.push('…');
    }

    let mut out_match_start = out.len();
    let mut out_match_end = out.len();
    let mut prev_ws = false;
    let mut started_match = false;

    for (rel, ch) in text[win_start..win_end].char_indices() {
        let abs = win_start + rel;
        if !started_match && abs >= m_start {
            out_match_start = out.len();
            started_match = true;
        }
        if ch.is_whitespace() {
            if !prev_ws && !(out.is_empty() || out == "…") {
                out.push(' ');
            }
            prev_ws = true;
        } else {
            out.push(ch);
            prev_ws = false;
        }
        let abs_end = abs + ch.len_utf8();
        if abs_end <= m_end {
            out_match_end = out.len();
        }
    }

    if out.ends_with(' ') {
        out.pop();
        out_match_end = out_match_end.min(out.len());
    }
    if suffix_ellipsis {
        out.push('…');
    }
    out_match_start = out_match_start.min(out_match_end).min(out.len());

    (out, out_match_start, out_match_end)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{Approval, Event, ToolCall, ToolOutput};
    use crate::app::Conversation;
    use crate::transcript::Transcript;

    fn sample_conversation() -> Conversation {
        let mut t = Transcript::new();
        t.user("How do I fix PipeWire rear line out?", 1_000);
        t.apply(Event::ReasoningDelta { text: "Check ALSA Auto-Mute Mode in PipeWire ACP.".into() }, 1_100);
        t.apply(
            Event::ToolCall {
                id: "t1".into(),
                call: ToolCall::new("run_command", serde_json::json!({"command": "wpctl status"})),
                needs: Approval::None,
            },
            1_200,
        );
        t.apply(
            Event::ToolOutput {
                id: "t1".into(),
                output: ToolOutput { text: "PipeWire Sink: Rear Line Out".into(), ..ToolOutput::default() },
            },
            1_300,
        );
        t.apply(
            Event::TextDelta {
                text: "# Audio Fix\n\nPatch **PipeWire** ACP config:\n\n```sh\nwpctl status\n```\n".into(),
            },
            1_400,
        );
        let mut c = Conversation::new_for_test(ConvId(1), 1_000);
        c.title = "PipeWire audio fix".into();
        c.transcript = t;
        c
    }

    #[test]
    fn search_conversation_aligns_with_markdown_prose_blocks() {
        let c = sample_conversation();
        let hits = search_conversation(&c, "pipewire", RoleFilter::All);
        // Hits in User, Reasoning, Tool output, and Answer paragraph.
        assert!(hits.len() >= 4, "got {} hits: {hits:#?}", hits.len());
        assert!(hits.iter().any(|h| h.kind == HitKind::User));
        assert!(hits.iter().any(|h| h.kind == HitKind::Thought));
        assert!(hits.iter().any(|h| h.kind == HitKind::Tool && h.block_id == 1));

        // Verify the Answer hit's byte range maps cleanly onto the stripped Prose block text
        // (without Markdown `**` syntax).
        let ans_hit = hits.iter().find(|h| h.kind == HitKind::Assistant).expect("assistant hit");
        let ans_item = c.transcript.items.iter().find(|i| Some(i.id) == ans_hit.item_id).unwrap();
        let Body::Answer(a) = &ans_item.body else { panic!("expected answer") };
        let prose_blocks = collect_doc_prose_texts(&a.doc);
        assert_eq!(prose_blocks[0], "Audio Fix");
        assert_eq!(prose_blocks[1], "Patch PipeWire ACP config:");
        assert_eq!(ans_hit.block_id, 1);
        assert_eq!(&prose_blocks[ans_hit.block_id][ans_hit.byte_range.clone()], "PipeWire");
    }

    #[test]
    fn role_filter_and_active_highlights_work() {
        let c = sample_conversation();
        let mut find = TranscriptFind {
            open: true,
            query: "pipewire".into(),
            role: RoleFilter::Assistant,
            active_conv: Some(c.id),
            active_hit: 0,
            jump_seq: 1,
            pending_remote_jump: None,
        };
        let hl = ActiveHighlights::build(&c, &find).expect("highlights");
        assert_eq!(hl.hits.len(), 1);
        let h = &hl.hits[0];
        let ranges = hl.for_block(h.item_id.unwrap(), h.block_id);
        assert_eq!(ranges.len(), 1);
        assert!(ranges[0].1, "first hit is active");

        find.role = RoleFilter::Tools;
        let tool_hl = ActiveHighlights::build(&c, &find).expect("tool highlights");
        assert_eq!(tool_hl.hits.len(), 1);
        assert_eq!(tool_hl.hits[0].kind, HitKind::Tool);
    }
}
