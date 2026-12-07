import { useEffect } from "react";
import { captureKeybind, type ActionId, type Keybinds } from "../keybinds";

/// Capture next keypress when listening to bind a new shortcut. Esc cancels
/// without writing; any other capturable keystroke updates the bound action.
/// Recording only lasts while `active` (Settings open on its Keyboard tab):
/// closing Settings or switching tabs cancels it, so a later keypress
/// elsewhere can't silently rebind the action.
export function useKeybindCapture(args: {
  active: boolean;
  listeningAction: ActionId | null;
  setListeningAction: React.Dispatch<React.SetStateAction<ActionId | null>>;
  setKeybinds: React.Dispatch<React.SetStateAction<Keybinds>>;
}): void {
  const { active, listeningAction, setListeningAction, setKeybinds } = args;
  useEffect(() => {
    if (!active && listeningAction) setListeningAction(null);
  }, [active, listeningAction, setListeningAction]);
  useEffect(() => {
    if (!listeningAction) return;
    const onKey = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === "Escape" && !e.ctrlKey && !e.shiftKey && !e.altKey) {
        setListeningAction(null);
        return;
      }
      const captured = captureKeybind(e);
      if (!captured) return;
      setKeybinds((prev) => ({ ...prev, [listeningAction]: captured }));
      setListeningAction(null);
    };
    window.addEventListener("keydown", onKey, { capture: true });
    return () => window.removeEventListener("keydown", onKey, { capture: true } as AddEventListenerOptions);
  }, [listeningAction, setListeningAction, setKeybinds]);
}
