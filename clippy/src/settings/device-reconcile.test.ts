import { describe, expect, it } from "vitest";
import { reconcileDevices } from "./device-reconcile";

const chat = { id: "new-chat", name: "SteelSeries Sonar - Chat" };
const mic = { id: "mic", name: "Yeti Classic" };

describe("reconcileDevices", () => {
  it("records the Windows name of connected selections", () => {
    const r = reconcileDevices(["mic"], [mic], {}, {});
    expect(r.osNames).toEqual({ mic: "Yeti Classic" });
    expect(r.selected).toEqual(["mic"]);
    expect(r.missing).toEqual([]);
    expect(r.changed).toBe(true);
  });

  it("is a no-op once names are recorded", () => {
    const r = reconcileDevices(["mic"], [mic], {}, { mic: "Yeti Classic" });
    expect(r.changed).toBe(false);
  });

  it("migrates a vanished ID to the device with its recorded name, keeping the label", () => {
    const r = reconcileDevices(
      ["old-chat"],
      [chat],
      { "old-chat": "Chat" },
      { "old-chat": "SteelSeries Sonar - Chat" },
    );
    expect(r.selected).toEqual(["new-chat"]);
    expect(r.customNames).toEqual({ "new-chat": "Chat" });
    expect(r.osNames).toEqual({ "new-chat": "SteelSeries Sonar - Chat" });
    expect(r.missing).toEqual([]);
  });

  it("drops a stale entry when its device is already selected under the new ID", () => {
    const r = reconcileDevices(
      ["old-chat", "new-chat"],
      [chat],
      { "old-chat": "Chat", "new-chat": "Voice" },
      { "old-chat": "SteelSeries Sonar - Chat" },
    );
    expect(r.selected).toEqual(["new-chat"]);
    // The directly-selected device keeps its own label.
    expect(r.customNames).toEqual({ "new-chat": "Voice" });
  });

  it("keeps unmatched selections and reports them missing", () => {
    // Saved before names were recorded — nothing to match on.
    const r = reconcileDevices(["ghost"], [mic], { ghost: "Music" }, {});
    expect(r.selected).toEqual(["ghost"]);
    expect(r.missing).toEqual(["ghost"]);
    expect(r.customNames).toEqual({ ghost: "Music" });
  });

  it("treats a name shared by several devices as missing, not a guess", () => {
    const a = { id: "a", name: "Speakers" };
    const b = { id: "b", name: "Speakers" };
    const r = reconcileDevices(["gone"], [a, b], {}, { gone: "Speakers" });
    expect(r.missing).toEqual(["gone"]);
  });
});
