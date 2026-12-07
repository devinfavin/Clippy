import { invoke } from "@tauri-apps/api/core";
import type { CaptureMode, EncoderPref, ResolutionKind, SaveBehavior } from "./replay-types";
import { CHANNELS, channelSpecs, type ChannelSpec, type Route, type Routes } from "./app-channels";
import { deviceTrackNames } from "./audio-tracks";

export const LS = {
  duration: "clippy-replay-duration-secs",
  mode: "clippy-replay-capture-mode",
  monitor: "clippy-replay-monitor-hwnd",
  saveBehavior: "clippy-replay-save-behavior",
  audioIds: "clippy-replay-audio-device-ids",
  audioNames: "clippy-replay-audio-device-names", // map: deviceId → custom name
  inputIds: "clippy-replay-input-device-ids",
  inputNames: "clippy-replay-input-device-names", // map: deviceId → custom name
  deviceOsNames: "clippy-replay-device-os-names", // map: deviceId → Windows device name
  processLoopback: "clippy-replay-process-loopback",
  appChannelsOn: "clippy-replay-app-channels-on",
  appRoutes: "clippy-replay-app-routes", // map: exe → "Game" | "Chat" | "Media" | "Aux" | "none"
  appNames: "clippy-replay-app-names", // map: exe → display name its executable reports
  autoStart: "clippy-replay-auto-start",
  hideOnClose: "clippy-hide-on-close",
  diagVerbose: "clippy-diag-verbose",
  // Phase 7 quality controls. (`fps` retired — 60 is the only sane default
  // for replay buffers above 1080p; > 60 doesn't materially improve the
  // saved clip and complicates the encoder cadence model.)
  bitrate: "clippy-replay-bitrate-kbps",
  resolutionKind: "clippy-replay-resolution-kind",
  resolutionW: "clippy-replay-resolution-w",
  resolutionH: "clippy-replay-resolution-h",
  encoderPref: "clippy-replay-encoder-pref",
  keyframeSecs: "clippy-replay-keyframe-secs", // 0 = auto
  maxWorkers: "clippy-replay-max-workers",
  // ----- in-game save-progress overlay -----
  overlayEnabled: "clippy-overlay-enabled",
  overlayPosition: "clippy-overlay-position",            // "bottomRight" | "topRight" | "topLeft" | "bottomLeft"
  overlayHideMs: "clippy-overlay-hide-ms",               // number, ms; bounded, hover pauses
  overlaySuccessSound: "clippy-overlay-success-sound",   // bool
  overlayFailureSound: "clippy-overlay-failure-sound",   // bool
  overlayVolume: "clippy-overlay-volume",                // 0..100
} as const;

export type OverlayPosition = "bottomRight" | "topRight" | "topLeft" | "bottomLeft";

export const OVERLAY_DEFAULTS = {
  enabled: true,
  position: "bottomRight" as OverlayPosition,
  // Single auto-hide timer for both success and failure. Always > 0 so the
  // cursor-poll loop backing click-through can't run indefinitely.
  hideMs: 5000,
  successSound: true,
  failureSound: true,
  volume: 50,
} as const;

export function readOverlaySettings() {
  return {
    enabled: lsBool(LS.overlayEnabled, OVERLAY_DEFAULTS.enabled),
    position: (localStorage.getItem(LS.overlayPosition) as OverlayPosition | null) ?? OVERLAY_DEFAULTS.position,
    hideMs: lsNum(LS.overlayHideMs, OVERLAY_DEFAULTS.hideMs),
    successSound: lsBool(LS.overlaySuccessSound, OVERLAY_DEFAULTS.successSound),
    failureSound: lsBool(LS.overlayFailureSound, OVERLAY_DEFAULTS.failureSound),
    volume: lsNum(LS.overlayVolume, OVERLAY_DEFAULTS.volume),
  };
}

/** Bitrate presets (kbps). Custom = user-typed value. */
export const BITRATE_PRESETS = [
  { label: "Low", kbps: 10_000 },
  { label: "Medium", kbps: 30_000 },
  { label: "High", kbps: 50_000 },
  { label: "Ultra", kbps: 100_000 },
] as const;

export function lsNum(key: string, fallback: number): number {
  const v = localStorage.getItem(key);
  if (v == null) return fallback;
  const n = parseInt(v, 10);
  return isFinite(n) ? n : fallback;
}

export function lsBool(key: string, fallback: boolean): boolean {
  const v = localStorage.getItem(key);
  if (v == null) return fallback;
  return v === "true";
}

export function lsArr(key: string): string[] {
  try {
    const v = localStorage.getItem(key);
    if (!v) return [];
    const arr = JSON.parse(v);
    return Array.isArray(arr) ? arr.filter((x): x is string => typeof x === "string") : [];
  } catch {
    return [];
  }
}

export function lsMap(key: string): Record<string, string> {
  try {
    const v = localStorage.getItem(key);
    if (!v) return {};
    const obj = JSON.parse(v);
    if (obj && typeof obj === "object" && !Array.isArray(obj)) {
      const out: Record<string, string> = {};
      for (const [k, val] of Object.entries(obj)) {
        if (typeof val === "string") out[k] = val;
      }
      return out;
    }
    return {};
  } catch {
    return {};
  }
}

export function getSaveBehavior(): SaveBehavior {
  return (localStorage.getItem(LS.saveBehavior) as SaveBehavior) ?? "auto-open";
}

