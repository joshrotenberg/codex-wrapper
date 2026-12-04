//! Read-side access to the CLI's on-disk session logs.
//!
//! Read-only. Mutation goes through the CLI, via
//! [`ArchiveCommand`](crate::ArchiveCommand) and
//! [`DeleteCommand`](crate::DeleteCommand).
//!
//! # On-disk layout
//!
//! ```text
//! $CODEX_HOME/sessions/<YYYY>/<MM>/<DD>/rollout-<ISO8601>-<uuid>.jsonl
//! ```
//!
//! A reverted thread's file is named `rollout-<ISO8601>-<uuid>_<uuid>.jsonl`:
//! the thread id, then the id of that rollout.
//!
//! The CLI compresses older sessions to `.jsonl.zst`, and restores the plain
//! file when one is resumed. Either path reads whichever of the two exists.
//!
//! The date partitioning is why [`SessionQuery::after`] and
//! [`SessionQuery::before`] are cheap: they filter directories, without opening
//! a file.
//!
//! # Two envelope generations
//!
//! A real machine holds sessions written by many CLI versions, and the line
//! format changed. Both were found on one machine while writing this, 205
//! files spanning both:
//!
//! **Modern**, from around 0.47 onward. Every line is an envelope:
//!
//! ```json
//! {"timestamp":"...","type":"session_meta","payload":{"id":"...","cwd":"..."}}
//! {"timestamp":"...","type":"response_item","payload":{"type":"message","role":"user"}}
//! ```
//!
//! **Legacy**, older files. No envelope at all: the first line *is* the
//! metadata, and later lines are bare records.
//!
//! ```json
//! {"id":"...","timestamp":"...","git":{},"instructions":null}
//! {"id":"...","type":"message","role":"user","content":[]}
//! ```
//!
//! A parser written against only the modern shape returns nothing at all for
//! the older half of a real history, silently. [`SessionEntry::entry_type`] is
//! `None` for a legacy line, and its `payload` is the whole line.
//!
//! Field-level drift is handled the same way: every metadata field is
//! optional, because older files carry no `cli_version`, no `cwd`, and a
//! different `instructions` key. [`SessionMeta::raw`] keeps whatever this
//! crate does not name.
//!
//! # Coverage of current history modes
//!
//! CLI 0.163.0 writes materialized, persistent `legacy` and `paginated` threads
//! under the layout above. Both use the modern envelope; the current
//! `history_mode: "legacy"` setting is distinct from the older bare-line format.
//! [`SessionMeta::raw`] preserves `history_mode`. Paginated `item_completed`
//! payloads are retained as written, including their nested item.
//!
//! This is a file reader, not the provider's logical thread-history view.
//! Discovery does not include archived sessions, ephemeral or unmaterialized
//! threads, or a server's other storage roots. It does not query the state
//! database. Entries are not normalized into turns, replayed, or deduplicated.
//! Envelope fields other than `timestamp`, `type`, and `payload` (including
//! paginated `ordinal`) are not exposed. Invalid JSON lines are skipped.
//!
//! For the provider's view, enable `app-server` and use
//! `AppServerHandle::request` with `thread/read`, `thread/turns/list`, or
//! `thread/items/list`. In an isolated 0.163.0 capture, `thread/read` and
//! cursor-paginated `thread/turns/list` worked for both materialized modes.
//! `thread/items/list` worked for paginated history and rejected legacy history.
//! Continue each method's opaque `nextCursor` until absent; do not derive a
//! cursor from rollout ordinals or treat one page as complete history.
//! Availability depends on CLI version, mode, and materialization. These probes
//! used failed offline turns and do not qualify every item kind or history
//! recovery scenario. Versioned fixture provenance ships in `tests/history/`.
//!
//! # Following a live session
//!
//! [`read_from`] continues from a [`Position`], and [`SessionEntry::record`]
//! gives typed access to the entries it returns.
//!
//! ```no_run
//! use codex_wrapper::history::{self, Continuation, Position, SessionRecord};
//!
//! # fn example(path: &std::path::Path, mut position: Position) -> codex_wrapper::Result<()> {
//! match history::read_from(path, &position)? {
//!     Continuation::Continued { entries, position: next } => {
//!         for entry in &entries {
//!             if let Some(SessionRecord::Prompt { text, .. }) = entry.record() {
//!                 println!("{text}");
//!             }
//!         }
//!         position = next;
//!     }
//!     // Not the file that was being followed, so start again.
//!     Continuation::Truncated | Continuation::Replaced => position = Position::default(),
//! }
//! # Ok(())
//! # }
//! ```
//!
//! To attach to a long session, start at [`Position::before_end`] and use
//! [`read_chunk`], which can limit a read and gives the offset of each entry.
//!
//! # Example
//!
//! ```no_run
//! use codex_wrapper::history::{self, SessionQuery};
//!
//! # fn example() -> codex_wrapper::Result<()> {
//! for session in history::list(&SessionQuery::new().after(2026, 8, 1))? {
//!     let log = history::read(&session.path)?;
//!     println!("{} in {:?}", session.id, log.meta.and_then(|m| m.cwd));
//! }
//! # Ok(())
//! # }
//! ```

use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{Error, Result};

/// A rollout file on disk, identified without opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFile {
    /// Full path to the `.jsonl` or `.jsonl.zst` file.
    pub path: PathBuf,
    /// The session id, taken from the filename.
    ///
    /// This is the `thread_id` a resume takes.
    pub id: String,
    /// The date directory this file sits in, as `(year, month, day)`.
    pub date: (u16, u8, u8),
}

/// Git metadata recorded with a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GitMeta {
    /// Commit the working tree was on.
    pub commit_hash: Option<String>,
    /// Branch name.
    pub branch: Option<String>,
    /// Remote URL.
    pub repository_url: Option<String>,
}

/// The session's opening metadata.
///
/// Every field is optional. Older files carry a different and smaller set, and
/// a reader that required any one of them would fail on a real history.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct SessionMeta {
    /// Session id as recorded inside the file.
    pub id: Option<String>,
    /// ISO 8601 start time.
    pub timestamp: Option<String>,
    /// Working directory the session ran in. Absent in legacy files.
    pub cwd: Option<PathBuf>,
    /// CLI version that wrote it. Absent in legacy files.
    pub cli_version: Option<String>,
    /// What started the session, for example `codex_cli_rs`.
    pub originator: Option<String>,
    /// Entry point, for example `cli`.
    pub source: Option<String>,
    /// Git metadata, when recorded.
    pub git: Option<GitMeta>,
    /// The metadata object as written, including keys not named above.
    pub raw: Value,
}

/// One line of a session log.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEntry {
    /// Envelope timestamp, when the line has an envelope.
    pub timestamp: Option<String>,
    /// Envelope type: `event_msg`, `response_item`, `turn_context`, and so on.
    ///
    /// `None` for a legacy line, which has no envelope. In that case
    /// `payload` is the whole line.
    pub entry_type: Option<String>,
    /// The payload, or the whole line for a legacy entry.
    ///
    /// Modern envelope extensions, such as paginated `ordinal`, are not retained.
    pub payload: Value,
}

impl SessionEntry {
    /// Parse one line of a session log. Errors when the line is not JSON.
    pub fn from_line(line: &str) -> serde_json::Result<Self> {
        serde_json::from_str(line).map(entry)
    }

    /// The payload's own `type`, which is the useful discriminator.
    ///
    /// For a modern `event_msg` this is `agent_message`, `token_count`, and
    /// so on; for a `response_item`, `message` or `reasoning`.
    #[must_use]
    pub fn payload_type(&self) -> Option<&str> {
        self.payload.get("type")?.as_str()
    }

