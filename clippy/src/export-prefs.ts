// The export dialog's choices, remembered across sessions. Quick export
// uses them as-is, so picking "10 MB" once makes every quick export fit
// Discord.

import {
  GIF_DEFAULT_RESOLUTION,
  GIF_RESOLUTION_PRESETS,
  SIZE_PRESETS,
  type ExportFormat,
  type ExportMode,
  type GifResolution,
  type SizeLimit,
} from "./types";

export type ExportPrefs = {
  format: ExportFormat;
  mode: ExportMode;
  size: SizeLimit;
  preserveTracks: boolean;
  gifResolution: GifResolution;
};

export const EXPORT_PREFS_KEY = "clippy.export.v1";

export const DEFAULT_EXPORT_PREFS: ExportPrefs = {
  format: "mp4",
  mode: "separate",
  size: SIZE_PRESETS[0],
  preserveTracks: false,
  gifResolution: GIF_DEFAULT_RESOLUTION,
};

/** Stored as plain values and matched back to the presets, so a preset
 *  dropped or relabelled in a later version falls back to the default. */
type Stored = {
  format?: unknown;
  mode?: unknown;
  sizeMb?: unknown;
  preserveTracks?: unknown;
  gifWidth?: unknown;
};

export function loadExportPrefs(): ExportPrefs {
  let s: Stored;
  try {
    s = JSON.parse(localStorage.getItem(EXPORT_PREFS_KEY) ?? "{}") ?? {};
  } catch {
    return DEFAULT_EXPORT_PREFS;
  }
  const d = DEFAULT_EXPORT_PREFS;
  return {
    format: s.format === "mp4" || s.format === "mp3" || s.format === "gif" ? s.format : d.format,
    mode: s.mode === "separate" || s.mode === "stitched" ? s.mode : d.mode,
    size:
      SIZE_PRESETS.find((p) => (p.kind === "none" ? s.sizeMb === null : p.mb === s.sizeMb)) ?? d.size,
    preserveTracks: typeof s.preserveTracks === "boolean" ? s.preserveTracks : d.preserveTracks,
    gifResolution:
      GIF_RESOLUTION_PRESETS.find((p) => (p.kind === "source" ? s.gifWidth === null : p.w === s.gifWidth)) ??
      d.gifResolution,
  };
}

export function saveExportPrefs(p: ExportPrefs) {
  const s: Stored = {
    format: p.format,
    mode: p.mode,
    sizeMb: p.size.kind === "mb" ? p.size.mb : null,
    preserveTracks: p.preserveTracks,
    gifWidth: p.gifResolution.kind === "px" ? p.gifResolution.w : null,
  };
  try {
    localStorage.setItem(EXPORT_PREFS_KEY, JSON.stringify(s));
  } catch {
    // Not remembered this time.
  }
}
