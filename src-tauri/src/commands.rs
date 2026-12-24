//! IPC commands and the shared application state. Every command is a thin
//! wrapper over a plain function on `AppState` so tests can call the handlers
//! without a webview. All arguments from the UI are untrusted.
use crate::errors;
use serde::Serialize;
use station_core::conversation::{read_image, ConvPage, Conversation, ImageError};
use station_core::history::{cost_on_rows, HistoryIndex, HistoryRow};
use station_core::host::HostKind;
use station_core::locate::{cwd_matches_project_dir, is_session_id, Locator};
use station_core::monitor::{AdoptRefusal, AdoptSource, ClosedKey, Monitor, SessionDetail, Snapshot};
use station_core::registry::{is_bridge_id, LiveSession, ProcessProbe, SessionStatus};
use station_core::search::{search_transcripts_limited, validate_query, Limits, SearchOutcome};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const MAX_ID_LEN: usize = 64;
const CONV_CACHE: usize = 2;
/// An open conversation not asked for this long is dropped (unless the UI
/// shows its session); one opened again is read anew. A long transcript's
/// parsed lines take tens of MB.
pub const CONV_IDLE: Duration = Duration::from_secs(60);
/// A cached snapshot older than this is recomputed by `get_snapshot` (guards
/// against a stalled background thread).
const SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(3);
/// How often `wait_not_live` re-reads the registry.
const ADOPT_POLL: Duration = Duration::from_millis(200);
/// How long `adopt_session` waits for the ended session to leave the registry.
const ADOPT_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryView {
    pub rows: Vec<HistoryRow>,
    pub today_cost: f64,
    /// Today's tokens, counted like `today_cost`.
    pub today_tokens: u64,
    pub today_complete: bool,
    pub indexing: bool,
    /// Cost per day of the live sessions (left out of `rows`), so the cost
    /// charts can count them on every day like `today_cost` does for today.
    pub live: Vec<LiveCost>,
}

/// The dashboard's "today" tile: `HistoryView`'s today fields without the rows.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TodayTotals {
    pub today_cost: f64,
    pub today_tokens: u64,
    pub today_complete: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCost {
    pub session_id: String,
    pub cwd: String,
    pub model: Option<String>,
    pub cost_by_day: BTreeMap<chrono::NaiveDate, f64>,
    pub tokens_by_day: BTreeMap<chrono::NaiveDate, u64>,
}

/// Last snapshot plus what history needs from the same refresh: the live ids
/// (= `snap.sessions`) and their cost on `day` and per day.
struct SnapCache {
    at: Instant,
    snap: Snapshot,
    day: chrono::NaiveDate,
    live_cost: f64,
    live_by_day: HashMap<String, BTreeMap<chrono::NaiveDate, f64>>,
    live_tokens_by_day: HashMap<String, BTreeMap<chrono::NaiveDate, u64>>,
}

/// What a resume is bound to: the session's first recorded cwd and the name
/// of the `projects/` folder its transcript is in.
struct ResumeSource {
    first_cwd: String,
    project_dir: String,
}

/// One image of the conversation, base64 as stored in the transcript.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvImage {
    pub media_type: String,
    pub data: String,
}

pub struct AppState {
    monitor: Mutex<Monitor>,
    history: Mutex<HistoryIndex>,
    /// Rows published by the indexer thread after each step so commands never
    /// wait on `HistoryIndex::step`.
    history_rows: Mutex<Vec<HistoryRow>>,
    projects_dir: PathBuf,
    probe: Box<dyn ProcessProbe + Send + Sync>,
    snapshot: Mutex<Option<SnapCache>>,
    indexing: AtomicBool,
    /// Set after repeated indexer panics; indexing stays off for this run.
    index_disabled: AtomicBool,
    /// Index changed since the last save.
    history_dirty: AtomicBool,
    /// Last built closed-session detail, keyed by transcript (path, len, mtime).
    closed_cache: Mutex<Option<(ClosedKey, SessionDetail)>>,
    /// Generation of the latest content search; a running search whose
    /// generation differs stops at its next line.
    search_gen: AtomicU32,
    /// Session ids with a move into the app under way (`adopt_session`).
    adopting: Mutex<HashSet<String>>,
    /// Open conversations, most recent first (at most [`CONV_CACHE`]). The
    /// outer lock only guards the list; each conversation has its own, so a
    /// long first read of one does not hold up the other.
    conversations: Mutex<Vec<(String, Arc<Mutex<Conversation>>)>>,
    /// When each cached conversation was last asked for (see [`CONV_IDLE`]).
    /// Locked after `conversations` when both are held.
    conv_used: Mutex<HashMap<String, Instant>>,
}

/// Holds a session id in `AppState::adopting`; dropping it releases the id.
pub struct AdoptGuard<'a> {
    state: &'a AppState,
    session_id: String,
}

impl Drop for AdoptGuard<'_> {
    fn drop(&mut self) {
        lock(&self.state.adopting).remove(&self.session_id);
    }
}

/// Error code for a refused move.
fn adopt_refusal_code(r: AdoptRefusal) -> &'static str {
    match r {
        AdoptRefusal::NotLive => errors::SESSION_NOT_LIVE,
        AdoptRefusal::NotMovable => errors::ADOPT_NOT_MOVABLE,
        AdoptRefusal::Busy => errors::ADOPT_BUSY,
        AdoptRefusal::Waiting => errors::ADOPT_WAITING,
        AdoptRefusal::AgentsRunning => errors::ADOPT_AGENTS_RUNNING,
    }
}

