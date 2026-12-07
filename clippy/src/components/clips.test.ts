import { describe, expect, it } from "vitest";
import {
  OTHER_GROUP,
  clipGame,
  clipTime,
  clipTitle,
  fmtDuration,
  dayLabel,
  filterClips,
  gameCounts,
  groupSessions,
  parseClipName,
  relativeTime,
  sortClips,
  type SavedReplay,
} from "./clips";

const clip = (name: string, modified_secs: number, starred = false): SavedReplay => ({
  path: `C:\\Replays\\${name}`,
  name,
  size_bytes: 100,
  modified_secs,
  starred,
  opened: false,
  edited: false,
});

describe("parseClipName", () => {
  it("reads the game from Clippy's replay names", () => {
    expect(parseClipName("Clippy_Replay_World_of_Warcraft_2026-12-06_21-14-08.mp4")).toEqual({
      game: "World of Warcraft",
      custom: false,
    });
    expect(parseClipName("Clippy_Replay_2026-12-06_21-14-08.mp4")).toEqual({
      game: "Unknown game",
      custom: false,
    });
  });

  it("treats anything else as the user's own name", () => {
    expect(parseClipName("Raid kill.mp4")).toEqual({ game: OTHER_GROUP, custom: true });
  });
});

describe("clipTime / clipTitle", () => {
  const now = new Date(2026, 11, 7, 12, 0);
  const at = (d: Date) => Math.floor(d.getTime() / 1000);

  it("says today / yesterday / the date", () => {
    expect(clipTime(at(new Date(2026, 11, 7, 9, 5)), now)).toMatch(/^Today, /);
    expect(clipTime(at(new Date(2026, 11, 6, 21, 14)), now)).toMatch(/^Yesterday, /);
    expect(clipTime(at(new Date(2026, 10, 2, 21, 14)), now)).not.toMatch(/Today|Yesterday|2026/);
    expect(clipTime(at(new Date(2025, 10, 2, 21, 14)), now)).toMatch(/2025/);
  });

  it("titles renamed clips by their name", () => {
    expect(clipTitle(clip("Raid kill.mp4", 0), now)).toBe("Raid kill");
  });
});

describe("fmtDuration", () => {
  it("formats minutes and hours", () => {
    expect(fmtDuration(42.4)).toBe("0:42");
    expect(fmtDuration(180)).toBe("3:00");
    expect(fmtDuration(3725)).toBe("1:02:05");
  });
});

describe("grouping and filtering", () => {
  const clips = [
    clip("Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", 300),
    clip("Clippy_Replay_World_of_Warcraft_2026-12-06_21-14-08.mp4", 500, true),
    clip("Clippy_Replay_World_of_Warcraft_2026-12-06_20-51-33.mp4", 400),
    clip("Raid kill.mp4", 900),
  ];

  it("orders games by most recent clip, other videos last", () => {
    expect(gameCounts(clips)).toEqual([
      { game: "World of Warcraft", count: 2 },
      { game: "Deadlock", count: 1 },
      { game: OTHER_GROUP, count: 1 },
    ]);
  });

  it("filters newest first by star, game and search", () => {
    expect(filterClips(clips, { kind: "all" }, "").map((c) => c.modified_secs)).toEqual([900, 500, 400, 300]);
    expect(filterClips(clips, { kind: "starred" }, "")).toHaveLength(1);
    expect(filterClips(clips, { kind: "game", game: "Deadlock" }, "").map((c) => clipGame(c))).toEqual(["Deadlock"]);
    expect(filterClips(clips, { kind: "all" }, "raid").map((c) => c.name)).toEqual(["Raid kill.mp4"]);
    expect(filterClips(clips, { kind: "all" }, "warcraft")).toHaveLength(2);
  });

  it("keeps a renamed replay with its game", () => {
    const renamed = { ...clip("Wipe at 5%.mp4", 450), game: "World of Warcraft" };
    const wow = filterClips([...clips, renamed], { kind: "game", game: "World of Warcraft" }, "");
    expect(wow.map((c) => c.name)).toContain("Wipe at 5%.mp4");
    expect(clipTitle(renamed)).toBe("Wipe at 5%");
  });
});

describe("sessions", () => {
  const h = 3600;
  it("starts a new session after a two-hour gap", () => {
    const newestFirst = [
      clip("Clippy_Replay_World_of_Warcraft_2026-12-07_21-14-08.mp4", 10 * h),
      clip("Clippy_Replay_World_of_Warcraft_2026-12-07_20-51-33.mp4", 9 * h),
      clip("Clippy_Replay_Deadlock_2026-12-07_19-30-00.mp4", 7.5 * h),
      clip("Clippy_Replay_Deadlock_2026-12-07_15-00-00.mp4", 3 * h),
    ];
    const s = groupSessions(newestFirst);
    expect(s.map((x) => x.clips.length)).toEqual([3, 1]);
    expect(s[0].games).toEqual(["World of Warcraft", "Deadlock"]);
    expect([s[0].start, s[0].end]).toEqual([7.5 * h, 10 * h]);
  });

  it("labels days", () => {
    const now = new Date(2026, 11, 7, 12, 0);
    const at = (d: Date) => Math.floor(d.getTime() / 1000);
    expect(dayLabel(at(new Date(2026, 11, 7, 1, 0)), now)).toBe("Today");
    expect(dayLabel(at(new Date(2026, 11, 6, 23, 0)), now)).toBe("Yesterday");
    expect(dayLabel(at(new Date(2026, 11, 4, 20, 0)), now)).toMatch(/day$/);
    expect(dayLabel(at(new Date(2025, 10, 2, 20, 0)), now)).toMatch(/2025/);
    expect(relativeTime(at(now) - 30, now)).toBe("Just now");
    expect(relativeTime(at(now) - 600, now)).toBe("10 min ago");
  });
});

describe("sortClips", () => {
  const a = { ...clip("Raid kill.mp4", 300), size_bytes: 50 };
  const b = { ...clip("Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4", 200), size_bytes: 90 };
  const c = { ...clip("Ace.mp4", 100), size_bytes: 70 };
  const len: Record<string, number> = { [a.path]: 120, [c.path]: 30 };
  const names = (xs: SavedReplay[]) => xs.map((x) => x.name);

  it("sorts by size, name and saved time", () => {
    expect(names(sortClips([a, b, c], { key: "size", desc: true }, () => null))).toEqual([b.name, c.name, a.name]);
    expect(names(sortClips([a, b, c], { key: "saved", desc: false }, () => null))).toEqual([c.name, b.name, a.name]);
    expect(sortClips([a, c], { key: "name", desc: false }, () => null)[0]).toBe(c);
  });

  it("puts unknown lengths last both ways", () => {
    expect(names(sortClips([b, a, c], { key: "length", desc: true }, (x) => len[x.path]))).toEqual([a.name, c.name, b.name]);
    expect(names(sortClips([b, a, c], { key: "length", desc: false }, (x) => len[x.path]))).toEqual([c.name, a.name, b.name]);
  });
});