    /// What this entry means, or `None` for one this crate does not type.
    ///
    /// Always `None` for a legacy line without an envelope.
    #[must_use]
    pub fn record(&self) -> Option<SessionRecord> {
        let payload = &self.payload;
        let string = |key: &str| payload.get(key)?.as_str().map(str::to_string);
        let call = |name: String, input: &str| {
            Some(SessionRecord::ToolCall {
                call_id: string("call_id"),
                name,
                namespace: string("namespace"),
                input: payload.get(input).cloned().unwrap_or_default(),
            })
        };
        let result = |output: &str| {
            Some(SessionRecord::ToolResult {
                call_id: string("call_id"),
                output: payload.get(output)?.clone(),
            })
        };

        match (self.entry_type.as_deref()?, self.payload_type()) {
            ("session_meta", _) => Some(SessionRecord::Meta(Box::new(parse_meta(payload)))),
            ("turn_context", _) => Some(SessionRecord::TurnContext {
                turn_id: string("turn_id"),
                cwd: string("cwd").map(PathBuf::from),
                model: string("model"),
            }),
            ("event_msg", Some("task_started")) => Some(SessionRecord::TurnStarted {
                turn_id: string("turn_id"),
                trigger: payload
                    .pointer("/turn_attribution/turn_trigger")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }),
            // A prompt is also written as a `response_item` message with the
            // user role, but so is the context the CLI adds by itself.
            ("event_msg", Some("user_message")) => Some(SessionRecord::Prompt {
                turn_id: None,
                text: string("message")?,
            }),
            ("event_msg", Some("item_completed")) => {
                let item = payload.get("item")?;
                if item.get("type")? != "UserMessage" {
                    return None;
                }
                let parts = item.get("content")?.as_array()?;
                Some(SessionRecord::Prompt {
                    turn_id: string("turn_id"),
                    text: parts
                        .iter()
                        .filter_map(|part| part.get("text")?.as_str())
                        .collect(),
                })
            }
            ("event_msg", Some("task_complete")) => Some(SessionRecord::TurnComplete {
                turn_id: string("turn_id"),
                last_agent_message: string("last_agent_message"),
                error: payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            }),
            ("event_msg", Some("turn_aborted")) => Some(SessionRecord::TurnAborted {
                turn_id: string("turn_id"),
                reason: string("reason"),
            }),
            ("response_item", Some("message")) => Some(SessionRecord::Message {
                role: string("role")?,
                text: payload
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|part| part.get("text")?.as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
                phase: string("phase"),
            }),
            ("response_item", Some("function_call")) => call(string("name")?, "arguments"),
            ("response_item", Some("custom_tool_call")) => call(string("name")?, "input"),
            ("response_item", Some("tool_search_call")) => call("tool_search".into(), "arguments"),
            ("response_item", Some("web_search_call")) => call("web_search".into(), "action"),
            // The fields are those in the CLI's source. The id of older calls
            // is in `id`.
            ("response_item", Some("local_shell_call")) => Some(SessionRecord::ToolCall {
                call_id: string("call_id").or_else(|| string("id")),
                name: "local_shell".into(),
                namespace: None,
                input: payload.get("action").cloned().unwrap_or_default(),
            }),
            ("response_item", Some("function_call_output" | "custom_tool_call_output")) => {
                result("output")
            }
            ("response_item", Some("tool_search_output")) => result("tools"),
            _ => None,
        }
    }
}

/// What a [`SessionEntry`] means.
///
/// The entry keeps the payload as written, for fields not named here.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum SessionRecord {
    /// Session metadata. The first line of a session.
    Meta(Box<SessionMeta>),
    /// The settings a turn runs with.
    #[non_exhaustive]
    TurnContext {
        /// The turn.
        turn_id: Option<String>,
        /// Working directory of the turn.
        cwd: Option<PathBuf>,
        /// Model of the turn.
        model: Option<String>,
    },
    /// A turn began.
    #[non_exhaustive]
    TurnStarted {
        /// The turn.
        turn_id: Option<String>,
        /// What started it, such as `exec`. 0.145.0 does not record it.
        trigger: Option<String>,
    },
    /// A message in the model's context.
    ///
    /// This repeats each [`Prompt`](Self::Prompt), and has text that the CLI
    /// adds by itself, also with the `user` role.
    #[non_exhaustive]
    Message {
        /// Who it is from: `user`, `assistant` or `developer`.
        role: String,
        /// The text, with parts joined by newlines.
        text: String,
        /// Where an assistant message belongs in its turn, when the model says
        /// so, such as `final_answer`. There is no captured sample of this.
        phase: Option<String>,
    },
    /// A message from the user.
    #[non_exhaustive]
    Prompt {
        /// The turn it belongs to. Not recorded in `legacy` history mode.
        turn_id: Option<String>,
        /// The text, without images or other attachments.
        text: String,
    },
    /// A tool call by the model.
    ///
    /// There is no captured sample of a `local_shell_call`, named `local_shell`
    /// here. `image_generation_call` is not typed.
    #[non_exhaustive]
    ToolCall {
        /// Matches the [`ToolResult`](Self::ToolResult). A web search has
        /// neither.
        call_id: Option<String>,
        /// Tool name.
        name: String,
        /// Where the tool comes from, such as an MCP server.
        namespace: Option<String>,
        /// The input as written. A function call has a string that contains
        /// JSON.
        input: Value,
    },
    /// The result of a tool call.
    #[non_exhaustive]
    ToolResult {
        /// The call this answers.
        call_id: Option<String>,
        /// The output as written: a string, or an array of content parts.
        output: Value,
    },
    /// A turn ended by itself.
    #[non_exhaustive]
    TurnComplete {
        /// The turn.
        turn_id: Option<String>,
        /// The final answer.
        last_agent_message: Option<String>,
        /// Why the turn failed, if it did.
        error: Option<String>,
    },
    /// A turn was interrupted.
    #[non_exhaustive]
    TurnAborted {
        /// The turn.
        turn_id: Option<String>,
        /// The reason, such as `interrupted`.
        reason: Option<String>,
    },
}

/// How far a session log has been read. The default is the start.
///
/// Serialize it to continue in another process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Position {
    offset: u64,
    fingerprint: u64,
}

impl Position {
    /// The position at a byte offset, counted without compression, such as
    /// [`ChunkEntry::offset`].
    ///
    /// From a place inside an entry, reading starts at the next one. Reading
    /// from an offset past the end gives `Truncated`, or `Replaced` if the log
    /// has grown past it since.
    ///
    /// This does not check that the log is the one the offset came from. Save
    /// the position instead of the offset to have later reads check that.
    ///
    /// A compressed log is decompressed to find the position.
    pub fn at_offset(path: impl AsRef<Path>, offset: u64) -> Result<Self> {
        Self::locate(path.as_ref(), |_| offset)
    }

    /// The position `bytes` before the end of a log, counted without
    /// compression, or the start of a shorter log.
    ///
    /// From a place inside an entry, reading starts at the next one, so there
    /// may be nothing to read if the last entry is longer than `bytes`.
    ///
    /// A compressed log is decompressed to find the position.
    pub fn before_end(path: impl AsRef<Path>, bytes: u64) -> Result<Self> {
        Self::locate(path.as_ref(), |end| end.saturating_sub(bytes))
    }

    fn locate(path: &Path, offset: impl FnOnce(u64) -> u64) -> Result<Self> {
        open(path)
            .and_then(|log| {
                let mut log = log.seekable()?;
                let offset = offset(log.seek(SeekFrom::End(0))?);
                Self::new(&mut log, offset)
            })
            .map_err(|e| read_error(path, e))
    }

    fn new(log: &mut (impl Read + Seek), offset: u64) -> io::Result<Self> {
        Ok(Self {
            offset,
            fingerprint: fingerprint(log, offset)?,
        })
    }

    /// Where reading continues, counted in bytes without compression.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }
}

/// What [`read_from`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Continuation {
    /// The log continues from the given position.
    Continued {
        /// New entries, which may be none. Unlike [`SessionLog::entries`],
        /// they include the metadata line.
        entries: Vec<SessionEntry>,
        /// Where to continue.
        position: Position,
    },
    /// The log is now shorter than the given position.
    Truncated,
    /// The log no longer has the content that was read before.
    Replaced,
}

/// What [`read_chunk`] found.
#[derive(Debug, Clone, PartialEq)]
pub enum Chunk {
    /// The log continues from the given position.
    Continued {
        /// New entries, including the metadata line. There are none only when
        /// the end of the log was reached.
        entries: Vec<ChunkEntry>,
        /// Where to continue.
        position: Position,
    },
    /// The log is now shorter than the given position.
    Truncated,
    /// The log no longer has the content that was read before.
    Replaced,
}

/// An entry and its place in the log.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ChunkEntry {
    /// Where the entry starts, counted in bytes without compression.
    ///
    /// [`Position::at_offset`] reads from here again.
    pub offset: u64,
    /// The entry.
    pub entry: SessionEntry,
}

/// One line of a session log and its place in it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Line {
    /// Where the line starts, counted in bytes without compression.
    pub offset: u64,
    /// The line as written, with its line end.
    pub bytes: Vec<u8>,
}

impl Line {
    /// Parse the line. A byte that is not valid UTF-8 is replaced instead of
    /// losing the entry. Errors when the line is not JSON.
    pub fn entry(&self) -> serde_json::Result<SessionEntry> {
        SessionEntry::from_line(&String::from_utf8_lossy(&self.bytes))
    }
}