/// The folder a session resumes in: its first recorded cwd, which must be an
/// absolute, local, existing directory whose Claude Code project-folder name
/// is `project_dir` (the folder the transcript sits in). Anything else is
/// `resume_folder_mismatch[:<folder code>]`.
fn checked_resume_dir(first_cwd: &str, project_dir: &str) -> Result<PathBuf, String> {
    let dir = validate_open_folder(first_cwd, &[first_cwd.to_string()])
        .map_err(|e| errors::with(errors::RESUME_FOLDER_MISMATCH, e))?;
    if !cwd_matches_project_dir(first_cwd, project_dir) {
        return Err(errors::RESUME_FOLDER_MISMATCH.into());
    }
    Ok(dir)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl AppState {
    pub fn new(
        claude_dir: PathBuf,
        cache_path: PathBuf,
        probe: Box<dyn ProcessProbe + Send + Sync>,
    ) -> Self {
        let projects_dir = claude_dir.join("projects");
        let history = HistoryIndex::load(cache_path, &Locator::new(projects_dir.clone()));
        let state = Self {
            monitor: Mutex::new(Monitor::new(claude_dir)),
            history: Mutex::new(history),
            history_rows: Mutex::new(Vec::new()),
            projects_dir,
            probe,
            snapshot: Mutex::new(None),
            indexing: AtomicBool::new(true),
            index_disabled: AtomicBool::new(false),
            history_dirty: AtomicBool::new(false),
            closed_cache: Mutex::new(None),
            search_gen: AtomicU32::new(0),
            adopting: Mutex::new(HashSet::new()),
            conversations: Mutex::new(Vec::new()),
            conv_used: Mutex::new(HashMap::new()),
        };
        state.publish_history();
        state
    }

    /// Copies the index rows into the published list (brief history lock).
    pub fn publish_history(&self) {
        let rows: Vec<HistoryRow> = lock(&self.history).rows(&HashSet::new()).into_iter().cloned().collect();
        *lock(&self.history_rows) = rows;
    }

    /// Recomputes the snapshot and stores it. The monitor lock is released
    /// before the snapshot lock is taken, and before the caller emits.
    pub fn refresh(&self) -> Snapshot {
        let day = chrono::Local::now().date_naive();
        let (snap, live_cost, live_by_day, live_tokens_by_day) = {
            let mut m = lock(&self.monitor);
            let snap = m.refresh(self.probe.as_ref(), SystemTime::now());
            (snap, m.live_cost_on(day).0, m.live_cost_by_day(), m.live_tokens_by_day())
        };
        *lock(&self.snapshot) = Some(SnapCache { at: Instant::now(), snap: snap.clone(), day, live_cost, live_by_day, live_tokens_by_day });
        snap
    }

    fn fresh_cache<R>(&self, f: impl Fn(&SnapCache) -> R) -> R {
        if let Some(r) = lock(&self.snapshot).as_ref().filter(|c| c.at.elapsed() < SNAPSHOT_MAX_AGE).map(&f) {
            return r;
        }
        self.refresh();
        f(lock(&self.snapshot).as_ref().expect("refresh stores a snapshot"))
    }

    pub fn get_snapshot(&self) -> Snapshot {
        self.fresh_cache(|c| c.snap.clone())
    }

    fn live_ids(&self) -> HashSet<String> {
        self.fresh_cache(|c| c.snap.sessions.iter().map(|s| s.session_id.clone()).collect())
    }

    /// Runs `f` on the session's conversation after bringing it up to date.
    /// A read error keeps what was read so far (the next call reads on); the
    /// transcript is first looked for once more, in case it moved.
    fn with_conversation<R>(&self, id: &str, f: impl FnOnce(&Conversation) -> R) -> Result<R, String> {
        if !is_session_id(id) {
            return Err(errors::SESSION_INVALID.into());
        }
        let locate = || Locator::new(self.projects_dir.clone()).transcript(id);
        // The cached entry, moved to the front of the list.
        let to_front = |cache: &mut Vec<(String, Arc<Mutex<Conversation>>)>| {
            let at = cache.iter().position(|(i, _)| i == id)?;
            let entry = cache.remove(at);
            let conv = entry.1.clone();
            cache.insert(0, entry);
            Some(conv)
        };
        let cached = to_front(&mut lock(&self.conversations));
        let conv = match cached {
            Some(conv) => conv,
            None => {
                // Looked up without the list lock (it walks the project folders).
                let path = locate().ok_or_else(|| errors::CONV_UNAVAILABLE.to_string())?;
                let mut cache = lock(&self.conversations);
                // Another call may have opened it meanwhile.
                to_front(&mut cache).unwrap_or_else(|| {
                    let conv = Arc::new(Mutex::new(Conversation::new(path)));
                    cache.insert(0, (id.to_string(), conv.clone()));
                    cache.truncate(CONV_CACHE);
                    conv
                })
            }
        };
        lock(&self.conv_used).insert(id.to_string(), Instant::now());
        let mut conv = lock(&conv);
        if conv.update().is_err() {
            match locate().filter(|p| p != conv.path()) {
                Some(moved) => {
                    *conv = Conversation::new(moved);
                    conv.update().map_err(|_| errors::CONV_UNAVAILABLE.to_string())?;
                }
                None => return Err(errors::CONV_UNAVAILABLE.into()),
            }
        }
        Ok(f(&conv))
    }

    /// Drops the cached conversations not asked for within `idle`, except
    /// those of the sessions in `keep` (on screen in the UI).
    pub fn drop_idle_conversations(&self, keep: &[String], idle: Duration) {
        let mut cache = lock(&self.conversations);
        let mut used = lock(&self.conv_used);
        cache.retain(|(id, _)| keep.contains(id) || used.get(id).is_some_and(|t| t.elapsed() < idle));
        used.retain(|id, _| cache.iter().any(|(i, _)| i == id));
    }

    pub fn conversation_page(&self, id: &str, before: Option<u32>) -> Result<ConvPage, String> {
        self.with_conversation(id, |c| c.page(before))
    }

    pub fn conversation_since(&self, id: &str, epoch: u32, from: u32) -> Result<ConvPage, String> {
        self.with_conversation(id, |c| c.since(epoch, from))
    }

    pub fn conversation_image(&self, id: &str, offset: u64, ordinal: u32) -> Result<ConvImage, String> {
        let (path, known) =
            self.with_conversation(id, |c| (c.path().to_path_buf(), c.has_image(offset, ordinal)))?;
        if !known {
            return Err(errors::CONV_IMAGE_GONE.into());
        }
        match read_image(&path, offset, ordinal) {
            Ok((media_type, data)) => Ok(ConvImage { media_type, data }),
            Err(ImageError::Gone) => Err(errors::CONV_IMAGE_GONE.into()),
            Err(ImageError::Io) => Err(errors::CONV_UNAVAILABLE.into()),
        }
    }

    pub fn get_session_detail(&self, session_id: &str) -> Option<SessionDetail> {
        if session_id.is_empty() || session_id.len() > MAX_ID_LEN {
            return None;
        }
        let now = SystemTime::now();
        // Live per the latest snapshot: never the closed path (one failed
        // registry read must not turn a running session into a closed one).
        let live_card = lock(&self.snapshot)
            .as_ref()
            .and_then(|c| c.snap.sessions.iter().find(|s| s.session_id == session_id).cloned());
        let closed = {
            let mut m = lock(&self.monitor);
            if let Some(d) = m.live_detail(session_id, self.probe.as_ref(), now) {
                return Some(d);
            }
            if let Some(card) = live_card {
                return Some(m.known_detail(&card));
            }
            m.closed_job(session_id)?
        };
        // Transcript streaming happens without the monitor lock; an unchanged
        // closed transcript is served from the cache.
        let key = closed.key();
        if let Some(k) = &key {
            if let Some((ck, d)) = lock(&self.closed_cache).as_ref() {
                if ck == k {
                    return Some(d.clone());
                }
            }
        }
        let d = closed.run(session_id, now)?;
        if let Some(k) = key {
            *lock(&self.closed_cache) = Some((k, d.clone()));
        }
        Some(d)
    }

    /// Rows exclude live sessions. Today's cost = indexed cost of the closed
    /// sessions + today's slice of each live session (and its agents) from the
    /// monitor; both use the live set of the same refresh, so nothing is counted
    /// twice. `today_complete` covers the closed part only.
    pub fn get_history(&self) -> HistoryView {
        let (live, day, live_cost, live_rows, live_tokens) = self.fresh_cache(|c| {
            let ids: HashSet<String> = c.snap.sessions.iter().map(|s| s.session_id.clone()).collect();
            let rows: Vec<LiveCost> = c
                .snap
                .sessions
                .iter()
                .filter_map(|s| {
                    let by_day = c.live_by_day.get(&s.session_id)?;
                    Some(LiveCost {
                        session_id: s.session_id.clone(),
                        cwd: s.cwd.clone(),
                        model: s.model.clone(),
                        cost_by_day: by_day.clone(),
                        tokens_by_day: c.live_tokens_by_day.get(&s.session_id).cloned().unwrap_or_default(),
                    })
                })
                .collect();
            let live_tokens: u64 = rows.iter().map(|r| r.tokens_by_day.get(&c.day).copied().unwrap_or(0)).sum();
            (ids, c.day, c.live_cost, rows, live_tokens)
        });
        let rows = lock(&self.history_rows);
        let today = today_on_rows(&rows, day, &live, live_cost, live_tokens);
        HistoryView {
            rows: rows.iter().filter(|r| !live.contains(&r.session_id)).cloned().collect(),
            today_cost: today.today_cost,
            today_tokens: today.today_tokens,
            today_complete: today.today_complete,
            indexing: self.is_indexing(),
            live: live_rows,
        }
    }

    /// `get_history`'s today fields alone: no row is copied, so the dashboard
    /// can poll it cheaply however long the history is.
    pub fn today_totals(&self) -> TodayTotals {
        let (live, day, live_cost, live_tokens) = self.fresh_cache(|c| {
            let ids: HashSet<String> = c.snap.sessions.iter().map(|s| s.session_id.clone()).collect();
            // The same sessions as get_history's `live` rows.
            let tokens: u64 = c
                .snap
                .sessions
                .iter()
                .filter(|s| c.live_by_day.contains_key(&s.session_id))
                .filter_map(|s| c.live_tokens_by_day.get(&s.session_id)?.get(&c.day).copied())
                .sum();
            (ids, c.day, c.live_cost, tokens)
        });
        today_on_rows(&lock(&self.history_rows), day, &live, live_cost, live_tokens)
    }

    /// Today's local date and estimated cost across closed and live sessions,
    /// counted like `get_history`'s `today_cost` but without copying the rows.
    pub fn today_cost(&self) -> (chrono::NaiveDate, f64) {
        let (live, day, live_cost) = self.fresh_cache(|c| {
            let ids: HashSet<String> = c.snap.sessions.iter().map(|s| s.session_id.clone()).collect();
            (ids, c.day, c.live_cost)
        });
        let (closed, _) = cost_on_rows(lock(&self.history_rows).iter(), day, &live);
        (day, closed + live_cost)
    }

    /// Whether history indexing still has work (false once everything is indexed).
    pub fn is_indexing(&self) -> bool {
        self.indexing.load(Ordering::Relaxed)
    }

    /// Gives up indexing for this run (after repeated panics) and publishes what exists.
    pub fn disable_indexing(&self) {
        self.index_disabled.store(true, Ordering::Relaxed);
        self.indexing.store(false, Ordering::Relaxed);
        self.publish_history();
    }

    /// Re-lists transcripts (new / changed closed sessions; live ones skipped)
    /// and publishes. Returns whether indexing has work.
    pub fn rescan_history(&self) -> bool {
        if self.index_disabled.load(Ordering::Relaxed) {
            return false;
        }
        let live = self.live_ids();
        let more = lock(&self.history).rescan(&Locator::new(self.projects_dir.clone()), &live);
        self.publish_history();
        self.indexing.store(more, Ordering::Relaxed);
        more
    }

    /// Runs one indexing slice, then publishes the result. Only the indexer
    /// thread calls this; commands read the published rows and never wait on it.
    pub fn index_step(&self, budget: Duration) -> bool {
        if self.index_disabled.load(Ordering::Relaxed) {
            return false;
        }
        let more = {
            let mut h = lock(&self.history);
            let had_work = h.has_work();
            let more = h.step(budget);
            if had_work {
                self.history_dirty.store(true, Ordering::Relaxed);
            }
            more
        };
        self.publish_history();
        self.indexing.store(more, Ordering::Relaxed);
        more
    }

    /// Saves the cache only when the index changed since the last save.
    /// Returns Ok(true) when something was written.
    pub fn save_history_if_dirty(&self) -> std::io::Result<bool> {
        if !self.history_dirty.swap(false, Ordering::Relaxed) {
            return Ok(false);
        }
        lock(&self.history).save().inspect_err(|_| self.history_dirty.store(true, Ordering::Relaxed))?;
        Ok(true)
    }

    /// Exit-time save that never waits on an indexing step in progress.
    pub fn save_history_on_exit(&self) {
        if !self.history_dirty.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(h) = self.history.try_lock() {
            if let Err(e) = h.save() {
                eprintln!("geçmiş önbelleği kaydedilemedi: {e}");
            }
        }
    }

    /// Session id and folder for `claude --resume`. The id must be a lowercase
    /// UUID of a session that is not live; the folder is looked up here (history
    /// rows, then the cached closed detail), never taken from the UI. It is the
    /// session's FIRST recorded cwd, never a later one the session moved to, and
    /// it must be an absolute, local, existing directory whose Claude Code
    /// project-folder name is the folder the transcript sits in. Anything else
    /// is refused with `resume_folder_mismatch[:<folder code>]`.
    pub fn resume_target(&self, session_id: &str) -> Result<(String, PathBuf), String> {
        if !is_session_id(session_id) {
            return Err(errors::SESSION_INVALID.into());
        }
        if self.live_ids().contains(session_id) {
            return Err(errors::SESSION_LIVE.into());
        }
        let src = self.resume_source(session_id).ok_or(errors::SESSION_UNKNOWN)?;
        let dir = checked_resume_dir(&src.first_cwd, &src.project_dir)?;
        Ok((session_id.to_string(), dir))
    }

    /// Session id, resume folder and process of a live session that may be
    /// moved into the app: an interactive terminal CLI session, idle with no
    /// agent running (read fresh from the registry and transcript, never from
    /// the cached snapshot), not already in an app terminal, whose first
    /// recorded cwd passes the same folder checks as `resume_target`. The
    /// folder is taken now, before the process is ended.
    ///
    /// The idle check runs twice: once to learn the process and folder, and
    /// again as the very last step, so the caller kills on a status read as
    /// recent as possible. The second read must name the same process.
    pub fn adopt_target(&self, session_id: &str) -> Result<(String, PathBuf, AdoptSource), String> {
        if !is_session_id(session_id) {
            return Err(errors::SESSION_INVALID.into());
        }
        let check = || {
            lock(&self.monitor)
                .adopt_check(session_id, self.probe.as_ref(), SystemTime::now())
                .map_err(adopt_refusal_code)
        };
        let first = check()?;
        if self.probe.host_kind(first.pid) == HostKind::Embedded {
            return Err(errors::ADOPT_EMBEDDED.into());
        }
        let dir = checked_resume_dir(&first.first_cwd, &first.project_dir)?;
        let src = check()?;
        if (src.pid, src.proc_start) != (first.pid, first.proc_start) {
            return Err(errors::SESSION_NOT_LIVE.into());
        }
        Ok((session_id.to_string(), dir, src))
    }

    /// Marks a move of `session_id` as under way until the guard is dropped;
    /// a second move of the same session meanwhile is `adopt_in_progress`.
    pub fn begin_adopt(&self, session_id: &str) -> Result<AdoptGuard<'_>, String> {
        if !lock(&self.adopting).insert(session_id.to_string()) {
            return Err(errors::ADOPT_IN_PROGRESS.into());
        }
        Ok(AdoptGuard { state: self, session_id: session_id.to_string() })
    }

    /// Re-reads the registry every 200 ms until `session_id` is no longer
    /// live (the ended process may linger briefly: `TerminateProcess` is
    /// asynchronous). `adopt_timeout` once `timeout` has passed.
    ///
    /// Returns on the FIRST read without the session. That is safe only
    /// because `adopt_session` calls it after `terminate_verified` succeeded
    /// (a registry file being rewritten would otherwise read as "gone"); it
    /// must never be moved before the kill.
    pub fn wait_not_live(&self, session_id: &str, timeout: Duration) -> Result<(), String> {
        let start = Instant::now();
        loop {
            if !self.refresh().sessions.iter().any(|s| s.session_id == session_id) {
                return Ok(());
            }
            let left = timeout.saturating_sub(start.elapsed());
            if left.is_zero() {
                return Err(errors::ADOPT_TIMEOUT.into());
            }
            std::thread::sleep(left.min(ADOPT_POLL));
        }
    }

    /// Pid and name of a live session for "Sekmeye git", both from the
    /// latest snapshot (the UI sends only the id).
    pub fn focus_target(&self, session_id: &str) -> Result<(u32, String), String> {
        if !is_session_id(session_id) {
            return Err(errors::SESSION_INVALID.into());
        }
        self.fresh_cache(|c| {
            c.snap
                .sessions
                .iter()
                .find(|s| s.session_id == session_id && s.pid != 0)
                .map(|s| (s.pid, s.name.clone()))
        })
        .ok_or_else(|| errors::SESSION_NOT_LIVE.into())
    }

    /// The shell pid of the app terminal a live session runs in, for sending
    /// it text. Read fresh from the registry (never the cached snapshot). Only
    /// an idle or busy session with nothing in `waitingFor` takes text; any
    /// other status (waiting, unknown, missing) is `send_waiting`, since the
    /// text could land in a prompt. "shell" (a shell command running in the
    /// session, also a background one) counts as busy: the text is queued.
    /// One outside an app terminal is `send_not_embedded`.
    pub fn send_target(&self, id: &str) -> Result<u32, String> {
        let l = self.fresh_live(id)?;
        let takes_text = match &l.status {
            SessionStatus::Idle | SessionStatus::Busy => true,
            SessionStatus::Other(o) => o == "shell",
            SessionStatus::Waiting => false,
        };
        let ready = takes_text && l.waiting_for.is_none();
        if !ready {
            return Err(errors::SEND_WAITING.into());
        }
        self.probe.terminal_pid(l.pid).ok_or_else(|| errors::SEND_NOT_EMBEDDED.into())
    }

    /// `https://claude.ai/code/<bridge id>` of a live session with Remote
    /// Control on, read fresh from the registry; `remote_off` otherwise.
    pub fn remote_url(&self, id: &str) -> Result<String, String> {
        let bridge = self.fresh_live(id)?.bridge_session_id.filter(|b| is_bridge_id(b)).ok_or(errors::REMOTE_OFF)?;
        Ok(format!("https://claude.ai/code/{bridge}"))
    }

    /// Skills a live session can run (from its transcript's listings); empty
    /// for a closed or unknown one, `session_invalid` for a malformed id.
    pub fn session_commands(&self, id: &str) -> Result<Vec<station_core::transcript::Skill>, String> {
        if !is_session_id(id) {
            return Err(errors::SESSION_INVALID.into());
        }
        Ok(lock(&self.monitor).session_skills(id))
    }

    /// Files of a live session's folder matching `query`, for the message
    /// box's `@` suggestions. The folder is checked like `open_folder`.
    pub fn session_files(&self, id: &str, query: &str) -> Result<Vec<station_core::files::FileHint>, String> {
        if !is_session_id(id) {
            return Err(errors::SESSION_INVALID.into());
        }
        if query.len() > MAX_FILE_QUERY || query.chars().any(char::is_control) {
            return Ok(Vec::new());
        }
        let cwd = self
            .get_snapshot()
            .sessions
            .iter()
            .find(|c| c.session_id == id)
            .map(|c| c.cwd.clone())
            .ok_or(errors::SESSION_NOT_LIVE)?;
        let dir = validate_open_folder(&cwd, &self.known_cwds())?;
        Ok(station_core::files::rank(&crate::sessionfiles::list(&dir), query, MAX_FILE_HINTS))
    }

    /// The registry entry of a live session, read fresh; `session_invalid`
    /// for a malformed id, `session_not_live` when it is not live.
    fn fresh_live(&self, id: &str) -> Result<LiveSession, String> {
        if !is_session_id(id) {
            return Err(errors::SESSION_INVALID.into());
        }
        lock(&self.monitor).live_session(id, self.probe.as_ref()).ok_or_else(|| errors::SESSION_NOT_LIVE.into())
    }

    /// First cwd and transcript folder of a closed session. Only an indexed
    /// row carries the transcript's cwd (an unindexed one only has the project
    /// folder name); the cached closed detail is the fallback.
    fn resume_source(&self, session_id: &str) -> Option<ResumeSource> {
        fn folder_of(p: &Path) -> Option<String> {
            p.parent().and_then(Path::file_name).map(|n| n.to_string_lossy().into_owned())
        }
        let from_rows = lock(&self.history_rows).iter().find(|r| r.session_id == session_id).and_then(|r| {
            Some(ResumeSource { first_cwd: r.summary.as_ref()?.first_cwd.clone()?, project_dir: folder_of(&r.path)? })
        });
        from_rows.filter(|s| !s.first_cwd.is_empty()).or_else(|| {
            let cache = lock(&self.closed_cache);
            let (key, d) = cache.as_ref().filter(|(_, d)| d.card.session_id == session_id)?;
            let first_cwd = d.first_cwd.clone().filter(|c| !c.is_empty())?;
            Some(ResumeSource { first_cwd, project_dir: folder_of(&key.0)? })
        })
    }

    /// "İçerikte ara": streams every transcript (live ones too), newest file
    /// first, for user/assistant text containing `query`. The latest call
    /// wins: storing its generation makes any older search still running stop
    /// at its next line and return `cancelled`. Last-writer-wins rather than
    /// "highest wins" so a reloaded UI, whose counter restarts, is not locked
    /// out by a higher number from before the reload.
    pub fn search_history(&self, query: &str, generation: u32) -> Result<SearchOutcome, String> {
        let query = validate_query(query).ok_or(errors::SEARCH_QUERY_INVALID)?;
        self.search_gen.store(generation, Ordering::SeqCst);
        let mut files: Vec<(u64, String, PathBuf)> = Locator::new(self.projects_dir.clone())
            .all_transcripts()
            .into_iter()
            .filter_map(|(p, md)| {
                let id = p.file_stem()?.to_str()?.to_string();
                let modified = md.modified().ok()?.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_millis() as u64;
                Some((modified, id, p))
            })
            .collect();
        files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let files: Vec<(String, PathBuf)> = files.into_iter().map(|(_, id, p)| (id, p)).collect();
        let gen = &self.search_gen;
        Ok(search_transcripts_limited(&files, &query, Limits::DEFAULT, &|| gen.load(Ordering::SeqCst) != generation))
    }

    /// Stops the content search of `generation` (History page left or
    /// cleared): the stored generation moves on, so that search sees a
    /// mismatch at its next check and returns `cancelled`. When a newer search
    /// already stored its own generation (the cancel arrived late), nothing
    /// changes: the new search keeps running.
    pub fn cancel_search(&self, generation: u32) {
        let _ = self.search_gen.compare_exchange(
            generation,
            generation.wrapping_add(1),
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Folders of the sessions the UI can show: live ones, indexed history
    /// rows, and the closed session whose detail was read last (its page can
    /// be open before the index has its row).
    pub fn known_cwds(&self) -> Vec<String> {
        let mut known: Vec<String> = self.get_snapshot().sessions.iter().map(|c| c.cwd.clone()).collect();
        known.extend(lock(&self.history_rows).iter().filter_map(|r| r.cwd.clone()));
        if let Some((_, d)) = lock(&self.closed_cache).as_ref() {
            known.push(d.card.cwd.clone());
        }
        known
    }

    /// A known session's folder to start a terminal in, checked like
    /// `open_folder` (no network path, no link on the way), without the
    /// trailing separator `open_folder` adds for explorer.
    pub fn terminal_dir(&self, cwd: &str) -> Result<PathBuf, String> {
        let dir = validate_open_folder(cwd, &self.known_cwds())?;
        let s = dir.to_string_lossy();
        // Keep a drive root's separator: "C:" alone is the drive's current folder.
        let trimmed = s.trim_end_matches(['\\', '/']);
        Ok(if trimmed.len() < s.len() && !trimmed.is_empty() && !trimmed.ends_with(':') {
            PathBuf::from(trimmed)
        } else {
            dir
        })
    }

    /// "Delete conversation": moves a closed session's transcript and its
    /// folder of subagent transcripts and tool results (`<id>/` next to it)
    /// to the recycle bin with `remove`, then drops it from History. Refused
    /// for a running session and one an app terminal is resuming.
    pub fn delete_session_with(
        &self,
        id: &str,
        resuming: bool,
        remove: impl FnOnce(&[PathBuf]) -> Result<(), String>,
    ) -> Result<(), String> {
        if !is_session_id(id) {
            return Err(errors::SESSION_INVALID.into());
        }
        if resuming || self.fresh_live(id).is_ok() || self.live_ids().contains(id) {
            return Err(errors::SESSION_LIVE.into());
        }
        let path = Locator::new(self.projects_dir.clone()).transcript(id).ok_or(errors::SESSION_UNKNOWN)?;
        if !path.starts_with(&self.projects_dir) {
            return Err(errors::SESSION_UNKNOWN.into());
        }
        let mut targets = vec![path.clone()];
        if let Some(dir) = path.parent().map(|p| p.join(id)).filter(|d| d.is_dir()) {
            targets.push(dir);
        }
        remove(&targets).map_err(|e| errors::with(errors::SESSION_DELETE_FAILED, e))?;
        if lock(&self.closed_cache).as_ref().is_some_and(|((p, _, _), _)| *p == path) {
            *lock(&self.closed_cache) = None;
        }
        lock(&self.history_rows).retain(|r| r.session_id != id);
        self.rescan_history();
        Ok(())
    }

    /// Whether a session folder has modified tracked files. Only a known
    /// session's local folder is looked at, checked like `open_folder`: a UNC
    /// path or network drive would make an outbound SMB request.
    pub fn git_dirty(&self, cwd: &str) -> Option<bool> {
        validate_open_folder(cwd, &self.known_cwds()).ok()?;
        crate::gitstat::dirty(cwd)
    }

    pub fn open_folder(&self, path: &str) -> Result<(), String> {
        let dir = validate_open_folder(path, &self.known_cwds())?;
        crate::platform::open_folder(&dir).map_err(|e| errors::with(errors::FOLDER_OPEN_FAILED, e))
    }
}

/// Accepts only a path equal to a known session cwd that is an absolute,
/// local, existing directory. explorer.exe would execute a file path, treats
/// `,`/leading `/` as switches, and `is_dir` on a UNC path would make an
/// outbound SMB request. Before the folder itself is touched, its drive must
/// be a local fixed or removable disk (a mapped network drive is refused) and
/// no component of the path may be a symlink or junction (either could point
/// at `\\host\share`). The returned path ends with `\` so explorer always
/// treats it as a folder.
#[cfg(windows)]
pub fn validate_open_folder(path: &str, known_cwds: &[String]) -> Result<PathBuf, String> {
    validate_open_folder_on(path, known_cwds, crate::platform::drive_kind)
}

/// [`validate_open_folder`] with the drive-kind lookup passed in (tests).
#[cfg(windows)]
pub fn validate_open_folder_on(
    path: &str,
    known_cwds: &[String],
    drive_kind: impl Fn(&Path) -> crate::platform::DriveKind,
) -> Result<PathBuf, String> {
    use crate::platform::DriveKind;
    if path.is_empty() || !known_cwds.iter().any(|c| c == path) {
        return Err(errors::FOLDER_UNKNOWN.into());
    }
    if path.starts_with(r"\\") || path.starts_with("//") {
        return Err(errors::FOLDER_NETWORK.into());
    }
    if path.contains(',') || path.starts_with('/') || path.starts_with('-') {
        return Err(errors::FOLDER_INVALID.into());
    }
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(errors::FOLDER_RELATIVE.into());
    }
    let root = drive_root(path).ok_or(errors::FOLDER_INVALID)?;
    match drive_kind(Path::new(&root)) {
        DriveKind::Local => {}
        DriveKind::Remote => return Err(errors::FOLDER_NETWORK.into()),
        DriveKind::Other => return Err(errors::FOLDER_INVALID.into()),
    }
    // `is_symlink` is true for symlinks and junctions (name surrogates), not
    // for cloud placeholders such as OneDrive folders.
    if p.ancestors().any(|a| std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())) {
        return Err(errors::FOLDER_INVALID.into());
    }
    if !p.is_dir() {
        return Err(errors::FOLDER_MISSING.into());
    }
    let mut s = p.as_os_str().to_os_string();
    if !path.ends_with('\\') {
        s.push("\\");
    }
    Ok(PathBuf::from(s))
}

