import { describe, expect, it } from "vitest";
import {
  OTHER_GROUP,
  clipTime,
  clipTitle,
  fmtDuration,
  gameCounts,
  groupClips,
  parseClipName,
  type SavedReplay,
} from "./clips";

const clip = (name: string, modified_secs: number, starred = false): SavedReplay => ({
  path: `C:\\Replays\\${name}`,
  name,
  size_bytes: 100,
  modified_secs,
  starred,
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

  it("groups newest first and applies the filter and search", () => {
    const all = groupClips(clips, { kind: "all" }, "");
    expect(all.map((g) => g.game)).toEqual(["World of Warcraft", "Deadlock", OTHER_GROUP]);
    expect(all[0].clips.map((c) => c.modified_secs)).toEqual([500, 400]);

    expect(groupClips(clips, { kind: "starred" }, "").flatMap((g) => g.clips)).toHaveLength(1);
    expect(groupClips(clips, { kind: "game", game: "Deadlock" }, "").map((g) => g.game)).toEqual(["Deadlock"]);
    expect(groupClips(clips, { kind: "all" }, "raid").flatMap((g) => g.clips.map((c) => c.name))).toEqual([
      "Raid kill.mp4",
    ]);
    expect(groupClips(clips, { kind: "all" }, "warcraft").flatMap((g) => g.clips)).toHaveLength(2);
  });

  it("keeps a renamed replay in its game's group", () => {
    const renamed = { ...clip("Wipe at 5%.mp4", 450), game: "World of Warcraft" };
    const groups = groupClips([...clips, renamed], { kind: "all" }, "");
    expect(groups[0].game).toBe("World of Warcraft");
    expect(groups[0].clips.map((c) => c.name)).toContain("Wipe at 5%.mp4");
    expect(clipTitle(renamed)).toBe("Wipe at 5%");
  });
});
