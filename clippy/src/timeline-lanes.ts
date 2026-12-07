/**
 * Timeline height and audio lanes. The bar between the player and the
 * timeline trades height between them; the timeline shows one lane per
 * audio track while each lane can be at least LANE_MIN tall, and folds into
 * a single lane (every track layered, as before lanes existed) below that.
 *
 * The saved preference is the height per lane, so a 4-track clip and a
 * 2-track clip both open split (or both folded) the way the user left it.
 */

/** Below this, the tracks fold into one lane. */
export const LANE_MIN = 36;
/** Taller lanes don't show anything new. */
export const LANE_MAX = 72;
/** Lane height when the timeline is opened split. */
export const LANE_DEFAULT = 44;
/** The folded timeline: one lane, the pre-lanes height. */
export const FOLDED_H = 64;
/** Shortest the timeline gets. */
export const TIMELINE_MIN = 56;
/** The timeline's border, top + bottom. */
const BORDER = 2;

/** Lanes the clip's audio needs: one per track, at least one. */
export function laneCount(tracks: number): number {
  return Math.max(1, tracks);
}

/** The tallest timeline worth having for this many tracks. */
export function timelineMax(tracks: number): number {
  return Math.max(laneCount(tracks) * LANE_MAX + BORDER, 2 * LANE_MAX + BORDER);
}

/** Timeline height for a saved per-lane height, before any space limit. */
export function timelineHeight(laneH: number, tracks: number): number {
  return clamp(laneCount(tracks) * laneH + BORDER, TIMELINE_MIN, timelineMax(tracks));
}

/** Per-lane height to save for a timeline height. */
export function laneHeightFor(timelineH: number, tracks: number): number {
  return (timelineH - BORDER) / laneCount(tracks);
}

/** How a timeline of this height lays out its lanes. */
export function laneLayout(timelineH: number, tracks: number): { split: boolean; laneH: number } {
  const inner = Math.max(0, timelineH - BORDER);
  const each = inner / laneCount(tracks);
  const split = tracks >= 2 && each >= LANE_MIN;
  return { split, laneH: split ? each : inner };
}

/** Double-click on the bar: split if folded, folded if split. */
export function toggledLaneHeight(timelineH: number, tracks: number): number {
  return laneLayout(timelineH, tracks).split
    ? laneHeightFor(FOLDED_H, tracks)
    : LANE_DEFAULT;
}

export function clamp(v: number, lo: number, hi: number): number {
  return Math.min(Math.max(v, lo), Math.max(lo, hi));
}
