import { describe, expect, it } from "vitest";
import { regionMixPayload, stitchBlock } from "./stitch-rules";
import type { TrackMix } from "./types";

const quiet: TrackMix = { 0: { volume: 0.5, muted: false } };
const muted1: TrackMix = { 1: { volume: 1, muted: true } };
describe("stitchBlock", () => {
  const crop = { x: 0, y: 0, w: 100, h: 100 };

  it("needs one crop for anything with video", () => {
    const clips = [{ crop }, {}];
    expect(stitchBlock(clips, "mp4")).toBe("crop");
    expect(stitchBlock(clips, "gif")).toBe("crop");
    expect(stitchBlock(clips, "mp3")).toBeNull();
    expect(stitchBlock([{ crop }, { crop: { ...crop } }], "mp4")).toBeNull();
    expect(stitchBlock([{ crop }], "mp4")).toBeNull();
  });

  it("lets speed and audio mix differ from region to region", () => {
    // Each region is cut on its own, so nothing has to match but the frame.
    const clips = [{ speed: 2, mix: quiet }, { mix: muted1 }, {}];
    for (const format of ["mp4", "mp3", "gif"] as const) {
      expect(stitchBlock(clips, format)).toBeNull();
    }
  });
});

describe("regionMixPayload", () => {
  it("spells out a region reset to defaults instead of inheriting", () => {
    // Clip-wide: track 0 at half. This region overrides back to defaults.
    expect(regionMixPayload({}, quiet, 2)).toEqual([
      { index: 0, volume: 1 },
      { index: 1, volume: 1 },
    ]);
  });

  it("uses the clip-wide mix for a region with no override", () => {
    expect(regionMixPayload(undefined, quiet, 2)).toEqual([
      { index: 0, volume: 0.5 },
      { index: 1, volume: 1 },
    ]);
    expect(regionMixPayload(muted1, quiet, 2)).toEqual([
      { index: 0, volume: 1 },
      { index: 1, volume: 0 },
    ]);
  });

  it("sends nothing for a clip with no audio", () => {
    expect(regionMixPayload(quiet, quiet, 0)).toBeNull();
  });
});