/// `X:\` of an absolute, non-UNC Windows path, or None.
#[cfg(windows)]
fn drive_root(path: &str) -> Option<String> {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return Some(format!("{}\\", &path[..2]));
    }
    None
}

/// Unix: accepts only a path equal to a known session cwd that is an
/// absolute, existing directory (symlinks are followed; `xdg-open` on a
/// file would launch it, so the target must be a directory). `//host/x`
/// style paths and control characters are refused. The path is returned as
/// given: it starts with `/`, so no opener can read it as an option.
#[cfg(unix)]
pub fn validate_open_folder(path: &str, known_cwds: &[String]) -> Result<PathBuf, String> {
    if path.is_empty() || !known_cwds.iter().any(|c| c == path) {
        return Err(errors::FOLDER_UNKNOWN.into());
    }
    if path.starts_with(r"\\") || path.starts_with("//") {
        return Err(errors::FOLDER_NETWORK.into());
    }
    if path.chars().any(char::is_control) {
        return Err(errors::FOLDER_INVALID.into());
    }
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(errors::FOLDER_RELATIVE.into());
    }
    if !p.is_dir() {
        return Err(errors::FOLDER_MISSING.into());
    }
    Ok(p.to_path_buf())
}

#[tauri::command(async)]
pub fn get_snapshot(state: tauri::State<'_, AppState>) -> Snapshot {
    state.get_snapshot()
}

/// Runs on the blocking pool: a closed session's transcript may be hundreds
/// of MB and must not occupy an async worker (pty_write shares them).
#[tauri::command]
pub async fn get_session_detail(
    app: tauri::AppHandle,
    session_id: String,
) -> Result<Option<SessionDetail>, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().get_session_detail(&session_id))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))
}

/// Conversation commands run on the blocking pool (they read the transcript).
#[tauri::command]
pub async fn get_conversation_page(
    app: tauri::AppHandle,
    session_id: String,
    before: Option<u32>,
) -> Result<ConvPage, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().conversation_page(&session_id, before))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

#[tauri::command]
pub async fn get_conversation_since(
    app: tauri::AppHandle,
    session_id: String,
    epoch: u32,
    from: u32,
) -> Result<ConvPage, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().conversation_since(&session_id, epoch, from))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

/// Most `@` suggestions sent; longest query looked at.
const MAX_FILE_HINTS: usize = 50;
const MAX_FILE_QUERY: usize = 512;

/// `@` suggestions: files of a live session's folder (walks the folder, so
/// on the blocking pool).
#[tauri::command]
pub async fn get_session_files(
    app: tauri::AppHandle,
    session_id: String,
    query: String,
) -> Result<Vec<station_core::files::FileHint>, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().session_files(&session_id, &query))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

/// Skills of a live session for the message box's command menu. Off the
/// main thread: it waits for the monitor lock a refresh may hold.
#[tauri::command(async)]
pub fn get_session_commands(
    state: tauri::State<'_, AppState>,
    session_id: String,
) -> Result<Vec<station_core::transcript::Skill>, String> {
    state.session_commands(&session_id)
}

#[tauri::command]
pub async fn get_conversation_image(
    app: tauri::AppHandle,
    session_id: String,
    offset: u64,
    ordinal: u32,
) -> Result<ConvImage, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        app.state::<AppState>().conversation_image(&session_id, offset, ordinal)
    })
    .await
    .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

/// Content search on the blocking pool (it streams every transcript).
/// Both arguments are untrusted: the query is validated (2..=200 chars), the
/// generation is only compared.
#[tauri::command]
pub async fn search_history(app: tauri::AppHandle, query: String, generation: u32) -> Result<SearchOutcome, String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().search_history(&query, generation))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

/// Stops the running content search of `generation` (only compared, as in
/// `search_history`).
#[tauri::command]
pub fn cancel_search(state: tauri::State<'_, AppState>, generation: u32) {
    state.cancel_search(generation);
}

/// Today's totals: the closed sessions from the published rows (live ones
/// skipped) plus the live sessions' share from the monitor.
fn today_on_rows(rows: &[HistoryRow], day: chrono::NaiveDate, live: &HashSet<String>, live_cost: f64, live_tokens: u64) -> TodayTotals {
    let (closed_cost, today_complete) = cost_on_rows(rows.iter(), day, live);
    let closed_tokens: u64 = rows
        .iter()
        .filter(|r| !live.contains(&r.session_id))
        .filter_map(|r| r.summary.as_ref())
        .map(|s| s.tokens_by_day.get(&day).copied().unwrap_or(0))
        .sum();
    TodayTotals { today_cost: closed_cost + live_cost, today_tokens: closed_tokens + live_tokens, today_complete }
}

#[tauri::command(async)]
pub fn get_history(state: tauri::State<'_, AppState>) -> HistoryView {
    state.get_history()
}

/// The dashboard's today tile; `get_history` stays for the History page.
#[tauri::command(async)]
pub fn get_today(state: tauri::State<'_, AppState>) -> TodayTotals {
    state.today_totals()
}

