import { WebglAddon } from "@xterm/addon-webgl";

interface GpuAddon {
  onContextLoss(cb: () => void): { dispose(): void };
  dispose(): void;
}

/** A terminal hidden this long gives its WebGL context back. */
export const GPU_IDLE_MS = 60_000;

/**
 * Loads the WebGL renderer (it draws box-drawing and block characters itself
 * with `customGlyphs`, so Claude Code's banner has no gaps). Must be called
 * after `term.open`. On load failure or a lost GPU context the addon is
 * disposed and xterm falls back to its default DOM renderer; `onLost` is
 * told of a lost context. Returns the loaded addon, or null.
 *
 * Each terminal holds its own WebGL context and Chromium keeps only about 16
 * live contexts per page: opening more makes it drop the oldest one, whose
 * terminal then gets onContextLoss and continues on the DOM renderer (box
 * characters may show small gaps there, otherwise it works the same).
 */
export function enableWebgl(
  term: { loadAddon(addon: never): void },
  create: () => GpuAddon = () => new WebglAddon(),
  onLost?: () => void,
): GpuAddon | null {
  let addon: GpuAddon;
  try { addon = create(); } catch { return null; }
  try {
    addon.onContextLoss(() => { addon.dispose(); onLost?.(); });
    term.loadAddon(addon as never);
    return addon;
  } catch {
    try { addon.dispose(); } catch { /* already unusable */ }
    return null;
  }
}

/**
 * The WebGL renderer of one terminal, held only while it is on screen: a
 * terminal hidden for `idleMs` disposes it (its context and glyph textures),
 * and gets a new one when shown again. A lost context is also replaced on
 * the next show. A renderer that cannot be created at all is not retried.
 */
export function gpuRenderer(
  term: { loadAddon(addon: never): void },
  create?: () => GpuAddon,
  idleMs = GPU_IDLE_MS,
) {
  let addon: GpuAddon | null = null;
  let broken = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const release = () => {
    timer = undefined;
    const a = addon;
    addon = null;
    try { a?.dispose(); } catch { /* terminal already gone */ }
  };
  return {
    /** On screen (the element has its real size). */
    shown(): void {
      if (timer !== undefined) { clearTimeout(timer); timer = undefined; }
      if (addon || broken) return;
      let lost = false;
      const a = enableWebgl(term, create, () => { lost = true; if (addon === a) addon = null; });
      if (a && !lost) addon = a; else if (!a) broken = true;
    },
    /** Off screen: the renderer goes after `idleMs` unless shown again. */
    hidden(): void {
      if (addon && timer === undefined) timer = setTimeout(release, idleMs);
    },
    /** Holds a renderer now (tests). */
    get active(): boolean { return addon !== null; },
  };
}
