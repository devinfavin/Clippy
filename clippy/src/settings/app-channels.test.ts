import { describe, expect, it } from "vitest";
import {
  appLabel,
  withAppNames,
  channelSpecs,
  exeName,
  listedApps,
  routeOf,
  setRoute,
  withoutTracked,
} from "./app-channels";

const wow = new Set(["wow.exe"]);

describe("routeOf", () => {
  it("falls back to the default route, then to no channel", () => {
    expect(routeOf("Discord.exe", {})).toBe("Chat");
    expect(routeOf("spotify.exe", {})).toBe("Media");
    expect(routeOf("obs64.exe", {})).toBe("none");
  });

  it("prefers an explicit choice, including opting a default out", () => {
    expect(routeOf("chrome.exe", { "chrome.exe": "Aux" })).toBe("Aux");
    expect(routeOf("discord.exe", { "discord.exe": "none" })).toBe("none");
  });

  it("puts tracked games on Game whatever was chosen", () => {
    expect(routeOf("Wow.exe", {}, wow)).toBe("Game");
    expect(routeOf("wow.exe", { "wow.exe": "Media" }, wow)).toBe("Game");
  });
});

describe("channelSpecs", () => {
  it("lists every channel with its apps, defaults included", () => {
    const specs = channelSpecs({ "obs64.exe": "Aux", "chrome.exe": "none" });
    expect(specs.map((s) => s.name)).toEqual(["Game", "Chat", "Media", "Aux"]);
    expect(specs[0].exes).toEqual([]);
    expect(specs[1].exes).toContain("discord.exe");
    expect(specs[2].exes).toContain("spotify.exe");
    expect(specs[2].exes).not.toContain("chrome.exe");
    expect(specs[3].exes).toEqual(["obs64.exe"]);
  });

  it("sends apps routed to Game but leaves tracked games to the backend", () => {
    const specs = channelSpecs({ "battle.net.exe": "Game", "wow.exe": "Media" }, wow);
    expect(specs[0].exes).toEqual(["battle.net.exe"]);
    expect(specs.flatMap((s) => s.exes)).not.toContain("wow.exe");
  });
});

describe("withoutTracked", () => {
  it("drops overrides on tracked games and keeps identity otherwise", () => {
    const routes = { "wow.exe": "Media" as const, "obs64.exe": "Aux" as const };
    expect(withoutTracked(routes, wow)).toEqual({ "obs64.exe": "Aux" });
    const clean = { "obs64.exe": "Aux" as const };
    expect(withoutTracked(clean, wow)).toBe(clean);
  });
});

describe("setRoute", () => {
  it("stores overrides and drops choices that match the default", () => {
    let r = setRoute({}, "Discord.exe", "Media");
    expect(r).toEqual({ "discord.exe": "Media" });
    r = setRoute(r, "discord.exe", "Chat");
    expect(r).toEqual({});
    expect(setRoute({}, "obs64.exe", "none")).toEqual({});
    expect(setRoute({}, "obs64.exe", "Aux")).toEqual({ "obs64.exe": "Aux" });
  });
});

describe("listedApps", () => {
  it("merges running apps with routed ones that are closed", () => {
    const rows = listedApps(
      [
        { exe: "Spotify.exe", active: true },
        { exe: "discord.exe", active: false },
      ],
      { "obs64.exe": "Aux", "spotify.exe": "Aux" },
      new Set(["spotify.exe"])
    );
    expect(rows).toEqual([
      { exe: "discord.exe", state: "open", tracked: false },
      { exe: "obs64.exe", state: "closed", tracked: false },
      { exe: "spotify.exe", state: "playing", tracked: true },
    ]);
  });
});

describe("exeName", () => {
  it("takes the lowercased file name of an allowlist path", () => {
    expect(exeName("c:\\games\\world of warcraft\\_retail_\\Wow.exe")).toBe("wow.exe");
    expect(exeName("Wow.exe")).toBe("wow.exe");
  });
});

describe("appLabel", () => {
  it("uses a known name or tidies the exe name", () => {
    expect(appLabel("msedge.exe")).toBe("Microsoft Edge");
    expect(appLabel("obs64.exe")).toBe("Obs64");
  });

  it("prefers the name the executable reports", () => {
    expect(appLabel("Wow.exe", { "wow.exe": "World of Warcraft" })).toBe("World of Warcraft");
  });
});

describe("withAppNames", () => {
  it("adds reported names and keeps identity when nothing is new", () => {
    const names = { "wow.exe": "World of Warcraft" };
    expect(withAppNames(names, [{ exe: "wow.exe", active: true, name: "World of Warcraft" }])).toBe(names);
    expect(
      withAppNames(names, [
        { exe: "Discord.exe", active: true, name: "Discord" },
        { exe: "x.exe", active: false, name: null },
      ])
    ).toEqual({ "wow.exe": "World of Warcraft", "discord.exe": "Discord" });
  });
});
