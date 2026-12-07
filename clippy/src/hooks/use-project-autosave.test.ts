import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useProjectAutosave } from "./use-project-autosave";
import { setTauriInvokeHandler } from "../test/setup";
import type { Region } from "../types";

type Props = Parameters<typeof useProjectAutosave>[0];

const region = (id: string, inSecs: number, outSecs: number): Region => ({ id, inSecs, outSecs });
const base = (over: Partial<Props>): Props => ({
  srcPath: "a.mp4",
  loadedFor: "a.mp4",
  regions: [],
  trackMix: {},
  trackColors: {},
  trackNames: {},
  ...over,
});

let saves: Array<{ srcPath: string; regions: Region[] }>;

beforeEach(() => {
  vi.useFakeTimers();
  saves = [];
  setTauriInvokeHandler((cmd, args) => {
    if (cmd === "save_project") {
      const a = args as { srcPath: string; state: { regions: Region[] } };
      saves.push({ srcPath: a.srcPath, regions: a.state.regions });
    }
  });
});

afterEach(() => {
  vi.useRealTimers();
});

describe("useProjectAutosave", () => {
  it("never saves before the file's project has been read back", () => {
    const { rerender } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({ loadedFor: null }),
    });
    rerender(base({ loadedFor: null, regions: [region("r1", 1, 2)] }));
    vi.advanceTimersByTime(5000);
    expect(saves).toEqual([]);
  });

  it("doesn't write the restored state back", () => {
    const restored = [region("r1", 1, 2)];
    const { rerender } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({ loadedFor: null }),
    });
    rerender(base({ regions: restored }));
    vi.advanceTimersByTime(5000);
    expect(saves).toEqual([]);
  });

  it("saves an edit once, debounced, with the latest state", () => {
    const { rerender } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({}),
    });
    rerender(base({ regions: [region("r1", 1, 2)] }));
    vi.advanceTimersByTime(300);
    rerender(base({ regions: [region("r1", 1, 3)] }));
    vi.advanceTimersByTime(599);
    expect(saves).toEqual([]);
    vi.advanceTimersByTime(1);
    expect(saves).toEqual([{ srcPath: "a.mp4", regions: [region("r1", 1, 3)] }]);
  });

  it("writes the previous file's pending edit when another file opens", () => {
    const edited = [region("r1", 4, 9)];
    const { rerender } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({}),
    });
    rerender(base({ regions: edited }));
    // Opening b.mp4 blanks the editor before its project loads.
    rerender(base({ srcPath: "b.mp4", loadedFor: null, regions: [] }));
    expect(saves).toEqual([{ srcPath: "a.mp4", regions: edited }]);
    vi.advanceTimersByTime(5000);
    expect(saves).toHaveLength(1);
  });

  it("writes a pending edit on unmount", () => {
    const { rerender, unmount } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({}),
    });
    rerender(base({ regions: [region("r1", 1, 2)] }));
    unmount();
    expect(saves).toEqual([{ srcPath: "a.mp4", regions: [region("r1", 1, 2)] }]);
  });

  it("skips a save when an edit is undone before the debounce fires", () => {
    const { rerender } = renderHook((p: Props) => useProjectAutosave(p), {
      initialProps: base({}),
    });
    rerender(base({ regions: [region("r1", 1, 2)] }));
    rerender(base({ regions: [] }));
    vi.advanceTimersByTime(5000);
    expect(saves).toEqual([]);
  });
});
