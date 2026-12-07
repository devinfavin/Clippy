import { beforeEach, describe, expect, it } from "vitest";
import { renderHook } from "@testing-library/react";
import { useBackendPrefsPush } from "./use-backend-prefs-push";
import { setTauriInvokeHandler } from "../test/setup";
import { LS } from "../settings/replay-ls";

let calls: Array<[string, unknown]>;

beforeEach(() => {
  localStorage.clear();
  calls = [];
  setTauriInvokeHandler((cmd, args) => {
    calls.push([cmd, args]);
  });
});

describe("useBackendPrefsPush", () => {
  it("pushes the saved close-to-tray and verbose-diagnostics choices at startup", () => {
    localStorage.setItem(LS.hideOnClose, "true");
    localStorage.setItem(LS.diagVerbose, "false");
    renderHook(() => useBackendPrefsPush());
    expect(calls).toEqual([
      ["set_hide_on_close", { enabled: true }],
      ["set_diag_verbose", { enabled: false }],
    ]);
  });

  it("pushes the defaults when nothing is saved", () => {
    renderHook(() => useBackendPrefsPush());
    expect(calls).toEqual([
      ["set_hide_on_close", { enabled: false }],
      ["set_diag_verbose", { enabled: false }],
    ]);
  });
});
