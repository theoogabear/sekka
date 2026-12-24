//! Tasuke's agent: the LLM client, the agent loop, its tools and the
//! command policy, skills, memory and sessions. UI-independent: the window
//! (`aizome-tasuke`) and the CLI (`tasuke ask`) drive it the same way.
//!
//! ```no_run
//! use tasuke_agent::{Agent, Decision, Event, Options, Session};
//!
//! let options = Options::from_config();
//! let session = Session::create(&options.data_dir).unwrap();
//! let turn = Agent::start(&session, "my sound stopped working", options);
//! for event in turn.events() {
//!     if let Event::ToolCall { id, needs, .. } = &event {
//!         if needs.asks() {
//!             turn.decide(id, Decision::Allow);
//!         }
//!     }
//! }
//! ```
//!
//! See apps/tasuke/DESIGN.md.

pub mod askpass;
mod acp;
mod agent;
mod anthropic;
pub mod bench;
pub mod changes;
pub mod chat;
mod claude_cli;
mod context;
mod delegate;
mod desktop;
mod event;
mod exec;
pub mod fleet_bridge;
pub mod git_state;
pub mod harness;
mod ids;
mod instructions;
pub mod import;
mod llm;
pub mod mcp_bridge;
pub mod memory;
mod memory_look;
mod memory_sql;
mod options;
pub mod policy;
pub mod pr_ci;
pub mod projects;
mod provider;
mod provider_tools;
pub mod remote_tool;
mod responses;
pub mod root;
pub mod session;
pub mod session_search;
pub mod skills;
mod subagents;
pub mod t3code_import;
mod textcalls;
pub mod title;
mod tools;
mod turn;
mod usage;
pub mod usage_history;
pub mod vision;
pub mod worktree;

pub use acp::shutdown_warm_acp;
pub use claude_cli::shutdown_warm_claude;
pub use agent::{Agent, Steer, TurnControl, TurnHandle};
pub use chat::{Attachment, Part};
pub use context::{PromptPart, added_to_prompt};
pub use event::{
    Approval, Decision, Event, FinishReason, Level, MouseButton, ScreenPoint, Subagent, SubagentStatus, ToolCall,
    ToolOutput, ToolStatus, Usage, UserOption, UserQuestion,
};
pub use fleet_bridge::{
    FleetBridge, FleetDispatchOptions, FleetDispatchResult, FleetMachineSummary, FleetSessionDetail, FleetSessionSummary,
    FleetTelemetryEntry, FleetToolOutcome,
};
pub use ids::{CallId, NoteId, SessionId, StepBudget, Timestamp, Tokens, TurnNumber};
pub use memory::check_project_instructions;
pub use memory::{
    AuditEntry, Cell, CustomTable, MAX_NOTE_CHARS, MAX_STATE_VALUE_CHARS, Memory, MemoryContents, MemoryError,
    MemoryScope, Note, NoteEdit, NoteHistoryEntry, Project, SnapshotInfo, SnapshotTier, SqlClass, SqlExecResult,
    SqlQueryResult, StateEntry, StateHistoryEntry, TableContents, TableLook, TableRow, TableRows,
};
pub use options::{Axis, Config, Coords, DEFAULT_PORT, DataDir, Options, read_api_key};
pub use session::{Entry, LinkedIssue, LinkedPr, Session, SessionWorktree};
pub use session_search::{
    SearchRole, SearchSort, SessionSearchHit, SessionSearchIndex, SessionSearchMatch, SessionSearchQuery,
    SessionSearchResults,
};
pub use skills::{Skill, Skills};
pub use title::{generate_title, sanitize_title};
pub use usage_history::UsageIndex;
pub use vision::{CaptureTarget, CapturedFrame, CropRect, PreflightInfo, VisionBuffer, VisionPolicy, WindowContext};

/// Encode raw bytes as standard base64.
pub fn encode_base64(data: &[u8]) -> String {
    crate::llm::base64(data)
}

/// Decode standard base64 (ignoring ASCII whitespace) into raw bytes.
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    crate::provider_tools::decode_base64(input)
}
