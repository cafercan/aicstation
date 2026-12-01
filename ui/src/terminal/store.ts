import { Channel, invoke } from "@tauri-apps/api/core";
import { folderName } from "../format";
import { askConfirm } from "../components/ConfirmDialog";
import { ClipboardAddon } from "@xterm/addon-clipboard";
import { FitAddon } from "@xterm/addon-fit";
import { SearchAddon } from "@xterm/addon-search";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { Terminal } from "@xterm/xterm";
import { useSyncExternalStore } from "react";
import { adoptSession, ptySpawnResume, type PtyInfo, type SessionCard } from "../api";
import { t, type Key, type Params } from "../i18n";
import { onTestReset } from "../prefs";
import { clampFontSize } from "./keys";
import { osc52Clipboard } from "./clipboard";
import { isWindows } from "../platform";
import { renderOptions } from "./theme";
import { createWriter } from "./writeQueue";
import { getAppearance, subscribeAppearance, xtermOptions } from "./appearance";
import { subscribeTheme } from "../theme";

export interface TerminalEntry {
  id: number;
  pid: number;
  /** 1-based creation counter, used for the "PowerShell N" fallback name. */
  n: number;
  term: Terminal;
  fit: FitAddon;
  search: SearchAddon;
  /** Name given at creation (resume terminals); else "PowerShell N". */
  title?: TerminalTitle;
  /** Font size set for this terminal alone (Ctrl+= / Ctrl+wheel); null follows Settings. */
  zoom?: number | null;
}

/**
 * A creation-time name: literal text (a session name) or a dictionary key
 * with params, translated when shown so it follows the language switch.
 */
export type TerminalTitle = { text: string } | { key: Key; params?: Params };

function titleText(title: TerminalTitle | undefined): string {
  if (!title) return "";
  return "text" in title ? title.text : t(title.key, title.params);
}

let terminals: TerminalEntry[] = [];
let counter = 0;
const listeners = new Set<() => void>();
const emit = () => listeners.forEach((l) => l());

export function getTerminals(): TerminalEntry[] { return terminals; }
export function subscribe(l: () => void): () => void {
  listeners.add(l);
  return () => { listeners.delete(l); };
}
export function useTerminals(): TerminalEntry[] {
  return useSyncExternalStore(subscribe, getTerminals);
}

/** Between tests: forget all terminals without touching the backend. */
onTestReset(() => {
  for (const t of terminals) t.term.dispose?.();
  terminals = [];
  counter = 0;
  emit();
});

/** Terminal id whose PTY pid equals the Claude session's parent pid. */
export function terminalForPid(parentPid: number | null | undefined): number | undefined {
  if (parentPid == null) return undefined;
  return terminals.find((t) => t.pid === parentPid)?.id;
}

export function sessionsIn(t: TerminalEntry, sessions: SessionCard[]): SessionCard[] {
  return sessions.filter((s) => s.parentPid === t.pid);
}

export function terminalName(t: TerminalEntry, sessions: SessionCard[]): string {
  return sessionsIn(t, sessions)[0]?.name || titleText(t.title) || `${isWindows() ? "PowerShell" : "Terminal"} ${t.n}`;
}

function removeEntry(id: number): void {
  const t = terminals.find((x) => x.id === id);
  if (!t) return;
  terminals = terminals.filter((x) => x.id !== id);
  t.term.dispose();
  emit();
}

/** OSC 8 links in terminal output never open a window or browser. */
const NO_LINKS = { activate: () => {} };

/** Spawns in flight; `killOrphans` must not kill a PTY whose id is not known yet. */
let spawning = 0;

type Spawn = (cols: number, rows: number, onOutput: Channel<ArrayBuffer>, onExit: Channel<number>) => Promise<PtyInfo>;

/** Starts a shell PTY; the xterm instance lives here so it survives tab switches. */
/** New terminal with the chosen shell, in the home folder or in `cwd` (a known session's folder, named after it). */
export function openTerminal(cwd?: string): Promise<TerminalEntry> {
  return startTerminal(
    (cols, rows, onOutput, onExit) =>
      invoke<PtyInfo>("pty_spawn", { cols, rows, onOutput, onExit, ...(cwd ? { cwd } : {}) }),
    cwd ? { text: folderName(cwd) || cwd } : undefined,
  );
}

/**
 * New terminal running `claude --resume <sessionId>` in the session's folder.
 * Only the id goes to the backend, which looks up the folder itself.
 */
export function openResumeTerminal(sessionId: string, name?: string): Promise<TerminalEntry> {
  return startTerminal(
    (cols, rows, onOutput, onExit) => ptySpawnResume(sessionId, cols, rows, onOutput, onExit),
    name ? { text: name } : { key: "term.resumeTitle", params: { id: sessionId.slice(0, 8) } },
  );
}

/** Like `openResumeTerminal`, but first ends the idle external Claude (done by the backend). */
export function openAdoptTerminal(sessionId: string, name?: string): Promise<TerminalEntry> {
  return startTerminal(
    (cols, rows, onOutput, onExit) => adoptSession(sessionId, cols, rows, onOutput, onExit),
    name ? { text: name } : { key: "term.resumeTitle", params: { id: sessionId.slice(0, 8) } },
  );
}

