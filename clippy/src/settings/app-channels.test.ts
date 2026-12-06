import { describe, expect, it } from "vitest";
import { appLabel, channelSpecs, listedApps, routeOf, setRoute } from "./app-channels";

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
});

describe("channelSpecs", () => {
  it("lists every channel with its apps, defaults included", () => {
    const specs = channelSpecs({ "obs64.exe": "Aux", "chrome.exe": "none" });
    expect(specs.map((s) => s.name)).toEqual(["Chat", "Media", "Aux"]);
    expect(specs[0].exes).toContain("discord.exe");
    expect(specs[1].exes).toContain("spotify.exe");
    expect(specs[1].exes).not.toContain("chrome.exe");
    expect(specs[2].exes).toEqual(["obs64.exe"]);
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
      { "obs64.exe": "Aux", "spotify.exe": "Aux" }
    );
    expect(rows).toEqual([
      { exe: "discord.exe", state: "open" },
      { exe: "obs64.exe", state: "closed" },
      { exe: "spotify.exe", state: "playing" },
    ]);
  });
});

describe("appLabel", () => {
  it("uses a known name or tidies the exe name", () => {
    expect(appLabel("msedge.exe")).toBe("Microsoft Edge");
    expect(appLabel("obs64.exe")).toBe("Obs64");
  });
});
