import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { keybindToShortcutString, type Keybind } from "../keybinds";
import { logErr } from "../logErr";

/// Push the save-replay binding to the OS whenever it changes. Backend
/// re-registers the global shortcut so it works while a game is focused.
///
/// The OS can refuse a binding (another app holds it). `onRejected` gets the
/// backend's message, which says which hotkey is in force instead: a rebind
/// that silently didn't take is a save that silently doesn't happen.
export function useReplayHotkeyPush(
  saveReplayBinding: Keybind,
  onRejected: (message: string) => void,
): void {
  // Keyed on the shortcut text, not the binding object: a new object for
  // the same keys is not a rebind.
  const shortcut = keybindToShortcutString(saveReplayBinding);
  const onRejectedRef = useRef(onRejected);
  useEffect(() => {
    onRejectedRef.current = onRejected;
  }, [onRejected]);
  useEffect(() => {
    if (!shortcut) return;
    pushSaveHotkey(shortcut, (m) => onRejectedRef.current(m));
  }, [shortcut]);
}

/// Ask the backend to make `shortcut` the save hotkey.
export function pushSaveHotkey(shortcut: string, onRejected: (message: string) => void): void {
  invoke("replay_set_save_hotkey", { shortcut }).catch((e) => {
    logErr("replay_set_save_hotkey", e);
    onRejected(String(e));
  });
}
