// What a stitched export needs of its regions, in one place: the export
// dialog disables its button on it, quick export refuses on it, and the
// backend enforces the same rule as a last resort.

import { cropsEqual, trackMixToBackend, type Crop, type ExportFormat, type TrackMix } from "./types";

export type StitchClip = { crop?: Crop; speed?: number; mix?: TrackMix };

/** Which per-region setting differs and can't. */
export type StitchBlock = "crop";

export const STITCH_BLOCK_MESSAGE: Record<StitchBlock, string> = {
  crop: "Stitched export needs every region to have the same crop. Set one in the Crop tab and choose Apply to all.",
};

/**
 * Why `clips` can't be stitched into one file, or null if they can.
 *
 * One video track has one frame size, so crops must match (MP3 has no video
 * and ignores crops). Speed and audio mix may differ in every format: each
 * region is cut on its own before the cuts are joined.
 */
export function stitchBlock(clips: StitchClip[], format: ExportFormat): StitchBlock | null {
  if (clips.length < 2 || format === "mp3") return null;
  return clips.some((c) => !cropsEqual(c.crop, clips[0].crop)) ? "crop" : null;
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
