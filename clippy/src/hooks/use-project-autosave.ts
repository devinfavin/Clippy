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

  // Closing the window or unmounting the editor keeps the last edit.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => () => flush(), []);
}