/** Shared lifecycle: xterm + addons, input queued until the spawn resolves, exit handling. */
async function startTerminal(spawn: Spawn, title?: TerminalTitle): Promise<TerminalEntry> {
  const term = new Terminal({
    ...renderOptions, ...xtermOptions(getAppearance()),
    linkHandler: NO_LINKS, windowsPty: { backend: "conpty" },
    // term.unicode (width tables) is a proposed API in xterm 6.
    allowProposedApi: true,
  });
  const fit = new FitAddon();
  term.loadAddon(fit);
  // Unicode 11 widths: emoji/CJK/symbols in Claude Code's TUI take the same
  // number of cells as in ConPTY, so the right edge of boxes lines up.
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  const search = new SearchAddon();
  term.loadAddon(search);
  // OSC 52: programs (Claude Code's fullscreen TUI) may set the clipboard,
  // never read it.
  term.loadAddon(new ClipboardAddon(undefined, osc52Clipboard()));

  // Raw bytes from the backend (an ArrayBuffer, not a JSON number array).
  const onOutput = new Channel<ArrayBuffer>();
  const onExit = new Channel<number>();
  onOutput.onmessage = (buf) => term.write(new Uint8Array(buf));
  let id = -1;
  let exited = false;
  onExit.onmessage = () => { exited = true; if (id >= 0) removeEntry(id); };

  // Wired before the spawn: ConPTY asks ESC[6n and powershell waits for the
  // reply, which xterm may produce before pty_spawn resolves. Data is queued
  // until the id is known, then sent in order.
  const queued: string[] = [];
  // In order and in pieces that fit one write (a large paste).
  const send = createWriter((data) => invoke("pty_write", { id, data }));
  term.onData((d) => { if (id < 0) queued.push(d); else send(d); });

  let info: PtyInfo;
  spawning++;
  try {
    info = await spawn(term.cols, term.rows, onOutput, onExit);
  } catch (e) {
    term.dispose();
    throw e;
  } finally {
    spawning--;
  }
  id = info.id;
  for (const d of queued.splice(0)) send(d);

  const entry: TerminalEntry = { id, pid: info.pid, n: ++counter, term, fit, search, title };
  terminals = [...terminals, entry];
  emit();
  // The shell may have exited before pty_spawn resolved.
  if (exited) removeEntry(id);
  return entry;
}

/** Open terminals take every appearance change at once (and are refit:
 *  font, spacing and padding change the cell grid). */
let appliedFontSize = getAppearance().fontSize;
function applyAppearance(): void {
  const a = getAppearance();
  // A new font size in Settings is for every terminal; any other change
  // keeps a terminal's own zoom.
  const sizeChanged = a.fontSize !== appliedFontSize;
  appliedFontSize = a.fontSize;
  const opts = xtermOptions(a);
  for (const t of terminals) {
    if (sizeChanged) t.zoom = null;
    Object.assign(t.term.options, opts, t.zoom ? { fontSize: t.zoom } : {});
    resizeTerminal(t);
  }
}
subscribeAppearance(applyAppearance);
// The app theme picks the scheme while the appearance follows it.
subscribeTheme(() => { if (getAppearance().followApp) applyAppearance(); });

export function resizeTerminal(t: TerminalEntry): void {
  try { t.fit.fit(); } catch { return; }
  invoke("pty_resize", { id: t.id, cols: t.term.cols, rows: t.term.rows }).catch(() => {});
}

/** Applies a font size (clamped to 8–32), refits and resizes the PTY. */
export function setFontSize(t: TerminalEntry, size: number): number {
  const n = clampFontSize(size);
  t.term.options.fontSize = n;
  t.zoom = n;
  resizeTerminal(t);
  return n;
}

export async function closeTerminal(id: number): Promise<void> {
  try { await invoke("pty_kill", { id }); } catch { /* already gone */ }
  removeEntry(id);
}

/**
 * True when closing may proceed: no Claude session (in any state) inside, or
 * the user agrees. `beforeAsk` runs only when there is a question (the tray's
 * Quit brings the hidden window forward to ask it).
 */
export async function confirmClose(ids: number[], sessions: SessionCard[], beforeAsk?: () => Promise<void>): Promise<boolean> {
  const active = terminals
    .filter((t) => ids.includes(t.id))
    .flatMap((t) => sessionsIn(t, sessions));
  if (active.length === 0) return true;
  await beforeAsk?.();
  return askConfirm(t("term.confirmClose", { n: active.length, names: active.map((s) => s.name).join(", ") }));
}

export function allTerminalIds(): number[] { return terminals.map((t) => t.id); }

/**
 * After a webview reload the backend may still run PTYs this page has no
 * handle to; kill every PTY that is not one of ours. Skipped while a spawn is
 * in flight (its id is not known yet, so it would look like an orphan).
 */
export async function killOrphans(): Promise<void> {
  if (spawning > 0) return;
  let list: PtyInfo[];
  try { list = await invoke<PtyInfo[]>("pty_list"); } catch { return; }
  if (spawning > 0 || !Array.isArray(list)) return;
  const known = new Set(terminals.map((t) => t.id));
  await Promise.all(
    list.filter((p) => !known.has(p.id)).map((p) => invoke("pty_kill", { id: p.id }).catch(() => {})),
  );
}
