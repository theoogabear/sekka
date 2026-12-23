//! Incremental SQLite + FTS5 full-text search index over Tasuke's saved
//! session JSONL files (`sessions/*.jsonl`).
//!
//! Each `.jsonl` file is fingerprinted by `(mtime_secs, mtime_nanos, size_bytes)`
//! so repeated searches only re-parse conversations that changed since the last
//! refresh. The index lives at `<data_dir>/search.sqlite3` and rebuilds
//! automatically when `SCHEMA_VERSION` changes.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::event::{Event, ToolStatus};
use crate::ids::{SessionId, Timestamp};
use crate::options::DataDir;
use crate::session::{Record, make_title_with_attachments, read_records};

/// Increment whenever the derived schema changes; `search.sqlite3` is a pure
/// cache over `sessions/*.jsonl` and rebuilds automatically.
const SCHEMA_VERSION: i64 = 1;

/// Cap individual tool output text indexed per chunk so multi-megabyte dumps do
/// not bloat the FTS5 database.
const MAX_TOOL_OUTPUT_INDEX_BYTES: usize = 64 * 1024;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS indexed_files (
    path TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    mtime_secs INTEGER NOT NULL,
    mtime_nanos INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS session_meta (
    session_id TEXT PRIMARY KEY,
    source_path TEXT NOT NULL,
    title TEXT NOT NULL,
    project TEXT,
    created INTEGER NOT NULL,
    updated INTEGER NOT NULL,
    pinned INTEGER NOT NULL,
    completed INTEGER NOT NULL,
    first_asked TEXT NOT NULL,
    changes_made TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS session_chunks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    ordinal INTEGER NOT NULL,
    role TEXT NOT NULL,
    text TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_session_chunks_session ON session_chunks (session_id, ordinal);

CREATE VIRTUAL TABLE IF NOT EXISTS session_chunks_fts USING fts5(
    text,
    role UNINDEXED,
    session_id UNINDEXED,
    content='session_chunks',
    content_rowid='id',
    tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS session_chunks_ai AFTER INSERT ON session_chunks BEGIN
    INSERT INTO session_chunks_fts(rowid, text, role, session_id)
    VALUES (new.id, new.text, new.role, new.session_id);
END;

CREATE TRIGGER IF NOT EXISTS session_chunks_ad AFTER DELETE ON session_chunks BEGIN
    INSERT INTO session_chunks_fts(session_chunks_fts, rowid, text, role, session_id)
    VALUES ('delete', old.id, old.text, old.role, old.session_id);
END;

CREATE TRIGGER IF NOT EXISTS session_chunks_au AFTER UPDATE ON session_chunks BEGIN
    INSERT INTO session_chunks_fts(session_chunks_fts, rowid, text, role, session_id)
    VALUES ('delete', old.id, old.text, old.role, old.session_id);
    INSERT INTO session_chunks_fts(rowid, text, role, session_id)
    VALUES (new.id, new.text, new.role, new.session_id);
END;
";

/// Which part of a conversation a search hit came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchRole {
    Title,
    User,
    Assistant,
    Thought,
    Tool,
    Notice,
    Error,
}

impl SearchRole {
    pub fn as_str(self) -> &'static str {
        match self {
            SearchRole::Title => "title",
            SearchRole::User => "user",
            SearchRole::Assistant => "assistant",
            SearchRole::Thought => "thought",
            SearchRole::Tool => "tool",
            SearchRole::Notice => "notice",
            SearchRole::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<SearchRole> {
        match s {
            "title" => Some(SearchRole::Title),
            "user" => Some(SearchRole::User),
            "assistant" => Some(SearchRole::Assistant),
            "thought" => Some(SearchRole::Thought),
            "tool" => Some(SearchRole::Tool),
            "notice" => Some(SearchRole::Notice),
            "error" => Some(SearchRole::Error),
            _ => None,
        }
    }
}

/// How matching sessions are ordered in [`SessionSearchResults`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    #[default]
    Relevance,
    Recent,
}

/// Parameters for a structured cross-session search.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchQuery {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Empty means search all roles.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<SearchRole>,
    #[serde(default)]
    pub sort: SearchSort,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_session: Option<SessionId>,
    #[serde(default = "default_max_sessions")]
    pub max_sessions: usize,
    #[serde(default = "default_max_hits_per_session")]
    pub max_hits_per_session: usize,
}

fn default_max_sessions() -> usize {
    40
}

fn default_max_hits_per_session() -> usize {
    8
}

impl SessionSearchQuery {
    pub fn new(query: impl Into<String>) -> SessionSearchQuery {
        SessionSearchQuery {
            query: query.into(),
            project: None,
            roles: Vec::new(),
            sort: SearchSort::Relevance,
            exclude_session: None,
            max_sessions: default_max_sessions(),
            max_hits_per_session: default_max_hits_per_session(),
        }
    }
}

/// One occurrence inside a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub turn: u32,
    pub ordinal: u32,
    pub role: SearchRole,
    pub snippet: String,
    /// Byte start of the matched substring inside `snippet`.
    pub match_start: usize,
    /// Byte end of the matched substring inside `snippet`.
    pub match_end: usize,
    /// Byte offset of the match inside the indexed chunk text.
    pub text_offset: usize,
}

