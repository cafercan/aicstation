import { beforeEach, expect, test, vi } from "vitest";

const { invoke, FakeChannel } = vi.hoisted(() => {
  class FakeChannel<T> {
    static all: FakeChannel<unknown>[] = [];
    onmessage: (m: T) => void = () => {};
    constructor() { FakeChannel.all.push(this as FakeChannel<unknown>); }
  }
  return { invoke: vi.fn(), FakeChannel };
});
vi.mock("@tauri-apps/api/core", () => ({
  invoke: (...a: unknown[]) => invoke(...a),
  Channel: FakeChannel,
}));
const writes: unknown[] = [];
let dataCb: (d: string) => void = () => {};
vi.mock("@xterm/xterm", () => ({
  Terminal: class {
    cols = 80; rows = 24;
    addons: unknown[] = [];
    unicode = { activeVersion: "6" };
    options: Record<string, unknown>;
    constructor(public opts: Record<string, unknown>) { this.options = { ...opts }; }
    onData(cb: (d: string) => void) { dataCb = cb; return { dispose() {} }; }
    write(d: unknown) { writes.push(d); }
    dispose() {}
    loadAddon(a: unknown) { this.addons.push(a); }
    open() {}
  },
}));
const askConfirm = vi.hoisted(() => vi.fn(async (_m: string) => true));
vi.mock("../components/ConfirmDialog", () => ({ askConfirm: (m: string) => askConfirm(m) }));
vi.mock("@xterm/addon-fit", () => ({ FitAddon: class { fit() {} } }));
vi.mock("@xterm/addon-unicode11", () => ({ Unicode11Addon: class { kind = "unicode11"; } }));
vi.mock("@xterm/addon-search", () => ({ SearchAddon: class { kind = "search"; } }));
vi.mock("@xterm/addon-clipboard", () => ({ ClipboardAddon: class { kind = "clipboard"; } }));

import { ubuntuTheme, terminalFont, renderOptions } from "./theme";
import {
  confirmClose, getTerminals, killOrphans, openAdoptTerminal, openResumeTerminal, openTerminal, setFontSize, terminalForPid, terminalName,
} from "./store";
import { resetUiState } from "../testing/reset";
import type { SessionCard } from "../api";
import { setOsForTests } from "../platform";
import { updateAppearance } from "./appearance";
import { SCHEMES } from "./schemes";
import { setLang } from "../i18n";

function card(over: Partial<SessionCard>): SessionCard {
  return {
    sessionId: "s", pid: 1, parentPid: null, name: "demo", cwd: "C:/x", status: "idle",
    waitingFor: null, model: null, contextPct: null, costUsd: 0, tokens: { input: 0, output: 0, cacheRead: 0, cacheCreation: 0, cacheCreation1h: 0 }, agentsTotal: 0,
    agentsFinished: 0, toolOk: 0, toolErr: 0, lastTool: null, startedAtMs: 0, lastActivityMs: 0, transcriptBytes: 0, permissionMode: null, backgroundShells: 0, queuedMessages: 0, turnOutputTokens: 0, statusSinceMs: 0, gitBranch: null, hostKind: "other", movable: false, agentsRunning: 0, remoteControl: false, ...over,
  };
}

beforeEach(() => {
  resetUiState();
  FakeChannel.all = [];
  writes.length = 0;
  invoke.mockReset();
  invoke.mockImplementation(async (cmd: string) => (cmd === "pty_spawn" ? { id: 7, pid: 4242 } : undefined));
});

test("tema spec değerleriyle birebir", () => {
  expect(ubuntuTheme).toEqual({
    background: "#300A24", foreground: "#EEEEEC", cursor: "#FFFFFF", selectionBackground: "#B5D5FF",
    black: "#2E3436", red: "#CC0000", green: "#2DC94E", yellow: "#C4A000",
    blue: "#4C93FF", magenta: "#75507B", cyan: "#06989A", white: "#D3D7CF",
    brightBlack: "#555753", brightRed: "#EF2929", brightGreen: "#6BEE85", brightYellow: "#FCE94F",
    brightBlue: "#8FBEFF", brightMagenta: "#AD7FA8", brightCyan: "#34E2E2", brightWhite: "#EEEEEC",
  });
  expect(Object.keys(ubuntuTheme)).toHaveLength(20);
  expect(terminalFont).toEqual({
    fontFamily: '"Cascadia Mono", "Cascadia Code", Consolas, "JetBrains Mono", "DejaVu Sans Mono", "Noto Sans Mono", "Liberation Mono", monospace', fontSize: 13,
    fontWeight: 350, fontWeightBold: "bold",
  });
});