/// "Sekmeye git" for a session in a Windows Terminal tab: brings its window
/// forward and selects the tab (best effort, Win32 + UI Automation on the
/// blocking pool). Only the id comes from the UI. Ok(Some(note code)) when the
/// window was focused but no single tab could be selected.
#[tauri::command]
pub async fn focus_session_tab(app: tauri::AppHandle, session_id: String) -> Result<Option<String>, String> {
    use tauri::Manager;
    let (pid, name) = app.state::<AppState>().focus_target(&session_id)?;
    tauri::async_runtime::spawn_blocking(move || crate::platform::focus_session_tab(pid, &name))
        .await
        .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

#[tauri::command(async)]
pub fn open_folder(state: tauri::State<'_, AppState>, path: String) -> Result<(), String> {
    state.open_folder(&path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    struct FakeProbe(HashMap<u32, u64>);
    impl ProcessProbe for FakeProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            self.0.get(&pid).copied()
        }
        fn parent_pid(&self, _pid: u32) -> Option<u32> {
            Some(1)
        }
    }

    #[test]
    fn open_folder_rejects_unknown_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        // An existing directory that no session uses is refused.
        assert_eq!(validate_open_folder(&real, &["D:\\baska".to_string()]).unwrap_err(), errors::FOLDER_UNKNOWN);
        assert_eq!(validate_open_folder("", &[String::new()]).unwrap_err(), errors::FOLDER_UNKNOWN);
        // Known and existing is accepted.
        assert!(validate_open_folder(&real, std::slice::from_ref(&real)).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn open_folder_hardening_rejections() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        // Each is listed as "known", so only the hardening rules can reject.
        for (bad, code) in [
            (r"\\sunucu\paylasim".to_string(), errors::FOLDER_NETWORK),
            ("//sunucu/paylasim".to_string(), errors::FOLDER_NETWORK),
            ("/windows".to_string(), errors::FOLDER_INVALID),
            ("-Ac".to_string(), errors::FOLDER_INVALID),
            (r"bagil\yol".to_string(), errors::FOLDER_RELATIVE),
            (format!("{real},/select"), errors::FOLDER_INVALID),
            (r"C:\a,b".to_string(), errors::FOLDER_INVALID),
            (format!(r"{real}\yok"), errors::FOLDER_MISSING),
        ] {
            assert_eq!(validate_open_folder(&bad, std::slice::from_ref(&bad)).unwrap_err(), code, "should reject {bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn open_folder_only_on_local_fixed_or_removable_drives() {
        use crate::platform::DriveKind;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        let known = std::slice::from_ref(&real);
        assert!(validate_open_folder_on(&real, known, |_| DriveKind::Local).is_ok());
        assert_eq!(validate_open_folder_on(&real, known, |_| DriveKind::Remote).unwrap_err(), errors::FOLDER_NETWORK);
        assert_eq!(validate_open_folder_on(&real, known, |_| DriveKind::Other).unwrap_err(), errors::FOLDER_INVALID);
        // The probe is asked about the drive root, before the folder is touched.
        let asked = std::cell::RefCell::new(None);
        let missing = format!(r"{real}\yok");
        let _ = validate_open_folder_on(&missing, std::slice::from_ref(&missing), |r| {
            *asked.borrow_mut() = Some(r.to_path_buf());
            DriveKind::Remote
        });
        assert_eq!(asked.into_inner().unwrap(), PathBuf::from(&real[..3]));
    }

    #[cfg(windows)]
    #[test]
    fn temp_folder_is_on_a_local_drive() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        assert_eq!(crate::platform::drive_kind(Path::new(&real[..3])), crate::platform::DriveKind::Local);
    }

    #[cfg(windows)]
    #[test]
    fn open_folder_rejects_a_junction_anywhere_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("hedef");
        fs::create_dir_all(target.join("alt")).unwrap();
        let link = dir.path().join("baglanti");
        let made = std::process::Command::new("cmd.exe")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .is_ok_and(|o| o.status.success());
        if !made {
            eprintln!("junction could not be created here; skipping");
            return;
        }
        for bad in [link.clone(), link.join("alt")] {
            let p = bad.to_string_lossy().into_owned();
            assert_eq!(validate_open_folder(&p, std::slice::from_ref(&p)).unwrap_err(), errors::FOLDER_INVALID, "{p}");
        }
        let ok = target.join("alt").to_string_lossy().into_owned();
        assert!(validate_open_folder(&ok, std::slice::from_ref(&ok)).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn open_folder_accepts_exact_known_absolute_dir_with_trailing_backslash() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        let out = validate_open_folder(&real, std::slice::from_ref(&real)).unwrap();
        assert!(out.to_string_lossy().ends_with('\\'));
    }

    #[cfg(unix)]
    #[test]
    fn open_folder_unix_rules() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().to_string_lossy().into_owned();
        // Each is listed as "known", so only the rules themselves can reject.
        for (bad, code) in [
            (r"\\sunucu\paylasim".to_string(), errors::FOLDER_NETWORK),
            ("//sunucu/paylasim".to_string(), errors::FOLDER_NETWORK),
            ("-Ac".to_string(), errors::FOLDER_RELATIVE),
            ("bagil/yol".to_string(), errors::FOLDER_RELATIVE),
            (format!("{real}/sat\nir"), errors::FOLDER_INVALID),
            (format!("{real}/yok"), errors::FOLDER_MISSING),
        ] {
            assert_eq!(validate_open_folder(&bad, std::slice::from_ref(&bad)).unwrap_err(), code, "should reject {bad}");
        }
        // A symlinked folder is fine; the result is the path as given.
        let link = dir.path().join("baglanti");
        std::fs::create_dir(dir.path().join("hedef")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("hedef"), &link).unwrap();
        let l = link.to_string_lossy().into_owned();
        assert_eq!(validate_open_folder(&l, std::slice::from_ref(&l)).unwrap(), link);
        assert_eq!(validate_open_folder(&real, std::slice::from_ref(&real)).unwrap(), dir.path());
    }

    #[test]
    fn open_folder_rejects_file_path() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("calistir.exe");
        fs::write(&f, b"x").unwrap();
        let p = f.to_string_lossy().into_owned();
        assert!(validate_open_folder(&p, std::slice::from_ref(&p)).is_err());
    }

    const LIVE_ID: &str = "11111111-2222-4333-8444-555555555555";
    const CLOSED_ID: &str = "aaaaaaaa-2222-4333-8444-555555555555";

    fn asst(mid: &str, out: u64, ts: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","cwd":"C:\\demo","message":{{"id":"{mid}","model":"claude-sonnet-5-5","usage":{{"input_tokens":0,"output_tokens":{out}}},"content":[]}}}}"#
        )
    }

    /// claude dir with one live session (pid 4242) and one closed session,
    /// each with one assistant line of `out` output tokens today.
    fn two_sessions(tmp: &Path, out: u64) -> (PathBuf, FakeProbe) {
        let claude = tmp.join("claude");
        let sessions = claude.join("sessions");
        let proj = claude.join("projects").join("C--demo");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(&proj).unwrap();
        fs::write(
            sessions.join("4242.json"),
            format!(r#"{{"pid":4242,"sessionId":"{LIVE_ID}","cwd":"C:\\demo","procStart":"777","status":"busy"}}"#),
        )
        .unwrap();
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        fs::write(proj.join(format!("{LIVE_ID}.jsonl")), asst("m1", out, &ts) + "\n").unwrap();
        fs::write(proj.join(format!("{CLOSED_ID}.jsonl")), asst("m2", out, &ts) + "\n").unwrap();
        (claude, FakeProbe(HashMap::from([(4242, 777)])))
    }

    #[test]
    fn git_status_only_for_folders_of_known_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let init = std::process::Command::new("git").args(["init", "-q"]).current_dir(&repo).status();
        assert!(init.is_ok_and(|s| s.success()), "git init");
        let repo = repo.to_string_lossy().into_owned();
        assert_eq!(crate::gitstat::dirty(&repo), Some(false), "a clean repository");
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        // Not the folder of any session: the UI has no business asking.
        assert_eq!(state.git_dirty(&repo), None);
        assert_eq!(state.git_dirty(r"\\host\share"), None);
    }

    #[test]
    fn at_suggestions_list_the_live_session_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let work = tmp.path().join("work");
        fs::create_dir_all(work.join("alt")).unwrap();
        fs::write(work.join("gizli.txt"), "x").unwrap();
        fs::write(work.join("alt").join("not.md"), "x").unwrap();
        let reg = serde_json::json!({"pid":4242,"sessionId":LIVE_ID,"cwd":work.to_string_lossy(),"procStart":"777","status":"idle"});
        fs::write(claude.join("sessions").join("4242.json"), reg.to_string()).unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        let got: Vec<(String, bool)> =
            state.session_files(LIVE_ID, "no").unwrap().into_iter().map(|h| (h.path, h.dir)).collect();
        assert_eq!(got, [("alt/not.md".to_string(), false)]);
        assert_eq!(state.session_files(LIVE_ID, "").unwrap().len(), 2, "the top level");
        assert_eq!(state.session_files(CLOSED_ID, "x").unwrap_err(), errors::SESSION_NOT_LIVE);
        assert_eq!(state.session_files("../x", "x").unwrap_err(), errors::SESSION_INVALID);
        assert!(state.session_files(LIVE_ID, "a\nb").unwrap().is_empty());
    }

    #[test]
    fn a_terminal_starts_only_in_a_known_local_session_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let work = tmp.path().join("work");
        fs::create_dir_all(&work).unwrap();
        let reg = serde_json::json!({"pid":4242,"sessionId":LIVE_ID,"cwd":work.to_string_lossy(),"procStart":"777","status":"idle"});
        fs::write(claude.join("sessions").join("4242.json"), reg.to_string()).unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        state.get_snapshot();
        let w = work.to_string_lossy().into_owned();
        assert_eq!(state.terminal_dir(&w).unwrap(), work, "no trailing separator");
        let other = tmp.path().to_string_lossy().into_owned();
        assert_eq!(state.terminal_dir(&other).unwrap_err(), errors::FOLDER_UNKNOWN);
        assert_eq!(state.terminal_dir(r"\\host\share").unwrap_err(), errors::FOLDER_UNKNOWN);
    }

    #[test]
    fn deleting_a_closed_session_moves_its_files_and_drops_its_row() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let proj = claude.join("projects").join("C--demo");
        fs::create_dir_all(proj.join(CLOSED_ID).join("subagents")).unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        state.get_snapshot();
        state.rescan_history();
        while state.index_step(Duration::from_secs(5)) {}
        assert!(state.get_history().rows.iter().any(|r| r.session_id == CLOSED_ID));

        // A failed move changes nothing.
        let e = state.delete_session_with(CLOSED_ID, false, |_| Err("in use".into())).unwrap_err();
        assert_eq!(e, "session_delete_failed:in use");
        assert!(state.get_history().rows.iter().any(|r| r.session_id == CLOSED_ID));

        let mut moved = Vec::new();
        state
            .delete_session_with(CLOSED_ID, false, |paths| {
                moved = paths.to_vec();
                for p in paths {
                    if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }.map_err(|e| e.to_string())?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(moved, [proj.join(format!("{CLOSED_ID}.jsonl")), proj.join(CLOSED_ID)]);
        assert!(!state.get_history().rows.iter().any(|r| r.session_id == CLOSED_ID));
        assert!(proj.join(format!("{LIVE_ID}.jsonl")).is_file(), "other sessions stay");
        assert_eq!(state.delete_session_with(CLOSED_ID, false, |_| Ok(())).unwrap_err(), errors::SESSION_UNKNOWN);
    }

    #[test]
    fn a_running_or_resuming_session_is_not_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        state.get_snapshot();
        let never = |_: &[PathBuf]| -> Result<(), String> { panic!("nothing may be moved") };
        assert_eq!(state.delete_session_with(LIVE_ID, false, never).unwrap_err(), errors::SESSION_LIVE);
        assert_eq!(state.delete_session_with(CLOSED_ID, true, never).unwrap_err(), errors::SESSION_LIVE);
        assert_eq!(state.delete_session_with("../x", false, never).unwrap_err(), errors::SESSION_INVALID);
    }

    #[test]
    fn a_closed_session_shown_before_indexing_knows_its_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1);
        let closed = claude.join("projects").join("C--demo").join(format!("{CLOSED_ID}.jsonl"));
        fs::write(&closed, asst("m2", 1, "2026-11-19T10:00:00.000Z").replace(r"C:\\demo", r"C:\\kapali") + "\n").unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        // Not indexed yet: no history row carries the real cwd.
        let d = state.get_session_detail(CLOSED_ID).unwrap();
        assert_eq!(d.card.cwd, r"C:\kapali");
        assert!(state.known_cwds().iter().any(|c| c == r"C:\kapali"), "the detail page's own folder is known");
    }

    #[test]
    fn today_cost_combines_closed_index_and_live_monitor_without_double_counting() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 1_000_000);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        state.rescan_history();
        while state.index_step(Duration::from_secs(5)) {}
        let hv = state.get_history();
        assert!(hv.today_complete);
        assert_eq!(hv.rows.len(), 1, "live session is not a history row");
        let one = hv.rows[0].summary.as_ref().unwrap().cost_usd;
        assert!(one > 0.0);
        assert!((hv.today_cost - 2.0 * one).abs() < 1e-9, "{} vs 2 x {one}", hv.today_cost);
        // The dashboard's row-free command agrees with the full view.
        let today = state.today_totals();
        assert_eq!(
            today,
            TodayTotals { today_cost: hv.today_cost, today_tokens: hv.today_tokens, today_complete: hv.today_complete }
        );
        assert!(today.today_tokens > 0);
        // The live session's per-day cost comes along for the charts, with its folder and model.
        assert_eq!(hv.live.len(), 1);
        let live = &hv.live[0];
        assert_eq!((live.session_id.as_str(), live.cwd.as_str()), (LIVE_ID, r"C:\demo"));
        assert_eq!(live.model.as_deref(), Some("claude-sonnet-5-5"));
        let live_total: f64 = live.cost_by_day.values().sum();
        assert!((live_total - one).abs() < 1e-9);
    }

    #[test]
    fn closed_detail_served_from_cache_until_transcript_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let path = claude.join("projects").join("C--demo").join(format!("{CLOSED_ID}.jsonl"));
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        assert_eq!(state.get_session_detail(CLOSED_ID).unwrap().tokens.output, 5);
        // Same length and mtime, different content: a cache hit returns the old detail.
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let text = fs::read_to_string(&path).unwrap().replace("\"output_tokens\":5", "\"output_tokens\":7");
        fs::write(&path, text).unwrap();
        fs::OpenOptions::new().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        assert_eq!(state.get_session_detail(CLOSED_ID).unwrap().tokens.output, 5, "cache hit");
        // Grown file: rebuilt.
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, (asst("m3", 1, &ts) + "\n").as_bytes()).unwrap();
        drop(f);
        assert_eq!(state.get_session_detail(CLOSED_ID).unwrap().tokens.output, 8);
    }

    #[test]
    fn history_saved_only_when_dirty() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let cache = tmp.path().join("c.json");
        let state = AppState::new(claude, cache.clone(), Box::new(probe));
        assert!(!state.save_history_if_dirty().unwrap(), "nothing indexed yet");
        assert!(!cache.exists());
        state.rescan_history();
        while state.index_step(Duration::from_secs(5)) {}
        assert!(state.save_history_if_dirty().unwrap());
        assert!(cache.exists());
        assert!(!state.save_history_if_dirty().unwrap(), "unchanged -> no write");
        state.index_step(Duration::from_secs(5)); // no work left
        assert!(!state.save_history_if_dirty().unwrap());
    }

    #[test]
    fn live_session_never_served_as_closed_when_registry_read_misses() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let reg = claude.join("sessions").join("4242.json");
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        assert_eq!(state.get_snapshot().sessions[0].session_id, LIVE_ID);
        // Claude Code is rewriting its registry file at this very moment.
        fs::write(&reg, "").unwrap();
        let d = state.get_session_detail(LIVE_ID).unwrap();
        assert_eq!(d.card.pid, 4242, "still live per the latest snapshot");
        assert_eq!(d.tokens.output, 5, "stats from the live state, not empty");
        assert_eq!(d.card.model.as_deref(), Some("claude-sonnet-5-5"));
        // The registry miss is debounced (process still alive): kept for 2 ticks.
        for _ in 0..2 {
            state.refresh();
            assert_eq!(state.get_session_detail(LIVE_ID).unwrap().card.pid, 4242);
        }
        // Once the miss persists, the closed path takes over.
        state.refresh();
        assert_eq!(state.get_session_detail(LIVE_ID).unwrap().card.pid, 0);
    }

    #[test]
    fn focus_target_takes_pid_and_name_from_the_live_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        let (pid, name) = state.focus_target(LIVE_ID).unwrap();
        assert_eq!(pid, 4242);
        assert_eq!(name, "demo", "card name (cwd folder fallback)");
        assert_eq!(state.focus_target(CLOSED_ID).unwrap_err(), errors::SESSION_NOT_LIVE);
        for bad in ["", "../x", "11111111-2222-4333-8444-55555555555G", "x; calc", "AAAAAAAA-2222-4333-8444-555555555555"] {
            assert_eq!(state.focus_target(bad).unwrap_err(), errors::SESSION_INVALID, "{bad}");
        }
    }

    const OK_ID: &str = "bbbbbbbb-2222-4333-8444-555555555555";
    const UNC_ID: &str = "cccccccc-2222-4333-8444-555555555555";
    const REL_ID: &str = "dddddddd-2222-4333-8444-555555555555";
    const UNKNOWN_ID: &str = "eeeeeeee-2222-4333-8444-555555555555";
    const MULTI_ID: &str = "ffffffff-2222-4333-8444-555555555555";
    const MISMATCH_ID: &str = "abababab-2222-4333-8444-555555555555";
    /// Started in the repository, then moved into a worktree (`claude -w`):
    /// the transcript is under the worktree's project folder.
    const WORKTREE_ID: &str = "cdcdcdcd-2222-4333-8444-555555555555";

    /// `<dir>/<id>.jsonl` with one user line per cwd, in order.
    fn write_session(dir: &Path, id: &str, cwds: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let body: String = cwds
            .iter()
            .map(|c| {
                let cwd = serde_json::to_string(c).unwrap();
                format!(r#"{{"type":"user","timestamp":"{ts}","cwd":{cwd},"message":{{"content":"x"}}}}"#) + "\n"
            })
            .collect();
        fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
    }

    /// Live LIVE_ID plus closed sessions:
    /// - OK_ID in the project folder of an existing `work` folder;
    /// - UNC_ID / REL_ID naming a network / relative path;
    /// - MULTI_ID started in `work`, later moved to the existing `work\other`
    ///   (the multi-cwd case from the audit's needs-validation note);
    /// - MISMATCH_ID whose first cwd is `work` but which sits in `C--demo`.
    fn resume_env(tmp: &Path) -> (AppState, PathBuf) {
        let (claude, probe) = two_sessions(tmp, 5);
        let projects = claude.join("projects");
        let demo = projects.join("C--demo");
        let work = tmp.join("is klasoru");
        let other = work.join("other");
        fs::create_dir_all(&other).unwrap();
        let (w, o) = (work.to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
        let home = projects.join(station_core::locate::project_dir_name(&w));
        write_session(&home, OK_ID, &[&w]);
        write_session(&home, MULTI_ID, &[&w, &o, &o]);
        write_session(&demo, UNC_ID, &[r"\\sunucu\pay"]);
        write_session(&demo, REL_ID, &[r"bagil\yol"]);
        write_session(&demo, MISMATCH_ID, &[&w]);
        write_session(&projects.join(station_core::locate::project_dir_name(&o)), WORKTREE_ID, &[&w, &o, &o]);
        (AppState::new(claude, tmp.join("c.json"), Box::new(probe)), work)
    }

    fn indexed(state: &AppState) {
        state.rescan_history();
        while state.index_step(Duration::from_secs(5)) {}
    }

    #[test]
    fn resume_rejects_ids_that_are_not_lowercase_uuids() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = resume_env(tmp.path());
        indexed(&state);
        for bad in ["", "../x", "BBBBBBBB-2222-4333-8444-555555555555", "bbbbbbbb-2222-4333-8444-55555555555", "x; calc"] {
            assert_eq!(state.resume_target(bad).unwrap_err(), errors::SESSION_INVALID, "{bad}");
        }
    }

    #[test]
    fn resume_rejects_unknown_live_unc_and_relative() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = resume_env(tmp.path());
        indexed(&state);
        assert_eq!(state.resume_target(UNKNOWN_ID).unwrap_err(), errors::SESSION_UNKNOWN);
        assert_eq!(state.resume_target(LIVE_ID).unwrap_err(), errors::SESSION_LIVE);
        assert_eq!(state.resume_target(UNC_ID).unwrap_err(), "resume_folder_mismatch:folder_network");
        assert_eq!(state.resume_target(REL_ID).unwrap_err(), "resume_folder_mismatch:folder_relative");
    }

    fn same_dir(dir: &Path, want: &Path) {
        assert_eq!(dir.to_string_lossy().trim_end_matches('\\'), want.to_string_lossy());
    }

    #[test]
    fn resume_uses_the_first_cwd_when_the_session_moved_later() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        indexed(&state);
        let (_, dir) = state.resume_target(MULTI_ID).unwrap();
        same_dir(&dir, &work);
    }

    #[test]
    fn resume_of_a_session_that_moved_into_a_worktree_runs_in_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        indexed(&state);
        let (_, dir) = state.resume_target(WORKTREE_ID).unwrap();
        same_dir(&dir, &work.join("other"));
        // Same answer through the closed detail (not indexed yet).
        let tmp2 = tempfile::tempdir().unwrap();
        let (state2, work2) = resume_env(tmp2.path());
        state2.get_session_detail(WORKTREE_ID).unwrap();
        let (_, dir2) = state2.resume_target(WORKTREE_ID).unwrap();
        same_dir(&dir2, &work2.join("other"));
    }

    #[test]
    fn resume_refuses_a_first_cwd_outside_the_project_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _) = resume_env(tmp.path());
        indexed(&state);
        assert_eq!(state.resume_target(MISMATCH_ID).unwrap_err(), errors::RESUME_FOLDER_MISMATCH);
    }

    #[test]
    fn resume_binding_also_applies_to_the_closed_detail_path() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        // Not indexed: the cwd comes from the cached closed detail.
        state.get_session_detail(MULTI_ID).unwrap();
        let (_, dir) = state.resume_target(MULTI_ID).unwrap();
        same_dir(&dir, &work);
        state.get_session_detail(MISMATCH_ID).unwrap();
        assert_eq!(state.resume_target(MISMATCH_ID).unwrap_err(), errors::RESUME_FOLDER_MISMATCH);
    }

    #[test]
    fn resume_binding_applies_to_a_tampered_history_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        indexed(&state);
        assert!(state.save_history_if_dirty().unwrap());
        let cache = tmp.path().join("c.json");
        // Someone rewrites the cached first cwd to another existing folder.
        let other = work.join("other").to_string_lossy().into_owned();
        let mut v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cache).unwrap()).unwrap();
        for e in v["entries"].as_array_mut().unwrap() {
            if e["path"].as_str().unwrap().contains(OK_ID) {
                e["summary"]["firstCwd"] = other.clone().into();
                e["summary"]["cwd"] = other.clone().into();
            }
        }
        fs::write(&cache, v.to_string()).unwrap();
        let (claude, probe) = (tmp.path().join("claude"), FakeProbe(HashMap::from([(4242, 777)])));
        let reloaded = AppState::new(claude, cache, Box::new(probe));
        assert_eq!(reloaded.get_history().rows.iter().find(|r| r.session_id == OK_ID).unwrap().cwd.as_deref(), Some(&*other));
        assert_eq!(reloaded.resume_target(OK_ID).unwrap_err(), errors::RESUME_FOLDER_MISMATCH);
    }

    #[test]
    fn resume_cwd_comes_from_history_row() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        indexed(&state);
        let (id, dir) = state.resume_target(OK_ID).unwrap();
        assert_eq!(id, OK_ID);
        assert_eq!(dir.to_string_lossy().trim_end_matches('\\'), work.to_string_lossy());
    }

    #[test]
    fn resume_cwd_comes_from_closed_detail_before_indexing() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        assert!(state.resume_target(OK_ID).is_err(), "nothing known yet");
        assert_eq!(state.get_session_detail(OK_ID).unwrap().card.pid, 0);
        assert_eq!(state.get_session_detail(OK_ID).unwrap().card.pid, 0);
        let (_, dir) = state.resume_target(OK_ID).unwrap();
        assert_eq!(dir.to_string_lossy().trim_end_matches('\\'), work.to_string_lossy());
    }

    #[test]
    fn resume_happy_path_spawns_in_the_session_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, work) = resume_env(tmp.path());
        indexed(&state);
        let (id, dir) = state.resume_target(OK_ID).unwrap();
        // Same code path as pty_spawn_resume, with a stub program instead of powershell/claude.
        let ptys = PtyManager::new();
        let (tx, rx) = std::sync::mpsc::channel::<Option<Vec<u8>>>();
        let tx2 = tx.clone();
        #[cfg(windows)]
        let args = crate::pty::stub::run(&format!("cd & echo {id}"));
        #[cfg(unix)]
        let args = crate::pty::stub::run(&format!("pwd; echo {id}"));
        let info = ptys
            .spawn_in(std::ffi::OsStr::new(crate::pty::stub::IDLE), &args, &dir, 500, 24, move |b| tx.send(Some(b.to_vec())).is_ok(), move |_| {
                let _ = tx2.send(None);
            })
            .unwrap();
        let mut text = String::new();
        while let Some(b) = rx.recv_timeout(Duration::from_secs(20)).expect("timed out") {
            text.push_str(&String::from_utf8_lossy(&b));
            if text.contains("\x1b[6n") {
                text = text.replace("\x1b[6n", "");
                let _ = ptys.write(info.id, "\x1b[1;1R");
            }
        }
        let flat: String = text.chars().filter(|c| *c != '\r' && *c != '\n').collect();
        assert!(flat.contains(&*work.to_string_lossy()), "cwd not used: {text:?}");
        assert!(flat.contains(OK_ID), "{text:?}");
    }

    #[test]
    fn handlers_report_fake_live_session_and_history() {
        let tmp = tempfile::tempdir().unwrap();
        let claude = tmp.path().join("claude");
        let sessions = claude.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::create_dir_all(claude.join("projects")).unwrap();
        let cwd = tmp.path().join("proje");
        fs::create_dir_all(&cwd).unwrap();
        let cwd_json = serde_json::to_string(&cwd.to_string_lossy()).unwrap();
        fs::write(
            sessions.join("4242.json"),
            format!(
                r#"{{"pid":4242,"sessionId":"11111111-2222-3333-4444-555555555555","cwd":{cwd_json},"startedAt":1000,"procStart":"777","name":"ornek","status":"busy","updatedAt":2000}}"#
            ),
        )
        .unwrap();
        let probe = FakeProbe(HashMap::from([(4242, 777)]));
        let cache = tmp.path().join("app").join("history-cache.json");
        let state = AppState::new(claude, cache, Box::new(probe));

        let snap = state.get_snapshot();
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].pid, 4242);
        assert_eq!(snap.sessions[0].parent_pid, Some(1));

        // Detail: valid id works, oversized / malformed ids yield None.
        assert!(state.get_session_detail("11111111-2222-3333-4444-555555555555").is_some());
        assert!(state.get_session_detail(&"a".repeat(65)).is_none());
        assert!(state.get_session_detail("../etc").is_none());

        // History is empty (no transcripts); the live session is not in it.
        let hv = state.get_history();
        assert!(hv.rows.is_empty());
        assert!(!state.index_step(std::time::Duration::from_millis(5)));
        assert!(!state.get_history().indexing);

        // open_folder refuses anything that is not a known history/live cwd.
        assert!(state.open_folder("C:\\Windows").is_err());
    }

    fn user_line(text: &str) -> String {
        serde_json::json!({"type":"user","timestamp":"2026-11-02T10:00:00Z","message":{"content":text}}).to_string()
    }

    #[test]
    fn search_history_validates_the_query_and_finds_live_and_closed_text() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let proj = claude.join("projects").join("C--demo");
        fs::write(proj.join(format!("{CLOSED_ID}.jsonl")), user_line("Kalibrasyon ADC") + "\n").unwrap();
        fs::write(proj.join(format!("{LIVE_ID}.jsonl")), user_line("ADC KALİBRASYONU") + "\n").unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(probe));
        assert_eq!(state.search_history("a", 1), Err(errors::SEARCH_QUERY_INVALID.into()));
        assert_eq!(state.search_history(&"x".repeat(201), 1), Err(errors::SEARCH_QUERY_INVALID.into()));
        let out = state.search_history("  kalibrasyon ", 2).unwrap();
        let mut ids: Vec<&str> = out.hits.iter().map(|h| h.session_id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, [LIVE_ID, CLOSED_ID]);
        assert!(!out.cancelled);
    }

    #[test]
    fn a_newer_search_generation_cancels_the_running_one() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let proj = claude.join("projects").join("C--demo");
        // A large closed transcript so the first search is still running.
        let body: String = (0..200_000).map(|i| user_line(&format!("satır {i}")) + "\n").collect();
        fs::write(proj.join(format!("{CLOSED_ID}.jsonl")), body).unwrap();
        let state = std::sync::Arc::new(AppState::new(claude, tmp.path().join("c.json"), Box::new(probe)));
        let s1 = state.clone();
        let first = std::thread::spawn(move || s1.search_history("bulunmayan metin", 1).unwrap());
        // Wait until the first search has registered its generation.
        while state.search_gen.load(Ordering::SeqCst) != 1 {
            std::thread::yield_now();
        }
        let second = state.search_history("satır 5", 2).unwrap();
        assert!(!second.cancelled);
        assert!(!second.hits.is_empty());
        assert!(first.join().unwrap().cancelled, "the older search stops");
        // A stale generation arriving later still runs (last writer wins).
        assert!(!state.search_history("satır 7", 1).unwrap().cancelled);
    }

    #[test]
    fn cancel_search_stops_the_running_search_and_later_searches_still_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let proj = claude.join("projects").join("C--demo");
        let body: String = (0..200_000).map(|i| user_line(&format!("satır {i}")) + "\n").collect();
        fs::write(proj.join(format!("{CLOSED_ID}.jsonl")), body).unwrap();
        let state = std::sync::Arc::new(AppState::new(claude, tmp.path().join("c.json"), Box::new(probe)));
        let s1 = state.clone();
        let first = std::thread::spawn(move || s1.search_history("bulunmayan metin", 7).unwrap());
        while state.search_gen.load(Ordering::SeqCst) != 7 {
            std::thread::yield_now();
        }
        state.cancel_search(7);
        assert!(first.join().unwrap().cancelled, "the search stops after cancel_search");
        // The same UI generation counter keeps working afterwards.
        let next = state.search_history("satır 5", 8).unwrap();
        assert!(!next.cancelled && !next.hits.is_empty());
    }

    #[test]
    fn a_late_cancel_of_an_older_search_leaves_the_new_one_running() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, probe) = two_sessions(tmp.path(), 5);
        let proj = claude.join("projects").join("C--demo");
        let body: String = (0..200_000).map(|i| user_line(&format!("satır {i}")) + "\n").collect();
        fs::write(proj.join(format!("{CLOSED_ID}.jsonl")), body).unwrap();
        let state = std::sync::Arc::new(AppState::new(claude, tmp.path().join("c.json"), Box::new(probe)));
        // Cleared (cancel of search 3) and searched again (9) at once: the
        // cancel arrives after the new search started.
        let s1 = state.clone();
        let next = std::thread::spawn(move || s1.search_history("bulunmayan metin", 9).unwrap());
        while state.search_gen.load(Ordering::SeqCst) != 9 {
            std::thread::yield_now();
        }
        state.cancel_search(3);
        assert!(!next.join().unwrap().cancelled, "a cancel of another search does not stop this one");
    }

    const ADOPT_ID: &str = "12121212-2222-4333-8444-555555555555";

    /// FakeProbe whose processes all run in an app terminal.
    struct EmbeddedProbe(FakeProbe);
    impl ProcessProbe for EmbeddedProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            self.0.start_filetime(pid)
        }
        fn parent_pid(&self, pid: u32) -> Option<u32> {
            self.0.parent_pid(pid)
        }
        fn host_kind(&self, _pid: u32) -> station_core::host::HostKind {
            station_core::host::HostKind::Embedded
        }
        fn terminal_pid(&self, _pid: u32) -> Option<u32> {
            Some(EMBED_SHELL)
        }
    }

    /// Shell pid of the app terminal `EmbeddedProbe` reports.
    const EMBED_SHELL: u32 = 4242;

    /// Live ADOPT_ID (pid 5151, interactive CLI, `status`) whose first cwd is
    /// the existing `work` folder. `in_project`: the transcript sits in
    /// `work`'s project folder (else in `C--demo`). Returns (claude dir, work,
    /// registry file).
    fn adopt_files(tmp: &Path, status: &str, in_project: bool) -> (PathBuf, PathBuf, PathBuf) {
        let claude = tmp.join("claude");
        let sessions = claude.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let work = tmp.join("is klasoru");
        fs::create_dir_all(&work).unwrap();
        let w = work.to_string_lossy().into_owned();
        let folder = if in_project { station_core::locate::project_dir_name(&w) } else { "C--demo".into() };
        write_session(&claude.join("projects").join(folder), ADOPT_ID, &[&w]);
        let reg = sessions.join("5151.json");
        write_registry(&reg, &w, status);
        (claude, work, reg)
    }

    fn write_registry(reg: &Path, cwd: &str, status: &str) {
        write_registry_with(reg, cwd, status, "");
    }

    /// `write_registry` plus raw JSON members (`extra` starts with a comma).
    fn write_registry_with(reg: &Path, cwd: &str, status: &str, extra: &str) {
        let cwd = serde_json::to_string(cwd).unwrap();
        fs::write(
            reg,
            format!(
                r#"{{"pid":5151,"sessionId":"{ADOPT_ID}","cwd":{cwd},"procStart":"888","status":"{status}","kind":"interactive","entrypoint":"cli"{extra}}}"#
            ),
        )
        .unwrap();
    }

    fn adopt_probe() -> FakeProbe {
        FakeProbe(HashMap::from([(5151, 888)]))
    }

    #[test]
    fn adopt_target_ok_for_idle_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        let (id, dir, src) = state.adopt_target(ADOPT_ID).unwrap();
        assert_eq!(id, ADOPT_ID);
        same_dir(&dir, &work);
        assert_eq!((src.pid, src.proc_start), (5151, 888));
        assert_eq!(state.adopt_target("../x").unwrap_err(), errors::SESSION_INVALID);
        assert_eq!(state.adopt_target(CLOSED_ID).unwrap_err(), errors::SESSION_NOT_LIVE);
    }

    #[test]
    fn adopt_refuses_when_status_turned_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, reg) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert_eq!(state.get_snapshot().sessions[0].status, station_core::registry::SessionStatus::Idle);
        // The cached snapshot still says idle; the registry no longer does.
        write_registry(&reg, &work.to_string_lossy(), "busy");
        assert_eq!(state.adopt_target(ADOPT_ID).unwrap_err(), errors::ADOPT_BUSY);
        write_registry(&reg, &work.to_string_lossy(), "waiting");
        assert_eq!(state.adopt_target(ADOPT_ID).unwrap_err(), errors::ADOPT_WAITING);
    }

    #[test]
    fn adopt_target_refuses_non_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, reg) = adopt_files(tmp.path(), "idle", true);
        let text = fs::read_to_string(&reg).unwrap().replace(r#""entrypoint":"cli""#, r#""entrypoint":"sdk-ts""#);
        fs::write(&reg, text).unwrap();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert_eq!(state.adopt_target(ADOPT_ID).unwrap_err(), errors::ADOPT_NOT_MOVABLE);
    }

    #[test]
    fn adopt_target_refuses_embedded() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(EmbeddedProbe(adopt_probe())));
        assert_eq!(state.adopt_target(ADOPT_ID).unwrap_err(), errors::ADOPT_EMBEDDED);
    }

    #[test]
    fn adopt_target_refuses_folder_outside_project() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", false);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert_eq!(state.adopt_target(ADOPT_ID).unwrap_err(), errors::RESUME_FOLDER_MISMATCH);
    }

    #[test]
    fn adopt_refuses_concurrent_move() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        let guard = state.begin_adopt(ADOPT_ID).unwrap();
        assert_eq!(state.begin_adopt(ADOPT_ID).err().unwrap(), errors::ADOPT_IN_PROGRESS);
        // Another session is not blocked.
        assert!(state.begin_adopt(OK_ID).is_ok());
        drop(guard);
        assert!(state.begin_adopt(ADOPT_ID).is_ok(), "released on drop");
    }

    #[test]
    fn errors_after_the_kill_say_the_process_was_ended() {
        assert_eq!(after_kill(errors::ADOPT_TIMEOUT.into()), errors::ADOPT_TIMEOUT, "timeout keeps its own text");
        assert_eq!(after_kill("pty_spawn_failed:os 5".into()), "adopt_resume_failed:pty_spawn_failed:os 5");
        assert_eq!(after_kill("pty_limit:32".into()), "adopt_resume_failed:pty_limit:32");
        assert_eq!(
            after_kill("session_resume_terminal_open:3".into()),
            "adopt_resume_failed:session_resume_terminal_open:3"
        );
    }

    #[test]
    fn wait_not_live_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        let t = Instant::now();
        assert_eq!(state.wait_not_live(ADOPT_ID, Duration::from_millis(300)).unwrap_err(), errors::ADOPT_TIMEOUT);
        assert!(t.elapsed() >= Duration::from_millis(300));
        // A session that is not live returns at once.
        assert!(state.wait_not_live(CLOSED_ID, Duration::from_millis(300)).is_ok());
    }

    #[test]
    fn wait_not_live_returns_once_the_process_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, reg) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert_eq!(state.get_snapshot().sessions.len(), 1);
        // Claude Code removes its registry file on exit.
        fs::remove_file(&reg).unwrap();
        assert!(state.wait_not_live(ADOPT_ID, Duration::from_secs(10)).is_ok());
    }

    const CONV_A: &str = "cccccccc-2222-4333-8444-555555555555";
    const CONV_B: &str = "cccccccd-2222-4333-8444-555555555555";
    const CONV_C: &str = "ccccccce-2222-4333-8444-555555555555";

    fn conv_state(tmp: &Path, ids: &[&str]) -> AppState {
        let claude = tmp.join("claude");
        let proj = claude.join("projects").join("C--demo");
        fs::create_dir_all(claude.join("sessions")).unwrap();
        fs::create_dir_all(&proj).unwrap();
        for id in ids {
            fs::write(
                proj.join(format!("{id}.jsonl")),
                r#"{"type":"user","uuid":"u1","parentUuid":null,"timestamp":"2026-01-01T00:00:00Z","message":{"content":"hello"}}"#.to_string() + "\n",
            )
            .unwrap();
        }
        AppState::new(claude, tmp.join("c.json"), Box::new(FakeProbe(HashMap::new())))
    }

    #[test]
    fn conversation_page_reads_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A]);
        let page = state.conversation_page(CONV_A, None).unwrap();
        assert_eq!((page.total, page.start, page.items.len()), (1, 0, 1));
        let since = state.conversation_since(CONV_A, page.epoch, 0).unwrap();
        assert_eq!(since.items.len(), 1);
    }

    #[test]
    fn conversation_rejects_bad_id() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[]);
        assert_eq!(state.conversation_page("../x", None).unwrap_err(), errors::SESSION_INVALID);
        assert_eq!(state.conversation_since("../x", 0, 0).unwrap_err(), errors::SESSION_INVALID);
        assert_eq!(state.conversation_image("../x", 0, 0).unwrap_err(), errors::SESSION_INVALID);
    }

    #[test]
    fn conversation_unavailable_without_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[]);
        assert_eq!(state.conversation_page(CONV_A, None).unwrap_err(), errors::CONV_UNAVAILABLE);
        assert_eq!(state.conversation_image(CONV_A, 0, 0).unwrap_err(), errors::CONV_UNAVAILABLE);
    }

    #[test]
    fn conversation_image_refuses_unknown_ref() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A]);
        assert_eq!(state.conversation_image(CONV_A, 0, 0).unwrap_err(), errors::CONV_IMAGE_GONE);
        assert_eq!(state.conversation_image(CONV_A, 999_999, 3).unwrap_err(), errors::CONV_IMAGE_GONE);
    }

    #[test]
    fn conversation_cache_keeps_two() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A, CONV_B, CONV_C]);
        for id in [CONV_A, CONV_B, CONV_C] {
            state.conversation_page(id, None).unwrap();
        }
        let ids: Vec<String> = lock(&state.conversations).iter().map(|(i, _)| i.clone()).collect();
        assert_eq!(ids, [CONV_C, CONV_B]);
        state.conversation_page(CONV_B, None).unwrap();
        let ids: Vec<String> = lock(&state.conversations).iter().map(|(i, _)| i.clone()).collect();
        assert_eq!(ids, [CONV_B, CONV_C]);
    }

    #[test]
    fn idle_conversations_are_dropped_unless_on_screen() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A, CONV_B]);
        state.conversation_page(CONV_A, None).unwrap();
        state.conversation_page(CONV_B, None).unwrap();
        let ids = || lock(&state.conversations).iter().map(|(i, _)| i.clone()).collect::<Vec<_>>();
        state.drop_idle_conversations(&[], Duration::from_secs(60));
        assert_eq!(ids(), [CONV_B, CONV_A], "recently used");
        state.drop_idle_conversations(&[CONV_A.to_string()], Duration::ZERO);
        assert_eq!(ids(), [CONV_A], "the one on screen stays");
        assert_eq!(lock(&state.conv_used).len(), 1);
        // Opened again: read anew.
        assert_eq!(state.conversation_page(CONV_B, None).unwrap().total, 1);
        assert_eq!(ids(), [CONV_B, CONV_A]);
    }

    #[test]
    fn conversation_image_returns_a_shown_image() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A]);
        let path = tmp.path().join("claude").join("projects").join("C--demo").join(format!("{CONV_A}.jsonl"));
        let first = fs::read_to_string(&path).unwrap();
        let line = r#"{"type":"user","uuid":"u2","parentUuid":"u1","timestamp":"2026-01-01T00:00:01Z","message":{"content":[{"type":"text","text":"look"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}]}}"#;
        fs::write(&path, format!("{first}{line}\n")).unwrap();
        state.conversation_page(CONV_A, None).unwrap();
        let img = state.conversation_image(CONV_A, first.len() as u64, 0).unwrap();
        assert_eq!((img.media_type.as_str(), img.data.as_str()), ("image/png", "iVBORw0KGgo="));
    }

    #[test]
    fn moved_transcript_is_found_again_at_once() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A]);
        state.conversation_page(CONV_A, None).unwrap();
        let projects = tmp.path().join("claude").join("projects");
        fs::create_dir_all(projects.join("C--moved")).unwrap();
        let name = format!("{CONV_A}.jsonl");
        fs::rename(projects.join("C--demo").join(&name), projects.join("C--moved").join(&name)).unwrap();
        let page = state.conversation_page(CONV_A, None).unwrap();
        assert_eq!(page.total, 1);
    }

    #[cfg(unix)]
    #[test]
    fn read_error_keeps_the_conversation() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A]);
        let path = tmp.path().join("claude").join("projects").join("C--demo").join(format!("{CONV_A}.jsonl"));
        let epoch = state.conversation_page(CONV_A, None).unwrap().epoch;
        // A line is appended (with nothing new the file is not even opened),
        // then the transcript cannot be opened for a moment.
        let first = fs::read_to_string(&path).unwrap();
        let line = r#"{"type":"user","uuid":"u2","parentUuid":"u1","timestamp":"2026-01-01T00:00:01Z","message":{"content":"more"}}"#;
        fs::write(&path, format!("{first}{line}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mode = |m: u32| fs::set_permissions(&path, fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        if fs::File::open(&path).is_ok() {
            mode(0o644);
            return; // root can still open it: nothing to test here
        }
        assert_eq!(state.conversation_page(CONV_A, None).unwrap_err(), errors::CONV_UNAVAILABLE);
        assert!(lock(&state.conversations).iter().any(|(i, _)| i == CONV_A), "cache entry dropped");
        mode(0o644);
        // Read on from where it was: the same epoch, nothing reloaded.
        let page = state.conversation_page(CONV_A, None).unwrap();
        assert_eq!((page.epoch, page.total), (epoch, 2));
    }

    #[test]
    fn a_busy_conversation_does_not_block_another() {
        let tmp = tempfile::tempdir().unwrap();
        let state = conv_state(tmp.path(), &[CONV_A, CONV_B]);
        state.conversation_page(CONV_A, None).unwrap();
        let a = lock(&state.conversations).iter().find(|(i, _)| i == CONV_A).map(|(_, c)| c.clone()).unwrap();
        // CONV_A is being read (its own lock is held); CONV_B is served meanwhile.
        let held = lock(&a);
        assert_eq!(state.conversation_page(CONV_B, None).unwrap().total, 1);
        drop(held);
        assert_eq!(state.conversation_page(CONV_A, None).unwrap().total, 1);
    }

    #[test]
    fn send_target_refuses_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, reg) = adopt_files(tmp.path(), "idle", true);
        let w = work.to_string_lossy().into_owned();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(EmbeddedProbe(adopt_probe())));
        assert_eq!(state.get_snapshot().sessions[0].status, station_core::registry::SessionStatus::Idle);
        // The cached snapshot still says idle; the registry no longer does.
        write_registry(&reg, &w, "waiting");
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_WAITING);
        write_registry_with(&reg, &w, "idle", r#","waitingFor":"permission""#);
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_WAITING);
        write_registry_with(&reg, &w, "busy", r#","waitingFor":"permission""#);
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_WAITING);
    }

    #[test]
    fn send_target_allows_busy_and_idle() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, reg) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(EmbeddedProbe(adopt_probe())));
        assert_eq!(state.send_target(ADOPT_ID), Ok(EMBED_SHELL));
        write_registry(&reg, &work.to_string_lossy(), "busy");
        assert_eq!(state.send_target(ADOPT_ID), Ok(EMBED_SHELL));
        // A shell command running in the session (also a background shell
        // while Claude is otherwise idle): typed text is queued, as when busy.
        write_registry(&reg, &work.to_string_lossy(), "shell");
        assert_eq!(state.send_target(ADOPT_ID), Ok(EMBED_SHELL));
        assert_eq!(state.send_target("../x").unwrap_err(), errors::SESSION_INVALID);
        assert_eq!(state.send_target(CLOSED_ID).unwrap_err(), errors::SESSION_NOT_LIVE);
    }

    #[test]
    fn session_commands_empty_when_not_live() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        state.get_snapshot();
        assert_eq!(state.session_commands(CLOSED_ID), Ok(vec![]));
        assert_eq!(state.session_commands(ADOPT_ID), Ok(vec![]), "live, no listing yet");
        assert_eq!(state.session_commands("../x").unwrap_err(), errors::SESSION_INVALID);
    }

    #[test]
    fn send_target_refuses_when_not_in_app_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_NOT_EMBEDDED);
    }

    #[test]
    fn remote_url_built_from_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, reg) = adopt_files(tmp.path(), "busy", true);
        write_registry_with(&reg, &work.to_string_lossy(), "busy", r#","bridgeSessionId":"session_01Va8WwprzgHk7fZBzuoLdPo""#);
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert!(state.get_snapshot().sessions[0].remote_control);
        assert_eq!(state.remote_url(ADOPT_ID).unwrap(), "https://claude.ai/code/session_01Va8WwprzgHk7fZBzuoLdPo");
        assert_eq!(state.remote_url("../x").unwrap_err(), errors::SESSION_INVALID);
        assert_eq!(state.remote_url(CLOSED_ID).unwrap_err(), errors::SESSION_NOT_LIVE);
    }

    #[test]
    fn remote_url_off() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, work, reg) = adopt_files(tmp.path(), "idle", true);
        let w = work.to_string_lossy().into_owned();
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(adopt_probe()));
        assert!(!state.get_snapshot().sessions[0].remote_control);
        assert_eq!(state.remote_url(ADOPT_ID).unwrap_err(), errors::REMOTE_OFF);
        for bad in [r#""session_../x""#, r#""https://evil.example/session_a""#, r#""cse_01A""#, "7"] {
            write_registry_with(&reg, &w, "idle", &format!(r#","bridgeSessionId":{bad}"#));
            assert_eq!(state.remote_url(ADOPT_ID).unwrap_err(), errors::REMOTE_OFF, "{bad}");
        }
    }

    /// Records writes; `on_write` runs after each one (n = writes so far),
    /// standing in for what happens in the terminal between the two writes.
    struct FakeTerms {
        shell: u32,
        writes: Mutex<Vec<(u32, String)>>,
        on_write: Box<dyn Fn(usize)>,
    }
    impl FakeTerms {
        fn new(on_write: impl Fn(usize) + 'static) -> Self {
            FakeTerms { shell: EMBED_SHELL, writes: Mutex::new(Vec::new()), on_write: Box::new(on_write) }
        }
        fn writes(&self) -> Vec<(u32, String)> {
            lock(&self.writes).clone()
        }
    }
    impl Terminals for FakeTerms {
        fn id_for_pid(&self, pid: u32) -> Option<u32> {
            (pid == self.shell).then_some(7)
        }
        fn write(&self, id: u32, data: &str) -> Result<(), String> {
            let n = {
                let mut w = lock(&self.writes);
                w.push((id, data.to_string()));
                w.len()
            };
            (self.on_write)(n);
            Ok(())
        }
    }

    fn send_env(tmp: &Path, status: &str) -> (AppState, PathBuf, String) {
        let (claude, work, reg) = adopt_files(tmp, status, true);
        let state = AppState::new(claude, tmp.join("c.json"), Box::new(EmbeddedProbe(adopt_probe())));
        (state, reg, work.to_string_lossy().into_owned())
    }

    #[test]
    fn send_text_writes_paste_then_enter() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _, _) = send_env(tmp.path(), "busy");
        let terms = FakeTerms::new(|_| {});
        send_text(&state, &terms, ADOPT_ID, "merhaba\x1b[201~", Duration::ZERO).unwrap();
        assert_eq!(terms.writes(), [(7, "\x1b[200~merhaba[201~\x1b[201~".to_string()), (7, "\r".to_string())]);
        assert_eq!(send_text(&state, &terms, ADOPT_ID, " \x1b ", Duration::ZERO).unwrap_err(), errors::SEND_EMPTY);
        assert_eq!(terms.writes().len(), 2, "nothing written for empty text");
    }

    #[test]
    fn empty_text_only_submits_what_is_in_the_input() {
        // A message of pasted images only: they already sit in Claude's input.
        let tmp = tempfile::tempdir().unwrap();
        let (state, _, _) = send_env(tmp.path(), "idle");
        let terms = FakeTerms::new(|_| {});
        send_text(&state, &terms, ADOPT_ID, "", Duration::ZERO).unwrap();
        assert_eq!(terms.writes(), [(7, "\r".to_string())]);
    }

    #[test]
    fn image_paste_sends_claude_codes_paste_key() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, reg, w) = send_env(tmp.path(), "busy");
        let terms = FakeTerms::new(|_| {});
        paste_image(&state, &terms, ADOPT_ID).unwrap();
        assert_eq!(terms.writes(), [(7, IMAGE_PASTE_KEY.to_string())]);
        write_registry(&reg, &w, "waiting");
        assert_eq!(paste_image(&state, &terms, ADOPT_ID).unwrap_err(), errors::SEND_WAITING);
        assert_eq!(remove_image(&state, &terms, ADOPT_ID, 2).unwrap_err(), errors::SEND_WAITING);
        assert_eq!(terms.writes().len(), 1);
        write_registry(&reg, &w, "idle");
        remove_image(&state, &terms, ADOPT_ID, 2).unwrap();
        let rm = "\x1b[H\x1b[C\x1b[C\x7f\x1b[F";
        assert_eq!(terms.writes()[1], (7, rm.to_string()), "line start, right to the tag's end, Backspace, back to the end");
        assert_eq!(remove_image(&state, &terms, ADOPT_ID, MAX_INPUT_AT + 1).unwrap_err(), errors::SEND_TOO_LARGE);
        assert_eq!(terms.writes().len(), 2);
    }

    #[test]
    fn send_text_refusal_before_the_paste_keeps_its_own_code() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, _, _) = send_env(tmp.path(), "waiting");
        let terms = FakeTerms::new(|_| {});
        assert_eq!(send_text(&state, &terms, ADOPT_ID, "evet", Duration::ZERO).unwrap_err(), errors::SEND_WAITING);
        assert!(terms.writes().is_empty());
    }

    #[test]
    fn send_text_skips_enter_when_the_session_turns_waiting_after_the_paste() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, reg, w) = send_env(tmp.path(), "busy");
        let (reg2, w2) = (reg.clone(), w.clone());
        let terms = FakeTerms::new(move |n| {
            if n == 1 {
                write_registry(&reg2, &w2, "waiting");
            }
        });
        assert_eq!(
            send_text(&state, &terms, ADOPT_ID, "evet", Duration::ZERO).unwrap_err(),
            "send_not_submitted:send_waiting"
        );
        assert_eq!(terms.writes().len(), 1, "no Enter after the paste");
    }

    #[test]
    fn send_text_skips_enter_when_the_session_left_its_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, reg, _) = send_env(tmp.path(), "idle");
        // /exit typed meanwhile: the session is gone, the shell stays.
        let terms = FakeTerms::new(move |n| {
            if n == 1 {
                fs::remove_file(&reg).unwrap();
            }
        });
        assert_eq!(
            send_text(&state, &terms, ADOPT_ID, "ls -la", Duration::ZERO).unwrap_err(),
            "send_not_submitted:session_not_live"
        );
        assert_eq!(terms.writes().len(), 1, "the text is never run in the shell");
    }

    /// Reports a different app terminal from the second lookup on (count shared with the test).
    struct MovingProbe(FakeProbe, std::sync::Arc<AtomicU32>);
    impl ProcessProbe for MovingProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            self.0.start_filetime(pid)
        }
        fn parent_pid(&self, pid: u32) -> Option<u32> {
            self.0.parent_pid(pid)
        }
        fn terminal_pid(&self, _pid: u32) -> Option<u32> {
            Some(EMBED_SHELL + self.1.fetch_add(1, Ordering::SeqCst).min(1))
        }
    }

    #[test]
    fn send_text_skips_enter_when_the_terminal_changed() {
        let tmp = tempfile::tempdir().unwrap();
        let (claude, _, _) = adopt_files(tmp.path(), "idle", true);
        let lookups = std::sync::Arc::new(AtomicU32::new(0));
        let state = AppState::new(claude, tmp.path().join("c.json"), Box::new(MovingProbe(adopt_probe(), lookups.clone())));
        lookups.store(0, Ordering::SeqCst);
        let terms = FakeTerms::new(|_| {});
        assert_eq!(
            send_text(&state, &terms, ADOPT_ID, "x", Duration::ZERO).unwrap_err(),
            "send_not_submitted:send_not_embedded"
        );
        assert_eq!(terms.writes().len(), 1, "no Enter once the session runs in another terminal");
    }

    #[test]
    fn send_target_refuses_other_statuses() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, reg, w) = send_env(tmp.path(), "compacting");
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_WAITING);
        fs::write(&reg, fs::read_to_string(&reg).unwrap().replace(r#""status":"compacting","#, "")).unwrap();
        assert_eq!(state.send_target(ADOPT_ID).unwrap_err(), errors::SEND_WAITING, "no status at all");
        write_registry(&reg, &w, "idle");
        assert_eq!(state.send_target(ADOPT_ID), Ok(EMBED_SHELL));
    }
}

