import { invoke, type Channel } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export type Unlisten = () => void;

/** Rust ToolState serializes with its variant names. */
export type ToolState = "Running" | "Ok" | "Error";

export interface ToolCall {
  id: string;
  name: string;
  target: string;
  /** RFC3339 */
  at: string;
  state: ToolState;
}

/** A file changed by successful editing tool calls (Edit, Write, ...). */
export interface ChangedFile {
  /** Full path, as the tool call named it. */
  path: string;
  edits: number;
  /** RFC3339 */
  lastAt: string;
}

/** "busy" | "waiting" | "idle" or any raw string the registry reports. */
export type SessionStatus = string;

export interface SessionCard {
  sessionId: string;
  pid: number;
  parentPid: number | null;
  name: string;
  cwd: string;
  status: SessionStatus;
  waitingFor: string | null;
  model: string | null;
  contextPct: number | null;
  costUsd: number;
  /** Main session plus its agents: exact (cost is an estimate). */
  tokens: Usage;
  agentsTotal: number;
  agentsFinished: number;
  /** Ok / Error results among the main session's last <= 50 tool calls (running ones excluded). */
  toolOk: number;
  toolErr: number;
  lastTool: ToolCall | null;
  startedAtMs: number;
  lastActivityMs: number;
  /** Transcript bytes read so far (0 when closed); grows with every new line. */
  transcriptBytes: number;
  /** Permission mode last written to the transcript ("auto", "plan", …). */
  permissionMode: string | null;
  /** Background tasks running (0 once the session was seen idle). */
  backgroundShells: number;
  /** Prompts typed while Claude was busy, still waiting. */
  queuedMessages: number;
  /** Output tokens of the current turn. */
  turnOutputTokens: number;
  /** When the live session's status began (ms); 0 when closed. */
  statusSinceMs: number;
  gitBranch: string | null;
  /** Where the Claude process runs; "other" for closed sessions. */
  hostKind: HostKind;
  /** Interactive CLI session that can be moved into an app terminal. */
  movable: boolean;
  /** Agents of this session currently running. */
  agentsRunning: number;
  /** Remote Control is on for the session (claude.ai/code can open it). */
  remoteControl: boolean;
}

export type HostKind = "embedded" | "windowsTerminal" | "other";

export interface Snapshot {
  sessions: SessionCard[];
  runningAgents: number;
  waitingCount: number;
}

export interface HistorySummary {
  name: string;
  cwd: string | null;
  model: string | null;
  /** Last recorded git branch (absent in old fixtures). */
  gitBranch?: string | null;
  firstAtMs: number;
  lastAtMs: number;
  agentsTotal: number;
  costUsd: number;
  costByDay: Record<string, number>;
  /** Exact token totals of the session and its agents. */
  tokens: Usage;
  tokensByDay: Record<string, number>;
}

export interface HistoryRow {
  sessionId: string;
  modifiedMs: number;
  size: number;
  name: string;
  cwd: string | null;
  summary: HistorySummary | null;
}

/** A live session's cost and tokens per local day (live sessions are not in `rows`). */
export interface LiveCost {
  sessionId: string;
  cwd: string;
  model: string | null;
  costByDay: Record<string, number>;
  /** Absent in old fixtures. */
  tokensByDay?: Record<string, number>;
}

/** Rust `TodayTotals`. */
export type TodayTotals = Pick<HistoryView, "todayCost" | "todayTokens" | "todayComplete">;

export interface HistoryView {
  rows: HistoryRow[];
  todayCost: number;
  /** Today's tokens (closed + live sessions), like `todayCost`. */
  todayTokens: number;
  todayComplete: boolean;
  indexing: boolean;
  /** Live sessions' cost per day, for the cost charts (absent in old fixtures). */
  live?: LiveCost[];
}

export interface Usage {
  input: number;
  output: number;
  cacheRead: number;
  cacheCreation: number;
  cacheCreation1h: number;
}

