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
  /** Loaded into the editor at least once — spared by "remove unopened". */
  opened: boolean;
  /** Has saved edits. */
  edited: boolean;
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

/** The clips a filter and search leave, newest first. */
export function filterClips(clips: SavedReplay[], filter: ClipFilter, search: string): SavedReplay[] {
  const q = search.trim().toLowerCase();
  return clips
    .filter((c) => {
      const game = clipGame(c);
      if (filter.kind === "starred" && !c.starred) return false;
      if (filter.kind === "game" && game !== filter.game) return false;
      if (!q) return true;
      return c.name.toLowerCase().includes(q) || game.toLowerCase().includes(q);
    })
    .sort((a, b) => b.modified_secs - a.modified_secs);
}

/** Saves further apart than this start a new play session. */
export const SESSION_GAP_SECS = 2 * 3600;

export type Session = {
  /** Newest clip's path — stable while the session only grows. */
  key: string;
  clips: SavedReplay[];
  games: string[];
  /** First and last save, epoch seconds. */
  start: number;
  end: number;
};

/** Split newest-first clips into play sessions: runs of saves with less
 *  than SESSION_GAP_SECS between neighbours. */
export function groupSessions(newestFirst: SavedReplay[], gapSecs = SESSION_GAP_SECS): Session[] {
  const out: Session[] = [];
  for (const c of newestFirst) {
    const cur = out[out.length - 1];
    if (cur && cur.start - c.modified_secs < gapSecs) {
      cur.clips.push(c);
      cur.start = c.modified_secs;
      const g = clipGame(c);
      if (!cur.games.includes(g)) cur.games.push(g);
    } else {
      out.push({ key: c.path, clips: [c], games: [clipGame(c)], start: c.modified_secs, end: c.modified_secs });
    }
  }
  return out;
}

const dayStart = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();

/** "Today" / "Yesterday" / "Saturday" (this week) / "Dec 2" / "Dec 2, 2025". */
export function dayLabel(epochSecs: number, now: Date = new Date()): string {
  const d = new Date(epochSecs * 1000);
  const days = Math.round((dayStart(now) - dayStart(d)) / 86_400_000);
  if (days === 0) return "Today";
  if (days === 1) return "Yesterday";
  if (days > 1 && days < 7) return d.toLocaleDateString(undefined, { weekday: "long" });
  return d.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    ...(d.getFullYear() !== now.getFullYear() ? { year: "numeric" } : {}),
  });
}

/** "21:14", in the user's clock format. */
export function clockTime(epochSecs: number): string {
  return new Date(epochSecs * 1000).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
}

/** "World of Warcraft · 5 clips · 19:58–21:14". */
export function sessionMeta(s: Session): string {
  const n = s.clips.length;
  const span = s.start === s.end ? clockTime(s.end) : `${clockTime(s.start)}–${clockTime(s.end)}`;
  return `${s.games.join(", ")} · ${n} clip${n === 1 ? "" : "s"} · ${span}`;
}

/** "Just now" / "12 min ago" / "3 h ago", then the same as clipTime. */
export function relativeTime(epochSecs: number, now: Date = new Date()): string {
  const secs = Math.floor(now.getTime() / 1000) - epochSecs;
  if (secs < 60) return "Just now";
  if (secs < 3600) return `${Math.floor(secs / 60)} min ago`;
  if (secs < 6 * 3600) return `${Math.floor(secs / 3600)} h ago`;
  return clipTime(epochSecs, now);
}

export type SortKey = "name" | "game" | "saved" | "length" | "size";
export type Sort = { key: SortKey; desc: boolean };

/** Order clips for the list view. Lengths come from `lengthOf` and may not
 *  be known yet; those sort last either way. */
export function sortClips(
  clips: SavedReplay[],
  sort: Sort,
  lengthOf: (c: SavedReplay) => number | null | undefined
): SavedReplay[] {
  const dir = sort.desc ? -1 : 1;
  const text = (a: string, b: string) => a.localeCompare(b, undefined, { sensitivity: "base", numeric: true });
  return [...clips].sort((a, b) => {
    switch (sort.key) {
      case "name":
        return dir * text(clipTitle(a), clipTitle(b));
      case "game":
        return dir * text(clipGame(a), clipGame(b)) || b.modified_secs - a.modified_secs;
      case "size":
        return dir * (a.size_bytes - b.size_bytes);
      case "length": {
        const la = lengthOf(a);
        const lb = lengthOf(b);
        if (la == null || lb == null) return la == null ? (lb == null ? 0 : 1) : -1;
        return dir * (la - lb);
      }
      default:
        return dir * (a.modified_secs - b.modified_secs);
    }
  });
}