/// Grouped search matches for one saved session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchMatch {
    pub session_id: SessionId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub updated: Timestamp,
    pub pinned: bool,
    pub completed: bool,
    pub total_hits: usize,
    pub score: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_asked: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes_made: Vec<String>,
    pub hits: Vec<SessionSearchHit>,
}

/// Structured cross-session search response.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchResults {
    pub query: String,
    pub total_sessions: usize,
    pub total_hits: usize,
    pub sessions: Vec<SessionSearchMatch>,
}

/// Incremental full-text search index stored at `<data_dir>/search.sqlite3`.
pub struct SessionSearchIndex;

impl SessionSearchIndex {
    pub fn db_path(data_dir: &DataDir) -> PathBuf {
        data_dir.path().join("search.sqlite3")
    }

    /// Refresh the incremental FTS5 index for `data_dir` and execute `query`.
    pub fn search(data_dir: &DataDir, query: &SessionSearchQuery) -> Result<SessionSearchResults, String> {
        let trimmed = query.query.trim();
        if trimmed.is_empty() {
            return Ok(SessionSearchResults {
                query: String::new(),
                total_sessions: 0,
                total_hits: 0,
                sessions: Vec::new(),
            });
        }

        let mut conn = open_and_init(data_dir)?;
        refresh_index(&mut conn, data_dir)?;
        execute_search(&conn, query)
    }
}

fn open_and_init(data_dir: &DataDir) -> Result<Connection, String> {
    fs::create_dir_all(data_dir.path()).map_err(|e| format!("creating data dir: {e}"))?;
    let db_path = SessionSearchIndex::db_path(data_dir);
    let conn = Connection::open(&db_path).map_err(|e| format!("opening {}: {e}", db_path.display()))?;
    let _ = conn.pragma_update(None, "journal_mode", "WAL");
    let _ = conn.pragma_update(None, "synchronous", "NORMAL");

    let current_ver: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0)).unwrap_or(0);
    if current_ver != SCHEMA_VERSION {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS session_chunks_ai;
             DROP TRIGGER IF EXISTS session_chunks_ad;
             DROP TRIGGER IF EXISTS session_chunks_au;
             DROP TABLE IF EXISTS session_chunks_fts;
             DROP TABLE IF EXISTS session_chunks;
             DROP TABLE IF EXISTS session_meta;
             DROP TABLE IF EXISTS indexed_files;",
        )
        .map_err(|e| format!("migrating search schema: {e}"))?;
        conn.execute_batch(SCHEMA).map_err(|e| format!("initializing search schema: {e}"))?;
        conn.pragma_update(None, "user_version", SCHEMA_VERSION)
            .map_err(|e| format!("recording search schema version: {e}"))?;
    } else {
        conn.execute_batch(SCHEMA).map_err(|e| format!("initializing search schema: {e}"))?;
    }
    Ok(conn)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    mtime_secs: i64,
    mtime_nanos: i64,
    size_bytes: i64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).unwrap_or_default();
    Some(FileStamp {
        mtime_secs: dur.as_secs() as i64,
        mtime_nanos: dur.subsec_nanos() as i64,
        size_bytes: meta.len() as i64,
    })
}

fn collect_session_files(data_dir: &DataDir) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(entries) = fs::read_dir(data_dir.sessions()) else {
        return files;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") && path.is_file() {
            files.push(path);
        }
    }
    files
}