/** Rust AgentKind: internally tagged by "kind". */
export type AgentKind =
  | { kind: "agent" }
  | { kind: "workflow"; id: string }
  | { kind: "phase"; name: string };

export interface AgentStats {
  tokens: Usage;
  costUsd: number;
  toolCalls: ToolCall[];
  toolCallCount: number;
  firstAt: string | null;
  lastAt: string | null;
  model?: string | null;
}

export interface AgentNode {
  id: string;
  kind: AgentKind;
  agentType: string | null;
  description: string | null;
  state: "running" | "finished";
  stats: AgentStats;
  children: AgentNode[];
}

export interface AgentTree {
  roots: AgentNode[];
  total: number;
  finished: number;
}

export interface SessionDetail {
  card: SessionCard;
  tokens: Usage;
  toolCallCount: number;
  tree: AgentTree;
  mainToolCalls: ToolCall[];
  /** Files changed by the session and its agents, most recent first (absent in old fixtures). */
  changedFiles?: ChangedFile[];
}

export interface ConvImageRef {
  offset: number;
  ordinal: number;
  mediaType: string;
}

export interface ConvStep {
  tool: string;
  target: string;
  done: boolean;
  isError: boolean;
  images: ConvImageRef[];
}

/** A file or folder named with `@` in a message (as Claude Code shows its path). */
export interface ConvFile { path: string; dir: boolean }

export type ConvItem =
  /** `files`: what the message named with `@`. */
  | { kind: "user"; text: string; truncated: boolean; images: ConvImageRef[]; files: ConvFile[]; atMs: number }
  | { kind: "assistant"; text: string; truncated: boolean; atMs: number }
  /** Claude's thinking that was kept with its text. */
  | { kind: "thinking"; text: string; truncated: boolean; atMs: number }
  | { kind: "steps"; steps: ConvStep[]; atMs: number }
  | { kind: "compacted"; atMs: number }
  /** A background task finished; an empty text: it carried no summary. */
  | { kind: "notice"; text: string; atMs: number }
  /** The end of a turn: how long it took; `atMs` is when it ended. */
  | { kind: "turnDone"; durationMs: number; atMs: number };

export interface ConvPage {
  epoch: number;
  total: number;
  start: number;
  items: ConvItem[];
}

export interface ConvImage {
  mediaType: string;
  /** Base64, as stored in the transcript. */
  data: string;
}

export const getSnapshot = () => invoke<Snapshot>("get_snapshot");
export const getHistory = () => invoke<HistoryView>("get_history");
/** The dashboard's today tile: `get_history`'s today fields, without the rows. */
export const getToday = () => invoke<TodayTotals>("get_today");
export const getSessionDetail = (sessionId: string) =>
  invoke<SessionDetail | null>("get_session_detail", { sessionId });
export const getConversationPage = (sessionId: string, before?: number) =>
  invoke<ConvPage>("get_conversation_page", { sessionId, before: before ?? null });
export const getConversationSince = (sessionId: string, epoch: number, from: number) =>
  invoke<ConvPage>("get_conversation_since", { sessionId, epoch, from });

/** A skill a session can run as `/name`. */
export interface SessionSkill { name: string; description: string }

/** Skills a live session listed; empty for a closed one. */
export const getSessionCommands = (sessionId: string) =>
  invoke<SessionSkill[]>("get_session_commands", { sessionId });
/** A file or folder of a session folder: `path` relative to it, with `/`. */
export interface FileHint { path: string; dir: boolean }
/** `@` suggestions: the live session's files matching `query`, best first. */
export const getSessionFiles = (sessionId: string, query: string) =>
  invoke<FileHint[]>("get_session_files", { sessionId, query });
export const getConversationImage = (sessionId: string, offset: number, ordinal: number) =>
  invoke<ConvImage>("get_conversation_image", { sessionId, offset, ordinal });
