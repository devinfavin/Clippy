import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { Sidebar } from "./Sidebar";
import type { SavedReplay } from "./clips";
import { setTauriInvokeHandler } from "../test/setup";
import type { ReplayStatus } from "../useReplayState";

vi.mock("../useReplayState", async () => {
  const actual = await vi.importActual<typeof import("../useReplayState")>("../useReplayState");
  return { ...actual, useReplayStatus: vi.fn<() => ReplayStatus>(() => ({ state: "Idle" })) };
});
import { useReplayStatus } from "../useReplayState";

function withStatus(s: ReplayStatus) {
  (useReplayStatus as unknown as ReturnType<typeof vi.fn>).mockReturnValue(s);
}

const base = { opened: false, edited: false, starred: false, size_bytes: 1_073_741_824, modified_secs: 0 };
const clips: SavedReplay[] = [
  { ...base, path: "C:\\R\\a.mp4", name: "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", starred: true },
  { ...base, path: "C:\\R\\b.mp4", name: "Clippy_Replay_Deadlock_2026-12-04_19-30-02.mp4" },
  { ...base, path: "C:\\R\\c.mp4", name: "Raid kill.mp4", game: "World of Warcraft" },
];

let calls: string[];
beforeEach(() => {
  calls = [];
  localStorage.clear();
  withStatus({ state: "Idle" });
  setTauriInvokeHandler((cmd) => {
    calls.push(cmd);
    return null;
  });
});

function renderSidebar(over: Partial<React.ComponentProps<typeof Sidebar>> = {}) {
  const props: React.ComponentProps<typeof Sidebar> = {
    clips,
    showing: "library",
    filter: { kind: "all" },
    onFilter: vi.fn(),
    openPath: null,
    onBackToEditor: vi.fn(),
    onOpenSettings: vi.fn(),
    settingsOpen: false,
    ...over,
  };
  render(<Sidebar {...props} />);
  return props;
}

describe("Sidebar", () => {
  it("lists clips, starred and games with counts, and filters on click", () => {
    const p = renderSidebar();
    expect(screen.getByRole("button", { name: /^Clips\s*3$/ })).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", { name: /^Starred\s*1$/ })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Deadlock\s*2/ }));
    expect(p.onFilter).toHaveBeenCalledWith({ kind: "game", game: "Deadlock" });
    expect(screen.getByRole("button", { name: /World of Warcraft\s*1/ })).toBeInTheDocument();
  });

  it("shows the clip being edited, and goes back to it", () => {
    const p = renderSidebar({ openPath: clips[2].path, showing: "editor" });
    const item = screen.getByRole("button", { name: /Editing/ });
    expect(item).toHaveTextContent("Raid kill");
    expect(item).toHaveAttribute("aria-current", "page");
    expect(screen.getByRole("button", { name: /^Clips/ })).not.toHaveAttribute("aria-current");
    fireEvent.click(item);
    expect(p.onBackToEditor).toHaveBeenCalled();
  });

  it("saves the replay from the recording card while a game is captured", () => {
    withStatus({ state: "Active", window_title: "Deadlock", buffered_secs: 180 });
    renderSidebar();
    expect(screen.getByText("Recording")).toBeInTheDocument();
    expect(screen.getByText("Deadlock", { selector: ".rec-card-sub" })).toBeInTheDocument();
    expect(screen.getByText("3:00")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Save replay" }));
    expect(calls).toContain("replay_save");
  });

  it("only offers Save while capturing", () => {
    withStatus({ state: "Watching" });
    renderSidebar();
    expect(screen.getByRole("button", { name: "Save replay" })).toBeDisabled();
  });

  it("points to Settings when the buffer is off", () => {
    const p = renderSidebar();
    expect(screen.queryByRole("button", { name: "Save replay" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: /Replay buffer is off/ }));
    expect(p.onOpenSettings).toHaveBeenCalledWith("replay");
  });

  it("measures storage against the cap", () => {
    localStorage.setItem("clippy.storage.cap_gb", "10");
    renderSidebar();
    expect(screen.getByText("3.00 GB of 10.0 GB")).toBeInTheDocument();
  });
});