// ---- terminals (ConPTY) ----------------------------------------------------
// The UI cannot choose a program or arguments: `pty_spawn` always starts
// the platform shell (see `shell.rs`). Unknown ids come back as Err.

use crate::pty::{PtyInfo, PtyManager};
use tauri::ipc::{Channel, InvokeResponseBody};

/// Terminal output as a raw body: the webview gets an ArrayBuffer. A
/// `Channel<Vec<u8>>` would send JSON number arrays (about 3.5x the bytes,
/// encoded here and parsed there for every read).
fn raw_output(on_output: Channel<InvokeResponseBody>) -> impl Fn(&[u8]) -> bool + Send + 'static {
    move |b| on_output.send(InvokeResponseBody::Raw(b.to_vec())).is_ok()
}

/// The launch of the shell chosen in the settings, resuming `resume` if set.
fn chosen_launch(settings: &SettingsStore, resume: Option<&str>) -> Result<crate::integration::Launch, String> {
    let s = settings.get();
    let shell = crate::shell::for_setting(&s.shell)?;
    let startup = crate::integration::Startup {
        resume: resume.map(str::to_string),
        ..crate::butaglyph::startup(&s.prompt, &s.prompt_preset)
    };
    crate::integration::launch(&shell, &startup)
}

/// An error once the outside process was ended: the session is closed now,
/// so anything but the wait timeout is `adopt_resume_failed:<code>` (the user
/// resumes it from the Terminal tab).
fn after_kill(e: String) -> String {
    if e == errors::ADOPT_TIMEOUT {
        e
    } else {
        errors::with(errors::ADOPT_RESUME_FAILED, e)
    }
}

