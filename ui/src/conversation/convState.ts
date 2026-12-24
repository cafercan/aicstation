import type { ConvItem, ConvPage } from "../api";

/** The loaded window of a conversation: items `start .. start + items.length` of `total`. */
export type ConvState = { epoch: number; start: number; total: number; items: ConvItem[] };

/**
 * Merges a page from `getConversationPage` (older items) or
 * `getConversationSince` (replaces the last loaded item and appends).
 * A new epoch, or a page that would leave a gap, replaces the window.
 */
export function applyPage(s: ConvState | null, p: ConvPage): ConvState {
  const fresh = { epoch: p.epoch, start: p.start, total: p.total, items: p.items };
  if (!s || s.epoch !== p.epoch) return fresh;
  // Assumption: an older page always ends exactly at `s.start`; p.start == s.start is a since page.
  if (p.start < s.start) {
    // Anything else (a gap, or reaching into the window after the total shrank) replaces the window.
    if (p.start + p.items.length !== s.start) return fresh;
    return { epoch: s.epoch, start: p.start, total: p.total, items: [...p.items, ...s.items] };
  }
  const at = p.start - s.start;
  if (at > s.items.length) return fresh;
  return { epoch: s.epoch, start: s.start, total: p.total, items: [...s.items.slice(0, at), ...p.items] };
}

export const hasOlder = (s: ConvState): boolean => s.start > 0;

export const lastIndex = (s: ConvState): number => (s.items.length ? s.start + s.items.length - 1 : 0);

/** Items kept loaded while following the newest end (older ones load again on scroll). */
export const MAX_LOADED = 500;

/**
 * Drops the oldest loaded items beyond `max` (they stay fetchable: the
 * window just starts later). For a list following its newest end, so a long
 * live session or a long scroll back does not keep every item in the page.
 */
export function trimOlder(s: ConvState, max = MAX_LOADED): ConvState {
  const extra = s.items.length - max;
  if (extra <= 0) return s;
  return { ...s, start: s.start + extra, items: s.items.slice(extra) };
}