fn refresh_index(conn: &mut Connection, data_dir: &DataDir) -> Result<(), String> {
    let mut existing: HashMap<String, (String, FileStamp)> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT path, session_id, mtime_secs, mtime_nanos, size_bytes FROM indexed_files")
            .map_err(|e| format!("reading indexed_files: {e}"))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    FileStamp {
                        mtime_secs: row.get(2)?,
                        mtime_nanos: row.get(3)?,
                        size_bytes: row.get(4)?,
                    },
                ))
            })
            .map_err(|e| format!("querying indexed_files: {e}"))?;
        for row in rows.flatten() {
            existing.insert(row.0, (row.1, row.2));
        }
    }

    let files = collect_session_files(data_dir);
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(files.len());
    let mut to_index: Vec<(PathBuf, String, FileStamp)> = Vec::new();

    for path in files {
        let Some(stamp) = file_stamp(&path) else { continue };
        let key = path.to_string_lossy().into_owned();
        seen_paths.insert(key.clone());
        if existing.get(&key).is_some_and(|(_, old)| *old == stamp) {
            continue;
        }
        to_index.push((path, key, stamp));
    }

    let removed: Vec<(String, String)> = existing
        .into_iter()
        .filter(|(p, _)| !seen_paths.contains(p))
        .map(|(p, (sid, _))| (p, sid))
        .collect();

    if to_index.is_empty() && removed.is_empty() {
        return Ok(());
    }

    let tx = conn.transaction().map_err(|e| format!("starting search index tx: {e}"))?;

    for (path, sid) in removed {
        tx.execute("DELETE FROM session_chunks WHERE session_id = ?1", params![sid])
            .map_err(|e| format!("pruning chunks: {e}"))?;
        tx.execute("DELETE FROM session_meta WHERE session_id = ?1", params![sid])
            .map_err(|e| format!("pruning session_meta: {e}"))?;
        tx.execute("DELETE FROM indexed_files WHERE path = ?1", params![path])
            .map_err(|e| format!("pruning indexed_files: {e}"))?;
    }

    for (path, key, stamp) in to_index {
        let Some(parsed) = parse_session_file(&path, stamp) else {
            continue;
        };
        let sid = parsed.session_id.as_str();
        tx.execute("DELETE FROM session_chunks WHERE session_id = ?1", params![sid])
            .map_err(|e| format!("clearing chunks for {sid}: {e}"))?;
        tx.execute(
            "INSERT INTO session_meta
             (session_id, source_path, title, project, created, updated, pinned, completed, first_asked, changes_made)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(session_id) DO UPDATE SET
                source_path = excluded.source_path,
                title = excluded.title,
                project = excluded.project,
                created = excluded.created,
                updated = excluded.updated,
                pinned = excluded.pinned,
                completed = excluded.completed,
                first_asked = excluded.first_asked,
                changes_made = excluded.changes_made",
            params![
                sid,
                key,
                parsed.title,
                parsed.project,
                parsed.created.0 as i64,
                parsed.updated.0 as i64,
                i64::from(parsed.pinned),
                i64::from(parsed.completed),
                parsed.first_asked,
                serde_json::to_string(&parsed.changes_made).unwrap_or_else(|_| "[]".into()),
            ],
        )
        .map_err(|e| format!("upserting session_meta for {sid}: {e}"))?;

        {
            let mut insert_chunk = tx
                .prepare_cached(
                    "INSERT INTO session_chunks (session_id, turn, ordinal, role, text)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(|e| format!("preparing chunk insert: {e}"))?;
            for chunk in parsed.chunks {
                if chunk.text.trim().is_empty() {
                    continue;
                }
                insert_chunk
                    .execute(params![sid, i64::from(chunk.turn), i64::from(chunk.ordinal), chunk.role.as_str(), chunk.text])
                    .map_err(|e| format!("inserting chunk for {sid}: {e}"))?;
            }
        }

        tx.execute(
            "INSERT INTO indexed_files (path, session_id, mtime_secs, mtime_nanos, size_bytes)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET
                session_id = excluded.session_id,
                mtime_secs = excluded.mtime_secs,
                mtime_nanos = excluded.mtime_nanos,
                size_bytes = excluded.size_bytes",
            params![key, sid, stamp.mtime_secs, stamp.mtime_nanos, stamp.size_bytes],
        )
        .map_err(|e| format!("updating indexed_files for {sid}: {e}"))?;
    }

    tx.commit().map_err(|e| format!("committing search index tx: {e}"))?;
    Ok(())
}

struct ParsedChunk {
    turn: u32,
    ordinal: u32,
    role: SearchRole,
    text: String,
}

struct ParsedSession {
    session_id: SessionId,
    title: String,
    project: Option<String>,
    created: Timestamp,
    updated: Timestamp,
    pinned: bool,
    completed: bool,
    first_asked: String,
    changes_made: Vec<String>,
    chunks: Vec<ParsedChunk>,
}