/// New terminal with the chosen shell, in the home folder or in `cwd`, a
/// known session's folder (checked like `open_folder`).
#[tauri::command(async)]
// Tauri states and the call's own arguments are all parameters.
#[allow(clippy::too_many_arguments)]
pub fn pty_spawn(
    settings: tauri::State<'_, SettingsStore>,
    app: tauri::State<'_, AppState>,
    state: tauri::State<'_, PtyManager>,
    cols: u16,
    rows: u16,
    on_output: Channel<InvokeResponseBody>,
    on_exit: Channel<i32>,
    cwd: Option<String>,
) -> Result<PtyInfo, String> {
    let dir = cwd.map(|c| app.terminal_dir(&c)).transpose()?;
    state.spawn_shell(
        &chosen_launch(&settings, None)?,
        dir.as_deref(),
        cols,
        rows,
        // A failed send means the webview side is gone (e.g. reload); the
        // manager then kills the orphaned terminal.
        raw_output(on_output),
        move |code| {
            let _ = on_exit.send(code);
        },
    )
}

/// New terminal resuming a closed session: the UI sends only the session id;
/// folder and command line are derived here (see `AppState::resume_target`).
/// A session still held by the terminal that resumed it is refused with
/// `session_resume_terminal_open:<terminal>` before the generic live check.
#[tauri::command(async)]
// Tauri states and the call's own arguments are all parameters.
#[allow(clippy::too_many_arguments)]
pub fn pty_spawn_resume(
    settings: tauri::State<'_, SettingsStore>,
    app: tauri::State<'_, AppState>,
    state: tauri::State<'_, PtyManager>,
    session_id: String,
    cols: u16,
    rows: u16,
    on_output: Channel<InvokeResponseBody>,
    on_exit: Channel<i32>,
) -> Result<PtyInfo, String> {
    state.check_resume_terminal(&session_id)?;
    let (id, cwd) = app.resume_target(&session_id)?;
    state.spawn_resume(
        &chosen_launch(&settings, Some(&id))?,
        &cwd,
        &id,
        cols,
        rows,
        raw_output(on_output),
        move |code| {
            let _ = on_exit.send(code);
        },
    )
}

