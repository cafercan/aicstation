//! JSONL transcript line parsing and an incremental, read-only reader.
use crate::model::{cap_display, cap_path, ToolCall, ToolState, Usage, EDIT_TOOLS};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::PathBuf;

/// Read buffer size used by [`TranscriptReader`].
pub const READ_BUF: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    Assistant {
        message_id: String,
        model: Option<String>,
        requested_model: Option<String>,
        usage: Option<Usage>,
        tool_uses: Vec<ToolCall>,
        at: DateTime<Utc>,
    },
    ToolResult {
        tool_use_id: String,
        is_error: bool,
        at: DateTime<Utc>,
    },
    Title(String),
    Meta {
        cwd: Option<String>,
        git_branch: Option<String>,
        at: Option<DateTime<Utc>>,
    },
    /// `permission-mode` line: the mode set for the session ("auto", "plan", …).
    PermissionMode(String),
    /// A Bash call started in the background; `id` is its task id.
    BackgroundStarted { id: String, at: DateTime<Utc> },
    /// A background task's notification (finished, failed or killed).
    TaskFinished(String),
    /// A prompt the user sent (not a tool result, notice or meta line).
    UserPrompt { at: DateTime<Utc> },
    /// A change to the queue of prompts typed while Claude was busy.
    Queue { op: QueueOp, content: Option<String>, at: DateTime<Utc> },
    /// Skills Claude Code listed for the session: all of them when
    /// `initial`, else only those that appeared since.
    SkillListing { initial: bool, skills: Vec<Skill> },
}

/// A skill a session can run as `/name`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Skill {
    pub name: String,
    /// First sentence of its description, at most [`SKILL_DESC_MAX`] chars.
    pub description: String,
}

/// Longest skill description kept, in chars (a cut one ends in `…`).
pub const SKILL_DESC_MAX: usize = 120;

/// `- name: description` lines of a `skill_listing`; malformed lines are skipped.
fn listed_skills(content: &str) -> Vec<Skill> {
    content
        .lines()
        .filter_map(|l| {
            let item = l.trim().strip_prefix("- ")?;
            // Some skills are listed by name alone; a name has no spaces, so
            // a wrapped description line cannot pass for one.
            let (name, text) = item.split_once(": ").unwrap_or((item, ""));
            let name = name.trim();
            if name.is_empty() || name.chars().count() > 200 || name.contains(char::is_whitespace) {
                return None;
            }
            let text = text.trim();
            let first = text.find(". ").map_or(text, |i| &text[..=i]);
            let description = if first.chars().count() > SKILL_DESC_MAX {
                format!("{}…", first.chars().take(SKILL_DESC_MAX - 1).collect::<String>())
            } else {
                first.to_string()
            };
            Some(Skill { name: name.to_string(), description })
        })
        .collect()
}

/// `queue-operation` kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueOp {
    Enqueue,
    /// Takes the oldest entry.
    Dequeue,
    /// Takes the entry with the given content.
    Remove,
    /// Takes all entries (the user pulled them back to edit).
    PopAll,
}

/// Text of a message `content`: the string itself, or its text blocks joined.
fn content_text(c: &Value) -> Option<String> {
    match c {
        Value::String(s) => Some(s.clone()),
        Value::Array(a) => {
            let t: Vec<&str> = a.iter().filter(|b| str_of(b, "type") == Some("text")).filter_map(|b| str_of(b, "text")).collect();
            (!t.is_empty()).then(|| t.join("\n"))
        }
        _ => None,
    }
}

/// The task ids of a `<task-notification>` text (one line may carry several).
fn notified_tasks(t: &str) -> Vec<String> {
    let mut out = Vec::new();
    if !t.contains("<task-notification>") {
        return out;
    }
    let mut rest = t;
    while let Some(s) = rest.find("<task-id>") {
        let from = &rest[s + "<task-id>".len()..];
        let Some(e) = from.find("</task-id>") else { break };
        let id = from[..e].trim();
        if !id.is_empty() {
            out.push(id.to_string());
        }
        rest = &from[e..];
    }
    out
}

/// The id of a shell command that runs in the background: "Command running
/// in background with ID: <id>. …", or one moved there later (a timeout, a
/// message arriving, Ctrl+B): "… moved to the background (ID: <id>) …",
/// "Command was manually backgrounded by user with ID: <id>. …".
fn background_id(t: &str) -> Option<String> {
    let t = t.trim_start();
    if !t.starts_with("Command ") {
        return None;
    }
    // The first sentence names the id; later text may quote anything.
    let head = &t[..t.char_indices().nth(200).map_or(t.len(), |(i, _)| i)];
    let bg = head.find("background")?;
    let at = bg + head[bg..].find("ID: ")? + "ID: ".len();
    let id: String = head[at..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
    (!id.is_empty()).then_some(id)
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(str_of(v, "timestamp")?)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn file_name(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
}

pub(crate) fn tool_target(name: &str, input: &Value) -> String {
    let get = |k: &str| input.get(k).and_then(Value::as_str);
    match name {
        "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            if let Some(p) = get("file_path").or_else(|| get("notebook_path")) {
                return file_name(p);
            }
        }
        "Bash" => {
            if let Some(c) = get("command") {
                return truncate(c, 60);
            }
        }
        "Grep" => {
            if let Some(p) = get("pattern") {
                return truncate(p, 60);
            }
        }
        _ => {}
    }
    input
        .as_object()
        .and_then(|o| o.values().find_map(Value::as_str))
        .map(|s| truncate(s, 60))
        .unwrap_or_default()
}

