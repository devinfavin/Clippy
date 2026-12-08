import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { logErr } from "../logErr";
import type {
  ProjectState,
  Region,
  TrackColorOverrides,
  TrackMix,
  TrackNameOverrides,
} from "../types";

const DEBOUNCE_MS = 600;

/** Window event that writes the pending edit out now. */
const FLUSH_EVENT = "clippy:flush-edits";

/**
 * Write any edit still waiting out its debounce. For code about to close
 * the window: `save_project` is a synchronous command, handled in order on
 * the backend's main thread, so a flush sent before the close request is
 * on disk before the window goes.
 */
export function flushPendingEdits(): void {
  window.dispatchEvent(new Event(FLUSH_EVENT));
}

type Pending = { path: string; state: ProjectState; json: string; timer: number };

function write(path: string, state: ProjectState) {
  invoke("save_project", { srcPath: path, state }).catch((err) => logErr("save_project", err));
}

/// Debounced save of the project state (regions, crops, speeds, track mix,
/// track colors, track names) to a sidecar JSON next to the proxy cache.
///
/// Saving waits for `loadedFor` to name the open source: until its saved
/// project has been read back, the editor holds a blank state that would
/// overwrite the real one. The state found on disk isn't written back, and
/// switching files writes out the previous file's pending edit at once
/// rather than dropping it.
export function useProjectAutosave(args: {
  srcPath: string | null;
  /** The source whose saved project has been read back (or found absent). */
  loadedFor: string | null;
  regions: Region[];
  trackMix: TrackMix;
  trackColors: TrackColorOverrides;
  trackNames: TrackNameOverrides;
}): void {
  const { srcPath, loadedFor, regions, trackMix, trackColors, trackNames } = args;
  const pending = useRef<Pending | null>(null);
  // What's on disk for `path`, as last read or written.
  const saved = useRef<{ path: string; json: string } | null>(null);

  const flush = () => {
    const p = pending.current;
    if (!p) return;
    window.clearTimeout(p.timer);
    pending.current = null;
    saved.current = { path: p.path, json: p.json };
    write(p.path, p.state);
  };

  useEffect(() => {
    if (pending.current && pending.current.path !== srcPath) flush();
    if (!srcPath || loadedFor !== srcPath) return;

    const state: ProjectState = { version: 1, regions, trackMix, trackColors, trackNames };
    const json = JSON.stringify(state);
    if (saved.current?.path !== srcPath) {
      // First state after the restore: it's what the file already holds.
      saved.current = { path: srcPath, json };
      return;
    }
    if (pending.current) window.clearTimeout(pending.current.timer);
    if (saved.current.json === json) {
      pending.current = null;
      return;
    }
    pending.current = { path: srcPath, state, json, timer: window.setTimeout(flush, DEBOUNCE_MS) };
    // flush only reads refs, so a stale closure is fine.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [srcPath, loadedFor, regions, trackMix, trackColors, trackNames]);

  // Unmounting the editor keeps the last edit — and so does closing the
  // window, which unmounts nothing: the page is simply torn down, and an
  // edit made in the last 600 ms went with it. The title bar's close button
  // asks for a flush first (FLUSH_EVENT). Alt+F4, the taskbar and the tray
  // don't pass through our code, so the page-teardown events and losing
  // focus flush too; those are best effort, the first is the guarantee.
  useEffect(() => {
    const events = [FLUSH_EVENT, "beforeunload", "pagehide", "blur"];
    events.forEach((ev) => window.addEventListener(ev, flush));
    return () => {
      events.forEach((ev) => window.removeEventListener(ev, flush));
      flush();
    };
    // flush only reads refs, so a stale closure is fine.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
}