test("render ayarları: hücre ızgarası sıkı, renkler değiştirilmez", () => {
  expect(renderOptions).toEqual({
    customGlyphs: true, lineHeight: 1, letterSpacing: 0,
    drawBoldTextInBrightColors: false, minimumContrastRatio: 1, allowTransparency: false,
  });
});

test("xterm seçenekleri: 10.000 satır geçmiş, unicode 11 genişlikleri, arama ve OSC 52 eklentisi", async () => {
  const t = await openTerminal();
  const term = t.term as unknown as {
    opts: Record<string, unknown>; unicode: { activeVersion: string }; addons: { kind?: string }[];
  };
  expect(term.opts).toMatchObject({
    ...terminalFont, ...renderOptions, theme: ubuntuTheme, scrollback: 10000, allowProposedApi: true,
  });
  expect(term.unicode.activeVersion).toBe("11");
  expect(term.addons.map((a) => a.kind).filter(Boolean)).toEqual(["unicode11", "search", "clipboard"]);
  expect((t.search as unknown as { kind: string }).kind).toBe("search");
});

test("setFontSize: 8–32 aralığında uygular, yeniden sığdırır ve pty_resize gönderir", async () => {
  const t = await openTerminal();
  const opts = (t.term as unknown as { options: { fontSize: number } }).options;
  expect(setFontSize(t, 40)).toBe(32);
  expect(opts.fontSize).toBe(32);
  expect(invoke).toHaveBeenCalledWith("pty_resize", { id: 7, cols: 80, rows: 24 });
  expect(setFontSize(t, 2)).toBe(8);
  expect(opts.fontSize).toBe(8);
});

test("görünüm değişince açık terminaller anında güncellenir ve yeniden sığdırılır", async () => {
  const t = await openTerminal();
  invoke.mockClear();
  updateAppearance({ scheme: "dracula", fontSize: 18, cursorStyle: "bar" });
  const opts = (t.term as unknown as { options: Record<string, unknown> }).options;
  expect(opts).toMatchObject({ fontSize: 18, cursorStyle: "bar", theme: SCHEMES.dracula.theme });
  expect(invoke).toHaveBeenCalledWith("pty_resize", { id: 7, cols: 80, rows: 24 });
});

test("bir terminalin yakınlaştırması başka görünüm değişikliğinde kalır; yazı boyutu ayarı hepsine uygulanır", async () => {
  const t = await openTerminal();
  const opts = (t.term as unknown as { options: Record<string, unknown> }).options;
  setFontSize(t, 20);
  updateAppearance({ cursorStyle: "underline", lineHeight: 1.3 });
  expect(opts).toMatchObject({ fontSize: 20, cursorStyle: "underline", lineHeight: 1.3 });
  updateAppearance({ fontSize: 15 });
  expect(opts.fontSize).toBe(15);
  updateAppearance({ cursorStyle: "bar" });
  expect(opts.fontSize).toBe(15);
});

test("şema uygulama temasını izlerken tema değişince açık terminaller de değişir", async () => {
  const { applyTheme } = await import("../theme");
  const t = await openTerminal();
  const opts = (t.term as unknown as { options: Record<string, unknown> }).options;
  applyTheme("station-dark");
  updateAppearance({ followApp: true });
  expect(opts.theme).toEqual(SCHEMES["tokyo-night"].theme);
  applyTheme("nord-dark");
  expect(opts.theme).toEqual(SCHEMES.nord.theme);
  updateAppearance({ followApp: false });
  expect(opts.theme).toEqual(SCHEMES.ubuntu.theme);
});

test("terminal adı: içindeki oturumun adı, yoksa \"PowerShell N\"", async () => {
  const t = await openTerminal();
  expect(terminalName(t, [])).toBe("PowerShell 1");
  expect(terminalName(t, [card({ parentPid: 4242, name: "projem" })])).toBe("projem");
  expect(terminalName(t, [card({ parentPid: 1, name: "başka" })])).toBe("PowerShell 1");
  setOsForTests("linux");
  expect(terminalName(t, [])).toBe("Terminal 1");
});

test("terminalForPid: oturumun parentPid değeri bir PTY pid ise o terminal id", async () => {
  await openTerminal();
  expect(terminalForPid(4242)).toBe(7);
  expect(terminalForPid(1)).toBeUndefined();
  expect(terminalForPid(null)).toBeUndefined();
});

