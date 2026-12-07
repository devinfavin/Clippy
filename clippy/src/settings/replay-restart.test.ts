import { beforeEach, describe, expect, it } from "vitest";
import { LS, replayNeedsRestart, startReplay, stopReplay } from "./replay-ls";
import { setTauriInvokeHandler } from "../test/setup";

beforeEach(async () => {
  localStorage.clear();
  setTauriInvokeHandler(() => undefined);
  await stopReplay();
});

describe("replayNeedsRestart", () => {
  it("is false until the buffer has been started", () => {
    localStorage.setItem(LS.bitrate, "50000");
    expect(replayNeedsRestart()).toBe(false);
  });

  it("flags settings the buffer only reads at start", async () => {
    await startReplay();
    expect(replayNeedsRestart()).toBe(false);
    localStorage.setItem(LS.bitrate, "50000");
    expect(replayNeedsRestart()).toBe(true);
  });

  it("ignores what applies live: app routing and device track names", async () => {
    localStorage.setItem(LS.audioIds, JSON.stringify(["dev1"]));
    await startReplay();
    localStorage.setItem(LS.appRoutes, JSON.stringify({ "obs64.exe": "Aux" }));
    localStorage.setItem(LS.audioNames, JSON.stringify({ dev1: "Game mix" }));
    expect(replayNeedsRestart()).toBe(false);
  });

  it("clears once the buffer stops", async () => {
    await startReplay();
    localStorage.setItem(LS.bitrate, "50000");
    await stopReplay();
    expect(replayNeedsRestart()).toBe(false);
  });
});
