// What a stitched export needs of its regions, in one place: the export
// dialog disables its button on it, quick export refuses on it, and the
// backend enforces the same rules as a last resort.

import {
  cropsEqual,
  trackEffectiveGain,
  trackMixToBackend,
  type Crop,
  type ExportFormat,
  type TrackMix,
} from "./types";

export type StitchClip = { crop?: Crop; speed?: number; mix?: TrackMix };

/** Which per-region setting differs and can't. */
export type StitchBlock = "crop" | "speed" | "mix";

export const STITCH_BLOCK_MESSAGE: Record<StitchBlock, string> = {
  crop: "Stitched export needs every region to have the same crop. Set one in the Crop tab and choose Apply to all.",
  speed: "A size-targeted or MP3 stitched export needs the same speed in every region.",
  mix: "A size-targeted or MP3 stitched export needs the same audio mix in every region.",
};

/** Same audible result: a region's override, or the clip-wide mix under it. */
function mixesEqual(a: TrackMix, b: TrackMix, totalTracks: number): boolean {
  for (let i = 0; i < totalTracks; i++) {
    if (trackEffectiveGain(a, i) !== trackEffectiveGain(b, i)) return false;
  }
  return true;
}

/**
 * Why `clips` can't be stitched into one file, or null if they can.
 *
 * - One video track has one frame size, so crops must match (MP3 has no
 *   video and ignores crops).
 * - A size-targeted MP4 and an MP3 are each encoded in a single pass over
 *   all regions, with one speed and one audio mix for the lot. A plain MP4
 *   or a GIF is cut region by region, so those may differ there.
 */
export function stitchBlock(
  clips: StitchClip[],
  opts: { format: ExportFormat; sized: boolean; trackMix: TrackMix; totalTracks: number },
): StitchBlock | null {
  if (clips.length < 2) return null;
  const first = clips[0];
  const isAudio = opts.format === "mp3";
  if (!isAudio && clips.some((c) => !cropsEqual(c.crop, first.crop))) return "crop";
  const singlePass = isAudio || (opts.format === "mp4" && opts.sized);
  if (!singlePass) return null;
  if (clips.some((c) => (c.speed ?? 1) !== (first.speed ?? 1))) return "speed";
  const firstMix = first.mix ?? opts.trackMix;
  if (clips.some((c) => !mixesEqual(c.mix ?? opts.trackMix, firstMix, opts.totalTracks))) return "mix";
  return null;
}

/**
 * A region's audio mix for a stitched export, always spelled out: its own
 * override if it has one, else the clip-wide mix. Never "inherit" — a
 * region explicitly reset to defaults would otherwise send nothing and pick
 * up a non-default clip-wide mix it had overridden.
 */
export function regionMixPayload(
  regionMix: TrackMix | undefined,
  trackMix: TrackMix,
  totalTracks: number,
): Array<{ index: number; volume: number }> | null {
  if (totalTracks < 1) return null;
  return trackMixToBackend(regionMix ?? trackMix, totalTracks);
}