export const openFolder = (path: string) => invoke<void>("open_folder", { path });
/**
 * Message box: sends `text` to the session's app terminal as a paste plus
 * Enter. Only the id and the text are sent; the backend finds the terminal.
 */
/** Sends `text` and Enter; an empty text only the Enter (a message of pasted images). */
export const sendToSession = (sessionId: string, text: string) =>
  invoke<void>("send_to_session", { sessionId, text });
/** Has Claude Code paste the clipboard's image into the session's input (its own paste key). */
export const pasteImageToSession = (sessionId: string) => invoke<void>("paste_image_to_session", { sessionId });
/** Drops the image whose `[Image #n]` tag ends `at` characters into Claude's input line. */
export const removeSessionImage = (sessionId: string, at: number) =>
  invoke<void>("remove_session_image", { sessionId, at });
/** Opens the session on claude.ai/code in the system browser; only the id is sent. */
export const openRemoteControl = (sessionId: string) => invoke<void>("open_remote_control", { sessionId });
export interface PtyInfo { id: number; pid: number }

/** Only the session id is sent; the backend validates it and finds the folder. */
export const ptySpawnResume = (
  sessionId: string, cols: number, rows: number, onOutput: Channel<ArrayBuffer>, onExit: Channel<number>,
) => invoke<PtyInfo>("pty_spawn_resume", { sessionId, cols, rows, onOutput, onExit });
/** Ends the idle external Claude and resumes the session in an app terminal; only the id is sent. */
export const adoptSession = (
  sessionId: string, cols: number, rows: number, onOutput: Channel<ArrayBuffer>, onExit: Channel<number>,
) => invoke<PtyInfo>("adopt_session", { sessionId, cols, rows, onOutput, onExit });
/**
 * Brings the session's Windows Terminal tab forward. Only the id is sent;
 * resolves to a note when the window was focused but no tab was selected.
 */
export const focusSessionTab = (sessionId: string) => invoke<string | null>("focus_session_tab", { sessionId });
/** No arguments: the backend uses fixed wt.exe arguments. */
/** Shell ids installed on this machine ("auto" first). */
export const listShells = () => invoke<string[]>("list_shells");
export type ButaglyphPreset = { name: string; description: string };
export type ButaglyphInfo = { installed: boolean; version: string | null; presets: ButaglyphPreset[] };
/** Whether butaglyph is installed, its version and presets. */
export const butaglyphInfo = () => invoke<ButaglyphInfo>("butaglyph_info");
/** Two sample prompts (ANSI) drawn by buta with `preset` ("" = own config). */
export const butaglyphPreview = (preset: string) => invoke<string[]>("butaglyph_preview", { preset });
/** butaglyph's own config editor in the browser; rejects with an error code. */
export const openButaglyphEditor = () => invoke<void>("open_butaglyph_editor");
export const openSystemTerminal = () => invoke<void>("open_system_terminal");
/** The system terminal (Windows Terminal on Windows) in a known session's folder. */
export const openSystemTerminalIn = (cwd: string) => invoke<void>("open_system_terminal_in", { cwd });
/** "Delete conversation": a closed session's files go to the recycle bin. */
export const deleteSession = (sessionId: string) => invoke<void>("delete_session", { sessionId });

export async function onSnapshot(cb: (s: Snapshot) => void): Promise<Unlisten> {
  return listen<Snapshot>("snapshot", (e) => cb(e.payload));
}