/// Reads a session log one line at a time, holding only that line in memory.
///
/// Unlike [`read_chunk`] this gives every line as written, also one that is not
/// JSON, and does not check that the log is the one an offset came from.
///
/// An incomplete last line is not returned until its end is written. Reading
/// can go on after the last line, but to notice that the log was truncated,
/// replaced or compressed, start again at [`Self::offset`].
///
/// A compressed log is decompressed up to the place to start from, and nothing
/// more is written to it. Its last line is complete without a line end, and
/// [`is_compressed`] tells when there is no need to read on.
///
/// ```no_run
/// use codex_wrapper::history::Lines;
///
/// # fn example(path: &std::path::Path) -> std::io::Result<()> {
/// let mut lines = Lines::before_end(path, 64 * 1024)?;
/// for line in &mut lines {
///     if let Ok(entry) = line?.entry() {
///         println!("{:?}", entry.record());
///     }
/// }
/// println!("continue at {}", lines.offset());
/// # Ok(())
/// # }
/// ```
pub struct Lines {
    log: Box<dyn BufRead + Send>,
    offset: u64,
    /// What was read of the line at `offset`.
    line: Vec<u8>,
    /// Whether that line started before `offset`.
    inside_line: bool,
    max_line: usize,
    compressed: bool,
}

impl Lines {
    /// Start at a byte offset, counted without compression. From a place
    /// inside a line, reading starts at the next one.
    ///
    /// Errors with [`io::ErrorKind::UnexpectedEof`] when the log is shorter.
    pub fn at_offset(path: impl AsRef<Path>, offset: u64) -> io::Result<Self> {
        Self::start(open(path.as_ref())?, offset)
    }

    /// Start `bytes` before the end of the log, counted without compression, or
    /// at the start of a shorter log. From a place inside a line, reading starts
    /// at the next one.
    ///
    /// That part of a compressed log is held in memory.
    pub fn before_end(path: impl AsRef<Path>, bytes: u64) -> io::Result<Self> {
        let log = match open(path.as_ref())? {
            Log::Plain(file) => {
                let len = file.metadata()?.len();
                return Self::start(Log::Plain(file), len.saturating_sub(bytes));
            }
            log => log,
        };
        // One byte more, as in `start`.
        let keep = bytes.saturating_add(1);
        let mut log = log.reader()?;
        let mut kept = Vec::new();
        let mut dropped = 0;
        while log
            .by_ref()
            .take(keep.max(64 * 1024))
            .read_to_end(&mut kept)?
            > 0
        {
            let excess = (kept.len() as u64).saturating_sub(keep);
            kept.drain(..excess as usize);
            dropped += excess;
        }
        let inside_line = kept.len() as u64 > bytes;
        Self::new(Box::new(Cursor::new(kept)), dropped, inside_line, true)
    }

    fn start(log: Log, offset: u64) -> io::Result<Self> {
        // That byte ends a line, unless the offset is inside one.
        let start = offset.saturating_sub(1);
        let compressed = matches!(log, Log::Compressed(_));
        let log: Box<dyn BufRead + Send> = match log {
            Log::Plain(mut file) => {
                file.seek(SeekFrom::Start(start))?;
                Box::new(BufReader::new(file))
            }
            log => {
                let mut log = BufReader::new(log.reader()?);
                io::copy(&mut log.by_ref().take(start), &mut io::sink())?;
                Box::new(log)
            }
        };
        let lines = Self::new(log, start, offset > 0, compressed)?;
        if lines.offset < offset {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(lines)
    }

    fn new(
        log: Box<dyn BufRead + Send>,
        offset: u64,
        inside_line: bool,
        compressed: bool,
    ) -> io::Result<Self> {
        let mut lines = Self {
            log,
            offset,
            line: Vec::new(),
            inside_line,
            max_line: usize::MAX,
            compressed,
        };
        lines.leave_line()?;
        Ok(lines)
    }

    /// Cut lines after this many bytes. The rest of such a line is passed over
    /// and never held in memory. A cut line has no line end, and is given
    /// without waiting for one.
    #[must_use]
    pub fn max_line_bytes(mut self, bytes: usize) -> Self {
        self.max_line = bytes.max(1);
        self
    }

    /// Where the next line starts, counted in bytes without compression. From
    /// inside an incomplete or cut line this is the place reached in it, and
    /// reading from there passes the rest of that line.
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.offset
    }

    fn leave_line(&mut self) -> io::Result<()> {
        let mut rest = Vec::new();
        while self.inside_line {
            rest.clear();
            let size = (&mut self.log).take(8192).read_until(b'\n', &mut rest)?;
            if size == 0 {
                break;
            }
            self.offset += size as u64;
            self.inside_line = rest.last() != Some(&b'\n');
        }
        Ok(())
    }

    fn read(&mut self) -> io::Result<Option<Line>> {
        self.leave_line()?;
        if self.inside_line {
            return Ok(None);
        }
        let room = self.max_line.saturating_sub(self.line.len());
        (&mut self.log)
            .take(room as u64)
            .read_until(b'\n', &mut self.line)?;
        let ended = self.line.last() == Some(&b'\n');
        let cut = !ended && self.line.len() >= self.max_line;
        let complete = self.compressed && !self.line.is_empty();
        if !ended && !cut && !complete {
            return Ok(None);
        }
        self.inside_line = cut;
        let bytes = std::mem::take(&mut self.line);
        let offset = self.offset;
        self.offset += bytes.len() as u64;
        Ok(Some(Line { offset, bytes }))
    }
}

impl Iterator for Lines {
    type Item = io::Result<Line>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read().transpose()
    }
}

/// Whether the CLI has compressed this log. It restores the plain file before it
/// writes more, so there is nothing new to read until then.
pub fn is_compressed(path: impl AsRef<Path>) -> io::Result<bool> {
    Ok(matches!(open(path.as_ref())?, Log::Compressed(_)))
}

/// A parsed session log.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionLog {
    /// The file this came from.
    pub path: PathBuf,
    /// Opening metadata, if the file had any.
    pub meta: Option<SessionMeta>,
    /// Every line after the metadata, in order.
    pub entries: Vec<SessionEntry>,
}

/// Which sessions to list.
#[derive(Debug, Clone, Default)]
pub struct SessionQuery {
    after: Option<(u16, u8, u8)>,
    before: Option<(u16, u8, u8)>,
    cwd: Option<PathBuf>,
}

impl SessionQuery {
    /// Every session.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// On or after this date. Filters directories, without opening files.
    #[must_use]
    pub fn after(mut self, year: u16, month: u8, day: u8) -> Self {
        self.after = Some((year, month, day));
        self
    }

    /// On or before this date. Filters directories, without opening files.
    #[must_use]
    pub fn before(mut self, year: u16, month: u8, day: u8) -> Self {
        self.before = Some((year, month, day));
        self
    }

    /// Only sessions recorded as running in this directory.
    ///
    /// Unlike the date filters this one has to open each candidate file to
    /// read its metadata, and legacy files record no `cwd` so they never
    /// match.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    fn matches_date(&self, date: (u16, u8, u8)) -> bool {
        self.after.is_none_or(|after| date >= after)
            && self.before.is_none_or(|before| date <= before)
    }
}

/// List sessions for the current environment, newest first.
///
/// Honors `CODEX_HOME`, defaulting to `~/.codex`.
pub fn list(query: &SessionQuery) -> Result<Vec<SessionFile>> {
    let home = crate::codex_home::resolve(&|key| std::env::var(key).ok());
    list_in(home, query)
}

/// [`list`], but against an explicit `CODEX_HOME`.
///
/// A missing `sessions` directory yields an empty list rather than an error:
/// no sessions is a normal state.
pub fn list_in(codex_home: impl AsRef<Path>, query: &SessionQuery) -> Result<Vec<SessionFile>> {
    let root = codex_home.as_ref().join("sessions");
    let mut found = Vec::new();

    for (date, day_dir) in date_dirs(&root) {
        if !query.matches_date(date) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&day_dir) else {
            continue;
        };
        for entry in entries.filter_map(std::result::Result::ok) {
            let path = entry.path();
            let Some(id) = session_id_from_path(&path) else {
                continue;
            };
            // Both files exist while the CLI compresses or restores a session.
            if path.extension().is_some_and(|ext| ext == "zst") && path.with_extension("").exists()
            {
                continue;
            }
            if let Some(wanted) = &query.cwd
                && !session_ran_in(&path, wanted)
            {
                continue;
            }
            found.push(SessionFile { path, id, date });
        }
    }

    // Newest first. The filename carries the timestamp, so it orders within a
    // day without opening anything.
    found.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.path.cmp(&a.path)));
    Ok(found)
}

