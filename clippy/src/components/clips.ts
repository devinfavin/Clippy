/**
 * Clips library logic: which game a saved replay belongs to, how it's
 * titled, and how the library groups and filters them. Saved replays are
 * named `Clippy_Replay_<Game_Title>_<YYYY-MM-DD_HH-MM-SS>.mp4` (see
 * replay/mod.rs); anything else (renamed clips, other videos) is grouped
 * under OTHER_GROUP and titled by its file name.
 */

export type SavedReplay = {
  path: string;
  name: string;
  size_bytes: number;
  modified_secs: number;
  starred: boolean;
  /** Recorded by the backend when a replay is renamed: its name no longer
   *  says which game it's from. */
  game?: string | null;
};

export const OTHER_GROUP = "Other videos";

const REPLAY_NAME = /^Clippy_Replay_(?:(.+)_)?\d{4}-\d{2}-\d{2}_\d{2}-\d{2}-\d{2}\.[^.]+$/;

/** The game a clip was recorded from, and whether its name is still the one
 *  Clippy gave it (titled by date then) or the user's own. */
export function parseClipName(name: string): { game: string; custom: boolean } {
  const m = REPLAY_NAME.exec(name);
  if (!m) return { game: OTHER_GROUP, custom: true };
  return { game: m[1] ? m[1].replace(/_/g, " ") : "Unknown game", custom: false };
}

/** The game a clip is grouped under. */
export function clipGame(c: SavedReplay): string {
  return c.game ?? parseClipName(c.name).game;
}

export function fileStem(name: string): string {
  return name.replace(/\.[^.]+$/, "");
}

/** "Today, 21:14" / "Yesterday, 21:14" / "Dec 6, 21:14" / "Dec 6 2025, 21:14". */
export function clipTime(epochSecs: number, now: Date = new Date()): string {
  const d = new Date(epochSecs * 1000);
  const time = d.toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  const day = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const days = Math.round((day(now) - day(d)) / 86_400_000);
  if (days === 0) return `Today, ${time}`;
  if (days === 1) return `Yesterday, ${time}`;
  const date = d.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    ...(d.getFullYear() !== now.getFullYear() ? { year: "numeric" } : {}),
  });
  return `${date}, ${time}`;
}

/** A card's title: the user's name for a renamed clip, else when it was saved. */
export function clipTitle(c: SavedReplay, now?: Date): string {
  return parseClipName(c.name).custom ? fileStem(c.name) : clipTime(c.modified_secs, now);
}

/** "0:42" / "3:00" / "1:02:05". */
export function fmtDuration(secs: number): string {
  const s = Math.max(0, Math.round(secs));
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const r = String(s % 60).padStart(2, "0");
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${r}` : `${m}:${r}`;
}

export function fmtBytes(b: number): string {
  if (b >= 1_073_741_824) return `${(b / 1_073_741_824).toFixed(b >= 10 * 1_073_741_824 ? 1 : 2)} GB`;
  if (b >= 1_048_576) return `${(b / 1_048_576).toFixed(0)} MB`;
  if (b >= 1024) return `${(b / 1024).toFixed(0)} KB`;
  return `${b} B`;
}

export type ClipFilter = { kind: "all" } | { kind: "starred" } | { kind: "game"; game: string };

/** Games with their clip counts, most recently played first. */
export function gameCounts(clips: SavedReplay[]): Array<{ game: string; count: number }> {
  const latest = new Map<string, number>();
  const counts = new Map<string, number>();
  for (const c of clips) {
    const g = clipGame(c);
    counts.set(g, (counts.get(g) ?? 0) + 1);
    latest.set(g, Math.max(latest.get(g) ?? 0, c.modified_secs));
  }
  return [...counts.entries()]
    .map(([game, count]) => ({ game, count }))
    .sort((a, b) => {
      // "Other videos" last; otherwise most recent first.
      if (a.game === OTHER_GROUP) return 1;
      if (b.game === OTHER_GROUP) return -1;
      return (latest.get(b.game) ?? 0) - (latest.get(a.game) ?? 0);
    });
}

/** The clips to show for a filter and search, grouped by game (newest first
 *  within each group, groups in `gameCounts` order). */
export function groupClips(
  clips: SavedReplay[],
  filter: ClipFilter,
  search: string
): Array<{ game: string; clips: SavedReplay[] }> {
  const q = search.trim().toLowerCase();
  const shown = clips.filter((c) => {
    const game = clipGame(c);
    if (filter.kind === "starred" && !c.starred) return false;
    if (filter.kind === "game" && game !== filter.game) return false;
    if (!q) return true;
    return c.name.toLowerCase().includes(q) || game.toLowerCase().includes(q);
  });
  return gameCounts(shown).map(({ game }) => ({
    game,
    clips: shown
      .filter((c) => clipGame(c) === game)
      .sort((a, b) => b.modified_secs - a.modified_secs),
  }));
}