fn parse_session_file(path: &Path, stamp: FileStamp) -> Option<ParsedSession> {
    let stem = path.file_stem().and_then(|s| s.to_str())?;
    let session_id = SessionId::parse(stem)?;
    let records = read_records(path).ok()?;

    let updated = Timestamp(stamp.mtime_secs.max(0) as u64);
    let mut created = None;
    let mut title = String::new();
    let mut project = None;
    let mut pinned = false;
    let mut completed = false;
    let mut first_asked = String::new();
    let mut changes_made: Vec<String> = Vec::new();
    let mut pending_asking: HashMap<String, String> = HashMap::new();

    let mut chunks: Vec<ParsedChunk> = Vec::new();
    let mut ordinal: u32 = 1; // 0 reserved for Title
    let mut open_answer: Option<(u32, String)> = None;
    let mut open_thought: Option<(u32, String)> = None;
    let mut tool_chunk_by_call: HashMap<String, usize> = HashMap::new();

    let flush_answer = |open_answer: &mut Option<(u32, String)>, chunks: &mut Vec<ParsedChunk>, ordinal: &mut u32| {
        if let Some((turn, text)) = open_answer.take()
            && !text.trim().is_empty()
        {
            chunks.push(ParsedChunk { turn, ordinal: *ordinal, role: SearchRole::Assistant, text });
            *ordinal += 1;
        }
    };
    let flush_thought = |open_thought: &mut Option<(u32, String)>, chunks: &mut Vec<ParsedChunk>, ordinal: &mut u32| {
        if let Some((turn, text)) = open_thought.take()
            && !text.trim().is_empty()
        {
            chunks.push(ParsedChunk { turn, ordinal: *ordinal, role: SearchRole::Thought, text });
            *ordinal += 1;
        }
    };

    for record in records {
        match record {
            Record::Meta { created: c, .. } if created.is_none() => created = Some(c),
            Record::Title { title: name, .. } => title = name,
            Record::Project { project: p, .. } => project = p,
            Record::Pinned { pinned: pin, .. } => pinned = pin,
            Record::Completed { completed: done, .. } => completed = done,
            Record::User { turn, text, attachments, .. } => {
                flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                if title.is_empty() {
                    title = make_title_with_attachments(&text, &attachments);
                }
                if first_asked.is_empty() && !text.trim().is_empty() {
                    first_asked = text.clone();
                }
                if !text.trim().is_empty() {
                    chunks.push(ParsedChunk { turn: turn.0, ordinal, role: SearchRole::User, text });
                    ordinal += 1;
                }
            }
            Record::Event { turn, event } => match event {
                Event::Steered { text, .. } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                    if !text.trim().is_empty() {
                        chunks.push(ParsedChunk { turn: turn.0, ordinal, role: SearchRole::User, text });
                        ordinal += 1;
                    }
                }
                Event::TextDelta { text } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    match &mut open_answer {
                        Some((_, buf)) => buf.push_str(&text),
                        None => open_answer = Some((turn.0, text)),
                    }
                }
                Event::ReasoningDelta { text } => {
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                    match &mut open_thought {
                        Some((_, buf)) => buf.push_str(&text),
                        None => open_thought = Some((turn.0, text)),
                    }
                }
                Event::ToolCall { id, call, needs } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                    let summary = call.summary();
                    if needs.asks() {
                        pending_asking.insert(id.as_str().to_owned(), summary.clone());
                    }
                    let idx = chunks.len();
                    chunks.push(ParsedChunk { turn: turn.0, ordinal, role: SearchRole::Tool, text: summary });
                    ordinal += 1;
                    tool_chunk_by_call.insert(id.as_str().to_owned(), idx);
                }
                Event::ToolOutput { id, output } => {
                    if output.status == ToolStatus::Done
                        && let Some(what) = pending_asking.remove(id.as_str())
                    {
                        changes_made.push(what);
                    }
                    let trimmed_out = output.text.trim();
                    if !trimmed_out.is_empty() {
                        let clipped = clip_utf8(trimmed_out, MAX_TOOL_OUTPUT_INDEX_BYTES);
                        if let Some(&idx) = tool_chunk_by_call.get(id.as_str()) {
                            chunks[idx].text.push('\n');
                            chunks[idx].text.push_str(clipped);
                        } else {
                            chunks.push(ParsedChunk {
                                turn: turn.0,
                                ordinal,
                                role: SearchRole::Tool,
                                text: clipped.to_owned(),
                            });
                            ordinal += 1;
                        }
                    }
                }
                Event::Notice { text, .. } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                    if !text.trim().is_empty() {
                        chunks.push(ParsedChunk { turn: turn.0, ordinal, role: SearchRole::Notice, text });
                        ordinal += 1;
                    }
                }
                Event::Error { text, .. } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                    if !text.trim().is_empty() {
                        chunks.push(ParsedChunk { turn: turn.0, ordinal, role: SearchRole::Error, text });
                        ordinal += 1;
                    }
                }
                Event::TurnFinished { .. } => {
                    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
                    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);
                }
                _ => {}
            },
            _ => {}
        }
    }
    flush_thought(&mut open_thought, &mut chunks, &mut ordinal);
    flush_answer(&mut open_answer, &mut chunks, &mut ordinal);

    if !title.trim().is_empty() {
        chunks.insert(0, ParsedChunk { turn: 0, ordinal: 0, role: SearchRole::Title, text: title.clone() });
    }

    Some(ParsedSession {
        session_id,
        title,
        project,
        created: created.unwrap_or(updated),
        updated,
        pinned,
        completed,
        first_asked,
        changes_made,
        chunks,
    })
}