/// Read and parse one session log.
pub fn read(path: impl AsRef<Path>) -> Result<SessionLog> {
    let path = path.as_ref();
    let mut contents = Vec::new();
    open(path)
        .and_then(|log| log.reader()?.read_to_end(&mut contents))
        .map_err(|e| read_error(path, e))?;

    let mut meta = None;
    let mut entries = Vec::new();

    for value in values(&contents) {
        if meta.is_none()
            && let Some(found) = metadata(&value)
        {
            meta = Some(parse_meta(found));
        } else {
            entries.push(entry(value));
        }
    }

    Ok(SessionLog {
        path: path.to_path_buf(),
        meta,
        entries,
    })
}

/// Read the entries written to a session log since `position`.
///
/// An incomplete last line is left for the next call. In a compressed log, the
/// last entry is complete without a line end. Compressing or restoring a
/// session does not affect its position. A compressed log is decompressed
/// from the start on every call.
///
/// A replaced log is found by comparing up to 4 KiB at the start and before the
/// position, so a change between those is not reported.
pub fn read_from(path: impl AsRef<Path>, position: &Position) -> Result<Continuation> {
    Ok(match read_chunk(path, position, None)? {
        Chunk::Continued { entries, position } => Continuation::Continued {
            entries: entries.into_iter().map(|found| found.entry).collect(),
            position,
        },
        Chunk::Truncated => Continuation::Truncated,
        Chunk::Replaced => Continuation::Replaced,
    })
}

/// [`read_from`], with the offset of each entry and an optional limit.
///
/// With `max_bytes`, a read stops before the entry that would exceed it. The
/// first entry is returned whatever its size, so repeated calls always reach
/// the end of the log.
///
/// The limit does not apply to a compressed log, where one call returns
/// everything up to the end. Each call has to decompress the log from the
/// start, so reading it in parts would repeat that for every part.
pub fn read_chunk(
    path: impl AsRef<Path>,
    position: &Position,
    max_bytes: Option<u64>,
) -> Result<Chunk> {
    let path = path.as_ref();
    open(path)
        .and_then(|log| {
            let compressed = matches!(log, Log::Compressed(_));
            let max_bytes = max_bytes.filter(|_| !compressed).unwrap_or(u64::MAX);
            continue_from(log.seekable()?, position, max_bytes, compressed)
        })
        .map_err(|e| read_error(path, e))
}

fn continue_from(
    mut log: impl Read + Seek,
    position: &Position,
    max_bytes: u64,
    compressed: bool,
) -> io::Result<Chunk> {
    if log.seek(SeekFrom::End(0))? < position.offset {
        return Ok(Chunk::Truncated);
    }
    if fingerprint(&mut log, position.offset)? != position.fingerprint {
        return Ok(Chunk::Replaced);
    }

    let mut inside_entry = false;
    if let Some(before) = position.offset.checked_sub(1) {
        let mut byte = [0];
        log.seek(SeekFrom::Start(before))?;
        log.read_exact(&mut byte)?;
        inside_entry = byte != *b"\n";
    } else {
        log.seek(SeekFrom::Start(0))?;
    }

    let mut reader = BufReader::new(&mut log);
    let mut offset = position.offset;
    let mut entries = Vec::new();
    let mut line = Vec::new();
    loop {
        let left = if entries.is_empty() {
            u64::MAX
        } else {
            max_bytes.saturating_sub(offset - position.offset)
        };
        line.clear();
        reader.by_ref().take(left).read_until(b'\n', &mut line)?;
        let ended = line.last() == Some(&b'\n');
        if !ended && !compressed {
            break;
        }
        let value = values(&line).next();
        // Nothing more is written to a compressed log, so its last entry needs
        // no line end.
        if !ended && value.is_none() {
            break;
        }
        if !inside_entry && let Some(value) = value {
            entries.push(ChunkEntry {
                offset,
                entry: entry(value),
            });
        }
        inside_entry = false;
        offset += line.len() as u64;
    }
    Ok(Chunk::Continued {
        entries,
        position: Position::new(&mut log, offset)?,
    })
}

/// FNV-1a of the bytes at the start of a log and those before `offset`.
///
/// Positions are saved, so this has to give the same value in every release.
/// `DefaultHasher` does not promise that.
fn fingerprint(log: &mut (impl Read + Seek), offset: u64) -> io::Result<u64> {
    if offset == 0 {
        return Ok(Position::default().fingerprint);
    }
    let window = offset.min(4096);
    let mut bytes = Vec::new();
    for start in [0, offset - window] {
        log.seek(SeekFrom::Start(start))?;
        log.by_ref().take(window).read_to_end(&mut bytes)?;
    }
    Ok(bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    }))
}

enum Log {
    Plain(File),
    Compressed(File),
}

trait ReadSeek: Read + Seek {}

impl<T: Read + Seek> ReadSeek for T {}

impl Log {
    fn reader(self) -> io::Result<Box<dyn Read + Send>> {
        Ok(match self {
            Self::Plain(file) => Box::new(file),
            Self::Compressed(file) => Box::new(Decompress {
                source: BufReader::new(file),
                decoder: FrameDecoder::new(),
            }),
        })
    }

    /// The log without compression. A compressed one is held in memory.
    fn seekable(self) -> io::Result<Box<dyn ReadSeek>> {
        Ok(match self {
            Self::Plain(file) => Box::new(file),
            Self::Compressed(_) => {
                let mut contents = Vec::new();
                self.reader()?.read_to_end(&mut contents)?;
                Box::new(Cursor::new(contents))
            }
        })
    }
}

/// Reads all frames of a compressed log. `ruzstd`'s own reader stops after one.
struct Decompress {
    source: BufReader<File>,
    decoder: FrameDecoder,
}

impl Read for Decompress {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.decoder.can_collect() == 0 {
            if !self.decoder.is_finished() {
                self.decoder
                    .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(io::Error::other)?;
                continue;
            }
            if self.source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.decoder.init(&mut self.source) {
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    let mut skipped = self.source.by_ref().take(length.into());
                    io::copy(&mut skipped, &mut io::sink())?;
                }
                started => started.map_err(io::Error::other)?,
            }
        }
        self.decoder.read(buffer)
    }
}

/// Open a log under either of its two names.
fn open(path: &Path) -> io::Result<Log> {
    let plain = match path.to_str().and_then(|path| path.strip_suffix(".zst")) {
        Some(plain) => PathBuf::from(plain),
        None => path.to_path_buf(),
    };
    let mut compressed = plain.clone().into_os_string();
    compressed.push(".zst");

    let missing = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    match File::open(&plain) {
        Err(e) if missing(&e) => match File::open(compressed) {
            // Restored between the two attempts. The CLI writes the new file
            // before it removes the old one.
            Err(e) if missing(&e) => File::open(&plain).map(Log::Plain),
            file => file.map(Log::Compressed),
        },
        file => file.map(Log::Plain),
    }
}

fn read_error(path: &Path, source: io::Error) -> Error {
    Error::Io {
        message: format!("failed to read {}: {source}", path.display()),
        source,
        working_dir: None,
    }
}

/// The JSON value of each line.
///
/// A line that will not parse is skipped rather than failing the read. These
/// files are appended to by a long-running process and a truncated tail should
/// not cost the caller the rest of the session.
fn values(contents: &[u8]) -> impl Iterator<Item = Value> {
    contents
        .split(|byte| *byte == b'\n')
        // Lossy so that an invalid byte in a string does not lose the entry.
        .filter_map(|line| serde_json::from_str(&String::from_utf8_lossy(line)).ok())
}

/// The metadata object, if the line holds one.
///
/// A legacy metadata line is recognised by carrying an id and no record type of
/// its own.
fn metadata(value: &Value) -> Option<&Value> {
    match envelope(value) {
        Some((_, entry_type, payload)) => (entry_type == "session_meta").then_some(payload),
        None => (value.get("id").is_some() && value.get("type").is_none()).then_some(value),
    }
}

fn entry(mut value: Value) -> SessionEntry {
    let found = envelope(&value)
        .map(|(timestamp, entry_type, _)| (timestamp.map(str::to_string), entry_type.to_string()));
    match found {
        Some((timestamp, entry_type)) => SessionEntry {
            timestamp,
            entry_type: Some(entry_type),
            payload: value["payload"].take(),
        },
        None => SessionEntry {
            timestamp: value
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string),
            entry_type: None,
            payload: value,
        },
    }
}

/// `(timestamp, type, payload)` for a modern envelope, `None` for a legacy
/// line.
fn envelope(value: &Value) -> Option<(Option<&str>, &str, &Value)> {
    let payload = value.get("payload")?;
    let entry_type = value.get("type")?.as_str()?;
    Some((
        value.get("timestamp").and_then(Value::as_str),
        entry_type,
        payload,
    ))
}

