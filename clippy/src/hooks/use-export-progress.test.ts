import { describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useState } from "react";
import type { ExportProgress, ExportRun } from "../types";

type Handler = (event: { payload: ExportProgress }) => void;
const handlers = new Map<string, Handler>();
vi.mock("@tauri-apps/api/event", () => ({
  listen: (name: string, handler: Handler) => {
    handlers.set(name, handler);
    return Promise.resolve(() => handlers.delete(name));
  },
}));

import { useExportProgress } from "./use-export-progress";

function setup(initial: ExportRun | null) {
  return renderHook(() => {
    const [run, setRun] = useState<ExportRun | null>(initial);
    useExportProgress(setRun);
    return run;
  });
}

const emit = (progress: number) =>
  act(() => handlers.get("export:progress")!({ payload: { progress, elapsed_secs: 1 } }));

describe("useExportProgress", () => {
  it("moves the running export's progress, keeping its clip count", () => {
    const { result } = setup({ progress: 0, current: 2, total: 5 });
    emit(0.4);
    expect(result.current).toEqual({ progress: 0.4, current: 2, total: 5 });
  });

  it("ignores a late event once the export is over", () => {
    const { result } = setup(null);
    emit(0.9);
    expect(result.current).toBeNull();
  });
});
