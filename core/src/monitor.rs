//! Live monitor: registry + transcripts + agent trees -> UI snapshots.
use crate::host::HostKind;
use crate::agents::{AgentCache, AgentKind, AgentNode, AgentState, AgentTree};
use crate::locate::Locator;
use crate::model::{ChangedFile, ToolCall, Usage};
use crate::registry::{read_live_sessions, LiveSession, ProcessProbe, SessionStatus};
use crate::stats::SessionStats;
use crate::transcript::{ReadEvent, TranscriptReader};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// Consecutive ticks a session may be missing from the registry (file being
/// rewritten) while its process is alive before it is dropped.
const MAX_MISSED_TICKS: u8 = 2;
/// Minimum gap between transcript lookups for a session whose file was not found.
const LOOKUP_RETRY: Duration = Duration::from_secs(10);
/// Transcript bytes read per live session per refresh; a huge transcript fills
/// in over several ticks instead of delaying the first snapshot.
pub const PUMP_BUDGET: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCard {
    pub session_id: String,
    pub pid: u32,
    /// The app terminal's shell when the session runs in one (matched against
    /// the terminal's pid by the UI), otherwise the direct parent.
    pub parent_pid: Option<u32>,
    pub name: String,
    pub cwd: String,
    pub status: SessionStatus,
    pub waiting_for: Option<String>,
    pub model: Option<String>,
    pub context_pct: Option<f32>,
    pub cost_usd: f64,
    /// Main session plus its agents (same scope as `cost_usd`).
    pub tokens: Usage,
    pub agents_total: u32,
    pub agents_finished: u32,
    /// Finished calls among the main session's last <= 50 tool calls.
    pub tool_ok: u32,
    pub tool_err: u32,
    pub last_tool: Option<ToolCall>,
    pub started_at_ms: u64,
    pub last_activity_ms: u64,
    /// Transcript bytes read so far; 0 for a closed session. Changes with every
    /// appended line, also one older than the status time in
    /// `last_activity_ms` (Claude Code marks a turn idle before it writes the
    /// turn's last lines), so the conversation tab refreshes on it.
    pub transcript_bytes: u64,
    /// Permission mode last written to the transcript ("auto", "plan", …).
    pub permission_mode: Option<String>,
    /// Background tasks running (0 once the session was seen idle).
    pub background_shells: u32,
    /// Prompts typed while Claude was busy, still waiting (0 once seen idle).
    pub queued_messages: u32,
    /// Output tokens of the current turn.
    pub turn_output_tokens: u64,
    /// When the live session's status began; 0 when closed.
    pub status_since_ms: u64,
    pub git_branch: Option<String>,
    /// Where the Claude process runs (decides "Sekmeye git"); Other when closed.
    pub host_kind: HostKind,
    /// Registry kind interactive + entrypoint cli: the session can be moved into the app.
    pub movable: bool,
    /// Agents currently running (own + nested), same scope as the snapshot total.
    pub agents_running: u32,
    /// Remote Control is on (the registry carries a valid `bridgeSessionId`).
    pub remote_control: bool,
}