fn parse_meta(value: &Value) -> SessionMeta {
    let string = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_string);
    SessionMeta {
        id: string("id").or_else(|| string("session_id")),
        timestamp: string("timestamp"),
        cwd: string("cwd").map(PathBuf::from),
        cli_version: string("cli_version"),
        originator: string("originator"),
        source: string("source"),
        git: value.get("git").and_then(|git| {
            let get = |key: &str| git.get(key).and_then(Value::as_str).map(str::to_string);
            let meta = GitMeta {
                commit_hash: get("commit_hash"),
                branch: get("branch"),
                repository_url: get("repository_url"),
            };
            (meta != GitMeta::default()).then_some(meta)
        }),
        raw: value.clone(),
    }
}

/// `(year, month, day)` directories under the sessions root.
fn date_dirs(root: &Path) -> Vec<((u16, u8, u8), PathBuf)> {
    let mut out = Vec::new();
    for year in numeric_children(root) {
        for month in numeric_children(&year.1) {
            for day in numeric_children(&month.1) {
                out.push(((year.0 as u16, month.0 as u8, day.0 as u8), day.1));
            }
        }
    }
    out
}

/// Child directories whose names are numbers, with the parsed value.
fn numeric_children(dir: &Path) -> Vec<(u32, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(std::result::Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let value = name.parse::<u32>().ok()?;
            entry.path().is_dir().then(|| (value, entry.path()))
        })
        .collect()
}

/// The thread id in `rollout-<ISO8601>-<thread_id>.jsonl`, compressed or not.
///
/// The timestamp itself contains dashes, so this takes the tail rather than
/// splitting: a uuid is five dash-separated groups. A reverted thread's name
/// has `_<rollout_id>` after the thread id, which a resume does not take.
fn session_id_from_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let name = name.strip_suffix(".zst").unwrap_or(name);
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let stem = stem.split_once('_').map_or(stem, |(thread, _)| thread);
    let parts: Vec<&str> = stem.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    Some(parts[parts.len() - 5..].join("-"))
}

