import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { setTauriInvokeHandler } from "./test/setup";
import { ReplayStatusPill } from "./ReplayStatusPill";
import type { ReplayStatus } from "./useReplayState";

// The pill polls useReplayStatus internally. Replace the hook so each
// test can pin a specific status without timing-dependent invoke mocks.
vi.mock("./useReplayState", async () => {
  const actual = await vi.importActual<typeof import("./useReplayState")>(
    "./useReplayState"
  );
  return {
    ...actual,
    useReplayStatus: vi.fn<() => ReplayStatus>(() => ({ state: "Idle" })),
  };
});

import { useReplayStatus } from "./useReplayState";

/** The pill itself (an active pill also has a Save button). */
const pill = () => screen.getAllByRole("button").find((b) => b.classList.contains("replay-pill"))!;

function withStatus(s: ReplayStatus) {
  (useReplayStatus as unknown as ReturnType<typeof vi.fn>).mockReturnValue(s);
}

describe("ReplayStatusPill", () => {
  it("renders nothing when Idle", () => {
    withStatus({ state: "Idle" });
    const { container } = render(<ReplayStatusPill />);
    expect(container.firstChild).toBeNull();
  });

  it("shows watching-state label when buffer is on but no game is focused", () => {
    withStatus({ state: "Watching" });
    render(<ReplayStatusPill />);
    const btn = screen.getByRole("button");
    expect(btn).toHaveClass("replay-pill-watching");
    expect(btn).toHaveTextContent(/watching for games/i);
  });

  it("shows game title when Active (no longer surfaces buffered time)", () => {
    withStatus({
      state: "Active",
      window_title: "Valorant",
      buffered_secs: 222,
    });
    render(<ReplayStatusPill />);
    const btn = pill();
    expect(btn).toHaveClass("replay-pill-active");
    expect(btn).toHaveTextContent("Valorant");
    // Buffered time was dropped in v0.2.3 — sessions are typically multi-hour
    // and the buffer is full ~99% of the time, so the timer sat at its cap
    // looking frozen. Pulsing dot animation signals liveness instead.
    expect(btn).not.toHaveTextContent(/\d:\d\d/);
  });

  it("truncates long window titles", () => {
    const long = "ABCDEFGHIJKLMNOPQRSTUVWXYZ-0123456789-extra-trailing-extra";
    withStatus({
      state: "Active",
      window_title: long,
      buffered_secs: 0,
    });
    render(<ReplayStatusPill />);
    const btn = pill();
    // 32-char limit with an ellipsis sentinel — don't pin exact text since
    // the truncate helper is private, but the original title must NOT be
    // rendered verbatim.
    expect(btn).not.toHaveTextContent(long);
    expect(btn.textContent ?? "").toContain("…");
  });

  it("falls back to 'no game focused' when title is empty", () => {
    withStatus({
      state: "Active",
      window_title: "",
      buffered_secs: 5,
    });
    render(<ReplayStatusPill />);
    expect(pill()).toHaveTextContent(/no game focused/i);
  });

  it("shows 'saving…' label during Saving state", () => {
    withStatus({ state: "Saving" });
    render(<ReplayStatusPill />);
    const btn = screen.getByRole("button");
    expect(btn).toHaveClass("replay-pill-saving");
    expect(btn).toHaveTextContent(/saving/i);
  });

  it("saves the buffer from the Save button while a game is captured", () => {
    const calls: string[] = [];
    setTauriInvokeHandler((cmd) => {
      calls.push(cmd);
    });
    withStatus({ state: "Active", window_title: "Valorant", buffered_secs: 60 });
    render(<ReplayStatusPill />);
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(calls).toContain("replay_save");
  });

  it("offers Save only while a game is captured", () => {
    withStatus({ state: "Watching" });
    render(<ReplayStatusPill />);
    expect(screen.queryByRole("button", { name: "Save" })).toBeNull();
  });
});