/// "Move to app": ends an idle Claude session running outside the app and
/// resumes it in a new app terminal. The UI sends only the session id; pid,
/// start time and folder come from the registry and transcript, read fresh.
/// Everything that can refuse runs before the kill, the fresh idle check
/// last: in-flight guard, resume-terminal check, shell launch, terminal
/// capacity, `adopt_target`; then kill only if the start time still matches,
/// wait for the session to leave the registry, spawn. Errors after the kill
/// go through `after_kill`.
#[tauri::command(async)]
// Tauri states and the call's own arguments are all parameters.
#[allow(clippy::too_many_arguments)]
pub fn adopt_session(
    settings: tauri::State<'_, SettingsStore>,
    app: tauri::State<'_, AppState>,
    state: tauri::State<'_, PtyManager>,
    session_id: String,
    cols: u16,
    rows: u16,
    on_output: Channel<InvokeResponseBody>,
    on_exit: Channel<i32>,
) -> Result<PtyInfo, String> {
    if !is_session_id(&session_id) {
        return Err(errors::SESSION_INVALID.into());
    }
    let _guard = app.begin_adopt(&session_id)?;
    state.check_resume_terminal(&session_id)?;
    // Resolved before the kill: a missing shell or a full terminal list must
    // not end the session.
    let launch = chosen_launch(&settings, Some(&session_id))?;
    state.check_capacity()?;
    let (id, dir, src) = app.adopt_target(&session_id)?;
    crate::platform::terminate_verified(src.pid, src.proc_start)?;
    // Must stay right after the kill: wait_not_live returns on the first read
    // without the session.
    app.wait_not_live(&id, ADOPT_WAIT).map_err(after_kill)?;
    state
        .spawn_resume(
            &launch,
            &dir,
            &id,
            cols,
            rows,
            raw_output(on_output),
            move |code| {
                let _ = on_exit.send(code);
            },
        )
        .map_err(after_kill)
}