/// Whether a session's metadata records it as having run in `wanted`.
fn session_ran_in(path: &Path, wanted: &Path) -> bool {
    let Ok(reader) = open(path).and_then(Log::reader) else {
        return false;
    };
    let mut lines = BufReader::new(reader)
        .split(b'\n')
        .map_while(io::Result::ok);
    let Some(first) = lines.find(|line| !line.trim_ascii().is_empty()) else {
        return false;
    };
    let Some(value) = values(&first).next() else {
        return false;
    };
    let meta = value.get("payload").unwrap_or(&value);
    meta.get("cwd").and_then(Value::as_str) == wanted.to_str()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codex-wrapper-history-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn write_session(home: &Path, date: (u16, u8, u8), name: &str, lines: &[&str]) -> PathBuf {
        let dir = home
            .join("sessions")
            .join(format!("{:04}", date.0))
            .join(format!("{:02}", date.1))
            .join(format!("{:02}", date.2));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        path
    }

    /// Transcribed from a real 2026 rollout: envelope of timestamp, type and
    /// payload on every line.
    const MODERN: &[&str] = &[
        r#"{"timestamp":"2026-08-06T10:11:24Z","type":"session_meta","payload":{"session_id":"019fd80e-eb27-70e3-ad2e-ed939930901a","id":"019fd80e-eb27-70e3-ad2e-ed939930901a","timestamp":"2026-08-06T10:11:24Z","cwd":"/repo","originator":"codex_cli_rs","cli_version":"0.145.0","source":"cli","git":{"commit_hash":"abc123","branch":"main","repository_url":"git@example.com:o/r.git"}}}"#,
        r#"{"timestamp":"2026-08-06T10:11:25Z","type":"turn_context","payload":{"model":"gpt-5.6-sol","cwd":"/repo"}}"#,
        r#"{"timestamp":"2026-08-06T10:11:30Z","type":"event_msg","payload":{"type":"agent_message","message":"hello"}}"#,
        r#"{"timestamp":"2026-08-06T10:11:31Z","type":"response_item","payload":{"type":"message","role":"assistant"}}"#,
    ];

    /// Transcribed from a real 2025-09 rollout: no envelope at all.
    const LEGACY: &[&str] = &[
        r#"{"id":"7b332612-1b8e-424b-bbb4-a239a64377fb","timestamp":"2025-09-01T19:51:34Z","instructions":null,"git":{"commit_hash":"old123"}}"#,
        r#"{"record_type":"state"}"#,
        r#"{"id":"item_0","type":"message","role":"user","content":[]}"#,
    ];

    #[test]
    fn discovers_both_current_history_modes_and_preserves_their_payloads() {
        let home = temp_home("current-history-modes");
        for (mode, fixture, id, item_type) in [
            (
                "legacy",
                include_str!("../tests/history/0.163.0-legacy.jsonl"),
                "00000000-0000-4000-8000-000000000001",
                "user_message",
            ),
            (
                "paginated",
                include_str!("../tests/history/0.163.0-paginated.jsonl"),
                "00000000-0000-4000-8000-000000000002",
                "item_completed",
            ),
        ] {
            let path = write_session(
                &home,
                (2026, 10, 20),
                &format!("rollout-2026-10-20T17-20-49-{id}.jsonl"),
                &fixture.lines().collect::<Vec<_>>(),
            );
            let log = read(&path).unwrap();
            let meta = log.meta.unwrap();
            assert_eq!(meta.id.as_deref(), Some(id));
            assert_eq!(meta.cli_version.as_deref(), Some("0.163.0"));
            assert_eq!(meta.raw["history_mode"], mode);
            assert_eq!(log.entries.len(), 4);
            let captured: Vec<serde_json::Value> = fixture
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            for (entry, envelope) in log.entries.iter().zip(&captured[1..]) {
                assert_eq!(entry.entry_type.as_deref(), Some("event_msg"));
                assert_eq!(entry.payload, envelope["payload"]);
            }
            assert_eq!(log.entries[0].payload_type(), Some(item_type));
            assert_eq!(log.entries[2].payload_type(), Some(item_type));
            if mode == "paginated" {
                assert_eq!(log.entries[0].payload["item"]["type"], "UserMessage");
                assert_eq!(
                    log.entries[0].payload["item"]["content"][0]["text"],
                    "synthetic offline history fixture"
                );
            }
        }
        let sessions = list_in(
            &home,
            &SessionQuery::new()
                .cwd("/fixture/workspace")
                .after(2026, 10, 20),
        )
        .unwrap();
        assert_eq!(sessions.len(), 2);
        std::fs::remove_dir_all(home).unwrap();
    }

    /// Moving the tested range needs a rollout from the new version. See
    /// `tests/history/README.md`.
    #[test]
    fn types_the_records_of_every_tested_cli_version() {
        use crate::version::{TESTED_CLI_VERSION_MAX, TESTED_CLI_VERSION_MIN};

        for version in [TESTED_CLI_VERSION_MIN, TESTED_CLI_VERSION_MAX] {
            let path = format!(
                "{}/tests/history/{version}.jsonl",
                env!("CARGO_MANIFEST_DIR")
            );
            let records: Vec<String> = follow(Path::new(&path), &Position::default())
                .0
                .iter()
                .filter_map(SessionEntry::record)
                .map(|record| match record {
                    SessionRecord::Meta(meta) => {
                        assert_eq!(meta.cwd, Some(PathBuf::from("/fixture/workspace")));
                        format!("meta {}", meta.cli_version.unwrap())
                    }
                    SessionRecord::TurnContext {
                        turn_id,
                        cwd,
                        model,
                    } => {
                        assert!(turn_id.is_some());
                        format!("context {} {}", cwd.unwrap().display(), model.unwrap())
                    }
                    SessionRecord::TurnStarted { turn_id, trigger } => {
                        assert!(turn_id.is_some());
                        format!("started {trigger:?}")
                    }
                    SessionRecord::Message { role, text, phase } => {
                        let first = text.lines().next().unwrap();
                        format!("message {role} {first} {phase:?}")
                    }
                    SessionRecord::Prompt { text, .. } => format!("prompt {text}"),
                    SessionRecord::ToolCall {
                        call_id,
                        name,
                        input,
                        ..
                    } => {
                        assert!(input.to_string().contains("fixture"));
                        format!("call {name} {call_id:?}")
                    }
                    SessionRecord::ToolResult { call_id, output } => {
                        assert!(output.is_string() || output.is_array());
                        format!("result {}", call_id.unwrap())
                    }
                    SessionRecord::TurnComplete {
                        turn_id,
                        last_agent_message,
                        error,
                    } => {
                        assert!(turn_id.is_some());
                        format!("complete {last_agent_message:?} {error:?}")
                    }
                    SessionRecord::TurnAborted { turn_id, reason } => {
                        assert!(turn_id.is_some());
                        format!("aborted {}", reason.unwrap())
                    }
                })
                .collect();
            let started = match version {
                TESTED_CLI_VERSION_MIN => "started None",
                _ => r#"started Some("exec")"#,
            };
            assert_eq!(
                records,
                [
                    format!("meta {version}").as_str(),
                    started,
                    "message user <environment_context></environment_context> None",
                    "context /fixture/workspace gpt-5.2-codex",
                    "message user first prompt None",
                    "prompt first prompt",
                    r#"call exec_command Some("call_1")"#,
                    "result call_1",
                    r#"call apply_patch Some("call_2")"#,
                    "result call_2",
                    r#"call tool_search Some("call_3")"#,
                    "result call_3",
                    "call web_search None",
                    "message assistant fixture answer None",
                    r#"complete Some("fixture answer") None"#,
                    started,
                    "context /fixture/workspace gpt-5.2-codex",
                    "message user interrupted prompt None",
                    "prompt interrupted prompt",
                    "message user <turn_aborted> None",
                    "aborted interrupted",
                ],
                "{version}"
            );
        }
    }

    /// The CLI leaves `action` out when the provider did not send one.
    #[test]
    fn a_web_search_without_an_action_is_still_a_call() {
        let line = br#"{"type":"response_item","payload":{"type":"web_search_call"}}"#;
        let record = values(line).map(entry).next().unwrap().record();
        assert!(matches!(
            record,
            Some(SessionRecord::ToolCall { name, input: Value::Null, .. }) if name == "web_search"
        ));
    }

    /// No captured log has these. The fields are those in the CLI's source.
    #[test]
    fn types_records_without_a_captured_sample() {
        let record = |fields: String| {
            let line = format!(r#"{{"type":"response_item","payload":{{{fields}}}}}"#);
            SessionEntry::from_line(&line).unwrap().record().unwrap()
        };
        let call = |id: &str, input| SessionRecord::ToolCall {
            call_id: Some(id.into()),
            name: "local_shell".into(),
            namespace: None,
            input,
        };
        let action = r#""type":"local_shell_call","action":{"command":["ls"]}"#;
        let command = serde_json::json!({"command": ["ls"]});
        assert_eq!(
            record(format!(r#"{action},"id":"a","call_id":"b""#)),
            call("b", command.clone())
        );
        assert_eq!(
            record(format!(r#"{action},"id":"a","call_id":null"#)),
            call("a", command)
        );
        assert_eq!(
            record(r#""type":"message","role":"assistant","content":[{"type":"output_text","text":"a"},{"type":"output_text","text":"b"}],"phase":"final_answer""#.into()
            ),
            SessionRecord::Message {
                role: "assistant".into(),
                text: "a\nb".into(),
                phase: Some("final_answer".into()),
            }
        );
    }

    #[test]
    fn a_failed_turn_has_its_error() {
        let log = include_str!("../tests/history/0.163.0-legacy.jsonl");
        let failed = values(log.as_bytes()).map(entry).find_map(|entry| {
            let SessionRecord::TurnComplete { error, .. } = entry.record()? else {
                return None;
            };
            error
        });
        assert!(failed.unwrap().contains("intentional offline fixture"));
    }

    fn follow(path: &Path, position: &Position) -> (Vec<SessionEntry>, Position) {
        match read_from(path, position).unwrap() {
            Continuation::Continued { entries, position } => (entries, position),
            other => panic!("expected the log to continue, got {other:?}"),
        }
    }

    #[test]
    fn continues_after_the_last_complete_line() {
        let home = temp_home("continue");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &MODERN[..2]);
        let (entries, position) = follow(&path, &Position::default());
        assert_eq!(entries.len(), 2);
        assert_eq!(
            position.offset(),
            std::fs::metadata(&path).unwrap().len(),
            "everything was read"
        );

        // Cut inside a character, as a write in progress can be.
        let line = r#"{"type":"event_msg","payload":{"type":"user_message","message":"é"}}"#;
        let cut = line.find('é').unwrap() + 1;
        let mut contents = std::fs::read(&path).unwrap();
        contents.extend(&line.as_bytes()[..cut]);
        std::fs::write(&path, &contents).unwrap();
        assert_eq!(follow(&path, &position), (vec![], position.clone()));

        contents.extend(&line.as_bytes()[cut..]);
        contents.push(b'\n');
        std::fs::write(&path, &contents).unwrap();
        let saved = serde_json::to_string(&position).unwrap();
        let (entries, _) = follow(&path, &serde_json::from_str(&saved).unwrap());
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].record(),
            Some(SessionRecord::Prompt {
                turn_id: None,
                text: "é".into()
            })
        );
    }

    #[test]
    fn reports_a_truncated_or_replaced_log() {
        let home = temp_home("replaced");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", MODERN);
        let (_, position) = follow(&path, &Position::default());

        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, contents.replace("019fd80e", "019fd80f")).unwrap();
        assert_eq!(
            read_from(&path, &position).unwrap(),
            Continuation::Replaced,
            "same length, another session"
        );

        std::fs::write(&path, MODERN[0]).unwrap();
        assert_eq!(
            read_from(&path, &position).unwrap(),
            Continuation::Truncated
        );
    }

    fn chunk(
        path: &Path,
        position: &Position,
        max_bytes: Option<u64>,
    ) -> (Vec<(u64, SessionEntry)>, Position) {
        match read_chunk(path, position, max_bytes).unwrap() {
            Chunk::Continued { entries, position } => (
                entries.into_iter().map(|e| (e.offset, e.entry)).collect(),
                position,
            ),
            other => panic!("expected the log to continue, got {other:?}"),
        }
    }

    /// Every entry of `MODERN` with the offset of its line.
    fn modern_entries() -> Vec<(u64, SessionEntry)> {
        let mut offset = 0;
        MODERN
            .iter()
            .map(|line| {
                let start = offset;
                offset += line.len() as u64 + 1;
                (start, entry(serde_json::from_str(line).unwrap()))
            })
            .collect()
    }

    #[test]
    fn starts_at_the_first_entry_after_a_place() {
        let home = temp_home("place");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", MODERN);
        let end = std::fs::metadata(&path).unwrap().len();
        let all = modern_entries();

        for offset in 0..=end {
            let expected: Vec<_> = all.iter().filter(|e| e.0 >= offset).cloned().collect();
            let position = Position::at_offset(&path, offset).unwrap();
            assert_eq!(position.offset(), offset);
            assert_eq!(Position::before_end(&path, end - offset).unwrap(), position);
            let (entries, next) = chunk(&path, &position, None);
            assert_eq!(entries, expected, "from {offset}");
            assert_eq!(next.offset(), end);
            assert_eq!(follow(&path, &position).0.len(), expected.len());
        }
        assert_eq!(
            Position::before_end(&path, end + 1).unwrap(),
            Position::default()
        );
    }

    #[test]
    fn an_incomplete_entry_is_skipped_from_a_place_inside_it() {
        let home = temp_home("place-incomplete");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &MODERN[..1]);
        let complete = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, format!("{complete}{}", &MODERN[1][..20])).unwrap();

        let position = Position::before_end(&path, 5).unwrap();
        assert_eq!(chunk(&path, &position, None), (vec![], position.clone()));

        std::fs::write(&path, format!("{}\n", MODERN.join("\n"))).unwrap();
        assert_eq!(chunk(&path, &position, None).0, modern_entries()[2..]);
    }

    #[test]
    fn a_place_past_the_end_is_not_in_the_log() {
        let home = temp_home("place-past-end");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &MODERN[..1]);
        let end = std::fs::metadata(&path).unwrap().len();
        let position = Position::at_offset(&path, end + 1).unwrap();
        assert_eq!(
            read_chunk(&path, &position, None).unwrap(),
            Chunk::Truncated
        );
        std::fs::write(&path, format!("{}\n", MODERN.join("\n"))).unwrap();
        assert_eq!(read_chunk(&path, &position, None).unwrap(), Chunk::Replaced);
    }

    #[test]
    fn a_limited_read_returns_at_least_one_entry() {
        let home = temp_home("limit");
        // A line that will not parse is not an entry.
        let mut lines = vec!["not json"];
        lines.extend(MODERN);
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &lines);
        let end = std::fs::metadata(&path).unwrap().len();
        let all = chunk(&path, &Position::default(), None).0;
        assert_eq!(all.len(), MODERN.len());

        for max_bytes in 0..=end {
            let mut position = Position::default();
            let mut read = Vec::new();
            loop {
                let (entries, next) = chunk(&path, &position, Some(max_bytes));
                if entries.is_empty() {
                    break;
                }
                assert!(
                    entries.len() == 1 || next.offset() - position.offset() <= max_bytes,
                    "{} entries with a limit of {max_bytes}",
                    entries.len()
                );
                read.extend(entries);
                position = next;
            }
            assert_eq!(read, all, "limit {max_bytes}");
            assert_eq!(position.offset(), end);
        }

        // Exactly two entries fit, and one byte less leaves the second.
        let two = all[2].0;
        assert_eq!(chunk(&path, &Position::default(), Some(two)).0, all[..2]);
        assert_eq!(
            chunk(&path, &Position::default(), Some(two - 1)).0,
            all[..1]
        );
    }

    #[test]
    fn a_compressed_log_has_the_same_places_and_no_limit() {
        let home = temp_home("compressed-places");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", MODERN);
        let all = modern_entries();
        let at = Position::at_offset(&path, all[1].0).unwrap();
        let before = Position::before_end(&path, 10).unwrap();

        compress(&path);

        assert_eq!(Position::at_offset(&path, all[1].0).unwrap(), at);
        assert_eq!(Position::before_end(&path, 10).unwrap(), before);
        assert_eq!(chunk(&path, &at, Some(1)).0, all[1..]);
    }

    #[test]
    fn a_compressed_session_is_the_same_session() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};

        let home = temp_home("compressed");
        let path = write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-bbbbbbbb-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );
        let query = SessionQuery::new().cwd("/repo");
        let log = read(&path).unwrap();
        let (_, position) = follow(&path, &Position::default());

        let compressed = path.with_extension("jsonl.zst");
        let contents = std::fs::read(&path).unwrap();
        std::fs::write(
            &compressed,
            compress_to_vec(contents.as_slice(), CompressionLevel::Fastest),
        )
        .unwrap();
        let listed = list_in(&home, &query).unwrap();
        assert_eq!(listed.len(), 1, "one session while both files exist");
        assert_eq!(listed[0].path, path);

        std::fs::remove_file(&path).unwrap();
        let listed = list_in(&home, &query).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, compressed);
        assert_eq!(listed[0].id, "bbbbbbbb-1111-2222-3333-444444444444");
        assert_eq!(read(&compressed).unwrap().entries, log.entries);
        // A caller that still has the old path.
        assert_eq!(read(&path).unwrap(), log);
        assert_eq!(follow(&path, &position), (vec![], position.clone()));

        // Restored, for a caller that has the compressed path.
        std::fs::write(&path, &contents).unwrap();
        std::fs::remove_file(&compressed).unwrap();
        assert_eq!(follow(&compressed, &position), (vec![], position));
    }

    fn compress(path: &Path) {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};

        let contents = std::fs::read(path).unwrap();
        std::fs::write(
            path.with_extension("jsonl.zst"),
            compress_to_vec(contents.as_slice(), CompressionLevel::Fastest),
        )
        .unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn an_invalid_byte_does_not_lose_the_entry() {
        let home = temp_home("invalid-utf-8");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &[]);
        let prompt = r#"{"type":"event_msg","payload":{"type":"user_message","message":"a?b"}}"#;
        let mut contents = format!("{}\n{prompt}\n{prompt}\n", MODERN[0]).into_bytes();
        for byte in &mut contents {
            if *byte == b'?' {
                *byte = 0xff;
            }
        }
        std::fs::write(&path, &contents).unwrap();

        let texts = |entries: &[SessionEntry]| -> Vec<_> {
            let text = |entry: &SessionEntry| match entry.record()? {
                SessionRecord::Prompt { text, .. } => Some(text),
                _ => None,
            };
            entries.iter().filter_map(text).collect()
        };
        let expected = ["a\u{fffd}b"; 2];
        assert_eq!(texts(&read(&path).unwrap().entries), expected);
        let lines: Vec<_> = Lines::at_offset(&path, 0)
            .unwrap()
            .map(|line| line.unwrap())
            .collect();
        let entries: Vec<_> = lines.iter().map(|line| line.entry().unwrap()).collect();
        assert_eq!(texts(&entries), expected);

        // Offsets count the bytes in the file.
        let (chunk, position) = chunk(&path, &Position::default(), None);
        let offsets: Vec<_> = chunk.iter().map(|(offset, _)| *offset).collect();
        assert_eq!(offsets, lines.iter().map(|l| l.offset).collect::<Vec<_>>());
        assert_eq!(position.offset(), contents.len() as u64);

        // Also in the metadata.
        let cwd = String::from_utf8(contents[..MODERN[0].len()].to_vec()).unwrap();
        let mut cwd = cwd.replace("abc123", "abc?").into_bytes();
        let at = cwd.iter().position(|byte| *byte == b'?').unwrap();
        cwd[at] = 0xff;
        std::fs::write(&path, cwd).unwrap();
        assert!(session_ran_in(&path, Path::new("/repo")));
    }

    #[test]
    fn lines_are_given_as_written_from_any_place() {
        let home = temp_home("lines");
        let path = write_session(
            &home,
            (2026, 8, 6),
            "log.jsonl",
            &[MODERN[0], "not json\r", "", MODERN[1]],
        );
        let contents = std::fs::read(&path).unwrap();
        let end = contents.len() as u64;
        let mut all = Vec::new();
        let mut offset = 0;
        for bytes in contents.split_inclusive(|byte| *byte == b'\n') {
            all.push(Line {
                offset,
                bytes: bytes.to_vec(),
            });
            offset += bytes.len() as u64;
        }
        assert_eq!(all.len(), 4);

        let check = || {
            for offset in 0..=end {
                let expected: Vec<_> = all.iter().filter(|l| l.offset >= offset).cloned().collect();
                for mut lines in [
                    Lines::at_offset(&path, offset).unwrap(),
                    Lines::before_end(&path, end - offset).unwrap(),
                ] {
                    assert_eq!(lines.offset(), expected.first().map_or(end, |l| l.offset));
                    let read: Vec<_> = lines.by_ref().map(|line| line.unwrap()).collect();
                    assert_eq!(read, expected, "from {offset}");
                    assert_eq!(lines.offset(), end);
                }
            }
            assert_eq!(Lines::before_end(&path, end + 1).unwrap().offset(), 0);
            let past = Lines::at_offset(&path, end + 1).err().unwrap();
            assert_eq!(past.kind(), io::ErrorKind::UnexpectedEof);
        };
        assert!(!is_compressed(&path).unwrap());
        check();
        compress(&path);
        assert!(is_compressed(&path).unwrap());
        check();
    }

    #[test]
    fn an_incomplete_line_is_given_when_its_end_is_written() {
        use std::io::Write;

        let home = temp_home("lines-incomplete");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &MODERN[..1]);
        let start = std::fs::metadata(&path).unwrap().len();
        let mut file = File::options().append(true).open(&path).unwrap();
        let (first, rest) = MODERN[1].split_at(20);
        file.write_all(first.as_bytes()).unwrap();

        let mut lines = Lines::at_offset(&path, start).unwrap();
        let mut inside = Lines::before_end(&path, 5).unwrap();
        assert!(lines.next().is_none() && inside.next().is_none());
        assert_eq!(lines.offset(), start);
        assert_eq!(inside.offset(), start + 20);

        file.write_all(format!("{rest}\n{}\n", MODERN[2]).as_bytes())
            .unwrap();
        let read: Vec<_> = lines.map(|line| line.unwrap()).collect();
        assert_eq!(read[0].bytes, format!("{}\n", MODERN[1]).into_bytes());
        assert_eq!(read[0].offset, start);
        assert_eq!(inside.next().unwrap().unwrap(), read[1]);
    }

    #[test]
    fn a_compressed_log_can_have_several_frames() {
        use ruzstd::encoding::{CompressionLevel, compress_to_vec};

        let home = temp_home("frames");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", MODERN);
        let log = read(&path).unwrap();
        let contents = std::fs::read(&path).unwrap();
        let (first, second) = contents.split_at(contents.len() / 2);
        let frame = |bytes: &[u8]| compress_to_vec(bytes, CompressionLevel::Fastest);
        // The third frame holds data for other programs, with its size first.
        let skipped = b"\x50\x2a\x4d\x18\x03\x00\x00\x00abc";
        let frames = [&frame(first)[..], &frame(b""), skipped, &frame(second)].concat();
        std::fs::write(path.with_extension("jsonl.zst"), frames).unwrap();
        std::fs::remove_file(&path).unwrap();

        assert_eq!(read(&path).unwrap(), log);
        assert_eq!(chunk(&path, &Position::default(), None).0, modern_entries());
        assert_eq!(Lines::at_offset(&path, 0).unwrap().count(), MODERN.len());
        let mut end = Lines::before_end(&path, 10).unwrap();
        assert!(end.next().is_none());
        assert_eq!(end.offset(), contents.len() as u64);
    }

    #[test]
    fn a_long_line_is_cut_and_passed_over() {
        let home = temp_home("lines-cut");
        let long = "x".repeat(100_000);
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", &["ab", &long, "cdefg"]);
        let end = std::fs::metadata(&path).unwrap().len();
        let check = || {
            let read: Vec<_> = Lines::at_offset(&path, 0)
                .unwrap()
                .max_line_bytes(5)
                .map(|line| line.unwrap())
                .map(|line| (line.offset, String::from_utf8(line.bytes).unwrap()))
                .collect();
            let expected = [(0, "ab\n"), (3, "xxxxx"), (end - 6, "cdefg")];
            assert_eq!(read, expected.map(|(offset, line)| (offset, line.into())));

            // From inside the long line, the next one is found.
            let mut lines = Lines::at_offset(&path, 0).unwrap().max_line_bytes(5);
            lines.nth(1);
            assert_eq!(lines.offset(), 8);
            assert_eq!(Lines::at_offset(&path, 8).unwrap().offset(), end - 6);
        };
        check();
        compress(&path);
        check();
    }

    #[test]
    fn lines_can_move_to_another_thread() {
        fn send<T: Send>() {}
        send::<Lines>();
    }

    #[test]
    fn the_last_line_of_a_compressed_log_needs_no_end() {
        let home = temp_home("compressed-last");
        let path = write_session(&home, (2026, 8, 6), "log.jsonl", MODERN);
        let contents = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, contents.trim_end()).unwrap();
        let plain = chunk(&path, &Position::default(), None);
        assert_eq!(plain.0, modern_entries()[..3]);

        compress(&path);
        let (entries, position) = chunk(&path, &plain.1, None);
        assert_eq!(entries, modern_entries()[3..]);
        assert_eq!(chunk(&path, &position, None), (vec![], position));
        let last = Lines::at_offset(&path, 0).unwrap().last().unwrap().unwrap();
        assert_eq!(last.bytes, MODERN[3].as_bytes());
    }

    #[test]
    fn a_missing_sessions_directory_is_empty_not_an_error() {
        let home = temp_home("empty");
        assert_eq!(list_in(&home, &SessionQuery::new()).unwrap(), vec![]);
    }

    #[test]
    fn lists_sessions_newest_first() {
        let home = temp_home("order");
        write_session(
            &home,
            (2026, 8, 1),
            "rollout-2026-08-01T10-00-00-aaaaaaaa-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );
        write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-bbbbbbbb-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );
        write_session(
            &home,
            (2025, 9, 1),
            "rollout-2025-09-01T19-51-34-cccccccc-1111-2222-3333-444444444444.jsonl",
            LEGACY,
        );

        let found = list_in(&home, &SessionQuery::new()).unwrap();
        let dates: Vec<_> = found.iter().map(|s| s.date).collect();
        assert_eq!(dates, vec![(2026, 8, 6), (2026, 8, 1), (2025, 9, 1)]);
        assert_eq!(found[0].id, "bbbbbbbb-1111-2222-3333-444444444444");
    }

    #[test]
    fn date_filters_narrow_the_listing() {
        let home = temp_home("dates");
        write_session(
            &home,
            (2026, 8, 1),
            "rollout-2026-08-01T10-00-00-aaaaaaaa-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );
        write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-bbbbbbbb-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );

        let after = list_in(&home, &SessionQuery::new().after(2026, 8, 5)).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].date, (2026, 8, 6));

        let before = list_in(&home, &SessionQuery::new().before(2026, 8, 5)).unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].date, (2026, 8, 1));

        let between = list_in(
            &home,
            &SessionQuery::new().after(2026, 8, 1).before(2026, 8, 6),
        )
        .unwrap();
        assert_eq!(between.len(), 2);
    }

    #[test]
    fn cwd_filter_matches_the_recorded_directory() {
        let home = temp_home("cwd");
        write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-bbbbbbbb-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );

        assert_eq!(
            list_in(&home, &SessionQuery::new().cwd("/repo"))
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            list_in(&home, &SessionQuery::new().cwd("/elsewhere"))
                .unwrap()
                .len(),
            0
        );
    }

    #[test]
    fn reads_a_modern_session() {
        let home = temp_home("modern");
        let path = write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-bbbbbbbb-1111-2222-3333-444444444444.jsonl",
            MODERN,
        );

        let log = read(&path).unwrap();
        let meta = log.meta.unwrap();
        assert_eq!(meta.cwd, Some(PathBuf::from("/repo")));
        assert_eq!(meta.cli_version.as_deref(), Some("0.145.0"));
        assert_eq!(meta.git.unwrap().branch.as_deref(), Some("main"));

        // The metadata line is not also an entry.
        assert_eq!(log.entries.len(), 3);
        assert_eq!(log.entries[0].entry_type.as_deref(), Some("turn_context"));
        assert_eq!(log.entries[1].payload_type(), Some("agent_message"));
    }

    /// The whole point of the two-generation handling: a parser written for
    /// the modern envelope returns nothing here, silently.
    #[test]
    fn reads_a_legacy_session_without_an_envelope() {
        let home = temp_home("legacy");
        let path = write_session(
            &home,
            (2025, 9, 1),
            "rollout-2025-09-01T19-51-34-cccccccc-1111-2222-3333-444444444444.jsonl",
            LEGACY,
        );

        let log = read(&path).unwrap();
        let meta = log.meta.expect("the first line is the metadata");
        assert_eq!(
            meta.id.as_deref(),
            Some("7b332612-1b8e-424b-bbb4-a239a64377fb")
        );
        assert_eq!(meta.cli_version, None, "legacy files record no version");
        assert_eq!(meta.cwd, None, "legacy files record no cwd");
        assert_eq!(meta.git.unwrap().commit_hash.as_deref(), Some("old123"));

        assert_eq!(log.entries.len(), 2);
        // No envelope, so the whole line is the payload.
        assert_eq!(log.entries[0].entry_type, None);
        assert_eq!(log.entries[1].payload_type(), Some("message"));
    }

    /// These files are appended to by a running process, so a truncated last
    /// line must not cost the caller the rest of the session.
    #[test]
    fn a_truncated_tail_does_not_lose_the_rest() {
        let home = temp_home("truncated");
        let mut lines = MODERN.to_vec();
        lines.push(r#"{"timestamp":"2026-08-06T10:11:32Z","type":"event_ms"#);
        let path = write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-dddddddd-1111-2222-3333-444444444444.jsonl",
            &lines,
        );

        let log = read(&path).unwrap();
        assert!(log.meta.is_some());
        assert_eq!(log.entries.len(), 3, "the good lines survive");
    }

    /// The timestamp in the filename also contains dashes, so the id has to be
    /// taken from the tail rather than by splitting on the first one.
    #[test]
    fn session_id_comes_from_the_uuid_tail() {
        assert_eq!(
            session_id_from_path(Path::new(
                "/x/rollout-2026-08-06T10-11-24-019fd80e-eb27-70e3-ad2e-ed939930901a.jsonl"
            )),
            Some("019fd80e-eb27-70e3-ad2e-ed939930901a".to_string())
        );
        assert_eq!(session_id_from_path(Path::new("/x/notes.txt")), None);
    }

    /// Name format from `codex-rs/rollout/src/rollout_file_name.rs` at
    /// `rust-v0.167.0`.
    #[test]
    fn a_reverted_thread_is_identified_by_its_thread_id() {
        for extension in ["jsonl", "jsonl.zst"] {
            let name = format!(
                "/x/rollout-2026-08-06T10-11-24-aaaaaaaa-1111-2222-3333-444444444444_bbbbbbbb-5555-6666-7777-888888888888.{extension}"
            );
            assert_eq!(
                session_id_from_path(Path::new(&name)).as_deref(),
                Some("aaaaaaaa-1111-2222-3333-444444444444"),
                "{extension}"
            );
        }
    }

    #[test]
    fn unknown_entry_types_are_kept_rather_than_dropped() {
        let home = temp_home("unknown");
        let path = write_session(
            &home,
            (2026, 8, 6),
            "rollout-2026-08-06T10-11-24-eeeeeeee-1111-2222-3333-444444444444.jsonl",
            &[
                MODERN[0],
                r#"{"timestamp":"2026-08-06T10:11:40Z","type":"something_new","payload":{"type":"unheard_of"}}"#,
            ],
        );

        let log = read(&path).unwrap();
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].entry_type.as_deref(), Some("something_new"));
        assert_eq!(log.entries[0].payload_type(), Some("unheard_of"));
    }
}