test("spawn: ESC[6n yanıtı pty_write ile iletilir, çıktı bayt olarak yazılır", async () => {
  await openTerminal();
  expect(invoke).toHaveBeenCalledWith("pty_spawn", expect.objectContaining({ cols: 80, rows: 24 }));
  FakeChannel.all[0].onmessage(new Uint8Array([104, 105]).buffer as never);
  expect(writes[0]).toBeInstanceOf(Uint8Array);
  expect([...(writes[0] as Uint8Array)]).toEqual([104, 105]);
  dataCb("\x1b[1;1R");
  await vi.waitFor(() => expect(invoke).toHaveBeenCalledWith("pty_write", { id: 7, data: "\x1b[1;1R" }));
});

test("a paste larger than one write arrives whole, in order, in pieces", async () => {
  await openTerminal();
  const big = "ş".repeat(40_000);
  dataCb(big);
  dataCb("x");
  await vi.waitFor(() => {
    const w = invoke.mock.calls.filter((c) => c[0] === "pty_write").map((c) => (c[1] as { data: string }).data);
    expect(w.join("")).toBe(big + "x");
    expect(w.length).toBeGreaterThan(2);
    for (const d of w) expect(new TextEncoder().encode(d).length).toBeLessThanOrEqual(64 * 1024);
  });
});

test("kapatma: içinde herhangi bir Claude oturumu varsa onay ister", async () => {
  await openTerminal();
  askConfirm.mockResolvedValue(false);
  const before = vi.fn(async () => {});
  expect(await confirmClose([7], [], before)).toBe(true);
  expect(await confirmClose([7], [card({ parentPid: 9999, status: "busy" })], before)).toBe(true);
  expect(askConfirm).not.toHaveBeenCalled();
  expect(before).not.toHaveBeenCalled();
  expect(await confirmClose([7], [card({ parentPid: 4242, status: "idle" })], before)).toBe(false);
  expect(await confirmClose([7], [card({ parentPid: 4242, status: "busy" })])).toBe(false);
  expect(await confirmClose([7], [card({ parentPid: 4242, status: "waiting" })])).toBe(false);
  expect(askConfirm).toHaveBeenCalledTimes(3);
  expect(before).toHaveBeenCalledTimes(1);
  askConfirm.mockResolvedValue(true);
  expect(await confirmClose([7], [card({ parentPid: 4242, status: "idle" })])).toBe(true);
  expect(askConfirm).toHaveBeenLastCalledWith("Terminalde açık 1 Claude oturumu var (demo). Yine de kapatılsın mı?");
  setLang("en");
  await confirmClose([7], [card({ parentPid: 4242 }), card({ parentPid: 4242, name: "iki" })]);
  expect(askConfirm).toHaveBeenLastCalledWith("The terminal has 2 open Claude sessions (demo, iki). Close it anyway?");
});

test("süreç çıkınca terminal menüden düşer", async () => {
  await openTerminal();
  expect(getTerminals()).toHaveLength(1);
  FakeChannel.all[1].onmessage(0 as never);
  expect(getTerminals()).toHaveLength(0);
  expect(terminalForPid(4242)).toBeUndefined();
});

test("spawn çözülmeden gelen klavye/yanıt verisi kaybolmaz, sırayla iletilir", async () => {
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd !== "pty_spawn") return undefined;
    // ConPTY's ESC[6n is answered by xterm before pty_spawn resolves.
    dataCb("\x1b[1;1R");
    dataCb("a");
    return { id: 9, pid: 55 };
  });
  await openTerminal();
  dataCb("b");
  await vi.waitFor(() => {
    const w = invoke.mock.calls.filter((c) => c[0] === "pty_write").map((c) => c[1]);
    expect(w).toEqual([
      { id: 9, data: "\x1b[1;1R" }, { id: 9, data: "a" }, { id: 9, data: "b" },
    ]);
  });
});

test("xterm: bağlantılar pencere açmaz, ConPTY arka ucu bildirilir", async () => {
  const open = vi.spyOn(window, "open").mockReturnValue(null);
  const t = await openTerminal();
  const opts = (t.term as unknown as { opts: Record<string, unknown> }).opts;
  expect(opts.windowsPty).toEqual({ backend: "conpty" });
  const lh = opts.linkHandler as { activate: (e: unknown, text: string) => void };
  expect(typeof lh.activate).toBe("function");
  lh.activate(new MouseEvent("click"), "https://example.invalid/");
  expect(open).not.toHaveBeenCalled();
  open.mockRestore();
});

test("yeniden yüklemede sahipsiz PTY'ler kapatılır, bilinenler kalır", async () => {
  await openTerminal(); // id 7 is ours
  invoke.mockImplementation(async (cmd: string) =>
    cmd === "pty_list" ? [{ id: 3, pid: 30 }, { id: 7, pid: 4242 }, { id: 5, pid: 50 }] : undefined);
  await killOrphans();
  const kills = invoke.mock.calls.filter((c) => c[0] === "pty_kill").map((c) => c[1]);
  expect(kills).toEqual([{ id: 3 }, { id: 5 }]);
});

