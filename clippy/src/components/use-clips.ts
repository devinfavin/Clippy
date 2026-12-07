import { useCallback, useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { logErr } from "../logErr";
import type { SavedReplay } from "./clips";

/**
 * The saved-replay list behind the sidebar and the clips library. Re-read
 * on every save, and whenever the library comes into view — opening or
 * editing a clip changes its Opened column.
 */
export function useClips(libraryVisible: boolean) {
  const [clips, setClips] = useState<SavedReplay[] | null>(null);

  const refresh = useCallback(() => {
    invoke<SavedReplay[]>("storage_list_replays", {})
      .then(setClips)
      .catch((e) => {
        logErr("storage_list_replays", e);
        setClips((cs) => cs ?? []);
      });
  }, []);

  useEffect(() => {
    const unlisten = listen("replay://saved", () => refresh());
    return () => {
      void unlisten.then((u) => u());
    };
  }, [refresh]);

  useEffect(() => {
    if (libraryVisible) refresh();
  }, [libraryVisible, refresh]);

  // The sidebar's counts need the list even when the app starts in the editor.
  const [startedInEditor] = useState(!libraryVisible);
  useEffect(() => {
    if (startedInEditor) refresh();
  }, [startedInEditor, refresh]);

  return { clips, setClips, refresh };
}
