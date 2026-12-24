/**
 * Whether the main window is on screen (not hidden to the tray, not
 * minimized). WebView2 keeps `document.hidden` false for a window hidden to
 * the tray, so the backend reports it ("main-on-screen"); polls that only
 * matter to a visible window check {@link isOnScreen} before asking.
 */
import { listen } from "@tauri-apps/api/event";
import { onTestReset } from "./prefs";

let onScreen = true;
const listeners = new Set<(on: boolean) => void>();

export function isOnScreen(): boolean {
  return onScreen && !(typeof document !== "undefined" && document.hidden);
}

/** Called with the new state when the window goes off or on screen. */
export function subscribeOnScreen(cb: (on: boolean) => void): () => void {
  listeners.add(cb);
  return () => { listeners.delete(cb); };
}

/** Sets the state (the backend event, and tests). */
export function setOnScreen(on: boolean): void {
  if (on === onScreen) return;
  onScreen = on;
  for (const l of [...listeners]) l(on);
}

/** Follows the backend's reports; returns the unlisten function. */
export async function watchOnScreen(): Promise<() => void> {
  const un = await listen<boolean>("main-on-screen", (e) => setOnScreen(e.payload));
  const onVis = () => { for (const l of [...listeners]) l(isOnScreen()); };
  document.addEventListener("visibilitychange", onVis);
  return () => { un(); document.removeEventListener("visibilitychange", onVis); };
}

onTestReset(() => { onScreen = true; listeners.clear(); });