fn usage_of(m: &Value) -> Option<Usage> {
    let u = m.get("usage")?.as_object()?;
    let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
    Some(Usage {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_read: n("cache_read_input_tokens"),
        cache_creation: n("cache_creation_input_tokens"),
        cache_creation_1h: u
            .get("cache_creation")
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
    })
}

fn tool_uses_of(msg: &Value, at: DateTime<Utc>) -> Vec<ToolCall> {
    let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|b| str_of(b, "type") == Some("tool_use"))
        .filter_map(|b| {
            let name = str_of(b, "name")?;
            let input = b.get("input").unwrap_or(&Value::Null);
            let edit_path = EDIT_TOOLS
                .contains(&name)
                .then(|| str_of(input, "file_path").or_else(|| str_of(input, "notebook_path")))
                .flatten()
                .and_then(cap_path);
            Some(ToolCall {
                id: str_of(b, "id")?.to_string(),
                name: name.to_string(),
                target: tool_target(name, input),
                at,
                state: ToolState::Running,
                edit_path,
            })
        })
        .collect()
}

/// Parse one JSONL line. Broken or unknown lines yield an empty vec.
pub fn parse_line(line: &str) -> Vec<Entry> {
    let line = line.trim();
    if line.is_empty() {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let at = parse_time(&v);
    let kind = str_of(&v, "type");
    let mut out = Vec::new();

    match kind {
        Some("assistant") => {
            if let (Some(msg), Some(at)) = (v.get("message"), at) {
                out.push(Entry::Assistant {
                    message_id: str_of(msg, "id").unwrap_or_default().to_string(),
                    model: str_of(msg, "model").map(cap_display),
                    requested_model: str_of(&v, "requestedModel").map(cap_display),
                    usage: usage_of(msg),
                    tool_uses: tool_uses_of(msg, at),
                    at,
                });
            }
        }
        Some("user") => {
            // `content` may be a plain string; then there are no tool results.
            let content = v.get("message").and_then(|m| m.get("content"));
            if let (Some(blocks), Some(at)) = (content.and_then(Value::as_array), at) {
                for b in blocks {
                    if str_of(b, "type") != Some("tool_result") {
                        continue;
                    }
                    if let Some(id) = str_of(b, "tool_use_id") {
                        out.push(Entry::ToolResult {
                            tool_use_id: id.to_string(),
                            is_error: b.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                            at,
                        });
                    }
                    if let Some(id) = b.get("content").and_then(content_text).as_deref().and_then(background_id) {
                        out.push(Entry::BackgroundStarted { id, at });
                    }
                }
            }
            let text = content.and_then(content_text);
            let done = text.as_deref().map(notified_tasks).unwrap_or_default();
            if !done.is_empty() {
                out.extend(done.into_iter().map(Entry::TaskFinished));
            } else if let (Some(t), Some(at)) = (text.as_deref(), at) {
                let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
                // Lines Claude Code writes itself: the summary after a compact,
                // a subagent's line, a line only for the transcript view.
                let meta = flag("isMeta") || flag("isCompactSummary") || flag("isSidechain") || flag("isVisibleInTranscriptOnly");
                let notice = v.get("origin").and_then(|o| str_of(o, "kind")) == Some("task-notification");
                let system = str_of(&v, "promptSource") == Some("system");
                let lead = t.trim_start();
                if !meta && !notice && !system && !lead.is_empty() && !lead.starts_with("<task-notification>") {
                    out.push(Entry::UserPrompt { at });
                }
            }
        }
        Some("attachment") => {
            if let Some(att) = v.get("attachment").filter(|a| str_of(a, "type") == Some("skill_listing")) {
                out.push(Entry::SkillListing {
                    initial: att.get("isInitial").and_then(Value::as_bool).unwrap_or(false),
                    skills: str_of(att, "content").map(listed_skills).unwrap_or_default(),
                });
            }
            let att = v.get("attachment").filter(|a| str_of(a, "type") == Some("queued_command"));
            if let Some(att) = att {
                let notice = str_of(att, "commandMode") == Some("task-notification")
                    || att.get("origin").and_then(|o| str_of(o, "kind")) == Some("task-notification");
                if notice {
                    let ids = att.get("prompt").and_then(content_text).as_deref().map(notified_tasks).unwrap_or_default();
                    out.extend(ids.into_iter().map(Entry::TaskFinished));
                }
            }
        }
        Some("permission-mode") => {
            if let Some(m) = str_of(&v, "permissionMode") {
                out.push(Entry::PermissionMode(cap_display(m)));
            }
        }
        Some("queue-operation") => {
            let op = match str_of(&v, "operation") {
                Some("enqueue") => Some(QueueOp::Enqueue),
                Some("dequeue") => Some(QueueOp::Dequeue),
                Some("remove") => Some(QueueOp::Remove),
                Some("popAll") => Some(QueueOp::PopAll),
                _ => None,
            };
            if let (Some(op), Some(at)) = (op, at) {
                out.push(Entry::Queue { op, content: str_of(&v, "content").map(str::to_string), at });
            }
        }
        Some("custom-title") => {
            if let Some(t) = str_of(&v, "customTitle") {
                out.push(Entry::Title(cap_display(t)));
            }
        }
        Some("agent-name") => {
            if let Some(t) = str_of(&v, "agentName") {
                out.push(Entry::Title(cap_display(t)));
            }
        }
        _ => {}
    }

    if matches!(kind, Some("assistant" | "user" | "system" | "attachment")) {
        let cwd = str_of(&v, "cwd").and_then(cap_path);
        let git_branch = str_of(&v, "gitBranch").map(cap_display);
        if cwd.is_some() || git_branch.is_some() {
            out.push(Entry::Meta { cwd, git_branch, at });
        }
    }
    out
}

#[derive(Debug, Default)]
pub struct ReadOutcome {
    pub entries: Vec<Entry>,
    /// True when the file shrank and was re-read from the start.
    pub reset: bool,
}

/// Event delivered by [`TranscriptReader::read_each`].
#[derive(Debug)]
pub enum ReadEvent {
    /// The file shrank and is re-read from the start; clear derived state.
    Reset,
    Entry(Entry),
}

pub struct TranscriptReader {
    path: PathBuf,
    offset: u64,
    carry: Vec<u8>,
    /// Inside a line longer than `max_line`: discard bytes until its newline.
    skipping: bool,
    max_line: usize,
}

/// Lines longer than this are dropped (memory guard against corrupt files).
pub const MAX_LINE: usize = 16 * 1024 * 1024;

impl TranscriptReader {
    pub fn new(path: PathBuf) -> Self {
        Self { path, offset: 0, carry: Vec::new(), skipping: false, max_line: MAX_LINE }
    }

    /// Bytes of the file read so far (restarts at 0 when the file shrank).
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Streams bytes appended since the last call, line by line, without collecting
    /// them. An unterminated trailing line stays in `carry` until its newline arrives.
    /// If the file shrank, `f(ReadEvent::Reset)` is called once BEFORE any entry so the
    /// caller can clear its state; then `f(ReadEvent::Entry(..))` per parsed entry.
    /// On an io error, entries already delivered stay delivered; `offset`/`carry`
    /// only ever cover bytes already handed over, so the next call neither loses nor
    /// repeats lines.
    pub fn read_each(&mut self, f: impl FnMut(ReadEvent)) -> io::Result<()> {
        self.read_each_limited(u64::MAX, f).map(|_| ())
    }

    /// Like [`read_each`](Self::read_each) but stops once about `max_bytes` have been
    /// read in this call (the partial line stays in `carry`, so nothing is lost or
    /// repeated). Returns true when the file holds more unread bytes.
    pub fn read_each_limited(&mut self, max_bytes: u64, f: impl FnMut(ReadEvent)) -> io::Result<bool> {
        // Both callbacks deliver through `f`.
        let f = std::cell::RefCell::new(f);
        let (more, _) = self.scan(
            max_bytes,
            || (f.borrow_mut())(ReadEvent::Reset),
            |s| {
                for e in parse_line(s) {
                    (f.borrow_mut())(ReadEvent::Entry(e));
                }
                ControlFlow::Continue(())
            },
        )?;
        Ok(more)
    }

    /// Streams the raw text of every complete line (UTF-8, at most `MAX_LINE`
    /// bytes) from the current offset to the end, without parsing it. `f` may
    /// return `ControlFlow::Break` to stop early; the reader is then spent
    /// (its position is somewhere inside the last read chunk) and must not be
    /// read again. Returns true when `f` stopped the read.
    pub fn read_lines(&mut self, f: impl FnMut(&str) -> ControlFlow<()>) -> io::Result<bool> {
        self.read_lines_checked(|_| ControlFlow::Continue(()), f)
    }

    /// [`read_lines`](Self::read_lines) with `on_chunk(bytes)` called after
    /// every chunk read from disk, before its lines are handed out. It also
    /// runs while an over-long line is being skipped (when no line is
    /// delivered for a long time), so a caller can stop on cancellation or a
    /// byte budget there too. A Break stops the read like one from `f`.
    pub fn read_lines_checked(
        &mut self,
        on_chunk: impl FnMut(u64) -> ControlFlow<()>,
        f: impl FnMut(&str) -> ControlFlow<()>,
    ) -> io::Result<bool> {
        let mut f = f;
        self.scan_with(u64::MAX, || {}, on_chunk, |_, l| f(l)).map(|(_, stopped)| stopped)
    }

    /// Streams every complete line appended since the last call together with
    /// the byte offset of its first byte in the file. `on_reset` runs once
    /// before any line when the file shrank (offsets then restart at 0).
    /// Over-long lines are skipped; later offsets stay exact.
    pub fn read_lines_at(&mut self, on_reset: impl FnMut(), mut f: impl FnMut(u64, &str)) -> io::Result<()> {
        self.scan_with(u64::MAX, on_reset, |_| ControlFlow::Continue(()), |at, l| {
            f(at, l);
            ControlFlow::Continue(())
        })
        .map(|_| ())
    }

    /// Shared line splitter of [`read_each_limited`](Self::read_each_limited)
    /// and [`read_lines`](Self::read_lines). Returns (more unread bytes, stopped).
    fn scan(
        &mut self,
        max_bytes: u64,
        on_reset: impl FnMut(),
        mut on_line: impl FnMut(&str) -> ControlFlow<()>,
    ) -> io::Result<(bool, bool)> {
        self.scan_with(max_bytes, on_reset, |_| ControlFlow::Continue(()), |_, l| on_line(l))
    }

    fn scan_with(
        &mut self,
        max_bytes: u64,
        mut on_reset: impl FnMut(),
        mut on_chunk: impl FnMut(u64) -> ControlFlow<()>,
        mut on_line: impl FnMut(u64, &str) -> ControlFlow<()>,
    ) -> io::Result<(bool, bool)> {
        // Nothing appended: no open and no read buffer (most calls; live
        // sessions and every agent file are polled each refresh).
        if std::fs::metadata(&self.path)?.len() == self.offset {
            return Ok((false, false));
        }
        let mut file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len < self.offset {
            self.offset = 0;
            self.carry.clear();
            self.skipping = false;
            on_reset();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut buf = vec![0u8; READ_BUF];
        let mut read = 0u64;
        while read < max_bytes {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            read += n as u64;
            self.offset += n as u64;
            if on_chunk(n as u64).is_break() {
                return Ok((self.offset < len, true));
            }
            let mut chunk = &buf[..n];
            if self.skipping {
                match chunk.iter().position(|&b| b == b'\n') {
                    None => continue,
                    Some(i) => {
                        self.skipping = false;
                        chunk = &chunk[i + 1..];
                    }
                }
            }
            // Only the newly read bytes can hold a new line end.
            let start = self.carry.len();
            self.carry.extend_from_slice(chunk);
            let Some(pos) = self.carry[start..].iter().rposition(|&b| b == b'\n') else {
                if self.carry.len() > self.max_line {
                    self.carry = Vec::new();
                    self.skipping = true;
                }
                continue;
            };
            // `carry` always holds the last `carry.len()` bytes read, so its first byte is here.
            let mut at = self.offset - self.carry.len() as u64;
            let rest = self.carry.split_off(start + pos + 1);
            // `carry` ends with the newline found above; the empty piece after it is not a line.
            for line in self.carry[..self.carry.len() - 1].split(|&b| b == b'\n') {
                let line_at = at;
                at += line.len() as u64 + 1;
                if line.len() > self.max_line {
                    continue;
                }
                if let Ok(s) = std::str::from_utf8(line) {
                    if on_line(line_at, s).is_break() {
                        return Ok((self.offset < len, true));
                    }
                }
            }
            self.carry = rest;
            if self.carry.len() > self.max_line {
                self.carry = Vec::new();
                self.skipping = true;
            }
        }
        Ok((self.offset < len, false))
    }

    /// Collecting variant of [`read_each`](Self::read_each); only for small reads/tests.
    pub fn read_new(&mut self) -> io::Result<ReadOutcome> {
        let mut out = ReadOutcome::default();
        self.read_each(|ev| match ev {
            ReadEvent::Reset => out.reset = true,
            ReadEvent::Entry(e) => out.entries.push(e),
        })?;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn read_lines_streams_raw_lines_and_stops_on_break() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        std::fs::write(&p, "bir\n\niki\nüç\nyarım").unwrap();
        let mut seen = Vec::new();
        let stopped = TranscriptReader::new(p.clone())
            .read_lines(|l| {
                seen.push(l.to_string());
                ControlFlow::Continue(())
            })
            .unwrap();
        assert!(!stopped);
        // The unterminated tail is not a line yet.
        assert_eq!(seen, ["bir", "", "iki", "üç"]);
        let mut n = 0;
        let stopped = TranscriptReader::new(p)
            .read_lines(|_| {
                n += 1;
                if n == 2 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            })
            .unwrap();
        assert!(stopped);
        assert_eq!(n, 2);
    }

    #[test]
    fn read_lines_checked_polls_per_chunk_even_while_skipping_an_overlong_line() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("t.jsonl");
        // One line far longer than max_line: no line is ever delivered.
        std::fs::write(&p, "x".repeat(5 * READ_BUF) + "
kısa
").unwrap();
        let mut r = TranscriptReader::new(p.clone());
        r.max_line = 1000;
        let mut chunks = 0;
        let mut lines = 0;
        let stopped = r
            .read_lines_checked(
                |n| {
                    assert!(n > 0);
                    chunks += 1;
                    if chunks == 2 { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
                },
                |_| {
                    lines += 1;
                    ControlFlow::Continue(())
                },
            )
            .unwrap();
        assert!(stopped);
        assert_eq!((chunks, lines), (2, 0));
        // Unchecked, the long line is skipped and the short one delivered.
        let mut r = TranscriptReader::new(p);
        r.max_line = 1000;
        let mut seen = Vec::new();
        r.read_lines(|l| {
            seen.push(l.to_string());
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(seen, ["kısa"]);
    }

    fn reader_over(content: &str) -> (tempfile::TempDir, TranscriptReader) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.jsonl");
        std::fs::write(&p, content).unwrap();
        (d, TranscriptReader::new(p))
    }

    fn collect_at(r: &mut TranscriptReader) -> (Vec<(u64, String)>, usize) {
        let (mut got, mut resets) = (Vec::new(), 0);
        r.read_lines_at(|| resets += 1, |at, l| got.push((at, l.to_string()))).unwrap();
        (got, resets)
    }

    #[test]
    fn read_lines_at_gives_byte_offsets() {
        // ü and ç are 2 bytes each.
        let (_d, mut r) = reader_over("ab\nüç\n\nx\n");
        let (got, resets) = collect_at(&mut r);
        assert_eq!(resets, 0);
        assert_eq!(got, [(0, "ab".into()), (3, "üç".into()), (8, "".into()), (9, "x".into())]);
    }

    #[test]
    fn offsets_cross_chunk_boundaries() {
        let (_d, mut r) = reader_over(&format!("{}\nz\n", "y".repeat(READ_BUF + 10)));
        let (got, _) = collect_at(&mut r);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 0);
        assert_eq!(got[1], ((READ_BUF + 11) as u64, "z".into()));
    }

    #[test]
    fn offsets_survive_partial_tail() {
        let (_d, mut r) = reader_over("a\nbc");
        assert_eq!(collect_at(&mut r).0, [(0, "a".into())]);
        let mut f = std::fs::OpenOptions::new().append(true).open(&r.path).unwrap();
        writeln!(f, "d").unwrap();
        assert_eq!(collect_at(&mut r).0, [(2, "bcd".into())]);
    }

    #[test]
    fn offsets_restart_after_shrink() {
        let (_d, mut r) = reader_over("aaaa\nb\n");
        assert_eq!(collect_at(&mut r).0.len(), 2);
        std::fs::write(&r.path, "c\n").unwrap();
        let (got, resets) = collect_at(&mut r);
        assert_eq!(resets, 1);
        assert_eq!(got, [(0, "c".into())]);
    }

    #[test]
    fn offsets_exact_after_overlong_line() {
        let (_d, mut r) = reader_over(&format!("{}\nok\n", "x".repeat(5000)));
        r.max_line = 1000;
        assert_eq!(collect_at(&mut r).0, [(5001, "ok".into())]);
    }

    const ASSISTANT: &str = r#"{"type":"assistant","timestamp":"2026-11-02T07:12:52.197Z","requestedModel":"claude-opus-5-5[1m]","message":{"id":"msg_1","model":"claude-opus-5-5","content":[{"type":"tool_use","id":"toolu_A","name":"Read","input":{"file_path":"C:\\demo\\adc.c"}}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":100,"cache_creation_input_tokens":20}}}"#;

    #[test]
    fn parses_assistant_with_usage_and_tool_use() {
        let e = parse_line(ASSISTANT);
        assert_eq!(e.len(), 1);
        let Entry::Assistant { message_id, model, requested_model, usage, tool_uses, .. } = &e[0] else {
            panic!("not assistant")
        };
        assert_eq!(message_id, "msg_1");
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(requested_model.as_deref(), Some("claude-opus-5-5[1m]"));
        assert_eq!(
            *usage,
            Some(Usage { input: 10, output: 5, cache_read: 100, cache_creation: 20, cache_creation_1h: 0 })
        );
        assert_eq!(tool_uses.len(), 1);
        assert_eq!(tool_uses[0].name, "Read");
        assert_eq!(tool_uses[0].id, "toolu_A");
        assert_eq!(tool_uses[0].state, ToolState::Running);
    }

    #[test]
    fn multiple_tool_uses_and_meta() {
        let l = r#"{"type":"assistant","timestamp":"2026-11-02T07:12:52Z","cwd":"C:\\demo","gitBranch":"main","message":{"id":"m","content":[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"ls"}},{"type":"text","text":"x"},{"type":"tool_use","id":"b","name":"Grep","input":{"pattern":"foo"}}]}}"#;
        let e = parse_line(l);
        assert_eq!(e.len(), 2);
        let Entry::Assistant { tool_uses, usage, .. } = &e[0] else { panic!() };
        assert_eq!(tool_uses.len(), 2);
        assert!(usage.is_none());
        assert!(matches!(&e[1], Entry::Meta { cwd: Some(c), git_branch: Some(g), .. } if c == "C:\\demo" && g == "main"));
    }

    #[test]
    fn parses_tool_result_error_flag() {
        let l = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_A","is_error":true,"content":"x"}]},"timestamp":"2026-11-02T07:12:53.000Z"}"#;
        let e = parse_line(l);
        assert!(matches!(&e[0], Entry::ToolResult { tool_use_id, is_error: true, .. } if tool_use_id == "toolu_A"));
        let s = r#"{"type":"user","message":{"role":"user","content":"hi"},"timestamp":"2026-11-02T07:12:53.000Z"}"#;
        assert!(matches!(&parse_line(s)[..], [Entry::UserPrompt { .. }]), "a plain prompt has no tool result");
    }

    #[test]
    fn title_from_custom_title() {
        let e = parse_line(r#"{"type":"custom-title","customTitle":"Pusula","sessionId":"s"}"#);
        assert_eq!(e, vec![Entry::Title("Pusula".into())]);
    }

    #[test]
    fn display_strings_are_capped_at_ingestion() {
        use crate::model::MAX_DISPLAY;
        let long = "t".repeat(5000);
        let e = parse_line(&format!(r#"{{"type":"custom-title","customTitle":"{long}"}}"#));
        assert_eq!(e, vec![Entry::Title("t".repeat(MAX_DISPLAY))]);
        let e = parse_line(&format!(r#"{{"type":"agent-name","agentName":"{long}"}}"#));
        assert_eq!(e, vec![Entry::Title("t".repeat(MAX_DISPLAY))]);
        let l = format!(
            r#"{{"type":"assistant","timestamp":"2026-11-02T07:12:52Z","gitBranch":"{long}","requestedModel":"{long}","message":{{"id":"m","model":"{long}","content":[]}}}}"#
        );
        let e = parse_line(&l);
        let Entry::Assistant { model, requested_model, .. } = &e[0] else { panic!() };
        assert_eq!(model.as_ref().unwrap().chars().count(), MAX_DISPLAY);
        assert_eq!(requested_model.as_ref().unwrap().chars().count(), MAX_DISPLAY);
        let Entry::Meta { git_branch, .. } = &e[1] else { panic!() };
        assert_eq!(git_branch.as_ref().unwrap().chars().count(), MAX_DISPLAY);
    }

    #[test]
    fn overlong_cwd_is_dropped_not_truncated() {
        // A truncated path is a different (possibly existing) folder.
        let long = format!(r"C:\\{}", "d".repeat(400));
        let l = format!(r#"{{"type":"user","timestamp":"2026-11-02T07:12:52Z","cwd":"{long}","gitBranch":"main","message":{{"content":"x"}}}}"#);
        let meta = |l: &str| parse_line(l).into_iter().find(|e| matches!(e, Entry::Meta { .. }));
        assert!(matches!(meta(&l), Some(Entry::Meta { cwd: None, git_branch: Some(g), .. }) if g == "main"));
        let ok = r#"{"type":"user","timestamp":"2026-11-02T07:12:52Z","cwd":"C:\\demo","message":{"content":"x"}}"#;
        assert!(matches!(meta(ok), Some(Entry::Meta { cwd: Some(c), .. }) if c == r"C:\demo"));
    }

    fn msg_line(i: usize) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-11-02T07:12:52Z","message":{{"id":"m{i}","content":[{{"type":"tool_use","id":"t{i}","name":"Bash","input":{{"command":"echo {i}"}}}}]}}}}"#
        )
    }

    fn ids(evs: &[Entry]) -> Vec<String> {
        evs.iter()
            .filter_map(|e| match e {
                Entry::Assistant { message_id, .. } => Some(message_id.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn read_each_limited_stops_early_without_losing_or_repeating_lines() {
        let (_d, p) = tmp();
        let n = 3000;
        let body: String = (0..n).map(|i| msg_line(i) + "\n").collect();
        std::fs::write(&p, &body).unwrap();
        let total = body.len() as u64;
        let mut r = TranscriptReader::new(p);
        let mut got = Vec::new();
        let mut calls = 0;
        loop {
            calls += 1;
            let before = r.offset;
            let more = r
                .read_each_limited(READ_BUF as u64, |ev| {
                    if let ReadEvent::Entry(e) = ev {
                        got.push(e)
                    }
                })
                .unwrap();
            assert!(r.offset - before <= 2 * READ_BUF as u64, "a call reads about max_bytes");
            if !more {
                break;
            }
            assert!(calls < 1000);
        }
        assert!(calls > 2, "budget split the read into several calls ({calls})");
        assert_eq!(r.offset, total);
        let expect: Vec<String> = (0..n).map(|i| format!("m{i}")).collect();
        assert_eq!(ids(&got), expect);
    }

    #[test]
    fn overlong_line_is_dropped_and_reading_continues() {
        let (_d, p) = tmp();
        let mut r = TranscriptReader::new(p.clone());
        r.max_line = 1000;
        let huge = format!(r#"{{"type":"assistant","x":"{}"}}"#, "a".repeat(200_000));
        // also a long-but-allowed line just under the cap boundary
        std::fs::write(&p, format!("{}\n{huge}\n{}\n", msg_line(1), msg_line(2))).unwrap();
        let o = r.read_new().unwrap();
        assert_eq!(ids(&o.entries), ["m1", "m2"]);
        assert!(r.carry.len() <= 1000 + READ_BUF, "carry stays bounded");
        // a huge unterminated tail is dropped too, then the next line is read
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        write!(f, "{}", "b".repeat(300_000)).unwrap();
        assert!(r.read_new().unwrap().entries.is_empty());
        assert!(r.carry.len() <= 1000 + READ_BUF);
        writeln!(f, "zz\n{}", msg_line(3)).unwrap();
        assert_eq!(ids(&r.read_new().unwrap().entries), ["m3"]);
    }

    #[test]
    fn unknown_and_broken_lines_yield_nothing() {
        assert!(parse_line("{not json").is_empty());
        assert!(parse_line(r#"{"type":"api-request-blob","x":1}"#).is_empty());
        assert!(parse_line("").is_empty());
    }

    #[test]
    fn edit_tools_keep_the_full_path() {
        let line = |name: &str, input: &str| {
            format!(
                r#"{{"type":"assistant","timestamp":"2026-06-10T10:00:00Z","message":{{"id":"m","content":[{{"type":"tool_use","id":"t","name":"{name}","input":{input}}}]}}}}"#
            )
        };
        let path_of = |l: String| match &parse_line(&l)[0] {
            Entry::Assistant { tool_uses, .. } => tool_uses[0].edit_path.clone(),
            e => panic!("{e:?}"),
        };
        assert_eq!(path_of(line("Edit", r#"{"file_path":"/w/src/a.rs"}"#)).as_deref(), Some("/w/src/a.rs"));
        assert_eq!(path_of(line("NotebookEdit", r#"{"notebook_path":"/w/n.ipynb"}"#)).as_deref(), Some("/w/n.ipynb"));
        // Reading a file changes nothing.
        assert_eq!(path_of(line("Read", r#"{"file_path":"/w/src/a.rs"}"#)), None);
        let long = format!(r#"{{"file_path":"/{}"}}"#, "a".repeat(300));
        assert_eq!(path_of(line("Write", &long)), None, "an overlong path is dropped");
    }

    #[test]
    fn tool_target_is_short() {
        let t = |n: &str, i: Value| tool_target(n, &i);
        assert_eq!(t("Read", serde_json::json!({"file_path":"C:\\x\\adc.c"})), "adc.c");
        assert_eq!(t("Read", serde_json::json!({"file_path":"/x/y/adc.c"})), "adc.c");
        let long = "a".repeat(100);
        assert_eq!(t("Bash", serde_json::json!({"command": long})).chars().count(), 60);
        assert_eq!(t("Grep", serde_json::json!({"pattern":"foo.*"})), "foo.*");
        assert_eq!(t("Other", serde_json::json!({"n":1,"q":"zzz"})), "zzz");
        assert_eq!(t("Other", serde_json::json!({})), "");
    }

    fn tmp() -> (tempfile::TempDir, PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.jsonl");
        (d, p)
    }

    #[test]
    fn partial_line_is_kept_for_next_read() {
        let (_d, p) = tmp();
        let half = &ASSISTANT[..30];
        std::fs::write(&p, format!("{ASSISTANT}\n{half}")).unwrap();
        let mut r = TranscriptReader::new(p.clone());
        let o = r.read_new().unwrap();
        assert_eq!(o.entries.len(), 1);
        assert!(!o.reset);
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        writeln!(f, "{}", &ASSISTANT[30..]).unwrap();
        let o = r.read_new().unwrap();
        assert_eq!(o.entries.len(), 1);
        assert!(r.read_new().unwrap().entries.is_empty());
    }

    #[test]
    fn shrunk_file_resets_offset() {
        let (_d, p) = tmp();
        std::fs::write(&p, format!("{ASSISTANT}\n{ASSISTANT}\n")).unwrap();
        let mut r = TranscriptReader::new(p.clone());
        assert_eq!(r.read_new().unwrap().entries.len(), 2);
        std::fs::write(&p, format!("{ASSISTANT}\n")).unwrap();
        let o = r.read_new().unwrap();
        assert!(o.reset);
        assert_eq!(o.entries.len(), 1);
    }

    #[test]
    fn reads_in_chunks_without_loading_file() {
        let (_d, p) = tmp();
        assert_eq!(READ_BUF, 64 * 1024);
        let mut f = std::io::BufWriter::new(File::create(&p).unwrap());
        let per_line = ASSISTANT.len() + 1;
        let n = 5 * 1024 * 1024 / per_line + 1;
        for _ in 0..n {
            writeln!(f, "{ASSISTANT}").unwrap();
        }
        f.flush().unwrap();
        drop(f);
        assert!(std::fs::metadata(&p).unwrap().len() >= 5 * 1024 * 1024);
        let mut r = TranscriptReader::new(p);
        let o = r.read_new().unwrap();
        assert_eq!(o.entries.len(), n);
    }

    #[test]
    fn fixture_parses() {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/transcript_basic.jsonl");
        let o = TranscriptReader::new(p).read_new().unwrap();
        // user prompt + meta, assistant + meta, tool_result, title
        assert_eq!(o.entries.len(), 6);
    }

    #[test]
    fn cache_creation_1h_split_is_parsed() {
        let line = r#"{"type":"assistant","timestamp":"2026-11-02T07:12:52.197Z","message":{"id":"m","model":"claude-opus-5-5","content":[],"usage":{"input_tokens":1,"output_tokens":2,"cache_read_input_tokens":3,"cache_creation_input_tokens":30,"cache_creation":{"ephemeral_5m_input_tokens":10,"ephemeral_1h_input_tokens":20}}}}"#;
        let e = parse_line(line).into_iter().next().expect("entry");
        match e {
            Entry::Assistant { usage, .. } => {
                let u = usage.unwrap();
                assert_eq!((u.cache_creation, u.cache_creation_1h), (30, 20));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn read_each_streams_without_collecting() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.jsonl");
        let mut f = std::fs::File::create(&p).unwrap();
        let mut lines = 0;
        while f.metadata().unwrap().len() < 1_200_000 {
            writeln!(f, "{ASSISTANT}").unwrap();
            lines += 1;
        }
        drop(f);
        let mut n = 0;
        let mut r = TranscriptReader::new(p.clone());
        r.read_each(|ev| {
            if let ReadEvent::Entry(_) = ev {
                n += 1;
            }
        })
        .unwrap();
        assert!(n >= lines);
        assert_eq!(n, TranscriptReader::new(p).read_new().unwrap().entries.len());
    }

    #[test]
    fn read_each_reset_reported_before_entries() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.jsonl");
        std::fs::write(&p, format!("{ASSISTANT}
{ASSISTANT}
")).unwrap();
        let mut r = TranscriptReader::new(p.clone());
        let mut evs = Vec::new();
        r.read_each(|e| evs.push(matches!(e, ReadEvent::Reset))).unwrap();
        assert!(evs.iter().all(|reset| !reset), "no reset on first read");
        std::fs::write(&p, format!("{ASSISTANT}
")).unwrap();
        evs.clear();
        r.read_each(|e| evs.push(matches!(e, ReadEvent::Reset))).unwrap();
        assert!(evs.len() >= 2);
        assert!(evs[0], "reset comes first");
        assert_eq!(evs.iter().filter(|x| **x).count(), 1);
    }

    #[test]
    fn parses_permission_mode() {
        assert_eq!(
            parse_line(r#"{"type":"permission-mode","permissionMode":"auto","sessionId":"s"}"#),
            vec![Entry::PermissionMode("auto".into())]
        );
    }

    #[test]
    fn parses_background_start_from_string_and_blocks() {
        let s = r#"{"type":"user","timestamp":"2026-11-19T07:28:50.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"Command running in background with ID: bwef6ptw2. Output is being written to: C:\\x"}]}}"#;
        assert!(parse_line(s).iter().any(|e| matches!(e, Entry::BackgroundStarted { id, .. } if id == "bwef6ptw2")));
        let b = r#"{"type":"user","timestamp":"2026-11-19T07:28:50.000Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":[{"type":"text","text":"Command running in background with ID: b2 now"}]}]}}"#;
        assert!(parse_line(b).iter().any(|e| matches!(e, Entry::BackgroundStarted { id, .. } if id == "b2")));
    }

    #[test]
    fn a_command_moved_to_the_background_later_is_a_background_start() {
        for (text, want) in [
            ("Command did not complete within its 300s timeout and was moved to the background (ID: b9r9jl2dr). Output is being written to: C:\\\\x", "b9r9jl2dr"),
            ("Command was moved to the background (ID: ba7m1jyx4) so that a message that arrived while it was running could be handled.", "ba7m1jyx4"),
            ("Command was manually backgrounded by user with ID: bq1. Output is being written to: C:\\\\x", "bq1"),
        ] {
            assert_eq!(background_id(text).as_deref(), Some(want), "{text}");
        }
        assert_eq!(background_id("The background color has ID: 5"), None, "not a command");
        assert_eq!(background_id("ok"), None);
    }

    #[test]
    fn parses_task_finished_from_user_line_and_attachment() {
        let note = "<task-notification>\\n<task-id>b1</task-id>\\n<status>killed</status>\\n</task-notification>";
        let u = format!(r#"{{"type":"user","timestamp":"2026-11-19T07:30:00.000Z","message":{{"role":"user","content":"{note}"}}}}"#);
        assert!(parse_line(&u).contains(&Entry::TaskFinished("b1".into())));
        assert!(!parse_line(&u).iter().any(|e| matches!(e, Entry::UserPrompt { .. })), "a notice is no prompt");
        let a = format!(r#"{{"type":"attachment","timestamp":"2026-11-19T07:30:00.000Z","attachment":{{"type":"queued_command","commandMode":"task-notification","prompt":"{note}"}}}}"#);
        assert!(parse_line(&a).contains(&Entry::TaskFinished("b1".into())));
        // Several notices in one line: each task is finished.
        let two = format!("{note}\\n<task-notification>\\n<task-id>b2</task-id>\\n</task-notification>");
        let u = format!(r#"{{"type":"user","timestamp":"2026-11-19T07:30:00.000Z","message":{{"role":"user","content":"{two}"}}}}"#);
        let done: Vec<Entry> = parse_line(&u).into_iter().filter(|e| matches!(e, Entry::TaskFinished(_))).collect();
        assert_eq!(done, [Entry::TaskFinished("b1".into()), Entry::TaskFinished("b2".into())]);
    }

    #[test]
    fn a_compact_summary_or_sidechain_line_is_no_prompt() {
        for extra in [r#""isCompactSummary":true,"#, r#""isSidechain":true,"#, r#""isVisibleInTranscriptOnly":true,"#] {
            let l = format!(r#"{{"type":"user",{extra}"timestamp":"2026-11-19T07:28:49.064Z","message":{{"role":"user","content":"This session is being continued"}}}}"#);
            assert!(!parse_line(&l).iter().any(|e| matches!(e, Entry::UserPrompt { .. })), "{extra}");
        }
    }

    #[test]
    fn parses_user_prompt_but_not_tool_results_or_meta() {
        let p = r#"{"type":"user","timestamp":"2026-11-19T07:28:49.064Z","message":{"role":"user","content":"Run ping"}}"#;
        assert!(parse_line(p).iter().any(|e| matches!(e, Entry::UserPrompt { .. })));
        let tr = r#"{"type":"user","timestamp":"2026-11-19T07:28:49.064Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"ok"}]}}"#;
        assert!(!parse_line(tr).iter().any(|e| matches!(e, Entry::UserPrompt { .. })));
        let meta = r#"{"type":"user","isMeta":true,"timestamp":"2026-11-19T07:28:49.064Z","message":{"role":"user","content":"x"}}"#;
        assert!(!parse_line(meta).iter().any(|e| matches!(e, Entry::UserPrompt { .. })));
    }

    #[test]
    fn parses_queue_operations() {
        let q = |op: &str, extra: &str| {
            format!(r#"{{"type":"queue-operation","operation":"{op}","timestamp":"2026-11-19T07:15:27.968Z","sessionId":"s"{extra}}}"#)
        };
        assert!(matches!(&parse_line(&q("enqueue", r#","content":"hi""#))[..], [Entry::Queue { op: QueueOp::Enqueue, content: Some(c), .. }] if c == "hi"));
        assert!(matches!(&parse_line(&q("dequeue", ""))[..], [Entry::Queue { op: QueueOp::Dequeue, content: None, .. }]));
        assert!(matches!(&parse_line(&q("remove", r#","content":"hi","reason":"absorbed_mid_turn""#))[..], [Entry::Queue { op: QueueOp::Remove, .. }]));
        assert!(matches!(&parse_line(&q("popAll", r#","content":"a""#))[..], [Entry::Queue { op: QueueOp::PopAll, .. }]));
        assert!(parse_line(&q("shuffle", "")).is_empty());
    }

    fn listing(initial: bool, content: &str) -> String {
        let att = serde_json::json!({"type": "skill_listing", "isInitial": initial, "content": content});
        serde_json::json!({"type": "attachment", "timestamp": "2026-11-19T07:00:00Z", "attachment": att}).to_string()
    }

    #[test]
    fn parses_skill_listing() {
        let long = "x".repeat(300);
        let c = format!("- caveman:caveman-init: Drop the rule. More text.\n- run: {long}");
        let e = parse_line(&listing(true, &c));
        let [Entry::SkillListing { initial: true, skills }] = &e[..] else { panic!("{e:?}") };
        assert_eq!(skills[0], Skill { name: "caveman:caveman-init".into(), description: "Drop the rule.".into() });
        assert_eq!(skills[1].name, "run");
        assert_eq!(skills[1].description.chars().count(), 120);
        assert!(skills[1].description.ends_with('…'));
    }

    #[test]
    fn skips_malformed_listing_lines() {
        let e = parse_line(&listing(false, "- two words\n- : x\n- ok: fine"));
        let [Entry::SkillListing { initial: false, skills }] = &e[..] else { panic!("{e:?}") };
        assert_eq!(skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["ok"]);
    }

    #[test]
    fn accepts_skills_listed_by_name_alone() {
        // Claude Code lists some skills as a bare "- name" line.
        let e = parse_line(&listing(true, "- anthropic-skills:pdf\n- run: Launch."));
        let [Entry::SkillListing { skills, .. }] = &e[..] else { panic!("{e:?}") };
        assert_eq!(skills[0], Skill { name: "anthropic-skills:pdf".into(), description: String::new() });
        assert_eq!(skills[1].name, "run");
    }
}
