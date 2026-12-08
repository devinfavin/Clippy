import { memo, useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { enable as autostartEnable, disable as autostartDisable, isEnabled as autostartIsEnabled } from "@tauri-apps/plugin-autostart";
import { useReplayStatus, isReplayRunning } from "./useReplayState";
import { logErr } from "./logErr";
import { AudioDeviceGroups, MissingDevices } from "./settings/audio-device-groups";
import { AppChannelList } from "./settings/app-channel-list";
import { deviceTrackNames, planTracks } from "./settings/audio-tracks";
import { TracksPreview } from "./settings/tracks-preview";
import type { ReplaySection } from "./settings";
import {
  appLabel,
  channelSpecs,
  exeName,
  setRoute,
  withAppNames,
  withoutTracked,
  type AudioApp,
  type Route,
  type Routes,
} from "./settings/app-channels";
import { reconcileDevices } from "./settings/device-reconcile";
import { GamesTrackedList } from "./settings/games-tracked-list";
import { ResourceImpact } from "./settings/resource-impact";
import { resolvedAutoEncoder } from "./settings/encoder-name";
import {
  BITRATE_PRESETS,
  LS,
  OVERLAY_DEFAULTS,
  getAutoStart,
  replayNeedsRestart,
  startReplay,
  stopReplay,
  getSaveBehavior,
  lsArr,
  lsBool,
  lsMap,
  lsNum,
  readRoutes,
  type OverlayPosition,
} from "./settings/replay-ls";
import {
  SelectField,
  SettingsGroup,
  SettingsLabel,
  SettingsRow,
  StatusCard,
  Stepper,
  Toggle,
} from "./settings/primitives";
import type {
  AudioDevice,
  CaptureMode,
  EncoderPref,
  MonitorInfo,
  ResolutionKind,
  SaveBehavior,
  SystemInfo,
} from "./settings/replay-types";

// Re-export the public API so callers keep importing from "./ReplaySettings".
export { getAutoStart, getReplayStartArgs, getSaveBehavior } from "./settings/replay-ls";
export { capabilityHint } from "./settings/resource-impact";
export type { EncoderPref, SaveBehavior, SystemInfo } from "./settings/replay-types";

export const ReplaySettings = memo(ReplaySettingsImpl);

const SECTION_HEADERS: Record<ReplaySection, { title: string; blurb: string }> = {
  general: {
    title: "General",
    blurb: "How Clippy starts and closes, and what goes into its diagnostics log.",
  },
  replay: {
    title: "Replay buffer",
    blurb:
      "Continuously captures the last few minutes of focused gameplay so you can save a clip after the fact. Press your save hotkey to write the buffer to an MP4.",
  },
  audio: {
    title: "Audio",
    blurb: "Which sounds end up in your clips, and on which tracks.",
  },
  video: {
    title: "Video quality",
    blurb: "How the buffer encodes video, and what that costs in memory and disk.",
  },
  games: {
    title: "Games",
    blurb:
      "In per-window mode the buffer only records games on this list. Steam games are found automatically; add others (Battle.net, Riot, Epic, itch.io) below.",
  },
  overlay: {
    title: "In-game overlay",
    blurb: "The notice that appears over your game while a replay saves.",
  },
};

function ReplaySettingsImpl({ section }: { section: ReplaySection }) {
  const status = useReplayStatus(500);
  const isRunning = isReplayRunning(status);

  // ----- core settings -----
  const [durationSecs, setDurationSecs] = useState<number>(() => lsNum(LS.duration, 180));
  const [captureMode, setCaptureMode] = useState<CaptureMode>(
    () => (localStorage.getItem(LS.mode) as CaptureMode) ?? "perWindow"
  );
  const [monitorHwnd, setMonitorHwnd] = useState<string>(
    () => localStorage.getItem(LS.monitor) ?? ""
  );
  const [saveBehavior, setSaveBehavior] = useState<SaveBehavior>(getSaveBehavior);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);

  // ----- audio settings -----
  const [audioDevices, setAudioDevices] = useState<AudioDevice[]>([]);
  const [selectedAudioIds, setSelectedAudioIds] = useState<Set<string>>(
    () => new Set(lsArr(LS.audioIds))
  );
  const [audioNames, setAudioNames] = useState<Record<string, string>>(
    () => lsMap(LS.audioNames)
  );
  const [inputDevices, setInputDevices] = useState<AudioDevice[]>([]);
  const [selectedInputIds, setSelectedInputIds] = useState<Set<string>>(
    () => new Set(lsArr(LS.inputIds))
  );
  const [inputNames, setInputNames] = useState<Record<string, string>>(
    () => lsMap(LS.inputNames)
  );
  // Windows' name per selected device ID — how a selection is re-found after
  // its endpoint ID changes (see reconcileDevices).
  const [deviceOsNames, setDeviceOsNames] = useState<Record<string, string>>(
    () => lsMap(LS.deviceOsNames)
  );
  const [useProcessLoopback, setUseProcessLoopback] = useState<boolean>(
    () => lsBool(LS.processLoopback, true)
  );
  // Sonar-style app channels (see settings/app-channels).
  const [appChannelsOn, setAppChannelsOn] = useState<boolean>(
    () => lsBool(LS.appChannelsOn, true)
  );
  const [appRoutes, setAppRoutes] = useState<Routes>(readRoutes);
  const [audioApps, setAudioApps] = useState<AudioApp[]>([]);
  // Display names apps have reported, kept so a closed app still shows
  // "World of Warcraft" rather than "Wow".
  const [appNames, setAppNames] = useState<Record<string, string>>(() => lsMap(LS.appNames));
  useEffect(() => {
    setAppNames((prev) => withAppNames(prev, audioApps));
  }, [audioApps]);
  useEffect(() => {
    localStorage.setItem(LS.appNames, JSON.stringify(appNames));
  }, [appNames]);

  // ----- games allowlist -----
  const [games, setGames] = useState<string[]>([]);
  const [recentGames, setRecentGames] = useState<string[]>([]);
  const [gameSearch, setGameSearch] = useState("");
  const [addCountdown, setAddCountdown] = useState<number | null>(null);


  // ----- in-game save-progress overlay settings -----
  const [overlayEnabled, setOverlayEnabled] = useState<boolean>(
    () => lsBool(LS.overlayEnabled, OVERLAY_DEFAULTS.enabled),
  );
  const [overlayPosition, setOverlayPosition] = useState<OverlayPosition>(
    () => (localStorage.getItem(LS.overlayPosition) as OverlayPosition | null) ?? OVERLAY_DEFAULTS.position,
  );
  const [overlayHideMs, setOverlayHideMs] = useState<number>(
    () => lsNum(LS.overlayHideMs, OVERLAY_DEFAULTS.hideMs),
  );
  const [overlaySuccessSound, setOverlaySuccessSound] = useState<boolean>(
    () => lsBool(LS.overlaySuccessSound, OVERLAY_DEFAULTS.successSound),
  );
  const [overlayFailureSound, setOverlayFailureSound] = useState<boolean>(
    () => lsBool(LS.overlayFailureSound, OVERLAY_DEFAULTS.failureSound),
  );
  const [overlayVolume, setOverlayVolume] = useState<number>(
    () => lsNum(LS.overlayVolume, OVERLAY_DEFAULTS.volume),
  );

  // ----- Phase 7 quality controls (fps removed — hardcoded 60 backend-side) -----
  const [bitrateKbps, setBitrateKbps] = useState<number>(() => lsNum(LS.bitrate, 25_000));
  const [resKind, setResKind] = useState<ResolutionKind>(
    () => (localStorage.getItem(LS.resolutionKind) as ResolutionKind) ?? "source"
  );
  const [customW, setCustomW] = useState<number>(() => lsNum(LS.resolutionW, 1920));
  const [customH, setCustomH] = useState<number>(() => lsNum(LS.resolutionH, 1080));
  const [encoderPref, setEncoderPref] = useState<EncoderPref>(
    () => (localStorage.getItem(LS.encoderPref) as EncoderPref) ?? "auto"
  );
  // 0 = "Auto" (let the encoder pick its default GOP).
  const [keyframeSecs, setKeyframeSecs] = useState<number>(() => lsNum(LS.keyframeSecs, 2));
  const [maxWorkers, setMaxWorkers] = useState<number>(() => lsNum(LS.maxWorkers, 3));

  // ----- launch / shutdown preferences -----
  const [autoStart, setAutoStart] = useState<boolean>(getAutoStart);
  const [hideOnClose, setHideOnCloseState] = useState<boolean>(() =>
    lsBool(LS.hideOnClose, false)
  );
  // Sync the runtime backend copy whenever the toggle changes (and on mount).
  useEffect(() => {
    invoke("set_hide_on_close", { enabled: hideOnClose }).catch(() => {});
    localStorage.setItem(LS.hideOnClose, String(hideOnClose));
  }, [hideOnClose]);

  // Verbose-diag opt-in. Default OFF so window titles of non-game apps
  // (browser tabs, document names) never end up in a copy-pasted diag report.
  const [diagVerbose, setDiagVerbose] = useState<boolean>(() =>
    lsBool(LS.diagVerbose, false)
  );
  useEffect(() => {
    invoke("set_diag_verbose", { enabled: diagVerbose }).catch(() => {});
    localStorage.setItem(LS.diagVerbose, String(diagVerbose));
  }, [diagVerbose]);
  // Whether Clippy itself launches on Windows boot. Backed by the OS's
  // login-items mechanism via the autostart plugin (not localStorage).
  const [autostartWithOs, setAutostartWithOs] = useState<boolean>(false);
  useEffect(() => {
    autostartIsEnabled()
      .then((v) => setAutostartWithOs(v))
      .catch(() => {});
  }, []);
  const toggleAutostartWithOs = useCallback(async (next: boolean) => {
    try {
      if (next) await autostartEnable();
      else await autostartDisable();
      setAutostartWithOs(next);
    } catch (e) {
      setError(`autostart: ${e}`);
    }
  }, []);


  // ----- system info (one-shot probe) -----
  const [sysInfo, setSysInfo] = useState<SystemInfo | null>(null);
  useEffect(() => {
    invoke<SystemInfo>("replay_get_system_info")
      .then(setSysInfo)
      .catch(() => {});
  }, []);

  // ----- transient -----
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  // Fetch monitors and audio devices once.
  useEffect(() => {
    let alive = true;
    invoke<MonitorInfo[]>("replay_list_monitors")
      .then((list) => {
        if (!alive) return;
        setMonitors(list);
        if (!monitorHwnd && list.length > 0) {
          const primary = list.find((m) => m.primary) ?? list[0];
          setMonitorHwnd(primary.hmonitor);
        }
      })
      .catch(() => {});
    // Both device lists, then reconcile the saved selections against them:
    // endpoint IDs change when virtual-device drivers reinstall.
    Promise.all([
      invoke<AudioDevice[]>("replay_list_audio_devices").catch(() => [] as AudioDevice[]),
      invoke<AudioDevice[]>("replay_list_input_devices").catch(() => [] as AudioDevice[]),
    ]).then(([outs, ins]) => {
      if (!alive) return;
      setAudioDevices(outs);
      setInputDevices(ins);
      // An empty list means enumeration failed — reconciling against it
      // would flag every selection missing.
      let os = lsMap(LS.deviceOsNames);
      if (outs.length > 0) {
        const r = reconcileDevices(lsArr(LS.audioIds), outs, lsMap(LS.audioNames), os);
        os = r.osNames;
        if (r.changed) {
          setSelectedAudioIds(new Set(r.selected));
          setAudioNames(r.customNames);
        }
      }
      if (ins.length > 0) {
        const r = reconcileDevices(lsArr(LS.inputIds), ins, lsMap(LS.inputNames), os);
        os = r.osNames;
        if (r.changed) {
          setSelectedInputIds(new Set(r.selected));
          setInputNames(r.customNames);
        }
      }
      setDeviceOsNames(os);
    });
    return () => {
      alive = false;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const refreshGames = useCallback(async () => {
    try {
      const [list, recent] = await Promise.all([
        invoke<string[]>("replay_list_games"),
        invoke<string[]>("replay_recent_games"),
      ]);
      setGames(list);
      setRecentGames(recent);
    } catch (e) {
      setError(String(e));
    }
  }, []);

  // Fetch on mount (the Audio tab needs the list to mark tracked games) and
  // again on opening Games, to pick up games added out-of-band.
  useEffect(() => {
    refreshGames();
  }, [section === "games", refreshGames]); // eslint-disable-line react-hooks/exhaustive-deps

  // Persistence.
  useEffect(() => { localStorage.setItem(LS.duration, String(durationSecs)); }, [durationSecs]);
  useEffect(() => { localStorage.setItem(LS.mode, captureMode); }, [captureMode]);
  useEffect(() => { if (monitorHwnd) localStorage.setItem(LS.monitor, monitorHwnd); }, [monitorHwnd]);
  useEffect(() => { localStorage.setItem(LS.saveBehavior, saveBehavior); }, [saveBehavior]);
  useEffect(() => {
    localStorage.setItem(LS.audioIds, JSON.stringify([...selectedAudioIds]));
  }, [selectedAudioIds]);
  useEffect(() => {
    localStorage.setItem(LS.audioNames, JSON.stringify(audioNames));
  }, [audioNames]);
  useEffect(() => {
    localStorage.setItem(LS.inputIds, JSON.stringify([...selectedInputIds]));
  }, [selectedInputIds]);
  useEffect(() => {
    localStorage.setItem(LS.inputNames, JSON.stringify(inputNames));
  }, [inputNames]);
  useEffect(() => {
    localStorage.setItem(LS.deviceOsNames, JSON.stringify(deviceOsNames));
  }, [deviceOsNames]);
  useEffect(() => {
    localStorage.setItem(LS.processLoopback, String(useProcessLoopback));
  }, [useProcessLoopback]);
  useEffect(() => {
    localStorage.setItem(LS.appChannelsOn, String(appChannelsOn));
  }, [appChannelsOn]);
  useEffect(() => {
    localStorage.setItem(LS.appRoutes, JSON.stringify(appRoutes));
  }, [appRoutes]);
  useEffect(() => { localStorage.setItem(LS.overlayEnabled, String(overlayEnabled)); }, [overlayEnabled]);
  useEffect(() => { localStorage.setItem(LS.overlayPosition, overlayPosition); }, [overlayPosition]);
  useEffect(() => { localStorage.setItem(LS.overlayHideMs, String(overlayHideMs)); }, [overlayHideMs]);
  useEffect(() => { localStorage.setItem(LS.overlaySuccessSound, String(overlaySuccessSound)); }, [overlaySuccessSound]);
  useEffect(() => { localStorage.setItem(LS.overlayFailureSound, String(overlayFailureSound)); }, [overlayFailureSound]);
  useEffect(() => { localStorage.setItem(LS.overlayVolume, String(overlayVolume)); }, [overlayVolume]);
  useEffect(() => { localStorage.setItem(LS.autoStart, String(autoStart)); }, [autoStart]);
  useEffect(() => { localStorage.setItem(LS.bitrate, String(bitrateKbps)); }, [bitrateKbps]);
  useEffect(() => { localStorage.setItem(LS.resolutionKind, resKind); }, [resKind]);
  useEffect(() => { localStorage.setItem(LS.resolutionW, String(customW)); }, [customW]);
  useEffect(() => { localStorage.setItem(LS.resolutionH, String(customH)); }, [customH]);
  useEffect(() => { localStorage.setItem(LS.encoderPref, encoderPref); }, [encoderPref]);
  useEffect(() => { localStorage.setItem(LS.keyframeSecs, String(keyframeSecs)); }, [keyframeSecs]);
  useEffect(() => { localStorage.setItem(LS.maxWorkers, String(maxWorkers)); }, [maxWorkers]);

  const start = useCallback(async () => {
    setError(null);
    setBusy(true);
    try {
      if (captureMode === "monitor" && !monitorHwnd) {
        throw new Error("pick a display first");
      }
      // localStorage was already updated by the persistence effects above,
      // so the helper sees the latest user choices.
      await startReplay();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, [captureMode, monitorHwnd]);

  const stop = useCallback(async () => {
    setError(null);
    setBusy(true);
    try {
      await stopReplay();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, []);

  // Most settings reach the buffer only when it starts. Rather than lock
  // them while it runs, say so and offer the restart. Checked after every
  // render, once the persistence effects above have written the change.
  const [restartNeeded, setRestartNeeded] = useState(false);
  useEffect(() => {
    setRestartNeeded(isRunning && replayNeedsRestart());
  });
  const restart = useCallback(async () => {
    setError(null);
    setBusy(true);
    try {
      await stopReplay();
      await startReplay();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  }, []);

  // ----- games actions -----
  const rescanLaunchers = useCallback(async () => {
    setError(null);
    try {
      await invoke<number>("replay_rescan_games");
      await refreshGames();
    } catch (e) {
      setError(String(e));
    }
  }, [refreshGames]);

  const addCurrentForeground = useCallback(() => {
    if (addCountdown != null) return;
    let n = 3;
    setAddCountdown(n);
    const tick = () => {
      n -= 1;
      if (n > 0) {
        setAddCountdown(n);
        setTimeout(tick, 1000);
      } else {
        setAddCountdown(null);
        invoke<string>("replay_add_current_game")
          .then(() => refreshGames())
          .catch((e) => setError(String(e)));
      }
    };
    setTimeout(tick, 1000);
  }, [addCountdown, refreshGames]);

  const browseAndAdd = useCallback(async () => {
    try {
      const picked = await openDialog({
        multiple: false,
        filters: [{ name: "Game executable", extensions: ["exe"] }],
      });
      if (typeof picked === "string" && picked.length > 0) {
        await invoke("replay_add_game", { exePath: picked });
        await refreshGames();
      }
    } catch (e) {
      setError(String(e));
    }
  }, [refreshGames]);

  const removeGame = useCallback(
    async (path: string) => {
      try {
        await invoke<boolean>("replay_remove_game", { exePath: path });
        await refreshGames();
      } catch (e) {
        setError(String(e));
      }
    },
    [refreshGames]
  );

  // Record the Windows name of every selected, connected device as soon as
  // it's selected, so a later ID change can be recovered even if Settings
  // is never reopened (the worker re-finds it by this name at replay start).
  useEffect(() => {
    setDeviceOsNames((prev) => {
      let next = prev;
      for (const d of [...audioDevices, ...inputDevices]) {
        const selected = selectedAudioIds.has(d.id) || selectedInputIds.has(d.id);
        if (selected && prev[d.id] !== d.name) {
          if (next === prev) next = { ...prev };
          next[d.id] = d.name;
        }
      }
      return next;
    });
  }, [audioDevices, inputDevices, selectedAudioIds, selectedInputIds]);

  const missingAudio = useMemo(
    () =>
      audioDevices.length === 0
        ? []
        : [...selectedAudioIds].filter((id) => !audioDevices.some((d) => d.id === id)),
    [audioDevices, selectedAudioIds]
  );
  const missingInput = useMemo(
    () =>
      inputDevices.length === 0
        ? []
        : [...selectedInputIds].filter((id) => !inputDevices.some((d) => d.id === id)),
    [inputDevices, selectedInputIds]
  );
  // Track names a save will give each selected device: the user's name, else
  // a short one ("Sonar Chat", "Yeti Classic"). The defaults (without the
  // user's names) are the rename fields' placeholders.
  const deviceNames = useCallback(
    (ids: string[], devices: AudioDevice[], custom: Record<string, string>, kind: "render" | "capture") => {
      const entries = ids.map((id) => ({
        osName: devices.find((d) => d.id === id)?.name ?? deviceOsNames[id] ?? "",
        custom: custom[id],
      }));
      const named = deviceTrackNames(entries, kind);
      const defaults = deviceTrackNames(entries.map((e) => ({ osName: e.osName })), kind);
      return {
        names: ids.map((_, i) => named[i]),
        defaults: Object.fromEntries(ids.map((id, i) => [id, defaults[i]])) as Record<string, string>,
      };
    },
    [deviceOsNames]
  );
  const outputNames = useMemo(
    () => deviceNames([...selectedAudioIds], audioDevices, audioNames, "render"),
    [deviceNames, selectedAudioIds, audioDevices, audioNames]
  );
  const inputTrackNames = useMemo(
    () => deviceNames([...selectedInputIds], inputDevices, inputNames, "capture"),
    [deviceNames, selectedInputIds, inputDevices, inputNames]
  );
  const missingLabel = (names: Record<string, string>) => (id: string) =>
    names[id] || deviceOsNames[id] || "Unknown device";

  // ----- audio helpers -----
  const routeApp = useCallback((exe: string, route: Route) => {
    setAppRoutes((prev) => setRoute(prev, exe, route));
  }, []);

  const toggleAudioDevice = useCallback((id: string) => {
    setSelectedAudioIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const setAudioName = useCallback((id: string, name: string) => {
    setAudioNames((prev) => {
      const next = { ...prev };
      const trimmed = name.trim();
      if (trimmed.length === 0) delete next[id];
      else next[id] = trimmed;
      return next;
    });
  }, []);

  const toggleInputDevice = useCallback((id: string) => {
    setSelectedInputIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }, []);

  const setInputName = useCallback((id: string, name: string) => {
    setInputNames((prev) => {
      const next = { ...prev };
      const trimmed = name.trim();
      if (trimmed.length === 0) delete next[id];
      else next[id] = trimmed;
      return next;
    });
  }, []);

  // Push the current device-id → friendly-name map down to the backend so
  // renames mid-buffer-session reach the next save. Debounced 300 ms so
  // typing doesn't spam the invoke channel; fires once on mount with the
  // localStorage-loaded map so the worker also sees pre-existing names.
  useEffect(() => {
    const t = window.setTimeout(() => {
      const merged = { ...audioNames, ...inputNames };
      invoke("replay_set_audio_names", { names: merged }).catch((e) =>
        logErr("replay_set_audio_names", e)
      );
    }, 300);
    return () => window.clearTimeout(t);
  }, [audioNames, inputNames]);

  // Tracked games are always on Game; drop any older override on them so
  // the persisted routes (which auto-start reads) agree with the list.
  const trackedExes = useMemo(() => new Set(games.map(exeName)), [games]);
  const trackPlan = useMemo(
    () =>
      planTracks({
        perWindow: captureMode === "perWindow",
        gameOnly: useProcessLoopback,
        channels: appChannelsOn ? channelSpecs(appRoutes, trackedExes) : [],
        outputs: outputNames.names,
        inputs: inputTrackNames.names,
        appLabel: (exe) => appLabel(exe, appNames),
        // Name what's running first, then the user's own routes, then
        // defaults for apps that may not even be installed.
        rank: (exe) =>
          audioApps.some((a) => a.exe.toLowerCase() === exe) ? 0 : exe in appRoutes ? 1 : 2,
      }),
    [captureMode, useProcessLoopback, appChannelsOn, appRoutes, trackedExes, outputNames, inputTrackNames, audioApps, appNames]
  );
  useEffect(() => {
    setAppRoutes((prev) => withoutTracked(prev, trackedExes));
  }, [trackedExes]);

  // App routing applies live, like moving an app between Sonar channels:
  // a running buffer re-routes without restarting (channels keep what
  // they've recorded), and a stopped one picks it up on the next start.
  useEffect(() => {
    const t = window.setTimeout(() => {
      const channels = appChannelsOn ? channelSpecs(appRoutes, trackedExes) : [];
      invoke("replay_set_app_channels", { channels }).catch((e) =>
        logErr("replay_set_app_channels", e)
      );
    }, 300);
    return () => window.clearTimeout(t);
  }, [appChannelsOn, appRoutes, trackedExes]);

  // Apps with audio open, refreshed while the Audio section is visible so
  // a newly launched app shows up without reopening Settings.
  useEffect(() => {
    if (section !== "audio" || !appChannelsOn) return;
    let alive = true;
    const load = () =>
      invoke<AudioApp[]>("replay_list_audio_apps")
        .then((apps) => {
          if (alive) setAudioApps(apps);
        })
        .catch((e) => logErr("replay_list_audio_apps", e));
    load();
    const t = window.setInterval(load, 3000);
    return () => {
      alive = false;
      window.clearInterval(t);
    };
  }, [section, appChannelsOn]);

  // ----- derived -----
  const minutes = (durationSecs / 60).toFixed(1).replace(/\.0$/, "");
  // (filteredGames + Recently-added / Steam / Manual grouping moved into
  // GamesTrackedList — it owns its own filtering + auto-expand-on-search.)

  return (
    <section className="settings-tab-pane">
      <header>
        <h3 className="settings-tab-pane-title">{SECTION_HEADERS[section].title}</h3>
        <p className="settings-tab-pane-blurb">{SECTION_HEADERS[section].blurb}</p>
      </header>

      {restartNeeded && (
        <StatusCard tone="warn">
          <div className="replay-buffer-status-text">
            <div className="replay-buffer-status-title">Restart the buffer to apply your changes</div>
            <div className="replay-buffer-status-sub">
              It's still recording with the settings it started with. Restarting clears what's
              buffered so far.
            </div>
          </div>
          <button className="btn primary" onClick={restart} disabled={busy}>
            {busy ? "…" : "Restart now"}
          </button>
        </StatusCard>
      )}

      {section === "replay" && (<>
      {/* Big status / start-stop card at the top — answers "is it running?"
          at a glance and gives the primary action. */}
      <StatusCard tone={isRunning ? "good" : "info"}>
        <span
          className="replay-buffer-status-dot"
          data-running={isRunning ? "1" : "0"}
          aria-hidden
        />
        <div className="replay-buffer-status-text">
          <div className="replay-buffer-status-title">
            {!isRunning
              ? "Replay buffer is off"
              : status.state === "Saving"
                ? "Saving last replay…"
                : status.state === "Active"
                  ? `Capturing · ${status.window_title || "focused game"}`
                  : captureMode === "monitor"
                    ? "Watching the selected display"
                    : "Watching for games"}
          </div>
          <div className="replay-buffer-status-sub mono">
            {isRunning
              ? `${minutes} min buffer · h264/aac · ${captureMode === "monitor" ? "monitor" : "per-window"}`
              : "Press Start to arm the buffer."}
          </div>
        </div>
        <button
          className={`btn primary${busy ? " is-busy" : ""}`}
          onClick={isRunning ? stop : start}
          disabled={busy}
        >
          {busy ? "…" : isRunning ? "Stop" : "Start"}
        </button>
      </StatusCard>

      </>)}

      {error && <div className="settings-error">{error}</div>}

      {section === "general" && (
      <div>
        <SettingsLabel>App behavior</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Start Clippy when Windows starts"
            subtitle="Auto-launch on login so the buffer is armed before your games are."
          >
            <Toggle value={autostartWithOs} onChange={toggleAutostartWithOs} />
          </SettingsRow>
          <SettingsRow
            title="Start the replay buffer when Clippy launches"
            subtitle="Skip the manual Start click each session."
          >
            <Toggle value={autoStart} onChange={setAutoStart} />
          </SettingsRow>
          <SettingsRow
            title="Close to system tray"
            subtitle="Keep Clippy running in the background when you hit ×. Right-click the tray icon to fully quit."
          >
            <Toggle value={hideOnClose} onChange={setHideOnCloseState} />
          </SettingsRow>
          <SettingsRow
            title="Verbose diagnostics"
            subtitle={
              <>Log non-game window titles. Off by default for privacy — browser tabs and document names appear as <span className="mono">&lt;non-game window&gt;</span> in the log unless this is on.</>
            }
          >
            <Toggle value={diagVerbose} onChange={setDiagVerbose} />
          </SettingsRow>
        </SettingsGroup>
      </div>
      )}

      {section === "replay" && (
      <div>
        <SettingsLabel>Buffer</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Buffer length"
            subtitle="How much gameplay Clippy keeps in memory; the save hotkey writes it to a clip."
          >
            <Stepper
              value={durationSecs / 60}
              onChange={(m) => setDurationSecs(Math.round(m * 60))}
              min={1}
              max={10}
              step={0.5}
              unit=" min"
            />
          </SettingsRow>
          <SettingsRow
            title="Capture mode"
            subtitle="Per-window keeps Clippy invisible until a tracked game has focus."
          >
            <SelectField
              value={captureMode}
              onChange={(v) => setCaptureMode(v as CaptureMode)}
              options={[
                { value: "perWindow", label: "Per-window (allowlist)" },
                { value: "monitor", label: "Full-screen monitor" },
              ]}
              width={200}
            />
          </SettingsRow>
          {captureMode === "monitor" && (
            <SettingsRow title="Display">
              <SelectField
                value={monitorHwnd}
                onChange={(v) => setMonitorHwnd(String(v))}
                options={
                  monitors.length === 0
                    ? [{ value: "", label: "(no displays detected)" }]
                    : monitors.map((m) => ({
                        value: m.hmonitor,
                        label: `${m.label} — ${m.width}×${m.height}`,
                      }))
                }
                width={240}
              />
            </SettingsRow>
          )}
          <SettingsRow
            title="When a replay is saved"
            subtitle="Auto-open lands you in the editor; Notify keeps the game in focus."
          >
            <SelectField
              value={saveBehavior}
              onChange={(v) => setSaveBehavior(v as SaveBehavior)}
              options={[
                { value: "auto-open", label: "Open in editor" },
                { value: "notify",    label: "Notification only" },
              ]}
              width={200}
            />
          </SettingsRow>
        </SettingsGroup>
      </div>
      )}

      {section === "overlay" && (
      <div>
        <SettingsLabel>Save notice</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Show overlay on save"
            subtitle="A notice over your game while the replay is written, with buttons to open it."
          >
            <Toggle value={overlayEnabled} onChange={setOverlayEnabled} />
          </SettingsRow>
          {/* The rest only matters while the overlay is on. */}
          {overlayEnabled && (<>
          <SettingsRow title="Position">
            <SelectField
              value={overlayPosition}
              onChange={(v) => setOverlayPosition(v as OverlayPosition)}
              options={[
                { value: "topLeft",     label: "Top-left" },
                { value: "topRight",    label: "Top-right" },
                { value: "bottomLeft",  label: "Bottom-left" },
                { value: "bottomRight", label: "Bottom-right" },
              ]}
              width={150}
            />
          </SettingsRow>
          <SettingsRow
            title="Auto-hide after"
            subtitle="Hovering the overlay pauses the timer; moving away restarts a fresh countdown."
          >
            <SelectField
              value={overlayHideMs}
              onChange={(v) => setOverlayHideMs(Number(v))}
              options={[
                { value: 3000,  label: "3 seconds" },
                { value: 5000,  label: "5 seconds" },
                { value: 8000,  label: "8 seconds" },
                { value: 15000, label: "15 seconds" },
                { value: 30000, label: "30 seconds" },
              ]}
              width={130}
            />
          </SettingsRow>
          <SettingsRow
            title="Chime on save"
            subtitle="Soft sound when a replay finishes saving."
          >
            <Toggle value={overlaySuccessSound} onChange={setOverlaySuccessSound} />
          </SettingsRow>
          <SettingsRow
            title="Tone on save failure"
            subtitle="Different sound when the save fails — so you notice while in-game."
          >
            <Toggle value={overlayFailureSound} onChange={setOverlayFailureSound} />
          </SettingsRow>
          <SettingsRow title="Overlay sound volume">
            <input
              type="range"
              min={0}
              max={100}
              step={5}
              value={overlayVolume}
              onChange={(e) => setOverlayVolume(parseInt(e.target.value, 10))}
              disabled={!overlaySuccessSound && !overlayFailureSound}
              className="replay-volume-slider"
            />
            <span className="mono s-row-stat">{overlayVolume}%</span>
          </SettingsRow>
          </>)}
        </SettingsGroup>
      </div>
      )}

      {section === "audio" && (
      <div className="settings-section-stack">
        <SettingsLabel>Tracks in your clips</SettingsLabel>
        <TracksPreview {...trackPlan} />

        <SettingsLabel>Game</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Record only the game's sound"
            subtitle="The Game track holds just the game you're playing, nothing else on your PC (Windows 11 22H2+). Off, the game is only in your output device tracks."
          >
            <Toggle
              value={useProcessLoopback}
              onChange={setUseProcessLoopback}
              ariaLabel="Record only the game's sound"
            />
          </SettingsRow>
        </SettingsGroup>

        <SettingsLabel>App channels</SettingsLabel>
        <p className="settings-section-blurb">
          Like Sonar's channels: route apps to Chat, Media or Aux and each is saved as its own track — left out of a clip when nothing on it was audible. Game is the game's own track: tracked games are always on it, and apps you route to Game (a launcher, a game companion app) are mixed in. Changes apply immediately, even while the buffer runs.
        </p>
        <SettingsGroup>
          <SettingsRow title="Record app channels" subtitle="Per-app capture, Win11 22H2+">
            <Toggle
              value={appChannelsOn}
              onChange={setAppChannelsOn}
              ariaLabel="Record app channels"
            />
          </SettingsRow>
        </SettingsGroup>
        {appChannelsOn && (
          <AppChannelList
            apps={audioApps}
            routes={appRoutes}
            tracked={trackedExes}
            names={appNames}
            onRoute={routeApp}
          />
        )}

        <SettingsLabel>Output devices</SettingsLabel>
        <p className="settings-section-blurb">
          Pick output devices to capture as separate audio tracks in the saved MP4. Useful if you have a virtual audio router (SteelSeries Sonar, Voicemeeter) splitting game / chat / music to different outputs.
        </p>

        {audioDevices.length === 0 ? (
          <p className="settings-section-blurb">No render devices detected.</p>
        ) : (
          <AudioDeviceGroups
            devices={audioDevices}
            selectedIds={selectedAudioIds}
            audioNames={audioNames}
            defaultNames={outputNames.defaults}
            onToggle={toggleAudioDevice}
            onRename={setAudioName}
          />
        )}
        <MissingDevices
          ids={missingAudio}
          label={missingLabel(audioNames)}
          onToggle={toggleAudioDevice}
        />
        {selectedAudioIds.size === 0 && (
          <p className="settings-section-blurb settings-help">
            With no devices selected, the buffer falls back to capturing the default output.
          </p>
        )}

        <SettingsLabel>Microphones / inputs</SettingsLabel>
        <p className="settings-section-blurb">
          Pick microphones or line-ins to record as additional tracks. These open the capture (input) side of the device — virtual mics like Sonar's process-mic appear here, not in Outputs.
        </p>
        {inputDevices.length === 0 ? (
          <p className="settings-section-blurb">No input devices detected.</p>
        ) : (
          <div className="settings-audio-groups">
            <div className="settings-audio-group is-open">
              <div className="settings-audio-group-body">
                {inputDevices.map((d) => {
                  const checked = selectedInputIds.has(d.id);
                  return (
                    <div key={d.id} className="settings-audio-row">
                      <label className="settings-checkbox">
                        <input
                          type="checkbox"
                          checked={checked}
                          onChange={() => toggleInputDevice(d.id)}
                        />
                        <span className="settings-audio-system" title={d.name}>{d.name}</span>
                      </label>
                      {checked && (
                        <span className="settings-audio-rename">
                          <span className="settings-audio-rename-prefix">Called</span>
                          <input
                            type="text"
                            className="settings-text settings-audio-name"
                            placeholder={inputTrackNames.defaults[d.id] || "Track name"}
                            value={inputNames[d.id] ?? ""}
                            onChange={(e) => setInputName(d.id, e.target.value)}
                            aria-label={`Track name for ${d.name}`}
                          />
                        </span>
                      )}
                    </div>
                  );
                })}
              </div>
            </div>
          </div>
        )}
        <MissingDevices
          ids={missingInput}
          label={missingLabel(inputNames)}
          onToggle={toggleInputDevice}
        />
      </div>
      )}

      {section === "video" && (<>
      <div>
        <SettingsLabel>Encoding</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Resolution"
            subtitle="Source matches the captured surface; Half saves disk space."
          >
            <SelectField
              value={resKind}
              onChange={(v) => setResKind(v as ResolutionKind)}
              options={[
                { value: "source", label: "Source" },
                { value: "half",   label: "Half (¼ pixels)" },
                { value: "custom", label: "Custom…" },
              ]}
              width={150}
            />
          </SettingsRow>
          {resKind === "custom" && (
            <SettingsRow title="Custom dimensions">
              <input
                type="number"
                className="settings-text settings-num"
                min={64}
                max={7680}
                step={16}
                value={customW}
                onChange={(e) => setCustomW(parseInt(e.target.value, 10) || 0)}
              />
              <span className="s-row-stat">×</span>
              <input
                type="number"
                className="settings-text settings-num"
                min={64}
                max={4320}
                step={16}
                value={customH}
                onChange={(e) => setCustomH(parseInt(e.target.value, 10) || 0)}
              />
            </SettingsRow>
          )}
          <SettingsRow title="Bitrate">
            <SelectField
              value={BITRATE_PRESETS.find((p) => p.kbps === bitrateKbps)?.kbps ?? -1}
              onChange={(v) => {
                const n = Number(v);
                if (n > 0) setBitrateKbps(n);
              }}
              options={[
                ...BITRATE_PRESETS.map((p) => ({
                  value: p.kbps,
                  label: `${p.label} — ${p.kbps / 1000} Mbps`,
                })),
                { value: -1, label: "Custom…" },
              ]}
              width={220}
            />
          </SettingsRow>
          {!BITRATE_PRESETS.some((p) => p.kbps === bitrateKbps) && (
            <SettingsRow title="Custom bitrate">
              <input
                type="number"
                className="settings-text settings-num"
                min={1000}
                max={200000}
                step={1000}
                value={bitrateKbps}
                onChange={(e) => setBitrateKbps(parseInt(e.target.value, 10) || 0)}
              />
              <span className="s-row-stat">kbps</span>
            </SettingsRow>
          )}
          <SettingsRow
            title="Encoder"
            subtitle={sysInfo ? `Auto resolves to ${resolvedAutoEncoder(sysInfo)} on this system.` : "Auto picks the best hardware encoder available."}
          >
            <SelectField
              value={encoderPref}
              onChange={(v) => setEncoderPref(v as EncoderPref)}
              options={[
                { value: "auto",     label: sysInfo ? `Auto · ${resolvedAutoEncoder(sysInfo)}` : "Auto" },
                { value: "nvenc",    label: "NVIDIA NVENC" },
                { value: "amf",      label: "AMD AMF" },
                { value: "qsv",      label: "Intel Quick Sync" },
                { value: "software", label: "Software (CPU)" },
              ]}
              width={220}
            />
          </SettingsRow>
          <SettingsRow
            title="Keyframe interval"
            subtitle="Tighter intervals = tighter trims at save time."
          >
            <SelectField
              value={keyframeSecs}
              onChange={(v) => setKeyframeSecs(Number(v))}
              options={[
                // Auto is the app's default, which is 2 seconds: say so.
                { value: 0, label: "Auto (2 s)" },
                { value: 1, label: "1 second" },
                { value: 2, label: "2 seconds" },
                { value: 4, label: "4 seconds" },
              ]}
              width={140}
            />
          </SettingsRow>
          <SettingsRow
            title="Max games captured"
            subtitle="When you focus a new game past the cap, the oldest worker is evicted."
          >
            <Stepper
              value={maxWorkers}
              onChange={setMaxWorkers}
              min={1}
              max={10}
              step={1}
            />
          </SettingsRow>
        </SettingsGroup>
      </div>

      {/* ---------------- Resource impact calculator ---------------- *
       *  Source-resolution policy:
       *    - monitor mode → the user's chosen display
       *    - per-window mode → primary monitor (best proxy for the game,
       *      whose window size we can't know until focus). Final fallback
       *      to 1920×1080 lives inside ResourceImpact for the no-monitor
       *      edge case (HMONITOR enumeration empty).                       */}
      <ResourceImpact
        durationSecs={durationSecs}
        bitrateKbps={bitrateKbps}
        fps={60}
        encoderPref={encoderPref}
        captureMode={captureMode}
        monitor={
          captureMode === "monitor"
            ? monitors.find((m) => m.hmonitor === monitorHwnd) ?? null
            : monitors.find((m) => m.primary) ?? monitors[0] ?? null
        }
        resKind={resKind}
        customW={customW}
        customH={customH}
        audioTrackCount={
          (selectedAudioIds.size > 0 ? selectedAudioIds.size : 1) +
          (captureMode === "perWindow" && useProcessLoopback ? 1 : 0)
        }
        sys={sysInfo}
      />
      </>)}

      {section === "games" && (
      <div className="settings-section-stack">

        <div className="settings-row" style={{ flexWrap: "wrap" }}>
          <button className="settings-secondary-btn" onClick={rescanLaunchers}>
            Rescan launchers
          </button>
          <button
            className="settings-secondary-btn"
            onClick={addCurrentForeground}
            disabled={addCountdown != null}
            title="Switch to your game window now; the foreground process will be added when the countdown ends."
          >
            {addCountdown != null
              ? `Switch to your game… ${addCountdown}`
              : "Add current foreground (3s delay)"}
          </button>
          <button className="settings-secondary-btn" onClick={browseAndAdd}>
            Add by .exe path…
          </button>
        </div>

        <div className="settings-row">
          <input
            className="settings-text"
            placeholder="Search games…"
            value={gameSearch}
            onChange={(e) => setGameSearch(e.target.value)}
          />
        </div>

        <GamesTrackedList
          games={games}
          recentGames={recentGames}
          search={gameSearch}
          onRemove={removeGame}
        />
      </div>
      )}
    </section>
  );
}
