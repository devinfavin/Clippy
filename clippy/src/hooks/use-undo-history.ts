import { useCallback, useEffect, useRef, useState } from "react";
import type { Region, TrackColorOverrides, TrackMix, TrackNameOverrides } from "../types";

/** The editor state undo covers: what the project file saves. */
export type EditSnapshot = {
  regions: Region[];
  trackMix: TrackMix;
  trackColors: TrackColorOverrides;
  trackNames: TrackNameOverrides;
};

/** Changes closer together than this are one step (a drag, a slider). */
const COALESCE_MS = 500;
const MAX_STEPS = 200;

const same = (a: EditSnapshot, b: EditSnapshot) =>
  a.regions === b.regions &&
  a.trackMix === b.trackMix &&
  a.trackColors === b.trackColors &&
  a.trackNames === b.trackNames;

/// Undo / redo over the editor's project state. Watches the state instead of
/// wrapping every setter: each change pushes the state before it, and a
/// burst of changes (dragging a region edge, moving a volume slider) is one
/// step. History starts over when `scope` changes — the open file once its
/// saved project has loaded — and records nothing while it's null.
export function useUndoHistory(args: {
  scope: string | null;
  state: EditSnapshot;
  apply: (s: EditSnapshot) => void;
  now?: () => number;
}): { undo: () => void; redo: () => void; canUndo: boolean; canRedo: boolean } {
  const { scope, state, apply } = args;
  const now = args.now ?? (() => performance.now());
  const past = useRef<EditSnapshot[]>([]);
  const future = useRef<EditSnapshot[]>([]);
  const current = useRef<EditSnapshot>(state);
  const scopeRef = useRef<string | null>(null);
  // State an undo/redo just applied: seeing it again isn't a new edit.
  const applied = useRef<EditSnapshot | null>(null);
  const lastChange = useRef(-Infinity);
  const [, setVersion] = useState(0);
  const bump = () => setVersion((v) => v + 1);

  useEffect(() => {
    if (scope !== scopeRef.current) {
      scopeRef.current = scope;
      past.current = [];
      future.current = [];
      current.current = state;
      applied.current = null;
      lastChange.current = -Infinity;
      bump();
      return;
    }
    if (scope == null || same(state, current.current)) return;
    if (applied.current && same(state, applied.current)) {
      applied.current = null;
      current.current = state;
      return;
    }
    applied.current = null;
    const t = now();
    if (t - lastChange.current >= COALESCE_MS || past.current.length === 0) {
      past.current.push(current.current);
      if (past.current.length > MAX_STEPS) past.current.shift();
    }
    lastChange.current = t;
    future.current = [];
    current.current = state;
    bump();
    // `now` and `apply` are read fresh each run; only state changes matter.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scope, state.regions, state.trackMix, state.trackColors, state.trackNames]);

  const step = useCallback(
    (from: React.MutableRefObject<EditSnapshot[]>, to: React.MutableRefObject<EditSnapshot[]>) => {
      const target = from.current.pop();
      if (!target) return;
      to.current.push(current.current);
      current.current = target;
      applied.current = target;
      // The next edit starts a new step rather than merging into this one.
      lastChange.current = -Infinity;
      apply(target);
      bump();
    },
    [apply]
  );

  return {
    undo: useCallback(() => step(past, future), [step]),
    redo: useCallback(() => step(future, past), [step]),
    canUndo: past.current.length > 0,
    canRedo: future.current.length > 0,
  };
}
