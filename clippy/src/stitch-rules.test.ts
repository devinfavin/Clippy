import { describe, expect, it } from "vitest";
import { regionMixPayload, stitchBlock } from "./stitch-rules";
import type { TrackMix } from "./types";

const quiet: TrackMix = { 0: { volume: 0.5, muted: false } };
const muted1: TrackMix = { 1: { volume: 1, muted: true } };
const plain = { format: "mp4" as const, sized: false, trackMix: {}, totalTracks: 2 };
const sized = { ...plain, sized: true };
const mp3 = { ...plain, format: "mp3" as const };
const gif = { ...plain, format: "gif" as const };

describe("stitchBlock", () => {
  it("lets matching regions through in every format", () => {
    const clips = [{ speed: 2 }, { speed: 2 }];
    for (const o of [plain, sized, mp3, gif]) expect(stitchBlock(clips, o)).toBeNull();
    expect(stitchBlock([{ speed: 2 }], sized)).toBeNull();
  });

  it("needs one crop for anything with video", () => {
    const clips = [{ crop: { x: 0, y: 0, w: 100, h: 100 } }, {}];
    expect(stitchBlock(clips, plain)).toBe("crop");
    expect(stitchBlock(clips, gif)).toBe("crop");
    expect(stitchBlock(clips, mp3)).toBeNull();
  });

  it("needs one speed only where the export is a single pass", () => {
    const clips = [{ speed: 2 }, {}];
    expect(stitchBlock(clips, sized)).toBe("speed");
    expect(stitchBlock(clips, mp3)).toBe("speed");
    expect(stitchBlock(clips, plain)).toBeNull();
    expect(stitchBlock(clips, gif)).toBeNull();
  });

  it("needs one audio mix where the export is a single pass", () => {
    const clips = [{ mix: quiet }, {}];
    expect(stitchBlock(clips, sized)).toBe("mix");
    expect(stitchBlock(clips, mp3)).toBe("mix");
    expect(stitchBlock(clips, plain)).toBeNull();
  });

  it("compares what is heard, not how it is stored", () => {
    // An override equal to the clip-wide mix is no difference...
    expect(stitchBlock([{ mix: quiet }, {}], { ...sized, trackMix: quiet })).toBeNull();
    // ...and an override back to defaults over a non-default clip mix is one.
    expect(stitchBlock([{ mix: {} }, {}], { ...sized, trackMix: quiet })).toBe("mix");
    // Muted and volume 0 sound the same.
    const zero: TrackMix = { 1: { volume: 0, muted: false } };
    expect(stitchBlock([{ mix: muted1 }, { mix: zero }], sized)).toBeNull();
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