fn clip_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Parsed query terms: quoted phrases stay intact; bare words split on whitespace.
#[derive(Debug)]
struct ParsedTerms {
    /// Terms to verify case-insensitively across each matching session.
    terms: Vec<String>,
    /// Safe FTS5 `MATCH` expression using OR of prefix-matched tokens, or `None`
    /// when the query contains only punctuation (handled by fallback substring scan).
    fts_expr: Option<String>,
}

fn parse_query_terms(raw: &str) -> ParsedTerms {
    let mut terms: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for ch in raw.chars() {
        if ch == '"' {
            if in_quotes {
                let t = cur.trim().to_owned();
                if !t.is_empty() {
                    terms.push(t);
                }
                cur.clear();
                in_quotes = false;
            } else {
                let t = cur.trim().to_owned();
                if !t.is_empty() {
                    terms.push(t);
                }
                cur.clear();
                in_quotes = true;
            }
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

    // Extract alphanumeric tokens for FTS5 candidate retrieval (unicode61 tokenizer).
    let mut fts_tokens: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for term in &terms {
        for tok in term.split(|c: char| !c.is_alphanumeric()) {
            if tok.is_empty() {
                continue;
            }
            let lower = tok.to_lowercase();
            if seen.insert(lower.clone()) {
                fts_tokens.push(format!("\"{}\"*", lower.replace('"', "")));
            }
        }
    }

    let fts_expr = if fts_tokens.is_empty() { None } else { Some(fts_tokens.join(" OR ")) };
    ParsedTerms { terms, fts_expr }
}

struct CandidateChunk {
    session_id: String,
    turn: u32,
    ordinal: u32,
    role: SearchRole,
    text: String,
    bm25: f64,
}

struct SessionMetaRow {
    title: String,
    project: Option<String>,
    updated: Timestamp,
    pinned: bool,
    completed: bool,
    first_asked: String,
    changes_made: Vec<String>,
}

fn execute_search(conn: &Connection, query: &SessionSearchQuery) -> Result<SessionSearchResults, String> {
    let parsed = parse_query_terms(&query.query);
    if parsed.terms.is_empty() {
        return Ok(SessionSearchResults {
            query: query.query.trim().to_owned(),
            total_sessions: 0,
            total_hits: 0,
            sessions: Vec::new(),
        });
    }

    let role_filter: Option<HashSet<SearchRole>> =
        if query.roles.is_empty() { None } else { Some(query.roles.iter().copied().collect()) };
    let exclude_id = query.exclude_session.as_ref().map(SessionId::as_str);

    // Fetch candidate chunks via FTS5 when possible, else fall back to scanning chunks
    // (for punctuation-only queries like "::" or "->").
    let mut candidates: Vec<CandidateChunk> = Vec::new();
    if let Some(ref fts_expr) = parsed.fts_expr {
        let mut stmt = conn
            .prepare(
                "SELECT c.session_id, c.turn, c.ordinal, c.role, c.text, bm25(session_chunks_fts)
                 FROM session_chunks_fts
                 JOIN session_chunks c ON c.id = session_chunks_fts.rowid
                 JOIN session_meta m ON m.session_id = c.session_id
                 WHERE session_chunks_fts MATCH ?1
                   AND (?2 IS NULL OR m.project = ?2)
                   AND (?3 IS NULL OR c.session_id != ?3)
                 ORDER BY bm25(session_chunks_fts) ASC
                 LIMIT 2000",
            )
            .map_err(|e| format!("preparing FTS5 search: {e}"))?;
        let rows = stmt
            .query_map(params![fts_expr, query.project.as_deref(), exclude_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, f64>(5)?,
                ))
            })
            .map_err(|e| format!("running FTS5 search: {e}"))?;
        for row in rows.flatten() {
            let Some(role) = SearchRole::parse(&row.3) else { continue };
            if role_filter.as_ref().is_some_and(|set| !set.contains(&role)) {
                continue;
            }
            candidates.push(CandidateChunk {
                session_id: row.0,
                turn: row.1.max(0) as u32,
                ordinal: row.2.max(0) as u32,
                role,
                text: row.4,
                bm25: row.5,
            });
        }
    } else {
        let needle_like = format!("%{}%", escape_like(&parsed.terms[0]));
        let mut stmt = conn
            .prepare(
                "SELECT c.session_id, c.turn, c.ordinal, c.role, c.text
                 FROM session_chunks c
                 JOIN session_meta m ON m.session_id = c.session_id
                 WHERE lower(c.text) LIKE lower(?1) ESCAPE '\\'
                   AND (?2 IS NULL OR m.project = ?2)
                   AND (?3 IS NULL OR c.session_id != ?3)
                 LIMIT 2000",
            )
            .map_err(|e| format!("preparing fallback search: {e}"))?;
        let rows = stmt
            .query_map(params![needle_like, query.project.as_deref(), exclude_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|e| format!("running fallback search: {e}"))?;
        for row in rows.flatten() {
            let Some(role) = SearchRole::parse(&row.3) else { continue };
            if role_filter.as_ref().is_some_and(|set| !set.contains(&role)) {
                continue;
            }
            candidates.push(CandidateChunk {
                session_id: row.0,
                turn: row.1.max(0) as u32,
                ordinal: row.2.max(0) as u32,
                role,
                text: row.4,
                bm25: -1.0,
            });
        }
    }

    // Group candidate chunks by session_id.
    let mut by_session: HashMap<String, Vec<CandidateChunk>> = HashMap::new();
    for c in candidates {
        by_session.entry(c.session_id.clone()).or_default().push(c);
    }
    if by_session.is_empty() {
        return Ok(SessionSearchResults {
            query: query.query.trim().to_owned(),
            total_sessions: 0,
            total_hits: 0,
            sessions: Vec::new(),
        });
    }

    // Load metadata for candidate sessions.
    let mut meta_map: HashMap<String, SessionMetaRow> = HashMap::with_capacity(by_session.len());
    {
        let mut stmt = conn
            .prepare(
                "SELECT title, project, updated, pinned, completed, first_asked, changes_made
                 FROM session_meta
                 WHERE session_id = ?1",
            )
            .map_err(|e| format!("preparing meta lookup: {e}"))?;
        for sid in by_session.keys() {
            if let Ok(row) = stmt.query_row(params![sid], |r| {
                let changes_json: String = r.get(6)?;
                let changes_made: Vec<String> = serde_json::from_str(&changes_json).unwrap_or_default();
                Ok(SessionMetaRow {
                    title: r.get(0)?,
                    project: r.get(1)?,
                    updated: Timestamp(r.get::<_, i64>(2)?.max(0) as u64),
                    pinned: r.get::<_, i64>(3)? != 0,
                    completed: r.get::<_, i64>(4)? != 0,
                    first_asked: r.get(5)?,
                    changes_made,
                })
            }) {
                meta_map.insert(sid.clone(), row);
            }
        }
    }

    let full_trimmed = query.query.trim();
    let max_hits_per_session = query.max_hits_per_session.max(1);
    let mut matched_sessions: Vec<SessionSearchMatch> = Vec::new();
    let mut grand_total_hits: usize = 0;

    for (sid, mut chunks) in by_session {
        let Some(session_id) = SessionId::parse(&sid) else { continue };
        let Some(meta) = meta_map.remove(&sid) else { continue };

        // Sort chunks in chronological transcript order for clean occurrence stepping.
        chunks.sort_by_key(|c| (c.turn, c.ordinal));

        let mut covered_terms: Vec<bool> = vec![false; parsed.terms.len()];
        let mut all_hits: Vec<SessionSearchHit> = Vec::new();
        let mut score: f64 = 0.0;

        for chunk in &chunks {
            let mut chunk_ranges: Vec<Range<usize>> = Vec::new();

            // Prefer full-phrase matches first when multi-word query appears contiguously.
            if parsed.terms.len() > 1 {
                let phrase_ranges = find_all_case_insensitive(&chunk.text, full_trimmed);
                if !phrase_ranges.is_empty() {
                    for flag in &mut covered_terms {
                        *flag = true;
                    }
                    score += 4000.0;
                    chunk_ranges.extend(phrase_ranges);
                }
            }

            for (ti, term) in parsed.terms.iter().enumerate() {
                let ranges = find_all_case_insensitive(&chunk.text, term);
                if !ranges.is_empty() {
                    covered_terms[ti] = true;
                    for r in ranges {
                        if !chunk_ranges.iter().any(|existing| ranges_overlap(existing, &r)) {
                            chunk_ranges.push(r);
                        }
                    }
                }
            }

            if chunk_ranges.is_empty() {
                continue;
            }

            chunk_ranges.sort_by_key(|r| r.start);
            // FTS5 bm25() returns negative scores where more negative = better match.
            score += (-chunk.bm25).max(0.1) * 1000.0;
            if chunk.role == SearchRole::Title {
                score += 2500.0;
            }

            for range in chunk_ranges {
                let (snippet, match_start, match_end) = build_snippet(&chunk.text, range.clone(), 56, 96);
                all_hits.push(SessionSearchHit {
                    turn: chunk.turn,
                    ordinal: chunk.ordinal,
                    role: chunk.role,
                    snippet,
                    match_start,
                    match_end,
                    text_offset: range.start,
                });
            }
        }

        // Require all query terms to appear somewhere in the session.
        if !covered_terms.iter().all(|&hit| hit) || all_hits.is_empty() {
            continue;
        }

        let total_hits = all_hits.len();
        grand_total_hits += total_hits;
        all_hits.truncate(max_hits_per_session);

        matched_sessions.push(SessionSearchMatch {
            session_id,
            title: meta.title,
            project: meta.project,
            updated: meta.updated,
            pinned: meta.pinned,
            completed: meta.completed,
            total_hits,
            score: score.round() as i64 + (total_hits as i64 * 50),
            first_asked: meta.first_asked,
            changes_made: meta.changes_made,
            hits: all_hits,
        });
    }

    match query.sort {
        SearchSort::Relevance => matched_sessions.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then(b.updated.cmp(&a.updated))
                .then(a.session_id.as_str().cmp(b.session_id.as_str()))
        }),
        SearchSort::Recent => matched_sessions.sort_by(|a, b| {
            b.updated
                .cmp(&a.updated)
                .then(b.score.cmp(&a.score))
                .then(a.session_id.as_str().cmp(b.session_id.as_str()))
        }),
    }

    let total_sessions = matched_sessions.len();
    matched_sessions.truncate(query.max_sessions.max(1));

    Ok(SessionSearchResults {
        query: full_trimmed.to_owned(),
        total_sessions,
        total_hits: grand_total_hits,
        sessions: matched_sessions,
    })
}

