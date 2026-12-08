import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { useState } from "react";
import { ClipsLibrary } from "./ClipsLibrary";
import type { ClipFilter, SavedReplay } from "./clips";
import { setTauriInvokeHandler } from "../test/setup";

const DIR = "C:\\Replays\\";
const now = Math.floor(Date.now() / 1000);
const base = { starred: false, opened: false, edited: false };
const clips: SavedReplay[] = [
  { ...base, path: DIR + "Clippy_Replay_World_of_Warcraft_2026-12-07_05-14-08.mp4", name: "Clippy_Replay_World_of_Warcraft_2026-12-07_05-14-08.mp4", size_bytes: 180e6, modified_secs: now - 60 },
  { ...base, path: DIR + "Raid kill.mp4", name: "Raid kill.mp4", size_bytes: 150e6, modified_secs: now - 500, opened: true },
  { ...base, path: DIR + "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", name: "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", size_bytes: 96e6, modified_secs: now - 86400 * 3, starred: true, opened: true, edited: true },
];

let calls: Array<[string, unknown]>;

beforeEach(() => {
  calls = [];
  localStorage.clear();
  setTauriInvokeHandler((cmd, args) => {
    calls.push([cmd, args]);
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

function Harness(props: {
  initial?: SavedReplay[];
  filter?: ClipFilter;
  openPath?: string | null;
  onLoadPath?: (p: string) => void;
  onBackToEditor?: () => void;
  onReleasePath?: (p: string) => void;
}) {
  const [list, setList] = useState<SavedReplay[] | null>(props.initial ?? clips.map((c) => ({ ...c })));
  return (
    <ClipsLibrary
      clips={list}
      setClips={setList}
      refresh={noop}
      filter={props.filter ?? { kind: "all" }}
      onOpenDialog={noop}
      onLoadPath={props.onLoadPath ?? noop}
      onOpenSettings={noop}
      openPath={props.openPath ?? null}
      onBackToEditor={props.onBackToEditor ?? noop}
      onReleasePath={props.onReleasePath ?? noop}
    />
  );
}

describe("ClipsLibrary — cards", () => {
  it("shows the latest save, then play sessions by day", () => {
    render(<Harness />);
    const latest = screen.getByRole("region", { name: "Latest save" });
    expect(within(latest).getByText("World of Warcraft")).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: /^Today/ })).toBeInTheDocument();
    expect(screen.getByText("Raid kill")).toBeInTheDocument();
    expect(screen.getByText("3 clips · 406 MB")).toBeInTheDocument();
  });

  it("titles the library by the sidebar's filter", () => {
    render(<Harness filter={{ kind: "game", game: "Deadlock" }} />);
    expect(screen.getByRole("heading", { name: "Deadlock", level: 2 })).toBeInTheDocument();
    expect(screen.getByText("1 clip · 92 MB")).toBeInTheDocument();
  });

  it("stars a clip through the backend", () => {
    render(<Harness />);
    fireEvent.click(screen.getByRole("button", { name: /^★ Star$/ }));
    expect(calls.some(([c, a]) => c === "storage_set_starred" && (a as { starred: boolean }).starred)).toBe(true);
    expect(screen.getByRole("button", { name: /Starred/ })).toHaveAttribute("aria-pressed", "true");
  });

  it("opens a clip, and goes back instead when it's the open one", () => {
    const onLoadPath = vi.fn();
    const onBack = vi.fn();
    render(<Harness openPath={clips[0].path} onLoadPath={onLoadPath} onBackToEditor={onBack} />);
    fireEvent.click(screen.getByRole("button", { name: "Open Raid kill" }));
    expect(onLoadPath).toHaveBeenCalledWith(clips[1].path);
    fireEvent.click(screen.getByRole("button", { name: "Back to editor" }));
    expect(onBack).toHaveBeenCalled();
  });

  it("closes the open clip before moving it to the Recycle Bin", async () => {
    const onRelease = vi.fn();
    render(<Harness openPath={clips[1].path} onReleasePath={onRelease} />);
    const card = screen.getByRole("button", { name: "Open Raid kill" }).closest(".clip-card") as HTMLElement;
    fireEvent.click(within(card).getByRole("button", { name: "More actions" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Move to Recycle Bin" }));
    expect(onRelease).toHaveBeenCalledWith(clips[1].path);
    await waitFor(() => expect(calls.some(([c]) => c === "library_trash")).toBe(true));
  });

  it("shows the hero when there are no clips and nothing is open", () => {
    render(<Harness initial={[]} />);
    expect(screen.getByText(/Capture the play/)).toBeInTheDocument();
  });
});

describe("ClipsLibrary — list", () => {
  const toList = () => fireEvent.click(screen.getByRole("button", { name: /List/ }));
  const rowNames = () =>
    screen.getAllByRole("row").slice(1).map((r) => r.querySelector(".lib-name-title")?.textContent ?? "");

  it("switches to the list and remembers it", () => {
    const { unmount } = render(<Harness />);
    toList();
    expect(screen.getByRole("table", { name: "Clips" })).toBeInTheDocument();
    expect(screen.getAllByRole("row")).toHaveLength(4);
    unmount();
    render(<Harness />);
    expect(screen.getByRole("table", { name: "Clips" })).toBeInTheDocument();
  });

  it("shows whether each clip was opened or edited", () => {
    render(<Harness />);
    toList();
    const opened = screen.getAllByRole("row").slice(1).map((r) => r.querySelector(".lib-opened")?.textContent);
    expect(opened).toEqual(["—", "Opened", "Edited"]);
  });

  it("sorts by a column, and flips on a second click", () => {
    render(<Harness />);
    toList();
    expect(rowNames()[0]).toMatch(/^Today/);
    fireEvent.click(screen.getByRole("button", { name: /^Size/ }));
    expect(rowNames()[0]).toMatch(/^Today/); // 180 MB is the biggest
    fireEvent.click(screen.getByRole("button", { name: /^Size/ }));
    expect(rowNames()[0]).not.toMatch(/^Today|Raid/);
  });

  it("selects a range with shift and recycles the selection", async () => {
    render(<Harness />);
    toList();
    const boxes = screen.getAllByRole("checkbox", { name: /^Select (?!all)/ });
    fireEvent.click(boxes[0]);
    fireEvent.click(boxes[2], { shiftKey: true });
    const bar = screen.getByRole("region", { name: "Selected clips" });
    expect(within(bar).getByText(/3 selected/)).toBeInTheDocument();
    fireEvent.click(within(bar).getByRole("button", { name: "Move to Recycle Bin" }));
    await waitFor(() => expect(calls.filter(([c]) => c === "library_trash")).toHaveLength(3));
    expect(screen.queryByRole("region", { name: "Selected clips" })).toBeNull();
  });

  it("shift-selects from the row that was clicked, wherever a re-sort moved it", () => {
    render(<Harness />);
    toList();
    const boxes = () => screen.getAllByRole("checkbox", { name: /^Select (?!all)/ });
    // Newest first: Today's clip is row 1. Tick it.
    fireEvent.click(boxes()[0]);
    // Smallest first: Deadlock, Raid kill, Today's — the ticked row is now last.
    fireEvent.click(screen.getByRole("button", { name: /^Size/ }));
    fireEvent.click(screen.getByRole("button", { name: /^Size/ }));
    expect(rowNames()[2]).toMatch(/^Today/);
    // Shift-click the row above it: those two, not rows 1-2 of the new order.
    fireEvent.click(boxes()[1], { shiftKey: true });
    const bar = screen.getByRole("region", { name: "Selected clips" });
    expect(within(bar).getByText(/2 selected/)).toBeInTheDocument();
    expect(boxes().map((b) => (b as HTMLInputElement).checked)).toEqual([false, true, true]);
  });

  it("opens a clip from its row", () => {
    const onLoadPath = vi.fn();
    render(<Harness onLoadPath={onLoadPath} />);
    toList();
    fireEvent.click(screen.getAllByRole("row")[2]);
    expect(onLoadPath).toHaveBeenCalledWith(clips[1].path);
  });
});
