import { useEffect } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { ExportProgress, ExportRun } from "../types";

export function useExportProgress(
  setExportRun: React.Dispatch<React.SetStateAction<ExportRun | null>>,
): void {
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    listen<ExportProgress>("export:progress", (event) => {
      setExportRun((run) => (run ? { ...run, progress: event.payload.progress } : run));
    }).then((u) => (unlisten = u));
    return () => {
      unlisten?.();
    };
    // setExportRun is a setState dispatcher, stable across renders
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
}
