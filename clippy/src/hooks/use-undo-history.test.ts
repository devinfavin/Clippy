import { describe, expect, it } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useState } from "react";
import { useUndoHistory, type EditSnapshot } from "./use-undo-history";
import type { Region } from "../types";

const r = (id: string, inSecs: number, outSecs: number): Region => ({ id, inSecs, outSecs });
const empty: EditSnapshot = { regions: [], trackMix: {}, trackColors: {}, trackNames: {} };

/** Editor stand-in: state plus the hook, with a controllable clock. */
function useEditor(scope: string | null, clock: { t: number }) {
  const [s, setS] = useState<EditSnapshot>(empty);
  const history = useUndoHistory({ scope, state: s, apply: setS, now: () => clock.t });
  return { s, setS, ...history };
}

function setup(scope: string | null = "a.mp4") {
  const clock = { t: 0 };
  const hook = renderHook(({ scope }) => useEditor(scope, clock), { initialProps: { scope } });
  const edit = (regions: Region[], dt = 1000) =>
    act(() => {
      clock.t += dt;
      hook.result.current.setS((p) => ({ ...p, regions }));
    });
  return { ...hook, clock, edit };
}

describe("useUndoHistory", () => {
  it("undoes and redoes edits one at a time", () => {
    const { result, edit } = setup();
    edit([r("a", 1, 2)]);
    edit([r("a", 1, 2), r("b", 3, 4)]);
    expect(result.current.canUndo).toBe(true);

    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([r("a", 1, 2)]);
    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([]);
    expect(result.current.canUndo).toBe(false);

    act(() => result.current.redo());
    act(() => result.current.redo());
    expect(result.current.s.regions).toEqual([r("a", 1, 2), r("b", 3, 4)]);
    expect(result.current.canRedo).toBe(false);
  });

  it("treats a burst of changes (a drag) as one step", () => {
    const { result, edit } = setup();
    edit([r("a", 1, 2)]);
    // Grab the edge a moment later, then move it every frame.
    edit([r("a", 1, 2.1)], 800);
    for (let out = 2.2; out <= 3; out += 0.1) edit([r("a", 1, out)], 16);
    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([r("a", 1, 2)]);
  });

  it("a new edit after undo drops the redo branch", () => {
    const { result, edit } = setup();
    edit([r("a", 1, 2)]);
    edit([r("b", 5, 6)]);
    act(() => result.current.undo());
    edit([r("c", 7, 8)]);
    expect(result.current.canRedo).toBe(false);
    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([r("a", 1, 2)]);
  });

  it("an edit right after an undo is its own step", () => {
    const { result, edit } = setup();
    edit([r("a", 1, 2)]);
    edit([r("b", 5, 6)]);
    act(() => result.current.undo());
    edit([r("c", 7, 8)], 10);
    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([r("a", 1, 2)]);
  });

  it("starts over for another file and records nothing while unscoped", () => {
    const { result, edit, rerender } = setup();
    edit([r("a", 1, 2)]);
    rerender({ scope: null });
    edit([]); // the editor blanks while the next file loads
    rerender({ scope: "b.mp4" });
    expect(result.current.canUndo).toBe(false);
    edit([r("b", 1, 2)]);
    act(() => result.current.undo());
    expect(result.current.s.regions).toEqual([]);
  });
});