/// What a move into the app needs, taken from the live session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptSource {
    pub pid: u32,
    pub proc_start: u64,
    /// First recorded cwd of the transcript (resume folder).
    pub first_cwd: String,
    /// Name of the folder holding the transcript.
    pub project_dir: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptRefusal {
    NotLive,
    NotMovable,
    Busy,
    Waiting,
    AgentsRunning,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub sessions: Vec<SessionCard>,
    pub running_agents: u32,
    pub waiting_count: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionDetail {
    pub card: SessionCard,
    /// First recorded cwd of the transcript (resume binding); not sent to the UI.
    #[serde(skip)]
    pub first_cwd: Option<String>,
    pub tokens: Usage,
    pub tool_call_count: u64,
    pub tree: AgentTree,
    pub main_tool_calls: Vec<ToolCall>,
    /// Files changed by the session and its agents, most recent first.
    pub changed_files: Vec<ChangedFile>,
}

struct SessionState {
    reader: Option<TranscriptReader>,
    stats: SessionStats,
    agents: AgentCache,
    /// Agent tree from the last update (today-cost of live sessions).
    tree: AgentTree,
    /// When a failed transcript lookup last happened.
    last_lookup: Option<SystemTime>,
    /// Entries applied so far (incremental-read check in tests).
    #[cfg(test)]
    applied: usize,
}

impl SessionState {
    fn new() -> Self {
        Self {
            reader: None,
            stats: SessionStats::default(),
            agents: AgentCache::default(),
            tree: AgentTree::default(),
            last_lookup: None,
            #[cfg(test)]
            applied: 0,
        }
    }

    /// A live session seen idle has no background task running and no
    /// prompt queued: what the transcript still holds from up to its status
    /// time is cleared for good. Nothing from before its process started is
    /// still there either: an earlier process (one that died, then resumed)
    /// took its shells and queue with it.
    fn settle(&mut self, l: &LiveSession) {
        if l.started_at_ms > 0 {
            if let Some(t) = chrono::DateTime::from_timestamp_millis(l.started_at_ms as i64) {
                self.stats.settle_idle(t);
            }
        }
        if l.status != SessionStatus::Idle {
            return;
        }
        if let Some(t) = chrono::DateTime::from_timestamp_millis(l.status_updated_at_ms as i64) {
            self.stats.settle_idle(t);
        }
    }

    /// Transcript bytes read so far (0 before the transcript is found).
    fn transcript_bytes(&self) -> u64 {
        self.reader.as_ref().map_or(0, TranscriptReader::offset)
    }

    /// Reads newly appended transcript lines into `stats`.
    fn pump(&mut self, budget: u64) {
        let Some(reader) = self.reader.as_mut() else { return };
        let stats = &mut self.stats;
        #[cfg(test)]
        let applied = &mut self.applied;
        let _ = reader.read_each_limited(budget, |ev| match ev {
            ReadEvent::Reset => *stats = SessionStats::default(),
            ReadEvent::Entry(e) => {
                #[cfg(test)]
                {
                    *applied += 1;
                }
                stats.apply(&e);
            }
        });
    }
}

pub struct Monitor {
    claude_dir: PathBuf,
    locator: Locator,
    states: HashMap<String, SessionState>,
    pump_budget: u64,
    /// Sessions of the previous tick with their consecutive missed ticks.
    last_live: HashMap<String, (LiveSession, u8)>,
}

fn dt_ms(t: Option<chrono::DateTime<chrono::Utc>>) -> Option<u64> {
    t.map(|t| t.timestamp_millis().max(0) as u64)
}

/// Cost of all agent nodes (workflow/phase groups carry no cost of their own).
fn agent_cost(nodes: &[AgentNode]) -> f64 {
    nodes
        .iter()
        .map(|n| {
            let own = if n.kind == AgentKind::Agent { n.stats.cost_usd } else { 0.0 };
            own + agent_cost(&n.children)
        })
        .sum()
}

/// Token usage of all agent nodes.
fn agent_tokens(nodes: &[AgentNode], out: &mut Usage) {
    for n in nodes {
        if n.kind == AgentKind::Agent {
            out.add(&n.stats.tokens);
        }
        agent_tokens(&n.children, out);
    }
}

/// Changed files of the main transcript and every agent, merged by path,
/// most recently changed first.
fn changed_files(stats: &SessionStats, tree: &AgentTree) -> Vec<ChangedFile> {
    fn add(into: &mut HashMap<String, ChangedFile>, from: &SessionStats) {
        for f in from.changed_files.values() {
            into.entry(f.path.clone())
                .and_modify(|e| {
                    e.edits = e.edits.saturating_add(f.edits);
                    e.last_at = e.last_at.max(f.last_at);
                })
                .or_insert_with(|| f.clone());
        }
    }
    fn walk(into: &mut HashMap<String, ChangedFile>, nodes: &[AgentNode]) {
        for n in nodes {
            add(into, &n.stats);
            walk(into, &n.children);
        }
    }
    let mut all = HashMap::new();
    add(&mut all, stats);
    walk(&mut all, &tree.roots);
    let mut v: Vec<ChangedFile> = all.into_values().collect();
    v.sort_by(|a, b| b.last_at.cmp(&a.last_at).then_with(|| a.path.cmp(&b.path)));
    v
}

fn running_agents(nodes: &[AgentNode]) -> u32 {
    nodes
        .iter()
        .map(|n| {
            let own = (n.kind == AgentKind::Agent && n.state == AgentState::Running) as u32;
            own + running_agents(&n.children)
        })
        .sum()
}

/// An agent without a `finished` marker whose transcript changed within this
/// window may still be running as far as a move into the app is concerned
/// (stricter than the display's `RUNNING_WINDOW`: a long tool call writes
/// nothing for minutes).
pub const ADOPT_AGENT_WINDOW: Duration = Duration::from_secs(15 * 60);

/// Whether any agent may still be running, for the kill decision only:
/// shown as running, or not marked finished and changed within
/// `ADOPT_AGENT_WINDOW` (a future mtime counts as recent).
fn agent_may_run(nodes: &[AgentNode], now: SystemTime) -> bool {
    nodes.iter().any(|n| {
        let own = n.kind == AgentKind::Agent
            && (n.state == AgentState::Running
                || n.unfinished_mtime
                    .is_some_and(|mt| now.duration_since(mt).map_or(true, |d| d <= ADOPT_AGENT_WINDOW)));
        own || agent_may_run(&n.children, now)
    })
}

fn status_rank(s: &SessionStatus) -> u8 {
    match s {
        SessionStatus::Waiting => 0,
        SessionStatus::Busy => 1,
        SessionStatus::Idle => 2,
        SessionStatus::Other(_) => 3,
    }
}

fn cwd_name(cwd: &str) -> String {
    cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

fn make_card(
    session_id: &str,
    live: Option<&LiveSession>,
    parent_pid: Option<u32>,
    host_kind: HostKind,
    stats: &SessionStats,
    transcript_bytes: u64,
    tree: &AgentTree,
) -> SessionCard {
    let cwd = live
        .map(|l| l.cwd.clone())
        .filter(|c| !c.is_empty())
        .or_else(|| stats.cwd.clone())
        .unwrap_or_default();
    let name = live
        .and_then(|l| l.name.clone())
        .filter(|n| !n.is_empty())
        .or_else(|| stats.title.clone())
        .unwrap_or_else(|| cwd_name(&cwd));
    let (tool_ok, tool_err) = stats.tool_outcomes();
    let mut tokens = stats.tokens;
    agent_tokens(&tree.roots, &mut tokens);
    SessionCard {
        session_id: session_id.to_string(),
        pid: live.map_or(0, |l| l.pid),
        parent_pid,
        name,
        cwd,
        status: live.map_or(SessionStatus::Idle, |l| l.status.clone()),
        waiting_for: live.and_then(|l| l.waiting_for.clone()),
        model: stats.model.clone(),
        context_pct: stats.context_pct(),
        cost_usd: stats.cost_usd + agent_cost(&tree.roots),
        tokens,
        agents_total: tree.total,
        agents_finished: tree.finished,
        tool_ok,
        tool_err,
        last_tool: stats.tool_calls.back().cloned(),
        started_at_ms: live.map(|l| l.started_at_ms).or_else(|| dt_ms(stats.first_at)).unwrap_or(0),
        last_activity_ms: live
            .map_or(0, |l| l.status_updated_at_ms)
            .max(dt_ms(stats.last_at).unwrap_or(0)),
        transcript_bytes,
        // Live state only: a closed session runs and queues nothing.
        permission_mode: live.and(stats.permission_mode.clone()),
        background_shells: if live.is_some() { stats.background_shells() } else { 0 },
        queued_messages: if live.is_some() { stats.queued_messages() } else { 0 },
        turn_output_tokens: if live.is_some() { stats.turn_output_tokens } else { 0 },
        status_since_ms: live.map_or(0, |l| l.status_updated_at_ms),
        git_branch: stats.git_branch.clone(),
        host_kind,
        movable: live.is_some_and(|l| l.movable),
        agents_running: running_agents(&tree.roots),
        remote_control: live.is_some_and(|l| l.bridge_session_id.is_some()),
    }
}

impl Monitor {
    pub fn new(claude_dir: PathBuf) -> Self {
        let locator = Locator::new(claude_dir.join("projects"));
        Self { claude_dir, locator, states: HashMap::new(), pump_budget: PUMP_BUDGET, last_live: HashMap::new() }
    }

    /// Finds the transcript for a live session (misses retried at most every
    /// `LOOKUP_RETRY`), pumps new lines and returns the session's agent tree.
    fn update_live(&mut self, id: &str, now: SystemTime) -> AgentTree {
        let st = self.states.entry(id.to_string()).or_insert_with(SessionState::new);
        if st.reader.is_none() {
            let due = st
                .last_lookup
                .is_none_or(|t| now.duration_since(t).map_or(true, |d| d >= LOOKUP_RETRY));
            if due {
                match self.locator.transcript(id) {
                    Some(p) => st.reader = Some(TranscriptReader::new(p)),
                    None => st.last_lookup = Some(now),
                }
            }
        }
        st.pump(self.pump_budget);
        if st.reader.is_none() {
            return AgentTree::default();
        }
        let tree = match self.locator.subagents_dir(id) {
            Some(dir) => st.agents.build(&dir, true, now),
            None => AgentTree::default(),
        };
        st.tree = tree.clone();
        tree
    }

    /// Cost on `day` of the sessions live at the last refresh (main transcript
    /// plus agents), and their ids. History excludes these ids, so the two sums
    /// never overlap.
    pub fn live_cost_on(&self, day: chrono::NaiveDate) -> (f64, HashSet<String>) {
        fn agents_on(nodes: &[AgentNode], day: chrono::NaiveDate) -> f64 {
            nodes
                .iter()
                .map(|n| {
                    let own = if n.kind == AgentKind::Agent {
                        n.stats.cost_by_day.get(&day).copied().unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    own + agents_on(&n.children, day)
                })
                .sum()
        }
        let mut total = 0.0;
        for st in self.states.values() {
            total += st.stats.cost_by_day.get(&day).copied().unwrap_or(0.0);
            total += agents_on(&st.tree.roots, day);
        }
        (total, self.states.keys().cloned().collect())
    }

    /// Cost per local day of each session live at the last refresh (main
    /// transcript plus agents), by session id. The Geçmiş charts add these to
    /// the closed sessions' rows (which exclude live ids).
    pub fn live_cost_by_day(&self) -> HashMap<String, BTreeMap<chrono::NaiveDate, f64>> {
        fn add_agents(nodes: &[AgentNode], out: &mut BTreeMap<chrono::NaiveDate, f64>) {
            for n in nodes {
                if n.kind == AgentKind::Agent {
                    for (d, c) in &n.stats.cost_by_day {
                        *out.entry(*d).or_insert(0.0) += c;
                    }
                }
                add_agents(&n.children, out);
            }
        }
        self.states
            .iter()
            .map(|(id, st)| {
                let mut by_day = st.stats.cost_by_day.clone();
                add_agents(&st.tree.roots, &mut by_day);
                (id.clone(), by_day)
            })
            .collect()
    }

    /// Tokens per local day of each session live at the last refresh (main
    /// transcript plus agents), by session id; the token twin of `live_cost_by_day`.
    pub fn live_tokens_by_day(&self) -> HashMap<String, BTreeMap<chrono::NaiveDate, u64>> {
        fn add_agents(nodes: &[AgentNode], out: &mut BTreeMap<chrono::NaiveDate, u64>) {
            for n in nodes {
                if n.kind == AgentKind::Agent {
                    for (d, t) in &n.stats.tokens_by_day {
                        let e = out.entry(*d).or_insert(0);
                        *e = e.saturating_add(*t);
                    }
                }
                add_agents(&n.children, out);
            }
        }
        self.states
            .iter()
            .map(|(id, st)| {
                let mut by_day = st.stats.tokens_by_day.clone();
                add_agents(&st.tree.roots, &mut by_day);
                (id.clone(), by_day)
            })
            .collect()
    }

    pub fn refresh(&mut self, probe: &dyn ProcessProbe, now: SystemTime) -> Snapshot {
        let mut live = read_live_sessions(&self.claude_dir.join("sessions"), probe);
        let mut next: HashMap<String, (LiveSession, u8)> =
            live.iter().map(|l| (l.session_id.clone(), (l.clone(), 0))).collect();
        for (sid, (l, missed)) in &self.last_live {
            if next.contains_key(sid) {
                continue;
            }
            let missed = missed + 1;
            if missed <= MAX_MISSED_TICKS && probe.start_filetime(l.pid) == Some(l.proc_start) {
                live.push(l.clone());
                next.insert(sid.clone(), (l.clone(), missed));
            }
        }
        self.last_live = next;
        let ids: HashSet<&str> = live.iter().map(|l| l.session_id.as_str()).collect();
        self.states.retain(|k, _| ids.contains(k.as_str()));

        let mut cards = Vec::new();
        let (mut running, mut waiting) = (0u32, 0u32);
        for l in &live {
            let tree = self.update_live(&l.session_id, now);
            running += running_agents(&tree.roots);
            if l.status == SessionStatus::Waiting {
                waiting += 1;
            }
            let st = self.states.get_mut(&l.session_id).expect("update_live made it");
            st.settle(l);
            let st = &*st;
            cards.push(make_card(&l.session_id, Some(l), probe.terminal_pid(l.pid).or_else(|| probe.parent_pid(l.pid)), probe.host_kind(l.pid), &st.stats, st.transcript_bytes(), &tree));
        }
        cards.sort_by(|a, b| {
            status_rank(&a.status)
                .cmp(&status_rank(&b.status))
                .then(b.last_activity_ms.cmp(&a.last_activity_ms))
        });
        Snapshot { sessions: cards, running_agents: running, waiting_count: waiting }
    }

    pub fn detail(
        &mut self,
        session_id: &str,
        probe: &dyn ProcessProbe,
        now: SystemTime,
    ) -> Option<SessionDetail> {
        match self.live_detail(session_id, probe, now) {
            Some(d) => Some(d),
            None => self.closed_job(session_id)?.run(session_id, now),
        }
    }

    /// Checks that a live session can be moved into the app and returns what the
    /// move needs. Reads the registry fresh; idle means status idle and no agent
    /// that may still run (see `agent_may_run`).
    pub fn adopt_check(
        &mut self,
        session_id: &str,
        probe: &dyn ProcessProbe,
        now: SystemTime,
    ) -> Result<AdoptSource, AdoptRefusal> {
        let l = read_live_sessions(&self.claude_dir.join("sessions"), probe)
            .into_iter()
            .find(|l| l.session_id == session_id)
            .ok_or(AdoptRefusal::NotLive)?;
        if !l.movable {
            return Err(AdoptRefusal::NotMovable);
        }
        match l.status {
            SessionStatus::Idle => {}
            SessionStatus::Waiting => return Err(AdoptRefusal::Waiting),
            SessionStatus::Busy | SessionStatus::Other(_) => return Err(AdoptRefusal::Busy),
        }
        let tree = self.update_live(session_id, now);
        if agent_may_run(&tree.roots, now) {
            return Err(AdoptRefusal::AgentsRunning);
        }
        let project_dir = self.locator.transcript(session_id).and_then(|p| crate::history::project_dir_of(&p));
        let first_cwd = project_dir
            .as_deref()
            .and_then(|d| self.states[session_id].stats.resume_cwd(d))
            .filter(|c| !c.is_empty());
        match (first_cwd, project_dir) {
            (Some(first_cwd), Some(project_dir)) => {
                Ok(AdoptSource { pid: l.pid, proc_start: l.proc_start, first_cwd, project_dir })
            }
            _ => Err(AdoptRefusal::NotLive),
        }
    }

    /// Skills a live session listed, by name; empty for a session the last
    /// refresh did not see live.
    pub fn session_skills(&self, id: &str) -> Vec<crate::transcript::Skill> {
        self.states.get(id).map(|st| st.stats.skills()).unwrap_or_default()
    }

    /// The live registry entry of `id`, read fresh (never the cached snapshot).
    pub fn live_session(&self, id: &str, probe: &dyn ProcessProbe) -> Option<LiveSession> {
        read_live_sessions(&self.claude_dir.join("sessions"), probe).into_iter().find(|l| l.session_id == id)
    }

    /// Detail of a live session (cheap: incremental state). `None` if not live.
    pub fn live_detail(
        &mut self,
        session_id: &str,
        probe: &dyn ProcessProbe,
        now: SystemTime,
    ) -> Option<SessionDetail> {
        let l = read_live_sessions(&self.claude_dir.join("sessions"), probe)
            .into_iter()
            .find(|l| l.session_id == session_id)?;
        let tree = self.update_live(session_id, now);
        let st = self.states.get_mut(session_id).expect("update_live made it");
        st.settle(&l);
        let st = &*st;
        let stats = &st.stats;
        Some(SessionDetail {
            card: make_card(session_id, Some(&l), probe.terminal_pid(l.pid).or_else(|| probe.parent_pid(l.pid)), probe.host_kind(l.pid), stats, st.transcript_bytes(), &tree),
            first_cwd: stats.first_cwd.clone(),
            tokens: stats.tokens,
            tool_call_count: stats.tool_call_count,
            main_tool_calls: stats.tool_calls.iter().cloned().collect(),
            changed_files: changed_files(stats, &tree),
            tree,
        })
    }

    /// Detail of a session that the last snapshot listed as live (`card` is its
    /// snapshot card) when the registry cannot be read right now, e.g. while
    /// Claude Code rewrites its file. Built from the state the snapshot keeps,
    /// so a live session is never shown as closed or empty because of one miss.
    pub fn known_detail(&self, card: &SessionCard) -> SessionDetail {
        match self.states.get(&card.session_id) {
            Some(st) => SessionDetail {
                card: card.clone(),
                first_cwd: st.stats.first_cwd.clone(),
                tokens: st.stats.tokens,
                tool_call_count: st.stats.tool_call_count,
                main_tool_calls: st.stats.tool_calls.iter().cloned().collect(),
                changed_files: changed_files(&st.stats, &st.tree),
                tree: st.tree.clone(),
            },
            None => SessionDetail {
                card: card.clone(),
                first_cwd: None,
                tokens: Usage::default(),
                tool_call_count: 0,
                main_tool_calls: Vec::new(),
                changed_files: Vec::new(),
                tree: AgentTree::default(),
            },
        }
    }

    /// Locates a closed session's files; the expensive streaming is done by
    /// `ClosedJob::run`, which needs no access to the monitor (no lock held).
    pub fn closed_job(&mut self, session_id: &str) -> Option<ClosedJob> {
        let path = self.locator.transcript(session_id)?;
        let subagents_dir = self.locator.subagents_dir(session_id);
        Some(ClosedJob { path, subagents_dir })
    }
}

/// Everything needed to build a closed session's detail without the monitor.
pub struct ClosedJob {
    path: PathBuf,
    subagents_dir: Option<PathBuf>,
}

/// Identity of a closed transcript's content: (path, length, mtime in ms).
pub type ClosedKey = (PathBuf, u64, u64);

impl ClosedJob {
    /// Cache key for the detail this job would build; `None` if the file is gone.
    pub fn key(&self) -> Option<ClosedKey> {
        let md = std::fs::metadata(&self.path).ok()?;
        let m = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        Some((self.path.clone(), md.len(), m))
    }

    pub fn run(self, session_id: &str, now: SystemTime) -> Option<SessionDetail> {
        let project_dir = crate::history::project_dir_of(&self.path);
        let mut reader = TranscriptReader::new(self.path);
        let mut stats = SessionStats::default();
        reader
            .read_each(|ev| match ev {
                ReadEvent::Reset => stats = SessionStats::default(),
                ReadEvent::Entry(e) => stats.apply(&e),
            })
            .ok()?;
        let tree = match self.subagents_dir {
            Some(dir) => AgentCache::default().build(&dir, false, now),
            None => AgentTree::default(),
        };
        Some(SessionDetail {
            card: make_card(session_id, None, None, HostKind::Other, &stats, 0, &tree),
            first_cwd: project_dir.and_then(|d| stats.resume_cwd(&d)),
            tokens: stats.tokens,
            tool_call_count: stats.tool_call_count,
            main_tool_calls: stats.tool_calls.iter().cloned().collect(),
            changed_files: changed_files(&stats, &tree),
            tree,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::UNIX_EPOCH;

    struct FakeProbe;
    impl ProcessProbe for FakeProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            Some(1000 + pid as u64)
        }
        fn parent_pid(&self, pid: u32) -> Option<u32> {
            Some(pid + 1)
        }
    }

    const NOW_S: u64 = 1_800_000_000;
    fn now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(NOW_S)
    }
    fn id(n: u32) -> String {
        format!("00000000-0000-4000-8000-{n:012x}")
    }

    struct Env {
        dir: tempfile::TempDir,
    }
    impl Env {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            fs::create_dir_all(dir.path().join("sessions")).unwrap();
            fs::create_dir_all(dir.path().join("projects").join("proj-a")).unwrap();
            Env { dir }
        }
        fn reg(&self, pid: u32, sid: &str, status: &str, updated: u64, name: Option<&str>) {
            let name = name.map(|n| format!(r#","name":"{n}""#)).unwrap_or_default();
            let j = format!(
                r#"{{"pid":{pid},"sessionId":"{sid}","cwd":"C:\\work\\demo","startedAt":1000,"procStart":"{}","status":"{status}","statusUpdatedAt":{updated}{name}}}"#,
                1000 + pid as u64
            );
            fs::write(self.dir.path().join("sessions").join(format!("{pid}.json")), j).unwrap();
        }
        fn reg_with(&self, pid: u32, sid: &str, status: &str, extra: &str) {
            let j = format!(
                r#"{{"pid":{pid},"sessionId":"{sid}","cwd":"C:\\work\\demo","startedAt":1000,"procStart":"{}","status":"{status}","statusUpdatedAt":10{extra}}}"#,
                1000 + pid as u64
            );
            fs::write(self.dir.path().join("sessions").join(format!("{pid}.json")), j).unwrap();
        }
        fn transcript(&self, sid: &str) -> PathBuf {
            self.dir.path().join("projects").join("proj-a").join(format!("{sid}.jsonl"))
        }
        fn append(&self, path: &PathBuf, line: &str) {
            let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            writeln!(f, "{line}").unwrap();
        }
        fn mon(&self) -> Monitor {
            Monitor::new(self.dir.path().to_path_buf())
        }
    }

    fn asst(mid: &str, out: u64, ts: &str) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","cwd":"C:\\work\\demo","gitBranch":"main","message":{{"id":"{mid}","model":"claude-sonnet-5-5","usage":{{"input_tokens":10,"output_tokens":{out}}},"content":[]}}}}"#
        )
    }

    struct DeadProbe;
    impl ProcessProbe for DeadProbe {
        fn start_filetime(&self, _pid: u32) -> Option<u64> {
            None
        }
        fn parent_pid(&self, _pid: u32) -> Option<u32> {
            None
        }
    }

    fn miss(e: &Env, pid: u32) {
        fs::write(e.dir.path().join("sessions").join(format!("{pid}.json")), "{ half-writ").unwrap();
    }

    #[test]
    fn transient_registry_miss_keeps_session() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, Some("demo"));
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        miss(&e, 1);
        let snap = m.refresh(&FakeProbe, now());
        assert_eq!(snap.sessions.len(), 1, "kept through a miss");
        assert_eq!(snap.sessions[0].name, "demo");
        assert_eq!(snap.sessions[0].pid, 1);
        assert_eq!(m.states[&sid].stats.tokens.output, 5, "state kept");
        let applied = m.states[&sid].applied;
        let snap = m.refresh(&FakeProbe, now());
        assert_eq!(snap.sessions.len(), 1, "kept through the second miss");
        assert_eq!(m.states[&sid].applied, applied, "not re-read from scratch");
        // reappearing resets the miss counter
        e.reg(1, &sid, "busy", 11, Some("demo"));
        m.refresh(&FakeProbe, now());
        miss(&e, 1);
        m.refresh(&FakeProbe, now());
        assert_eq!(m.refresh(&FakeProbe, now()).sessions.len(), 1);
    }

    #[test]
    fn dead_process_drops_immediately() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        miss(&e, 1);
        let snap = m.refresh(&DeadProbe, now());
        assert!(snap.sessions.is_empty());
        assert!(!m.states.contains_key(&sid));
    }

    #[test]
    fn third_consecutive_miss_drops() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        miss(&e, 1);
        assert_eq!(m.refresh(&FakeProbe, now()).sessions.len(), 1);
        assert_eq!(m.refresh(&FakeProbe, now()).sessions.len(), 1);
        assert!(m.refresh(&FakeProbe, now()).sessions.is_empty());
        assert!(!m.states.contains_key(&sid));
    }

    #[test]
    fn snapshot_lists_only_live_sessions() {
        let e = Env::new();
        e.reg(1, &id(1), "idle", 10, None);
        // pid 2 file exists but procStart mismatches -> not live
        fs::write(
            e.dir.path().join("sessions/2.json"),
            format!(r#"{{"pid":2,"sessionId":"{}","cwd":"x","procStart":"5","status":"busy"}}"#, id(2)),
        )
        .unwrap();
        e.append(&e.transcript(&id(2)), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let snap = e.mon().refresh(&FakeProbe, now());
        assert_eq!(snap.sessions.len(), 1);
        assert_eq!(snap.sessions[0].session_id, id(1));
        assert_eq!(snap.sessions[0].parent_pid, Some(2));
        assert_eq!(snap.sessions[0].host_kind, HostKind::Other, "default probe knows no host");
    }

    /// Claude behind a launcher in an app terminal: direct parent 50, terminal shell 40.
    struct LauncherProbe;
    impl ProcessProbe for LauncherProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            Some(1000 + pid as u64)
        }
        fn parent_pid(&self, _pid: u32) -> Option<u32> {
            Some(50)
        }
        fn host_kind(&self, _pid: u32) -> HostKind {
            HostKind::Embedded
        }
        fn terminal_pid(&self, _pid: u32) -> Option<u32> {
            Some(40)
        }
    }

    #[test]
    fn card_parent_pid_is_the_app_terminal_shell_when_a_launcher_sits_between() {
        let e = Env::new();
        e.reg(1, &id(1), "idle", 10, None);
        let mut m = e.mon();
        assert_eq!(m.refresh(&LauncherProbe, now()).sessions[0].parent_pid, Some(40));
        assert_eq!(m.live_detail(&id(1), &LauncherProbe, now()).unwrap().card.parent_pid, Some(40));
    }

    struct WtProbe;
    impl ProcessProbe for WtProbe {
        fn start_filetime(&self, pid: u32) -> Option<u64> {
            Some(1000 + pid as u64)
        }
        fn parent_pid(&self, pid: u32) -> Option<u32> {
            Some(pid + 1)
        }
        fn host_kind(&self, pid: u32) -> HostKind {
            if pid == 1 { HostKind::WindowsTerminal } else { HostKind::Embedded }
        }
    }

    #[test]
    fn cards_carry_the_probe_host_kind_live_only() {
        let e = Env::new();
        e.reg(1, &id(1), "idle", 10, None);
        e.reg(2, &id(2), "idle", 5, None);
        let mut m = e.mon();
        let snap = m.refresh(&WtProbe, now());
        let kind = |sid: &str| snap.sessions.iter().find(|c| c.session_id == sid).unwrap().host_kind;
        assert_eq!(kind(&id(1)), HostKind::WindowsTerminal);
        assert_eq!(kind(&id(2)), HostKind::Embedded);
        assert_eq!(m.live_detail(&id(1), &WtProbe, now()).unwrap().card.host_kind, HostKind::WindowsTerminal);
        let v = serde_json::to_value(&snap.sessions[0]).unwrap();
        assert!(v.get("hostKind").is_some());
        // closed sessions are never reachable
        e.append(&e.transcript(&id(9)), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        assert_eq!(e.mon().detail(&id(9), &WtProbe, now()).unwrap().card.host_kind, HostKind::Other);
    }

    #[test]
    fn sorted_waiting_then_busy_then_idle_then_recent() {
        let e = Env::new();
        e.reg(1, &id(1), "idle", 100, None);
        e.reg(2, &id(2), "busy", 50, None);
        e.reg(3, &id(3), "waiting", 10, None);
        e.reg(4, &id(4), "idle", 200, None);
        e.reg(5, &id(5), "weird", 999, None);
        e.reg(6, &id(6), "busy", 60, None);
        let snap = e.mon().refresh(&FakeProbe, now());
        let order: Vec<_> = snap.sessions.iter().map(|c| c.pid).collect();
        assert_eq!(order, vec![3, 6, 2, 4, 1, 5]);
        assert_eq!(snap.waiting_count, 1);
    }

    #[test]
    fn refresh_is_incremental() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        let t = e.transcript(&sid);
        e.append(&t, &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        let first = m.states[&sid].applied;
        assert!(first > 0);
        m.refresh(&FakeProbe, now());
        assert_eq!(m.states[&sid].applied, first, "nothing new -> nothing re-read");
        e.append(&t, &asst("m2", 7, "2026-11-02T07:00:05Z"));
        m.refresh(&FakeProbe, now());
        let after = m.states[&sid].applied;
        assert_eq!(after - first, 2, "only the new line (assistant + meta) is read");
        assert_eq!(m.states[&sid].stats.tokens.output, 12);
    }

    /// Claude Code marks the session idle before it appends the turn's last
    /// lines, whose timestamps are older than that status: the activity time
    /// stays, but the card still changes as the transcript grows.
    #[test]
    fn card_transcript_bytes_grow_with_lines_older_than_the_status() {
        let e = Env::new();
        let sid = id(1);
        let t = e.transcript(&sid);
        e.append(&t, &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let status_ms = 1_793_602_810_000; // 2026-11-02T07:00:10Z
        e.reg(1, &sid, "idle", status_ms, None);
        let mut m = e.mon();
        let before = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!(before.last_activity_ms, status_ms);
        assert_eq!(before.transcript_bytes, fs::metadata(&t).unwrap().len());
        e.append(&t, &asst("m2", 7, "2026-11-02T07:00:05Z"));
        let after = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!(after.last_activity_ms, status_ms, "older line: activity time unchanged");
        assert_eq!(after.transcript_bytes, fs::metadata(&t).unwrap().len(), "grown by the new line");
        assert!(after.transcript_bytes > before.transcript_bytes);
        let v = serde_json::to_value(&after).unwrap();
        assert!(v.get("transcriptBytes").is_some());
    }

    #[test]
    fn card_status_fields_and_idle_clears_shells_and_queue() {
        let e = Env::new();
        let sid = id(1);
        let t = e.transcript(&sid);
        e.append(&t, r#"{"type":"permission-mode","permissionMode":"auto","sessionId":"s"}"#);
        e.append(&t, r#"{"type":"user","timestamp":"2026-11-02T07:00:01Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"Command running in background with ID: b1."}]}}"#);
        e.append(&t, r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-11-02T07:00:02Z","content":"hi"}"#);
        e.reg(1, &sid, "busy", 1_793_602_803_000, None); // 07:00:03Z
        let mut m = e.mon();
        let c = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!(
            (c.permission_mode.as_deref(), c.background_shells, c.queued_messages, c.status_since_ms),
            (Some("auto"), 1, 1, 1_793_602_803_000)
        );
        e.reg(1, &sid, "idle", 1_793_602_810_000, None); // 07:00:10Z
        let c = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!((c.background_shells, c.queued_messages), (0, 0));
        e.reg(1, &sid, "busy", 1_793_602_820_000, None);
        let c = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!((c.background_shells, c.queued_messages), (0, 0), "cleared for good");
        let v = serde_json::to_value(&c).unwrap();
        for k in ["permissionMode", "backgroundShells", "queuedMessages", "turnOutputTokens", "statusSinceMs"] {
            assert!(v.get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn a_shell_written_before_idle_but_read_after_it_is_not_counted() {
        let e = Env::new();
        let sid = id(1);
        let t = e.transcript(&sid);
        e.append(&t, r#"{"type":"permission-mode","permissionMode":"auto","sessionId":"s"}"#);
        e.reg(1, &sid, "busy", 1_793_602_803_000, None); // 07:00:03Z
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        e.reg(1, &sid, "idle", 1_793_602_810_000, None); // 07:00:10Z
        assert_eq!(m.refresh(&FakeProbe, now()).sessions[0].background_shells, 0);
        // Its line reaches the file (or the reader) only after idle was seen.
        e.append(&t, r#"{"type":"user","timestamp":"2026-11-02T07:00:05Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"Command running in background with ID: b1."}]}}"#);
        assert_eq!(m.refresh(&FakeProbe, now()).sessions[0].background_shells, 0);
    }

    #[test]
    fn shells_and_queue_of_an_earlier_process_are_gone_after_a_resume() {
        let e = Env::new();
        let sid = id(1);
        let t = e.transcript(&sid);
        // The old process started a background shell and died without going idle.
        e.append(&t, r#"{"type":"user","timestamp":"2026-11-02T07:00:01Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"Command running in background with ID: b1."}]}}"#);
        e.append(&t, r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-11-02T07:00:02Z","content":"hi"}"#);
        // Resumed: a new process started at 07:00:05Z, busy.
        let j = format!(
            r#"{{"pid":2,"sessionId":"{sid}","cwd":"C:\\work\\demo","startedAt":1793602805000,"procStart":"1002","status":"busy","statusUpdatedAt":1793602806000}}"#
        );
        fs::write(e.dir.path().join("sessions").join("2.json"), j).unwrap();
        let mut m = e.mon();
        let c = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!((c.background_shells, c.queued_messages), (0, 0));
        // One the new process starts counts.
        e.append(&t, r#"{"type":"user","timestamp":"2026-11-02T07:00:07Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"Command running in background with ID: b2."}]}}"#);
        let c = m.refresh(&FakeProbe, now()).sessions[0].clone();
        assert_eq!(c.background_shells, 1);
    }

    #[test]
    fn a_closed_card_has_no_live_state() {
        use crate::transcript::{Entry, QueueOp};
        let at = chrono::DateTime::parse_from_rfc3339("2026-11-02T07:00:01Z").unwrap().with_timezone(&chrono::Utc);
        let mut s = SessionStats::default();
        s.apply(&Entry::PermissionMode("auto".into()));
        s.apply(&Entry::BackgroundStarted { id: "b1".into(), at });
        s.apply(&Entry::Queue { op: QueueOp::Enqueue, content: Some("hi".into()), at });
        assert_eq!((s.background_shells(), s.queued_messages()), (1, 1), "the transcript says so");
        let c = make_card(&id(1), None, None, HostKind::Other, &s, 0, &AgentTree::default());
        assert_eq!(
            (c.permission_mode, c.background_shells, c.queued_messages, c.turn_output_tokens),
            (None, 0, 0, 0),
            "a closed session runs nothing and queues nothing"
        );
    }

    #[test]
    fn session_skills_from_the_transcript() {
        let e = Env::new();
        let sid = id(1);
        let t = e.transcript(&sid);
        e.append(&t, r#"{"type":"attachment","timestamp":"2026-11-02T07:00:00Z","attachment":{"type":"skill_listing","isInitial":true,"content":"- run: Launch the app.\n- caveman:caveman-help: Card."}}"#);
        e.reg(1, &sid, "idle", 10, None);
        let mut m = e.mon();
        assert!(m.session_skills(&sid).is_empty(), "nothing read before a refresh");
        m.refresh(&FakeProbe, now());
        let names: Vec<_> = m.session_skills(&sid).into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["caveman:caveman-help", "run"]);
        assert!(m.session_skills(&id(9)).is_empty());
    }

    #[test]
    fn pump_respects_byte_budget() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        let t = e.transcript(&sid);
        let n = 2000;
        for i in 0..n {
            e.append(&t, &asst(&format!("m{i}"), 1, "2026-11-02T07:00:00Z"));
        }
        let mut m = e.mon();
        m.pump_budget = 64 * 1024;
        let snap = m.refresh(&FakeProbe, now());
        assert_eq!(snap.sessions.len(), 1, "card appears at once");
        let first = m.states[&sid].stats.tokens.output;
        assert!(first > 0 && first < n, "partial stats after one tick: {first}");
        let mut ticks = 1;
        while m.states[&sid].stats.tokens.output < n {
            m.refresh(&FakeProbe, now());
            ticks += 1;
            assert!(ticks < 100);
        }
        assert_eq!(m.states[&sid].stats.tokens.output, n, "every line exactly once");
        assert!(ticks > 2);
    }

    #[test]
    fn live_cost_on_sums_main_and_agents_for_the_day() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        e.append(&e.transcript(&sid), &asst("m1", 1_000_000, "2026-11-02T12:00:00Z"));
        let sub = e.dir.path().join("projects/proj-a").join(&sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        e.append(&sub.join("agent-a1.jsonl"), &asst("s1", 1_000_000, "2026-11-02T12:00:00Z"));
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        let day = chrono::DateTime::parse_from_rfc3339("2026-11-02T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Local)
            .date_naive();
        let (cost, ids) = m.live_cost_on(day);
        let main = m.states[&sid].stats.cost_usd;
        assert!((cost - 2.0 * main).abs() < 1e-9, "{cost} vs {main}");
        assert_eq!(ids, HashSet::from([sid.clone()]));
        assert_eq!(m.live_cost_on(day.succ_opt().unwrap()).0, 0.0);
        // Per day and session: the same total, on the same day.
        let by_day = m.live_cost_by_day();
        assert_eq!(by_day.len(), 1);
        assert_eq!(by_day[&sid].len(), 1);
        assert!((by_day[&sid][&day] - cost).abs() < 1e-9);
    }

    #[test]
    fn closed_job_key_tracks_size() {
        let e = Env::new();
        let sid = id(9);
        let t = e.transcript(&sid);
        e.append(&t, &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let mut m = e.mon();
        let k1 = m.closed_job(&sid).unwrap().key().unwrap();
        assert_eq!(k1, m.closed_job(&sid).unwrap().key().unwrap());
        e.append(&t, &asst("m2", 5, "2026-11-02T07:00:01Z"));
        assert_ne!(k1, m.closed_job(&sid).unwrap().key().unwrap());
    }

    #[test]
    fn ended_session_state_dropped() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let mut m = e.mon();
        m.refresh(&FakeProbe, now());
        assert!(m.states.contains_key(&sid));
        fs::remove_file(e.dir.path().join("sessions/1.json")).unwrap();
        let snap = m.refresh(&DeadProbe, now());
        assert!(snap.sessions.is_empty());
        assert!(m.states.is_empty());
    }

    #[test]
    fn session_cost_includes_subagents() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        e.append(&e.transcript(&sid), &asst("m1", 1_000_000, "2026-11-02T07:00:00Z"));
        let sub = e.dir.path().join("projects/proj-a").join(&sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        e.append(&sub.join("agent-a1.jsonl"), &asst("s1", 1_000_000, "2026-11-02T07:00:00Z"));
        fs::write(sub.join("agent-a1.meta.json"), r#"{"agentType":"Explore","finished":true}"#).unwrap();
        let mut m = e.mon();
        let snap = m.refresh(&FakeProbe, now());
        let c = &snap.sessions[0];
        let main = m.states[&sid].stats.cost_usd;
        assert!(main > 0.0);
        assert!((c.cost_usd - 2.0 * main).abs() < 1e-9, "{} vs {}", c.cost_usd, main);
        assert_eq!(c.agents_total, 1);
        assert_eq!(c.agents_finished, 1);
    }

    #[test]
    fn card_serializes_tool_outcome_counts_camel_case() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let snap = e.mon().refresh(&FakeProbe, now());
        let v = serde_json::to_value(&snap.sessions[0]).unwrap();
        assert_eq!(v["toolOk"], 0);
        assert_eq!(v["toolErr"], 0);
    }

    #[test]
    fn name_falls_back_to_cwd_folder() {
        let e = Env::new();
        e.reg(1, &id(1), "idle", 10, None);
        e.reg(2, &id(2), "idle", 20, Some("kayitli"));
        let snap = e.mon().refresh(&FakeProbe, now());
        let by = |p| snap.sessions.iter().find(|c| c.pid == p).unwrap();
        assert_eq!(by(1).name, "demo");
        assert_eq!(by(2).name, "kayitli");
    }

    #[test]
    fn closed_job_reads_a_transcript_larger_than_the_pump_budget() {
        let e = Env::new();
        let sid = id(9);
        let t = e.transcript(&sid);
        // ~34 MiB in 64 KiB-read chunks: more than one PUMP_BUDGET, lines
        // straddling every read boundary.
        let pad = "x".repeat(40_000);
        let n = 900u64;
        {
            let mut f = fs::File::create(&t).unwrap();
            for i in 0..n {
                let line = asst(&format!("m{i}"), 1, "2026-11-02T07:00:00Z")
                    .replacen(r#""content":[]"#, &format!(r#""content":[],"pad":"{pad}""#), 1);
                writeln!(f, "{line}").unwrap();
            }
        }
        assert!(fs::metadata(&t).unwrap().len() > PUMP_BUDGET);
        let d = e.mon().closed_job(&sid).unwrap().run(&sid, now()).unwrap();
        assert_eq!(d.tokens.output, n);
        assert_eq!(d.card.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(d.card.cwd, r"C:\work\demo");
    }

    #[test]
    fn known_detail_uses_live_state_and_snapshot_card() {
        let e = Env::new();
        let sid = id(1);
        e.reg(1, &sid, "busy", 10, None);
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let mut m = e.mon();
        let card = m.refresh(&FakeProbe, now()).sessions[0].clone();
        let d = m.known_detail(&card);
        assert_eq!(d.card.pid, 1);
        assert_eq!(d.tokens.output, 5);
        // No state yet: the card alone, never a closed-looking card.
        let mut other = card.clone();
        other.session_id = id(2);
        assert_eq!(m.known_detail(&other).card.pid, 1);
    }

    #[test]
    fn detail_for_closed_session_from_history() {
        let e = Env::new();
        let sid = id(9);
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let sub = e.dir.path().join("projects/proj-a").join(&sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        // fresh mtime and no finished flag: would be Running if the session were live
        e.append(&sub.join("agent-a1.jsonl"), &asst("s1", 5, "2026-11-02T07:00:00Z"));
        let d = e.mon().detail(&sid, &FakeProbe, now()).unwrap();
        assert_eq!(d.card.pid, 0);
        assert_eq!(d.card.parent_pid, None);
        assert_eq!(d.card.status, SessionStatus::Idle);
        assert_eq!(d.card.name, "demo");
        assert_eq!(d.tokens.output, 5);
        assert_eq!(d.tree.total, 1);
        assert_eq!(d.tree.finished, 1);
        assert!(d.tree.roots.iter().all(|n| n.state == AgentState::Finished));
        assert!(e.mon().detail(&id(77), &FakeProbe, now()).is_none());
    }

    fn edit_lines(mid: &str, tool: &str, path: &str, ts: &str) -> String {
        let call = format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{mid}","content":[{{"type":"tool_use","id":"{mid}-t","name":"{tool}","input":{{"file_path":"{path}"}}}}]}}}}"#
        );
        let result = format!(
            r#"{{"type":"user","timestamp":"{ts}","message":{{"content":[{{"type":"tool_result","tool_use_id":"{mid}-t"}}]}}}}"#
        );
        format!("{call}\n{result}")
    }

    #[test]
    fn detail_merges_changed_files_of_session_and_agents() {
        let e = Env::new();
        let sid = id(10);
        let t = e.transcript(&sid);
        e.append(&t, &edit_lines("m1", "Edit", "/w/a.rs", "2026-11-02T07:00:00Z"));
        e.append(&t, &edit_lines("m2", "Write", "/w/b.rs", "2026-11-02T07:05:00Z"));
        let sub = e.dir.path().join("projects/proj-a").join(&sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        e.append(&sub.join("agent-a1.jsonl"), &edit_lines("s1", "Edit", "/w/a.rs", "2026-11-02T07:09:00Z"));
        let d = e.mon().detail(&sid, &FakeProbe, now()).unwrap();
        let got: Vec<(&str, u32)> = d.changed_files.iter().map(|f| (f.path.as_str(), f.edits)).collect();
        assert_eq!(got, [("/w/a.rs", 2), ("/w/b.rs", 1)], "merged by path, most recent first");
    }

    const CLI: &str = r#","kind":"interactive","entrypoint":"cli""#;

    fn adopt_env(status: &str, extra: &str) -> (Env, String, Monitor) {
        let e = Env::new();
        let sid = id(1);
        e.reg_with(1, &sid, status, extra);
        e.append(&e.transcript(&sid), &asst("m1", 5, "2026-11-02T07:00:00Z"));
        let m = e.mon();
        (e, sid, m)
    }

    #[test]
    fn adopt_check_ok_for_idle_cli_session() {
        let (_e, sid, mut m) = adopt_env("idle", CLI);
        let src = m.adopt_check(&sid, &FakeProbe, now()).unwrap();
        assert_eq!(src.pid, 1);
        assert_eq!(src.proc_start, 1001);
        assert_eq!(src.first_cwd, r"C:\work\demo");
        assert_eq!(src.project_dir, "proj-a");
    }

    #[test]
    fn adopt_check_refuses_busy() {
        let (_e, sid, mut m) = adopt_env("busy", CLI);
        assert_eq!(m.adopt_check(&sid, &FakeProbe, now()).unwrap_err(), AdoptRefusal::Busy);
    }

    #[test]
    fn adopt_check_refuses_waiting() {
        let (_e, sid, mut m) = adopt_env("waiting", CLI);
        assert_eq!(m.adopt_check(&sid, &FakeProbe, now()).unwrap_err(), AdoptRefusal::Waiting);
    }

    fn running_agent(e: &Env, sid: &str) {
        let sub = e.dir.path().join("projects/proj-a").join(sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        e.append(&sub.join("agent-x.jsonl"), &asst("s1", 5, "2026-11-02T07:00:00Z"));
    }

    #[test]
    fn adopt_check_refuses_running_agent() {
        let (e, sid, mut m) = adopt_env("idle", CLI);
        running_agent(&e, &sid);
        let real_now = SystemTime::now();
        assert_eq!(m.adopt_check(&sid, &FakeProbe, real_now).unwrap_err(), AdoptRefusal::AgentsRunning);
    }

    #[test]
    fn adopt_check_refuses_unfinished_agent_seen_recently() {
        let (e, sid, mut m) = adopt_env("idle", CLI);
        let sub = e.dir.path().join("projects/proj-a").join(&sid).join("subagents");
        fs::create_dir_all(&sub).unwrap();
        // No finished marker; the last line is a tool_result, so no open tool.
        let agent = sub.join("agent-q.jsonl");
        e.append(&agent, &edit_lines("s1", "Edit", "/w/a.rs", "2026-11-02T07:00:00Z"));
        let mtime = fs::metadata(&agent).unwrap().modified().unwrap();
        let five = mtime + Duration::from_secs(5 * 60);
        assert_eq!(m.adopt_check(&sid, &FakeProbe, five).unwrap_err(), AdoptRefusal::AgentsRunning);
        // The display heuristic (2 min) already calls it finished.
        assert_eq!(m.refresh(&FakeProbe, five).sessions[0].agents_running, 0);
        let twenty = mtime + Duration::from_secs(20 * 60);
        assert!(m.adopt_check(&sid, &FakeProbe, twenty).is_ok());
        // A finished marker clears it at once.
        fs::write(sub.join("agent-q.meta.json"), r#"{"finished":true}"#).unwrap();
        let mut fresh = e.mon();
        assert!(fresh.adopt_check(&sid, &FakeProbe, five).is_ok());
    }

    #[test]
    fn adopt_check_refuses_non_cli() {
        let (_e, sid, mut m) = adopt_env("idle", r#","kind":"interactive","entrypoint":"sdk-ts""#);
        assert_eq!(m.adopt_check(&sid, &FakeProbe, now()).unwrap_err(), AdoptRefusal::NotMovable);
        assert_eq!(m.adopt_check(&id(99), &FakeProbe, now()).unwrap_err(), AdoptRefusal::NotLive);
    }

    #[test]
    fn card_reports_agents_running() {
        let (e, sid, mut m) = adopt_env("idle", CLI);
        running_agent(&e, &sid);
        let snap = m.refresh(&FakeProbe, SystemTime::now());
        assert_eq!(snap.sessions[0].agents_running, 1);
        assert!(snap.sessions[0].movable);
    }

    #[test]
    fn card_marks_remote_control_and_live_session_reads_fresh() {
        let e = Env::new();
        e.reg_with(1, &id(1), "idle", r#","bridgeSessionId":"session_01Va8WwprzgHk7fZBzuoLdPo""#);
        e.reg_with(2, &id(2), "busy", "");
        let mut m = e.mon();
        let snap = m.refresh(&FakeProbe, now());
        let card = |sid: &str| snap.sessions.iter().find(|c| c.session_id == sid).unwrap().clone();
        assert!(card(&id(1)).remote_control);
        assert!(!card(&id(2)).remote_control);
        assert!(serde_json::to_string(&card(&id(1))).unwrap().contains(r#""remoteControl":true"#));
        let l = m.live_session(&id(1), &FakeProbe).unwrap();
        assert_eq!(l.bridge_session_id.as_deref(), Some("session_01Va8WwprzgHk7fZBzuoLdPo"));
        // Read fresh: a change after the snapshot shows at once.
        e.reg_with(1, &id(1), "waiting", "");
        let l = m.live_session(&id(1), &FakeProbe).unwrap();
        assert_eq!((l.status, l.bridge_session_id), (SessionStatus::Waiting, None));
        assert!(m.live_session(&id(9), &FakeProbe).is_none());
        assert!(m.live_session(&id(1), &DeadProbe).is_none());
    }
}
