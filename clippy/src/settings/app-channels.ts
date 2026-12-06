/**
 * Sonar-style app channels. Each app routes to Chat, Media or Aux (or no
 * channel); the backend records every app on a channel as that channel's
 * own track in saved replays. Game audio isn't routed here — the focused
 * game is always its own track.
 *
 * Only explicit choices are persisted (exe → route). Anything unset falls
 * back to DEFAULT_ROUTES, so common chat and media apps land in a channel
 * without setup, as they do in Sonar.
 */

export const CHANNELS = ["Chat", "Media", "Aux"] as const;
export type Channel = (typeof CHANNELS)[number];
export type Route = Channel | "none";
/** Explicit routing choices, keyed by lowercased exe name. */
export type Routes = Record<string, Route>;

/** An app holding an audio session, from `replay_list_audio_apps`. */
export interface AudioApp {
  exe: string;
  /** Playing right now rather than just holding a session open. */
  active: boolean;
}

/** One entry of `replay_start`'s / `replay_set_app_channels`' channel list. */
export interface ChannelSpec {
  name: Channel;
  exes: string[];
}

const CHAT_APPS = [
  "discord.exe",
  "discordptb.exe",
  "discordcanary.exe",
  "teamspeak.exe",
  "ts3client_win64.exe",
  "mumble.exe",
  "slack.exe",
  "ms-teams.exe",
  "teams.exe",
  "zoom.exe",
  "guilded.exe",
  "signal.exe",
  "telegram.exe",
  "whatsapp.exe",
];

const MEDIA_APPS = [
  "spotify.exe",
  "chrome.exe",
  "msedge.exe",
  "firefox.exe",
  "brave.exe",
  "opera.exe",
  "vivaldi.exe",
  "vlc.exe",
  "mpc-hc64.exe",
  "mpc-be64.exe",
  "foobar2000.exe",
  "musicbee.exe",
  "aimp.exe",
  "itunes.exe",
  "applemusic.exe",
  "tidal.exe",
];

export const DEFAULT_ROUTES: Readonly<Record<string, Channel>> = Object.fromEntries([
  ...CHAT_APPS.map((e) => [e, "Chat"] as const),
  ...MEDIA_APPS.map((e) => [e, "Media"] as const),
]);

const LABELS: Readonly<Record<string, string>> = {
  "discord.exe": "Discord",
  "discordptb.exe": "Discord PTB",
  "discordcanary.exe": "Discord Canary",
  "teamspeak.exe": "TeamSpeak",
  "ts3client_win64.exe": "TeamSpeak 3",
  "ms-teams.exe": "Microsoft Teams",
  "teams.exe": "Microsoft Teams",
  "chrome.exe": "Google Chrome",
  "msedge.exe": "Microsoft Edge",
  "vlc.exe": "VLC",
  "mpc-hc64.exe": "MPC-HC",
  "mpc-be64.exe": "MPC-BE",
  "itunes.exe": "iTunes",
  "applemusic.exe": "Apple Music",
  "aimp.exe": "AIMP",
  "whatsapp.exe": "WhatsApp",
  "musicbee.exe": "MusicBee",
};

export function routeOf(exe: string, routes: Routes): Route {
  const key = exe.toLowerCase();
  return routes[key] ?? DEFAULT_ROUTES[key] ?? "none";
}

/** Every channel with the apps routed to it (defaults included). */
export function channelSpecs(routes: Routes): ChannelSpec[] {
  const exes = [...new Set([...Object.keys(DEFAULT_ROUTES), ...Object.keys(routes)])].sort();
  return CHANNELS.map((name) => ({
    name,
    exes: exes.filter((e) => routeOf(e, routes) === name),
  }));
}

/** Record a choice. Choosing an app's default drops the explicit entry, so
 *  persisted routes only hold real overrides. */
export function setRoute(routes: Routes, exe: string, route: Route): Routes {
  const key = exe.toLowerCase();
  const next = { ...routes };
  if ((DEFAULT_ROUTES[key] ?? "none") === route) delete next[key];
  else next[key] = route;
  return next;
}

export function appLabel(exe: string): string {
  const key = exe.toLowerCase();
  const known = LABELS[key];
  if (known) return known;
  const base = exe.replace(/\.exe$/i, "");
  return base.charAt(0).toUpperCase() + base.slice(1);
}

export interface ListedApp {
  exe: string;
  state: "playing" | "open" | "closed";
}

/** Rows for the routing list: every app holding an audio session now, plus
 *  apps the user routed explicitly that aren't running (so their routing
 *  stays visible and editable). Sorted by label. */
export function listedApps(running: AudioApp[], routes: Routes): ListedApp[] {
  const rows = new Map<string, ListedApp>();
  for (const a of running) {
    const exe = a.exe.toLowerCase();
    rows.set(exe, { exe, state: a.active ? "playing" : "open" });
  }
  for (const exe of Object.keys(routes)) {
    if (!rows.has(exe)) rows.set(exe, { exe, state: "closed" });
  }
  return [...rows.values()].sort((a, b) => appLabel(a.exe).localeCompare(appLabel(b.exe)));
}
