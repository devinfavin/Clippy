import { useEffect } from "react";
import {
  GLOBAL_ACTIONS,
  REDO_ALIAS,
  matchesBinding,
  type ActionId,
  type Keybinds,
} from "../keybinds";
import type { Phase } from "../types";

/// Window-level keydown handler that dispatches in-app actions when the
/// user presses a bound shortcut. Suppressed while a modal is open (`blocked`),
/// while the keybind editor is capturing, while typing into INPUT/TEXTAREA,
/// and (for non-openFile actions) when the editor isn't in a ready/exporting
/// phase.
export function useGlobalKeybinds(args: {
  keybinds: Keybinds;
  listeningAction: ActionId | null;
  phase: Phase;
  /** A modal is covering the editor: its keys are its own. Without this,
   *  Space in the export dialog played the video underneath, and I / O /
   *  Ctrl+Z edited regions the user couldn't see. */
  blocked: boolean;
  dispatch: (action: ActionId) => void;
}): void {
  const { keybinds, listeningAction, phase, blocked, dispatch } = args;
  useEffect(() => {
    if (blocked) return;
    const onKey = (e: KeyboardEvent) => {
      // Don't fire app shortcuts while the keybind editor is capturing.
      if (listeningAction != null) return;
      // openFile is allowed even before a video is loaded; everything else needs a ready/exporting phase.
      const tag = (e.target as HTMLElement | null)?.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA") return;

      for (const action of Object.keys(keybinds) as ActionId[]) {
        // Global actions are routed by the OS hotkey, not the in-app dispatch.
        if (GLOBAL_ACTIONS.has(action)) continue;
        if (matchesBinding(e, keybinds[action])) {
          if (action !== "openFile" && phase.kind !== "ready" && phase.kind !== "exporting") return;
          e.preventDefault();
          dispatch(action);
          return;
        }
      }
      // Nothing claimed the key: Ctrl+Y redoes, as elsewhere on Windows.
      if (matchesBinding(e, REDO_ALIAS) && (phase.kind === "ready" || phase.kind === "exporting")) {
        e.preventDefault();
        dispatch("redo");
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [keybinds, listeningAction, phase, blocked, dispatch]);
}
