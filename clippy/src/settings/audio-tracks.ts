/**
 * What a saved replay's audio tracks will be, worked out from the audio
 * settings — mirrors the order and rules of the backend worker
 * (replay/worker.rs): the Game track first, then output devices, then
 * microphones, then app channels; "Default output" when nothing else would
 * record the game.
 */
import { GAME_ROUTE, type ChannelSpec } from "./app-channels";

/** "Speakers (Realtek(R) Audio)" → endpoint "Speakers", description
 *  "Realtek(R) Audio". The description is the last parenthesised group,
 *  which may itself contain parentheses. */
export function splitEndpointName(name: string): { endpoint: string; description: string | null } {
  const trimmed = name.replace(/\s*\(Default\)\s*$/, "").trim();
  if (!trimmed.endsWith(")")) return { endpoint: trimmed, description: null };
  let depth = 0;
  for (let i = trimmed.length - 1; i >= 0; i--) {
    if (trimmed[i] === ")") depth++;
    else if (trimmed[i] === "(") {
      depth--;
      if (depth === 0) {
        const endpoint = trimmed.slice(0, i).trim();
        return endpoint
          ? { endpoint, description: trimmed.slice(i + 1, -1).trim() }
          : { endpoint: trimmed, description: null };
      }
    }
  }
  return { endpoint: trimmed, description: null };
}

/** Windows' generic endpoint names for inputs — the device model in the
 *  description says more ("Microphone (Yeti Classic)" → "Yeti Classic"). */
const GENERIC_INPUTS = new Set([
  "microphone",
  "microphone array",
  "headset microphone",
  "line in",
  "external mic",
]);

/** A track name for a device: "Sonar Chat", "Yeti Classic", "ASUS VG27AQ",
 *  "Speakers". */
export function shortDeviceName(name: string, kind: "render" | "capture"): string {
  const { endpoint, description } = splitEndpointName(name);
  const sonar = /^SteelSeries Sonar\s*-\s*(.+)$/i.exec(endpoint);
  if (sonar) return `Sonar ${sonar[1].trim()}`;
  if (kind === "capture" && description && GENERIC_INPUTS.has(endpoint.toLowerCase())) {
    return description.replace(/\((R|TM)\)/gi, "").replace(/\s+/g, " ").trim();
  }
  // Multi-sink GPU audio: "1 - ASUS VG27AQ".
  return endpoint.replace(/^\d+\s*-\s*/, "");
}

/** Track names for the selected devices of one kind, in order: the user's
 *  name, else the short name — or Windows' full name where two short names
 *  would collide. */
export function deviceTrackNames(
  devices: Array<{ osName: string; custom?: string }>,
  kind: "render" | "capture"
): string[] {
  const shorts = devices.map((d) => shortDeviceName(d.osName, kind));
  return devices.map((d, i) => {
    const custom = d.custom?.trim();
    if (custom) return custom;
    const clash = shorts.some((s, j) => j !== i && s === shorts[i]);
    return clash ? d.osName.replace(/\s*\(Default\)\s*$/, "").trim() : shorts[i];
  });
}

export type PlannedTrack = {
  name: string;
  /** What's on it, in a few words. */
  source: string;
  /** Left out of a clip when nothing on it was audible. */
  whenAudible: boolean;
  /** Other tracks likely to carry the same sound. */
  overlaps: string[];
};

export function planTracks(input: {
  perWindow: boolean;
  /** "Capture only the focused game's audio" (process loopback). */
  gameOnly: boolean;
  /** Effective app channels (empty when channels are off), Game included. */
  channels: ChannelSpec[];
  outputs: string[];
  inputs: string[];
  appLabel: (exe: string) => string;
  /** Order apps are named in (lower first) — e.g. running apps before
   *  default routes for apps that may not be installed. */
  rank?: (exe: string) => number;
}): { tracks: PlannedTrack[]; devicesRecordEverything: boolean } {
  const rank = input.rank ?? (() => 0);
  const list = (exes: string[]) => {
    const names = [...exes].sort((a, b) => rank(a) - rank(b)).map(input.appLabel);
    return names.length > 3 ? `${names.slice(0, 3).join(", ")} +${names.length - 3}` : names.join(", ");
  };
  const routedToGame = input.channels.find((c) => c.name === GAME_ROUTE)?.exes ?? [];
  const tracks: PlannedTrack[] = [];

  const gamePinned = input.perWindow && input.gameOnly;
  if (gamePinned) {
    tracks.push({
      name: "Game",
      source: routedToGame.length
        ? `the game you're playing + ${list(routedToGame)}`
        : "the game you're playing",
      whenAudible: false,
      overlaps: [],
    });
  } else if (routedToGame.length || !input.perWindow) {
    // No single game to pin: monitor mode records running tracked games;
    // either way the routed apps join. Kept only when audible.
    const parts = [!input.perWindow ? "tracked games that are running" : null, routedToGame.length ? list(routedToGame) : null]
      .filter(Boolean)
      .join(" + ");
    tracks.push({ name: "Game", source: parts, whenAudible: true, overlaps: [] });
  }

  for (const name of input.outputs) {
    tracks.push({ name, source: "everything played on this device", whenAudible: false, overlaps: [] });
  }
  for (const name of input.inputs) {
    tracks.push({ name, source: "microphone", whenAudible: false, overlaps: [] });
  }
  if (input.outputs.length === 0 && input.inputs.length === 0 && !gamePinned) {
    tracks.push({ name: "Default output", source: "everything on your default output", whenAudible: false, overlaps: [] });
  }
  for (const c of input.channels) {
    if (c.name === GAME_ROUTE || c.exes.length === 0) continue;
    tracks.push({ name: c.name, source: list(c.exes), whenAudible: true, overlaps: [] });
  }

  // A Sonar device named for a channel carries that channel's apps too.
  const sonarFor: Record<string, string> = { gaming: "Game", game: "Game", chat: "Chat", media: "Media", aux: "Aux" };
  for (const t of tracks) {
    const m = /^Sonar (\w+)/i.exec(t.name);
    const channel = m ? sonarFor[m[1].toLowerCase()] : undefined;
    if (!channel) continue;
    const other = tracks.find((o) => o !== t && o.name === channel);
    if (other) {
      t.overlaps.push(other.name);
      other.overlaps.push(t.name);
    }
  }

  const deviceTracks = input.outputs.length > 0 || tracks.some((t) => t.name === "Default output");
  const perSourceTracks = gamePinned || tracks.some((t) => t.whenAudible);
  return { tracks, devicesRecordEverything: deviceTracks && perSourceTracks };
}
