import { beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook, waitFor } from "@testing-library/react";
import { useReplayHotkeyPush } from "./use-replay-hotkey-push";
import { setTauriInvokeHandler } from "../test/setup";
import type { Keybind } from "../keybinds";

let calls: Array<[string, unknown]>;
let refuse: string | null;

beforeEach(() => {
  calls = [];
  refuse = null;
  setTauriInvokeHandler((cmd, args) => {
    calls.push([cmd, args]);
    if (refuse) throw refuse;
  });
});

const setup = (binding: Keybind) => {
  const onRejected = vi.fn();
  const hook = renderHook(({ b }) => useReplayHotkeyPush(b, onRejected), {
    initialProps: { b: binding },
  });
  return { ...hook, onRejected };
};

describe("useReplayHotkeyPush", () => {
  it("pushes the binding, and again only when the keys change", () => {
    const { rerender } = setup({ key: "t", ctrl: true, shift: true });
    expect(calls).toEqual([["replay_set_save_hotkey", { shortcut: "Ctrl+Shift+T" }]]);

    // A new object for the same keys is not a rebind.
    rerender({ b: { key: "t", ctrl: true, shift: true } });
    expect(calls).toHaveLength(1);

    rerender({ b: { key: "F10", alt: true } });
    expect(calls[1]).toEqual(["replay_set_save_hotkey", { shortcut: "Alt+F10" }]);
  });

  it("tells the user when the OS refuses the binding", async () => {
    refuse = "Couldn't use Ctrl+Shift+T as the save hotkey. Alt+F10 is still the save hotkey.";
    const { onRejected } = setup({ key: "t", ctrl: true, shift: true });
    await waitFor(() => expect(onRejected).toHaveBeenCalledWith(refuse));
  });

  it("stays quiet when the binding is accepted", async () => {
    const { onRejected } = setup({ key: "F10", alt: true });
    await Promise.resolve();
    expect(onRejected).not.toHaveBeenCalled();
  });

  it("pushes nothing for a binding the OS can't take", () => {
    setup({ key: "Shift" });
    expect(calls).toEqual([]);
  });
});