#[tauri::command(async)]
pub fn pty_write(state: tauri::State<'_, PtyManager>, id: u32, data: String) -> Result<(), String> {
    state.write(id, &data)
}

/// Gap between the paste and the Enter that submits it, so Claude Code has
/// taken the paste in before the `\r` arrives.
const SUBMIT_DELAY: Duration = Duration::from_millis(60);

/// The app terminals as `send_text` sees them (a test stands in for them).
pub trait Terminals {
    /// The terminal whose shell is `pid`.
    fn id_for_pid(&self, pid: u32) -> Option<u32>;
    fn write(&self, id: u32, data: &str) -> Result<(), String>;
}

impl Terminals for PtyManager {
    fn id_for_pid(&self, pid: u32) -> Option<u32> {
        PtyManager::id_for_pid(self, pid)
    }
    fn write(&self, id: u32, data: &str) -> Result<(), String> {
        PtyManager::write(self, id, data)
    }
}

/// Message box: sends `text` to the session as a bracketed paste, then Enter.
/// The text is cleaned by `paste_payload`; the terminal is the app terminal
/// the session's process runs in, found from a fresh registry read
/// (`send_target`), never one the UI names. After the paste and `gap`, the
/// target is checked again: the Enter is written only when the session is
/// still idle or busy (not waiting: Enter would answer its prompt) and still
/// runs in the same terminal (else Enter would run the text in the shell).
/// A failure after the paste is `send_not_submitted:<inner code>`: the text
/// then sits unsent in the terminal's input. An empty `text` only writes the
/// Enter: a message of images pasted into Claude's input (`paste_image`).
pub fn send_text(
    app: &AppState,
    terms: &dyn Terminals,
    session_id: &str,
    text: &str,
    gap: Duration,
) -> Result<(), String> {
    let payload = if text.is_empty() { None } else { Some(crate::pty::paste_payload(text).map_err(String::from)?) };
    let shell = app.send_target(session_id)?;
    let id = terms.id_for_pid(shell).ok_or(errors::SEND_NOT_EMBEDDED)?;
    if let Some(payload) = payload {
        terms.write(id, &payload)?;
        std::thread::sleep(gap);
    }
    let submit = || {
        if app.send_target(session_id)? != shell || terms.id_for_pid(shell) != Some(id) {
            return Err(errors::SEND_NOT_EMBEDDED.to_string());
        }
        terms.write(id, "\r")
    };
    submit().map_err(|e| errors::with(errors::SEND_NOT_SUBMITTED, e))
}

/// The key Claude Code pastes the clipboard's image with: Alt+V on Windows,
/// Ctrl+V elsewhere.
#[cfg(windows)]
const IMAGE_PASTE_KEY: &str = "\x1bv";
#[cfg(not(windows))]
const IMAGE_PASTE_KEY: &str = "\x16";

/// Message box: an image was pasted. Claude Code reads images from the system
/// clipboard itself, so its paste key goes to the session's app terminal
/// (checked as in `send_text`); it puts `[Image #n]` into its input, which
/// the next message sends along.
pub fn paste_image(app: &AppState, terms: &dyn Terminals, session_id: &str) -> Result<(), String> {
    input_key(app, terms, session_id, IMAGE_PASTE_KEY)
}

/// Farthest place in Claude's input line `remove_image` walks to.
const MAX_INPUT_AT: u32 = 4096;

/// Message box: one image waiting in Claude's input is dropped. `at` is
/// where its `[Image #n]` tag ends on the input's first line (characters
/// from the line's start): Home, `at` times Right, then one Backspace, which
/// removes a whole image tag in Claude Code, and End, so text sent next goes
/// after the images left, not between them.
pub fn remove_image(app: &AppState, terms: &dyn Terminals, session_id: &str, at: u32) -> Result<(), String> {
    if at > MAX_INPUT_AT {
        return Err(errors::SEND_TOO_LARGE.into());
    }
    input_key(app, terms, session_id, &format!("\x1b[H{}\x7f\x1b[F", "\x1b[C".repeat(at as usize)))
}

/// One key to the session's app terminal, checked as in `send_text`.
fn input_key(app: &AppState, terms: &dyn Terminals, session_id: &str, key: &str) -> Result<(), String> {
    let shell = app.send_target(session_id)?;
    let id = terms.id_for_pid(shell).ok_or(errors::SEND_NOT_EMBEDDED)?;
    terms.write(id, key)
}

#[tauri::command(async)]
pub fn paste_image_to_session(app: tauri::AppHandle, session_id: String) -> Result<(), String> {
    use tauri::Manager;
    paste_image(&app.state::<AppState>(), app.state::<PtyManager>().inner(), &session_id)
}

#[tauri::command(async)]
pub fn remove_session_image(app: tauri::AppHandle, session_id: String, at: u32) -> Result<(), String> {
    use tauri::Manager;
    remove_image(&app.state::<AppState>(), app.state::<PtyManager>().inner(), &session_id, at)
}


/// `send_text` on the blocking pool (it sleeps between the two writes).
/// Only the id and the text come from the UI.
#[tauri::command]
pub async fn send_to_session(app: tauri::AppHandle, session_id: String, text: String) -> Result<(), String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        send_text(&app.state::<AppState>(), app.state::<PtyManager>().inner(), &session_id, &text, SUBMIT_DELAY)
    })
    .await
    .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

/// Remote Control mark: opens `https://claude.ai/code/<bridge id>` in the
/// system browser. Only the session id comes from the UI; the bridge id is
/// read from the registry and checked by `is_bridge_id`.
#[tauri::command(async)]
pub fn open_remote_control(app: tauri::State<'_, AppState>, session_id: String) -> Result<(), String> {
    let url = app.remote_url(&session_id)?;
    crate::platform::open_url(&url).map_err(|e| errors::with(errors::URL_OPEN_FAILED, e))
}

#[tauri::command(async)]
pub fn pty_resize(
    state: tauri::State<'_, PtyManager>,
    id: u32,
    cols: u16,
    rows: u16,
) -> Result<(), String> {
    state.resize(id, cols, rows)
}

#[tauri::command(async)]
pub fn pty_kill(state: tauri::State<'_, PtyManager>, id: u32) -> Result<(), String> {
    state.kill(id)
}

#[tauri::command(async)]
pub fn pty_list(state: tauri::State<'_, PtyManager>) -> Vec<PtyInfo> {
    state.list()
}

/// Shell ids (settings `shell`) installed on this machine, `auto` first.
#[tauri::command(async)]
pub fn list_shells() -> Vec<String> {
    crate::shell::installed()
}

/// Whether butaglyph is installed, its version and its presets (runs
/// `buta`, so on the blocking pool).
#[tauri::command(async)]
pub fn butaglyph_info() -> crate::butaglyph::Info {
    crate::butaglyph::info()
}

/// Two sample prompts (ANSI) drawn by buta with `preset` ("" = the user's
/// own config). The name is validated before anything runs.
#[tauri::command(async)]
pub fn butaglyph_preview(preset: String) -> Result<Vec<String>, String> {
    crate::butaglyph::preview(&preset)
}

/// Opens butaglyph's own config editor (`buta config`) in the browser.
#[tauri::command(async)]
pub fn open_butaglyph_editor() -> Result<(), String> {
    crate::butaglyph::open_editor()
}

/// Opens a terminal outside the app in the home folder. Takes nothing from
/// the UI: program and arguments are fixed. Windows: a new PowerShell tab in
/// Windows Terminal (see `wt.rs`); Unix: the user's terminal emulator.
#[tauri::command(async)]
pub fn open_system_terminal() -> Result<(), String> {
    #[cfg(windows)]
    return crate::wt::open();
    #[cfg(unix)]
    return crate::platform::open_external_terminal();
}

/// The system terminal (Windows Terminal; on Linux the user's emulator)
/// opened in a known session's folder, checked like `open_folder`.
#[tauri::command(async)]
pub fn open_system_terminal_in(app: tauri::State<'_, AppState>, cwd: String) -> Result<(), String> {
    let dir = app.terminal_dir(&cwd)?;
    #[cfg(windows)]
    return crate::wt::open_in(&dir);
    #[cfg(unix)]
    return crate::platform::open_external_terminal_at(Some(&dir));
}

/// "Delete conversation" of a closed session: its files go to the recycle
/// bin (see `AppState::delete_session_with`). Only the id comes from the UI.
#[tauri::command]
pub async fn delete_session(app: tauri::AppHandle, session_id: String) -> Result<(), String> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || {
        let resuming = app.state::<PtyManager>().check_resume_terminal(&session_id).is_err();
        app.state::<AppState>().delete_session_with(&session_id, resuming, |paths| {
            trash::delete_all(paths).map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|e| errors::with(errors::TASK_FAILED, e))?
}

#[cfg(test)]
mod wt_command_tests {
    #[test]
    fn open_system_terminal_takes_no_arguments() {
        // Compile-time check: any parameter would change the fn type.
        let _f: fn() -> Result<(), String> = super::open_system_terminal;
    }
}

// ---- settings, notifications, tray ------------------------------------------

use crate::notifier::Notifier;
use crate::settings::{Settings, SettingsStore};

#[tauri::command(async)]
pub fn get_settings(store: tauri::State<'_, SettingsStore>) -> Settings {
    store.get()
}

/// Validated (unknown language refused), unknown keys ignored, missing keys
/// defaulted; `trayNoticeShown` from the UI is ignored. Returns what is stored.
#[tauri::command(async)]
pub fn set_settings(store: tauri::State<'_, SettingsStore>, settings: Settings) -> Result<Settings, String> {
    store.set_from_ui(settings)
}

/// The sessions the UI shows (the detail view's session, or the Claude
/// sessions in the visible terminal panes; at most two, empty for any other
/// view); their notifications are held back while the window is focused,
/// and the ones already shown are closed. Each id is validated; more than
/// two are refused.
#[tauri::command(async)]
pub fn set_focus_context(
    app: tauri::AppHandle,
    notifier: tauri::State<'_, Notifier>,
    session_ids: Vec<String>,
) -> Result<(), String> {
    notifier.set_focus(session_ids)?;
    crate::notifier::withdraw_shown(&app);
    Ok(())
}

/// Window close with "minimize to tray" on: hides the window (terminals and
/// monitoring keep running). Takes nothing from the UI.
#[tauri::command(async)]
pub fn hide_to_tray(app: tauri::AppHandle) -> Result<(), String> {
    crate::notifier::hide_to_tray(&app)
}

fn app_data(app: &tauri::AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    app.path().app_data_dir().map_err(|e| e.to_string())
}

/// Status line data for the per-terminal Claude bars.
#[tauri::command]
pub async fn claude_status(app: tauri::AppHandle) -> Result<crate::statusline::ClaudeStatus, String> {
    let data = app_data(&app)?;
    tauri::async_runtime::spawn_blocking(move || crate::statusline::status_now(&data)).await.map_err(|e| e.to_string())
}

/// "Show Claude usage limits": the status line bridge on or off.
#[tauri::command]
pub async fn set_usage_bridge(app: tauri::AppHandle, on: bool) -> Result<bool, String> {
    let data = app_data(&app)?;
    tauri::async_runtime::spawn_blocking(move || crate::statusline::set_bridge(&data, on))
        .await
        .map_err(|e| e.to_string())?
}

/// Whether the session folder has modified tracked files (`None`: unknown).
#[tauri::command]
pub async fn git_dirty(app: tauri::AppHandle, cwd: String) -> Option<bool> {
    use tauri::Manager;
    tauri::async_runtime::spawn_blocking(move || app.state::<AppState>().git_dirty(&cwd)).await.ok().flatten()
}
