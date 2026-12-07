import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { useRef } from "react";
import { LaneHeads } from "./TrackLanes";
import { useTimelineResize } from "../hooks/use-timeline-resize";
import { FOLDED_H, LANE_DEFAULT } from "../timeline-lanes";
import type { AudioTrack } from "../types";

const track = (index: number, title: string): AudioTrack => ({
  index, codec: "aac", channels: 2, layout: "stereo", title, language: null,
});
const tracks = [track(0, "Game"), track(1, "Chat"), track(2, "Mic")];

describe("LaneHeads", () => {
  const base = {
    laneH: 44,
    height: 134,
    tracks,
    trackNames: {},
    trackColors: {},
    regionLabel: null,
  };

  it("mutes a track in the mix it's given", () => {
    const onMixChange = vi.fn();
    render(<LaneHeads {...base} split mix={{ 2: { volume: 0.5, muted: false } }} onMixChange={onMixChange} />);
    fireEvent.click(screen.getByRole("button", { name: "Mute Chat" }));
    expect(onMixChange).toHaveBeenCalledWith({ 1: { volume: 1, muted: true }, 2: { volume: 0.5, muted: false } });
    fireEvent.click(screen.getByRole("button", { name: "Mute Mic" }));
    expect(onMixChange).toHaveBeenLastCalledWith({ 2: { volume: 0.5, muted: true } });
  });

  it("says which region a mute applies to", () => {
    render(<LaneHeads {...base} split mix={{ 0: { volume: 1, muted: true } }} onMixChange={() => {}} regionLabel="Kill" />);
    const btn = screen.getByRole("button", { name: "Unmute Game" });
    expect(btn).toHaveAttribute("aria-pressed", "true");
    expect(btn).toHaveAttribute("title", "Unmute Game in Kill");
  });

  it("shows one head for the folded lane", () => {
    render(<LaneHeads {...base} split={false} mix={{}} onMixChange={() => {}} />);
    expect(screen.getByText("All tracks")).toBeInTheDocument();
    expect(screen.queryByRole("button")).toBeNull();
  });
});

function Bar({ tracks: n }: { tracks: number }) {
  const stageRef = useRef<HTMLDivElement | null>(null);
  const timelineRef = useRef<HTMLDivElement | null>(null);
  const t = useTimelineResize({ tracks: n, enabled: true, stageRef, timelineRef });
  return (
    <>
      <div ref={stageRef} />
      <div ref={timelineRef} data-testid="timeline" data-split={String(t.split)} style={{ height: t.height }} />
      <div data-testid="bar" {...t.dividerProps} />
    </>
  );
}

describe("useTimelineResize", () => {
  beforeEach(() => {
    localStorage.clear();
    vi.stubGlobal("ResizeObserver", class { observe() {} disconnect() {} });
  });
  const height = () => Number(screen.getByRole("separator").getAttribute("aria-valuenow"));

  it("opens split, and double-click folds and splits again", () => {
    render(<Bar tracks={3} />);
    expect(height()).toBe(3 * LANE_DEFAULT + 2);
    expect(screen.getByTestId("timeline").dataset.split).toBe("true");
    fireEvent.doubleClick(screen.getByRole("separator"));
    expect(height()).toBe(FOLDED_H);
    expect(screen.getByTestId("timeline").dataset.split).toBe("false");
    fireEvent.doubleClick(screen.getByRole("separator"));
    expect(height()).toBe(3 * LANE_DEFAULT + 2);
  });

  it("drags up to grow the timeline and remembers it", () => {
    const { unmount } = render(<Bar tracks={2} />);
    const bar = screen.getByRole("separator");
    bar.setPointerCapture = () => {};
    fireEvent.pointerDown(bar, { button: 0, clientY: 500, pointerId: 1 });
    fireEvent.pointerMove(bar, { clientY: 470, pointerId: 1 });
    fireEvent.pointerUp(bar, { clientY: 470, pointerId: 1 });
    expect(height()).toBe(2 * LANE_DEFAULT + 2 + 30);
    unmount();
    render(<Bar tracks={2} />);
    expect(height()).toBe(2 * LANE_DEFAULT + 2 + 30);
  });

  it("moves with the arrow keys", () => {
    render(<Bar tracks={2} />);
    fireEvent.keyDown(screen.getByRole("separator"), { key: "ArrowDown" });
    expect(height()).toBe(2 * LANE_DEFAULT + 2 - 12);
  });
});
