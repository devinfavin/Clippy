import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ClipsLibrary } from "./ClipsLibrary";
import { setTauriInvokeHandler } from "../test/setup";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));

const DIR = "C:\\Replays\\";
const now = Math.floor(Date.now() / 1000);
const clips = [
  { path: DIR + "Clippy_Replay_World_of_Warcraft_2026-12-07_05-14-08.mp4", name: "Clippy_Replay_World_of_Warcraft_2026-12-07_05-14-08.mp4", size_bytes: 180e6, modified_secs: now - 60, starred: false },
  { path: DIR + "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", name: "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", size_bytes: 96e6, modified_secs: now - 86400 * 3, starred: true },
  { path: DIR + "Raid kill.mp4", name: "Raid kill.mp4", size_bytes: 150e6, modified_secs: now - 500, starred: false },
];

let calls: Array<[string, unknown]>;

beforeEach(() => {
  calls = [];
  setTauriInvokeHandler((cmd, args) => {
    calls.push([cmd, args]);
    if (cmd === "storage_list_replays") return clips.map((c) => ({ ...c }));
    if (cmd === "get_replay_status") return { state: "Idle" };
    return null;
  });
  // jsdom has no IntersectionObserver; cards don't need thumbnails here.
  vi.stubGlobal(
    "IntersectionObserver",
    class {
      observe() {}
      disconnect() {}
    }
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
});

const noop = () => {};

describe("ClipsLibrary", () => {
  it("groups clips by game and titles them", async () => {
    render(
      <ClipsLibrary onOpenDialog={noop} onLoadPath={noop} onOpenSettings={noop} openPath={null} onBackToEditor={noop} onReleasePath={noop} />
    );
    expect(await screen.findByRole("heading", { name: /World of Warcraft/ })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: /Deadlock/ })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: /Other videos/ })).toBeInTheDocument();
    expect(screen.getByText("Raid kill")).toBeInTheDocument();
    expect(screen.getByText("3 clips · 406 MB")).toBeInTheDocument();
  });

  it("stars a clip through the backend", async () => {
    render(
      <ClipsLibrary onOpenDialog={noop} onLoadPath={noop} onOpenSettings={noop} openPath={null} onBackToEditor={noop} onReleasePath={noop} />
    );
    await screen.findByText("Raid kill");
    fireEvent.click(screen.getAllByRole("button", { name: "Star" })[0]);
    expect(calls.some(([c, a]) => c === "storage_set_starred" && (a as { starred: boolean }).starred)).toBe(true);
  });

  it("opens a clip, and goes back instead when it's the open one", async () => {
    const onLoadPath = vi.fn();
    const onBack = vi.fn();
    render(
      <ClipsLibrary onOpenDialog={noop} onLoadPath={onLoadPath} onOpenSettings={noop} openPath={clips[0].path} onBackToEditor={onBack} onReleasePath={noop} />
    );
    await screen.findByText("Raid kill");
    fireEvent.click(screen.getByRole("button", { name: "Open Raid kill" }));
    expect(onLoadPath).toHaveBeenCalledWith(clips[2].path);
    fireEvent.click(screen.getByRole("button", { name: /Back to World of Warcraft/ }));
    expect(onBack).toHaveBeenCalled();
  });

  it("closes the open clip before moving it to the Recycle Bin", async () => {
    const onRelease = vi.fn();
    render(
      <ClipsLibrary onOpenDialog={noop} onLoadPath={noop} onOpenSettings={noop} openPath={clips[2].path} onBackToEditor={noop} onReleasePath={onRelease} />
    );
    await screen.findByText("Raid kill");
    const menus = screen.getAllByRole("button", { name: "More actions" });
    // Groups: WoW, Deadlock, Other videos → Raid kill's menu is last.
    fireEvent.click(menus[menus.length - 1]);
    fireEvent.click(screen.getByRole("menuitem", { name: "Move to Recycle Bin" }));
    expect(onRelease).toHaveBeenCalledWith(clips[2].path);
    await waitFor(() => expect(calls.some(([c]) => c === "library_trash")).toBe(true));
  });

  it("shows the hero when there are no clips and nothing is open", async () => {
    setTauriInvokeHandler((cmd) =>
      cmd === "storage_list_replays" ? [] : cmd === "get_replay_status" ? { state: "Idle" } : null
    );
    render(
      <ClipsLibrary onOpenDialog={noop} onLoadPath={noop} onOpenSettings={noop} openPath={null} onBackToEditor={noop} onReleasePath={noop} />
    );
    expect(await screen.findByText(/Capture the play/)).toBeInTheDocument();
  });
});
