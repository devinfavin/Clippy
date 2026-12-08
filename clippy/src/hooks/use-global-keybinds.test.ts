import { describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useGlobalKeybinds } from "./use-global-keybinds";
import { DEFAULT_KEYBINDS, type ActionId } from "../keybinds";
import type { Phase } from "../types";

type Props = Parameters<typeof useGlobalKeybinds>[0];
const ready: Phase = { kind: "ready" };

function setup(over: Partial<Props> = {}) {
  const dispatch = vi.fn<(a: ActionId) => void>();
  const props: Props = {
    keybinds: DEFAULT_KEYBINDS,
    listeningAction: null,
    phase: ready,
    blocked: false,
    dispatch,
    ...over,
  };
  const hook = renderHook((p: Props) => useGlobalKeybinds(p), { initialProps: props });
  return { dispatch, props, ...hook };
}

const press = (key: string, init: KeyboardEventInit = {}) =>
  window.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true, ...init }));

describe("useGlobalKeybinds", () => {
  it("dispatches a bound key in the editor", () => {
    const { dispatch } = setup();
    press(" ");
    expect(dispatch).toHaveBeenCalledWith("playPause");
  });

  it("leaves every key alone while a modal is open", () => {
    const { dispatch, props, rerender } = setup({ blocked: true });
    press(" ");
    press("z", { ctrlKey: true });
    press("y", { ctrlKey: true });
    expect(dispatch).not.toHaveBeenCalled();

    // The modal closes: shortcuts are back.
    rerender({ ...props, blocked: false });
    press(" ");
    expect(dispatch).toHaveBeenCalledTimes(1);
  });

  it("only opens a file before one is loaded", () => {
    const { dispatch } = setup({ phase: { kind: "idle" } });
    press(" ");
    expect(dispatch).not.toHaveBeenCalled();
  });
});