/** Persisted "auto-start replay buffer when Clippy launches" flag. */
export function getAutoStart(): boolean {
  return localStorage.getItem(LS.autoStart) === "true";
}

/** Persisted app-channel overrides, dropping anything that isn't a route. */
export function readRoutes(): Routes {
  const valid = new Set<string>([...CHANNELS, "none"]);
  const out: Routes = {};
  for (const [exe, r] of Object.entries(lsMap(LS.appRoutes))) {
    if (valid.has(r)) out[exe] = r as Route;
  }
  return out;
}

/** The channel list the backend should record: empty when app channels are
 *  switched off. */
export function currentChannelSpecs(): ChannelSpec[] {
  return lsBool(LS.appChannelsOn, true) ? channelSpecs(readRoutes()) : [];
}

/**
 * Build the argument object for `replay_start` from persisted settings so the
 * Settings UI's manual Start button and the App-mount auto-start path agree
 * on what to pass.
 */
export function getReplayStartArgs(): Record<string, unknown> {
  const durationSecs = lsNum(LS.duration, 180);
  const captureMode = (localStorage.getItem(LS.mode) as CaptureMode) ?? "perWindow";
  const monitorHwnd = localStorage.getItem(LS.monitor) ?? "";
  const audioDeviceIds = lsArr(LS.audioIds);
  const audioNamesMap = lsMap(LS.audioNames);
  const audioInputDeviceIds = lsArr(LS.inputIds);
  const audioInputNamesMap = lsMap(LS.inputNames);
  // Windows' own device names, parallel to the ID lists ("" = unknown), so a
  // worker can re-find a device whose endpoint ID changed (driver reinstall).
  const osNames = lsMap(LS.deviceOsNames);
  const audioDeviceOsNames = audioDeviceIds.map((id) => osNames[id] ?? "");
  const audioInputDeviceOsNames = audioInputDeviceIds.map((id) => osNames[id] ?? "");
  // Track names, parallel to the ID lists: the user's name, else a short
  // one ("Sonar Chat"); "" (Windows' name unknown) lets the worker use the
  // system name.
  const audioDeviceNames = deviceTrackNames(
    audioDeviceIds.map((id, i) => ({ osName: audioDeviceOsNames[i], custom: audioNamesMap[id] })),
    "render"
  );
  const audioInputDeviceNames = deviceTrackNames(
    audioInputDeviceIds.map((id, i) => ({ osName: audioInputDeviceOsNames[i], custom: audioInputNamesMap[id] })),
    "capture"
  );
  const useProcessLoopback = lsBool(LS.processLoopback, true);
  const bitrateKbps = lsNum(LS.bitrate, 25_000);
  const encoderPreference = (localStorage.getItem(LS.encoderPref) as EncoderPref) ?? "auto";
  const keyframeSecs = lsNum(LS.keyframeSecs, 2);
  const maxConcurrentWorkers = lsNum(LS.maxWorkers, 3);

  const resKind = (localStorage.getItem(LS.resolutionKind) as ResolutionKind) ?? "source";
  let resolutionMode: unknown;
  if (resKind === "half") {
    resolutionMode = { kind: "half" };
  } else if (resKind === "custom") {
    const w = lsNum(LS.resolutionW, 1920);
    const h = lsNum(LS.resolutionH, 1080);
    resolutionMode = { kind: "custom", width: w, height: h };
  } else {
    resolutionMode = { kind: "source" };
  }

  const args: Record<string, unknown> = {
    durationSecs,
    audioDeviceIds,
    audioDeviceNames,
    audioInputDeviceIds,
    audioInputDeviceNames,
    audioDeviceOsNames,
    audioInputDeviceOsNames,
    useProcessLoopback,
    // fps retired from the frontend — backend defaults to 60.
    bitrateKbps,
    resolutionMode,
    encoderPreference,
    // Tauri's serde mapping for Option<Option<u32>>: pass null to disable
    // GOP override (encoder picks); a positive number sets seconds.
    keyframeIntervalSecs: keyframeSecs > 0 ? keyframeSecs : null,
    maxConcurrentWorkers,
    appChannels: currentChannelSpecs(),
  };
  if (captureMode === "monitor" && monitorHwnd) {
    args.captureMode = { kind: "monitor", hmonitor: monitorHwnd };
  } else {
    args.captureMode = { kind: "perWindow" };
  }
  return args;
}

// The running buffer's settings, minus what applies live (app channels,
// device track names — renames reach saves through replay_set_audio_names).
// null while stopped or unknown.
let startedWith: string | null = null;

function restartSignature(args: Record<string, unknown>): string {
  const rest = { ...args };
  delete rest.appChannels;
  delete rest.audioDeviceNames;
  delete rest.audioInputDeviceNames;
  return JSON.stringify(rest);
}

/** Start the replay buffer with the saved settings and remember them, so
 *  Settings can tell when a change only applies after a restart. */
export async function startReplay(): Promise<void> {
  const args = getReplayStartArgs();
  await invoke("replay_start", args);
  startedWith = restartSignature(args);
}

export async function stopReplay(): Promise<void> {
  await invoke("replay_stop");
  startedWith = null;
}

/** Whether the running buffer's settings differ from the saved ones. */
export function replayNeedsRestart(): boolean {
  return startedWith != null && startedWith !== restartSignature(getReplayStartArgs());
}
