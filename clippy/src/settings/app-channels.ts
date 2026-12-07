/**
 * Sonar-style app channels. Each app routes to Game, Chat, Media or Aux (or
 * no channel); the backend records every app on Chat, Media and Aux as that
 * channel's own track in saved replays, and mixes apps on Game into the
 * game's track.
 *
 * Tracked games (the replay allowlist) are always on Game — the game being
 * captured is that track — so they can't be routed elsewhere.
 *
 * Only explicit choices are persisted (exe → route). Anything unset falls
 * back to DEFAULT_ROUTES, so common chat and media apps land in a channel
 * without setup, as they do in Sonar.
 */

export const CHANNELS = ["Game", "Chat", "Media", "Aux"] as const;
/** The channel whose apps join the game's own track (backend GAME_CHANNEL). */
export const GAME_ROUTE = "Game" as const;
export type Channel = (typeof CHANNELS)[number];
export type Route = Channel | "none";
/** Explicit routing choices, keyed by lowercased exe name. */
export type Routes = Record<string, Route>;

/** An app holding an audio session, from `replay_list_audio_apps`. */
export interface AudioApp {
  exe: string;
  /** Playing right now rather than just holding a session open. */
  active: boolean;
  /** The executable's own display name ("World of Warcraft"), if it has one. */
  name?: string | null;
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

const NO_GAMES: ReadonlySet<string> = new Set();

/** "C:\\Games\\WoW\\Wow.exe" → "wow.exe" — how tracked games (allowlist
 *  paths) are matched against apps. */
export function exeName(path: string): string {
  return (path.split(/[\\/]/).pop() ?? path).toLowerCase();
}

export function routeOf(
  exe: string,
  routes: Routes,
  tracked: ReadonlySet<string> = NO_GAMES
): Route {
  const key = exe.toLowerCase();
  if (tracked.has(key)) return GAME_ROUTE;
  return routes[key] ?? DEFAULT_ROUTES[key] ?? "none";
}

/** Every channel with the apps routed to it (defaults included). Tracked
 *  games are left out: the backend records them as the game track itself. */
export function channelSpecs(
  routes: Routes,
  tracked: ReadonlySet<string> = NO_GAMES
): ChannelSpec[] {
  const exes = [...new Set([...Object.keys(DEFAULT_ROUTES), ...Object.keys(routes)])]
    .filter((e) => !tracked.has(e))
    .sort();
  return CHANNELS.map((name) => ({
    name,
    exes: exes.filter((e) => routeOf(e, routes) === name),
  }));
}

/** `routes` without overrides on apps that became tracked games (those are
 *  always on Game). Returns `routes` itself when nothing changes. */
export function withoutTracked(routes: Routes, tracked: ReadonlySet<string>): Routes {
  const stale = Object.keys(routes).filter((e) => tracked.has(e));
  if (stale.length === 0) return routes;
  const next = { ...routes };
  for (const e of stale) delete next[e];
  return next;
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

/** An app's display name: the name its executable reports (remembered in
 *  `names` once seen), else a known label, else the tidied exe name. */
export function appLabel(exe: string, names?: Readonly<Record<string, string>>): string {
  const key = exe.toLowerCase();
  const known = names?.[key] ?? LABELS[key];
  if (known) return known;
  const base = exe.replace(/\.exe$/i, "");
  return base.charAt(0).toUpperCase() + base.slice(1);
}

export interface ListedApp {
  exe: string;
  state: "playing" | "open" | "closed";
  /** A tracked game — always on Game. */
  tracked: boolean;
}

/** Rows for the routing list: every app holding an audio session now, plus
 *  apps the user routed explicitly that aren't running (so their routing
 *  stays visible and editable). Sorted by label. */
export function listedApps(
  running: AudioApp[],
  routes: Routes,
  tracked: ReadonlySet<string> = NO_GAMES,
  names?: Readonly<Record<string, string>>
): ListedApp[] {
  const rows = new Map<string, ListedApp>();
  for (const a of running) {
    const exe = a.exe.toLowerCase();
    rows.set(exe, { exe, state: a.active ? "playing" : "open", tracked: tracked.has(exe) });
  }
  for (const exe of Object.keys(routes)) {
    if (!rows.has(exe)) rows.set(exe, { exe, state: "closed", tracked: tracked.has(exe) });
  }
  return [...rows.values()].sort((a, b) =>
    appLabel(a.exe, names).localeCompare(appLabel(b.exe, names))
  );
}

/** `names` plus any display names `apps` report; the same object when
 *  nothing is new. */
export function withAppNames(
  names: Record<string, string>,
  apps: AudioApp[]
): Record<string, string> {
  const fresh = apps.filter((a) => a.name && names[a.exe.toLowerCase()] !== a.name);
  if (fresh.length === 0) return names;
  const next = { ...names };
  for (const a of fresh) next[a.exe.toLowerCase()] = a.name as string;
  return next;
}