fn ranges_overlap(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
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

    // Unicode path: map every lowered byte back to its originating char boundary in `haystack`.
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

    // Find char-based window start and end around `m_start..m_end`.
    let mut win_start = m_start;
    let mut count = 0;
    for (idx, _) in text[..m_start].char_indices().rev() {
        win_start = idx;
        count += 1;
        if count >= before_chars {
            break;
        }
    }
    // Snap forward to a word boundary if we cut mid-word (without crossing `m_start`).
    if win_start > 0
        && let Some(ws) = text[win_start..m_start].find(char::is_whitespace)
        && ws < 16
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

    // Collapse whitespace runs to a single space while tracking exact match span.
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
    use crate::event::{Approval, ToolCall, ToolOutput};
    use crate::ids::{CallId, TurnNumber};
    use crate::session::{Session, Writer};

    fn temp_dir() -> DataDir {
        let p = std::env::temp_dir().join(format!(
            "tasuke-search-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&p).unwrap();
        DataDir::new(p)
    }

    #[test]
    fn fts5_indexes_and_finds_hits_across_roles_and_projects() {
        let dir = temp_dir();
        let a = Session::create_in_project(&dir, Some("sekka")).unwrap();
        let mut wa = Writer::open(&a).unwrap();
        wa.append(&Record::User {
            turn: TurnNumber(1),
            text: "My PipeWire audio stopped working on rear line out".into(),
            attachments: vec![],
            at: Timestamp(100),
        })
        .unwrap();
        wa.append(&Record::Event {
            turn: TurnNumber(1),
            event: Event::ReasoningDelta { text: "Checking ALSA Auto-Mute Mode for lineout.".into() },
        })
        .unwrap();
        let cid = CallId::new("c1");
        wa.append(&Record::Event {
            turn: TurnNumber(1),
            event: Event::ToolCall {
                id: cid.clone(),
                call: ToolCall::RunAsRoot {
                    command: "systemctl unmask pipewire.socket".into(),
                    purpose: String::new(),
                    timeout_seconds: 60,
                },
                needs: Approval::AskRoot { reason: "root".into() },
            },
        })
        .unwrap();
        wa.append(&Record::Event {
            turn: TurnNumber(1),
            event: Event::ToolOutput { id: cid, output: ToolOutput::done("Unmasked pipewire.socket cleanly") },
        })
        .unwrap();
        wa.append(&Record::Event {
            turn: TurnNumber(1),
            event: Event::TextDelta { text: "PipeWire is running again and lineout is unmuted.".into() },
        })
        .unwrap();

        let b = Session::create_in_project(&dir, Some("other")).unwrap();
        let mut wb = Writer::open(&b).unwrap();
        wb.append(&Record::User {
            turn: TurnNumber(1),
            text: "Set my time zone to Tokyo".into(),
            attachments: vec![],
            at: Timestamp(200),
        })
        .unwrap();

        // Prefix match across multiple roles.
        let res = SessionSearchIndex::search(&dir, &SessionSearchQuery::new("pipew")).unwrap();
        assert_eq!(res.total_sessions, 1);
        assert_eq!(res.sessions[0].session_id, *a.id());
        assert!(res.sessions[0].total_hits >= 3);
        assert!(res.sessions[0].hits.iter().any(|h| h.role == SearchRole::Assistant));
        assert!(res.sessions[0].hits.iter().any(|h| h.role == SearchRole::Tool));
        for hit in &res.sessions[0].hits {
            assert!(hit.match_start < hit.match_end);
            assert!(hit.snippet[hit.match_start..hit.match_end].eq_ignore_ascii_case("pipew"));
        }

        // Role filter isolates reasoning hits only.
        let mut thought_q = SessionSearchQuery::new("Auto-Mute");
        thought_q.roles = vec![SearchRole::Thought];
        let thought_res = SessionSearchIndex::search(&dir, &thought_q).unwrap();
        assert_eq!(thought_res.total_sessions, 1);
        assert!(thought_res.sessions[0].hits.iter().all(|h| h.role == SearchRole::Thought));

        // Project filter excludes non-matching project.
        let mut proj_q = SessionSearchQuery::new("Tokyo");
        proj_q.project = Some("sekka".into());
        assert_eq!(SessionSearchIndex::search(&dir, &proj_q).unwrap().total_sessions, 0);

        // Incremental update detects newly appended turn immediately.
        wb.append(&Record::User {
            turn: TurnNumber(2),
            text: "Also check pipewire in Tokyo".into(),
            attachments: vec![],
            at: Timestamp(300),
        })
        .unwrap();
        let res2 = SessionSearchIndex::search(&dir, &SessionSearchQuery::new("pipewire")).unwrap();
        assert_eq!(res2.total_sessions, 2);

        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn a_message_sent_into_a_running_turn_is_found_as_the_persons() {
        let dir = temp_dir();
        let s = Session::create_in_project(&dir, Some("sekka")).unwrap();
        let mut w = Writer::open(&s).unwrap();
        let turn = TurnNumber(1);
        let say = |text: &str| Record::Event { turn, event: Event::TextDelta { text: text.into() } };
        w.append(&Record::User { turn, text: "Move the photos".into(), attachments: vec![], at: Timestamp(100) }).unwrap();
        w.append(&say("Copying them ")).unwrap();
        w.append(&Record::Event {
            turn,
            event: Event::Steered {
                id: "s1".into(),
                text: "leave out the quixotic folder".into(),
                attachments: vec![],
                at: Timestamp(200),
            },
        })
        .unwrap();
        w.append(&say("without it.")).unwrap();

        let found = SessionSearchIndex::search(&dir, &SessionSearchQuery::new("quixotic")).unwrap();
        assert_eq!(found.total_sessions, 1);
        assert_eq!(found.sessions[0].title, "Move the photos", "the title stays the first message's");
        assert!(found.sessions[0].hits.iter().all(|h| h.role == SearchRole::User), "{:?}", found.sessions[0].hits);
        // What was said before it and after it are two answers.
        let across = SessionSearchIndex::search(&dir, &SessionSearchQuery::new("them without")).unwrap();
        assert!(across.sessions.iter().flat_map(|s| &s.hits).all(|h| !h.snippet.contains("them without")));
        fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn unicode_and_punctuation_queries_never_panic() {
        let sample = "prefix İstanbul foo::bar RÉSUMÉ suffix";
        let hits = find_all_case_insensitive(sample, "résumé");
        assert_eq!(hits.len(), 1);
        let (snip, s, e) = build_snippet(sample, hits[0].clone(), 6, 4);
        assert!(s < e && e <= snip.len());
        assert!(snip.is_char_boundary(s) && snip.is_char_boundary(e));
        assert_eq!(&snip[s..e], "RÉSUMÉ");

        // Multi-byte case-expansion character (`İ` -> `i\u{307}`) before match never shifts offsets.
        let punct = find_all_case_insensitive("İstanbul foo::bar", "::");
        assert_eq!(punct.len(), 1);
        assert_eq!(&"İstanbul foo::bar"[punct[0].clone()], "::");
    }
}
