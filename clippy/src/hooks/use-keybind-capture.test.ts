import { describe, expect, it } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { useState } from "react";
import { useKeybindCapture } from "./use-keybind-capture";
import { DEFAULT_KEYBINDS, type ActionId, type Keybinds } from "../keybinds";

function useHarness(active: boolean) {
  const [listeningAction, setListeningAction] = useState<ActionId | null>(null);
  const [keybinds, setKeybinds] = useState<Keybinds>(DEFAULT_KEYBINDS);
  useKeybindCapture({ active, listeningAction, setListeningAction, setKeybinds });
  return { listeningAction, setListeningAction, keybinds };
}

const press = (key: string) =>
  act(() => {
    window.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true }));
  });

describe("useKeybindCapture", () => {
  it("records the next key while active", () => {
    const { result } = renderHook(({ active }) => useHarness(active), {
      initialProps: { active: true },
    });
    act(() => result.current.setListeningAction("playPause"));
    press("k");
    expect(result.current.listeningAction).toBeNull();
    expect(result.current.keybinds.playPause).not.toEqual(DEFAULT_KEYBINDS.playPause);
  });

  it("cancels a pending recording when Settings closes, leaving the binding alone", () => {
    const { result, rerender } = renderHook(({ active }) => useHarness(active), {
      initialProps: { active: true },
    });
    act(() => result.current.setListeningAction("playPause"));
    rerender({ active: false });
    expect(result.current.listeningAction).toBeNull();
    press("k");
    expect(result.current.keybinds.playPause).toEqual(DEFAULT_KEYBINDS.playPause);
  });
});
