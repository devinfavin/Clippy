import { describe, expect, it } from "vitest";
import {
  FOLDED_H,
  LANE_DEFAULT,
  LANE_MIN,
  TIMELINE_MIN,
  laneHeightFor,
  laneLayout,
  timelineHeight,
  timelineMax,
  toggledLaneHeight,
} from "./timeline-lanes";

describe("timeline lanes", () => {
  it("opens split at the default lane height", () => {
    const h = timelineHeight(LANE_DEFAULT, 4);
    expect(h).toBe(4 * LANE_DEFAULT + 2);
    expect(laneLayout(h, 4)).toEqual({ split: true, laneH: LANE_DEFAULT });
  });

  it("folds into one lane once lanes would be shorter than the minimum", () => {
    expect(laneLayout(4 * LANE_MIN + 2, 4).split).toBe(true);
    expect(laneLayout(4 * LANE_MIN + 1, 4)).toEqual({ split: false, laneH: 4 * LANE_MIN - 1 });
  });

  it("never splits one track", () => {
    expect(laneLayout(200, 1).split).toBe(false);
    expect(laneLayout(200, 0).split).toBe(false);
  });

  it("keeps the timeline within its bounds", () => {
    expect(timelineHeight(1, 3)).toBe(TIMELINE_MIN);
    expect(timelineHeight(500, 3)).toBe(timelineMax(3));
    expect(timelineHeight(LANE_DEFAULT, 1)).toBe(TIMELINE_MIN);
  });

  it("carries the per-lane height across clips with different track counts", () => {
    const lane = laneHeightFor(timelineHeight(50, 2), 2);
    expect(lane).toBe(50);
    expect(laneLayout(timelineHeight(lane, 4), 4)).toEqual({ split: true, laneH: 50 });
  });

  it("double-click toggles between split and folded", () => {
    const folded = timelineHeight(toggledLaneHeight(timelineHeight(LANE_DEFAULT, 3), 3), 3);
    expect(folded).toBe(FOLDED_H);
    expect(laneLayout(folded, 3).split).toBe(false);
    expect(toggledLaneHeight(folded, 3)).toBe(LANE_DEFAULT);
  });
});