/** settings.json in the app data dir (Rust `Settings`). */
export interface Settings {
  notifyWaiting: boolean;
  notifyFinished: boolean;
  notifySubagent: boolean;
  /** A session's context use reaches `contextThreshold` percent. */
  notifyContext: boolean;
  /** 50–99. */
  contextThreshold: number;
  /** A busy session shows no activity for `stalledMinutes`. */
  notifyStalled: boolean;
  /** 2–120. */
  stalledMinutes: number;
  /** Today's estimated cost reaches `dailyBudgetUsd`. */
  notifyBudget: boolean;
  /** Whole dollars, 1–10000. */
  dailyBudgetUsd: number;
  notifySound: boolean;
  closeToTray: boolean;
  /** Shell id of the embedded terminals ("auto" = platform default). */
  shell: string;
  /** "own" (the shell's rc files decide) or "butaglyph". */
  prompt: string;
  /** butaglyph preset name; "" = the user's own butaglyph config. */
  promptPreset: string;
  /** Owned by the backend; a value sent here is ignored. */
  trayNoticeShown: boolean;
  /** Usage limits bridge was turned on by default once (owned by Rust). */
  usageBridgeOffered: boolean;
  /** UI language, for the texts the backend shows (toasts, tray). */
  lang: string;
}

export const getSettings = () => invoke<Settings>("get_settings");
/** Resolves to what was stored; rejects with an error code. */
export const setSettings = (settings: Settings) => invoke<Settings>("set_settings", { settings });
/**
 * The sessions on screen: the detail view's session, or the Claude sessions
 * in the visible terminal panes (at most two; empty for any other view).
 */
export const setFocusContext = (sessionIds: string[]) => invoke<void>("set_focus_context", { sessionIds });
/** Hides the window to the tray (close with "minimize to tray" on). */
export const hideToTray = () => invoke<void>("hide_to_tray");

/** Tray menu / toast click: open a session's detail (or the dashboard when null). */
export async function onNavigate(cb: (sessionId: string | null) => void): Promise<Unlisten> {
  return listen<{ session: string | null }>("navigate", (e) => cb(e.payload?.session ?? null));
}

/** "Quit" chosen in the tray menu. */
export async function onTrayQuit(cb: () => void): Promise<Unlisten> {
  return listen("tray-quit", () => cb());
}

/** Snippet split around the match (the backend cuts it; at most 120 chars in all). */
export interface SearchSnippet { before: string; hit: string; after: string }

export interface SearchHit {
  sessionId: string;
  /** Message time (ms), 0 when unknown. */
  atMs: number;
  role: "user" | "assistant";
  snippet: SearchSnippet;
}

export interface SearchOutcome {
  hits: SearchHit[];
  /** A limit was reached (50 hits, 8 s or 2 GiB read); more matches may exist. */
  truncated: boolean;
  /** A newer search replaced this one; ignore it. */
  cancelled: boolean;
}

/**
 * "İçerikte ara": streams the transcripts for user/assistant text. A call
 * with a different `generation` stops a search still running.
 */
export const searchHistory = (query: string, generation: number) =>
  invoke<SearchOutcome>("search_history", { query, generation });

/** Stops the running content search (page left or search cleared). */
/** Stops the content search of `generation`; a newer search is left running. */
export const cancelSearch = (generation: number) => invoke<void>("cancel_search", { generation });

/** One usage window of the status line: percent used and when it resets. */
export interface UsageWindow { usedPct: number; resetsAtMs: number | null }

export interface UsageLimits {
  fiveHour: UsageWindow | null;
  sevenDay: UsageWindow | null;
  updatedMs: number;
}

/** What one session's status line knows (statusline.rs SessionLine). */
export interface SessionLine {
  effort: string | null;
  linesAdded: number | null;
  linesRemoved: number | null;
  updatedMs: number;
}

export interface ClaudeStatus {
  /** AI C-Station is Claude Code's status line (Settings: show usage limits). */
  bridge: boolean;
  limits: UsageLimits | null;
  /** Per session; the effort is known only from here (a session may not run the default). */
  sessions: Record<string, SessionLine>;
}

export const claudeStatus = () => invoke<ClaudeStatus>("claude_status");
/** Turns the status line bridge on or off; resolves with whether it is on. */
export const setUsageBridge = (on: boolean) => invoke<boolean>("set_usage_bridge", { on });
/** Modified tracked files in the folder; null when unknown (not a repo, no git). */
export const gitDirty = (cwd: string) => invoke<boolean | null>("git_dirty", { cwd });
