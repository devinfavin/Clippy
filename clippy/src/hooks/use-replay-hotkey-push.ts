import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { keybindToShortcutString, type Keybind } from "../keybinds";
import { logErr } from "../logErr";

/// Push the save-replay binding to the OS whenever it changes. Backend
/// re-registers the global shortcut so it works while a game is focused.
export function useReplayHotkeyPush(saveReplayBinding: Keybind): void {
  useEffect(() => {
    const s = keybindToShortcutString(saveReplayBinding);
    if (!s) return;
    invoke("replay_set_save_hotkey", { shortcut: s }).catch((e) =>
      logErr("replay_set_save_hotkey", e)
    );
  }, [saveReplayBinding]);
}
