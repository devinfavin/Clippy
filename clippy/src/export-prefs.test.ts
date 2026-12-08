import { beforeEach, describe, expect, it } from "vitest";
import {
  DEFAULT_EXPORT_PREFS,
  EXPORT_PREFS_KEY,
  loadExportPrefs,
  saveExportPrefs,
  type ExportPrefs,
} from "./export-prefs";
import { GIF_RESOLUTION_PRESETS, SIZE_PRESETS } from "./types";

describe("export prefs", () => {
  beforeEach(() => localStorage.clear());

  it("defaults when nothing is stored", () => {
    expect(loadExportPrefs()).toEqual(DEFAULT_EXPORT_PREFS);
  });

  it("round-trips every choice back to its preset", () => {
    const p: ExportPrefs = {
      format: "gif",
      mode: "stitched",
      size: SIZE_PRESETS[1],
      preserveTracks: true,
      gifResolution: GIF_RESOLUTION_PRESETS[3],
    };
    saveExportPrefs(p);
    const back = loadExportPrefs();
    expect(back).toEqual(p);
    // The preset object itself, so the modal's segmented buttons match it.
    expect(back.size).toBe(SIZE_PRESETS[1]);
  });

  it("falls back per field on junk or a retired preset", () => {
    localStorage.setItem(
      EXPORT_PREFS_KEY,
      JSON.stringify({ format: "webm", mode: "stitched", sizeMb: 25, preserveTracks: "yes", gifWidth: 640 })
    );
    expect(loadExportPrefs()).toEqual({ ...DEFAULT_EXPORT_PREFS, mode: "stitched" });
    localStorage.setItem(EXPORT_PREFS_KEY, "{not json");
    expect(loadExportPrefs()).toEqual(DEFAULT_EXPORT_PREFS);
  });
});