test("exit_before_spawn_resolves_removes_terminal", async () => {
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd !== "pty_spawn") return undefined;
    FakeChannel.all[1].onmessage(0 as never); // shell exits before spawn resolves
    return { id: 9, pid: 55 };
  });
  await openTerminal();
  expect(getTerminals()).toHaveLength(0);
  expect(terminalForPid(55)).toBeUndefined();
});

test("devam terminali: yalnız oturum kimliği gönderilir, ad oturum adı, aynı yaşam döngüsü", async () => {
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd !== "pty_spawn_resume") return undefined;
    dataCb("\x1b[1;1R"); // answered before the spawn resolves: queued
    return { id: 11, pid: 99 };
  });
  const t = await openResumeTerminal("f00dcafe-0000-4000-8000-000000000001", "projem");
  const call = invoke.mock.calls.find((c) => c[0] === "pty_spawn_resume")!;
  expect(Object.keys(call[1] as object).sort()).toEqual(["cols", "onExit", "onOutput", "rows", "sessionId"]);
  expect(call[1]).toMatchObject({ sessionId: "f00dcafe-0000-4000-8000-000000000001", cols: 80, rows: 24 });
  expect(invoke).toHaveBeenCalledWith("pty_write", { id: 11, data: "\x1b[1;1R" });
  expect(getTerminals().map((x) => x.id)).toEqual([11]);
  expect(terminalName(t, [])).toBe("projem");
  // Claude inside reports its own name once it is live.
  expect(terminalName(t, [card({ parentPid: 99, name: "canli" })])).toBe("canli");
  const term = t.term as unknown as { opts: Record<string, unknown>; addons: { kind?: string }[] };
  expect(term.opts).toMatchObject({ theme: ubuntuTheme, scrollback: 10000 });
  expect(term.addons.map((a) => a.kind).filter(Boolean)).toEqual(["unicode11", "search", "clipboard"]);
  FakeChannel.all[1].onmessage(0 as never); // exit
  expect(getTerminals()).toHaveLength(0);
});

test("devam terminali: ad yoksa \"Devam: <kısa id>\"; hata atılır ve terminal eklenmez", async () => {
  invoke.mockImplementation(async (cmd: string) => (cmd === "pty_spawn_resume" ? { id: 12, pid: 5 } : undefined));
  const t = await openResumeTerminal("f00dcafe-0000-4000-8000-000000000001");
  expect(terminalName(t, [])).toBe("Devam: f00dcafe");
  // The fallback title follows the language (key + params, not a frozen string).
  setLang("en");
  expect(terminalName(t, [])).toBe("Resume: f00dcafe");
  setLang("az");
  expect(terminalName(t, [])).toBe("Davam: f00dcafe");
  setLang("tr");
  invoke.mockImplementation(async (cmd: string) => {
    if (cmd === "pty_spawn_resume") throw "session_live";
    return undefined;
  });
  await expect(openResumeTerminal("f00dcafe-0000-4000-8000-000000000001", "x")).rejects.toBe("session_live");
  expect(getTerminals().map((x) => x.id)).toEqual([12]);
});

test("openAdoptTerminal_invokes_adopt_session", async () => {
  invoke.mockImplementation(async (cmd: string) => (cmd === "adopt_session" ? { id: 21, pid: 77 } : undefined));
  const t = await openAdoptTerminal("f00dcafe-0000-4000-8000-000000000001", "projem");
  const call = invoke.mock.calls.find((c) => c[0] === "adopt_session")!;
  expect(Object.keys(call[1] as object).sort()).toEqual(["cols", "onExit", "onOutput", "rows", "sessionId"]);
  expect(call[1]).toMatchObject({ sessionId: "f00dcafe-0000-4000-8000-000000000001", cols: 80, rows: 24 });
  expect(terminalName(t, [])).toBe("projem");
  expect(getTerminals().map((x) => x.id)).toEqual([21]);
});

test("a terminal opened in a session's folder sends the folder and is named after it", async () => {
  const t = await openTerminal("C:/isler/pusula");
  expect(invoke).toHaveBeenCalledWith("pty_spawn", expect.objectContaining({ cwd: "C:/isler/pusula" }));
  expect(terminalName(t, [])).toBe("pusula");
  await openTerminal();
  const spawns = invoke.mock.calls.filter(([c]) => c === "pty_spawn");
  expect("cwd" in (spawns[spawns.length - 1][1] as Record<string, unknown>)).toBe(false);
});
