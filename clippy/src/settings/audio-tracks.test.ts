import { describe, expect, it } from "vitest";
import { deviceTrackNames, planTracks, shortDeviceName, splitEndpointName } from "./audio-tracks";
import type { ChannelSpec } from "./app-channels";

const label = (exe: string) => exe.replace(/\.exe$/, "");

describe("splitEndpointName", () => {
  it("splits off the last parenthesised group, nested parens included", () => {
    expect(splitEndpointName("Speakers (Realtek(R) Audio)")).toEqual({
      endpoint: "Speakers",
      description: "Realtek(R) Audio",
    });
    expect(splitEndpointName("Arctis Nova Pro Wireless")).toEqual({
      endpoint: "Arctis Nova Pro Wireless",
      description: null,
    });
  });

  it("ignores the (Default) marker the device list adds", () => {
    expect(splitEndpointName("Speakers (Realtek(R) Audio) (Default)").endpoint).toBe("Speakers");
  });
});

describe("shortDeviceName", () => {
  it("names Sonar's virtual devices after their channel", () => {
    expect(
      shortDeviceName("SteelSeries Sonar - Chat (SteelSeries Sonar Virtual Audio Device)", "render")
    ).toBe("Sonar Chat");
    expect(
      shortDeviceName("SteelSeries Sonar - Microphone (SteelSeries Sonar Virtual Audio Device)", "capture")
    ).toBe("Sonar Microphone");
  });

  it("uses the model for generic inputs and the endpoint otherwise", () => {
    expect(shortDeviceName("Microphone (Yeti Classic)", "capture")).toBe("Yeti Classic");
    expect(shortDeviceName("Speakers (Realtek(R) Audio)", "render")).toBe("Speakers");
    expect(shortDeviceName("1 - ASUS VG27AQ (AMD High Definition Audio Device)", "render")).toBe(
      "ASUS VG27AQ"
    );
  });
});

describe("deviceTrackNames", () => {
  it("prefers the user's name and falls back to Windows' name on a clash", () => {
    expect(
      deviceTrackNames(
        [
          { osName: "Speakers (Realtek(R) Audio)" },
          { osName: "Speakers (USB DAC) (Default)" },
          { osName: "SteelSeries Sonar - Chat (SteelSeries Sonar Virtual Audio Device)", custom: "Discord" },
        ],
        "render"
      )
    ).toEqual(["Speakers (Realtek(R) Audio)", "Speakers (USB DAC)", "Discord"]);
  });
});

describe("planTracks", () => {
  const channels: ChannelSpec[] = [
    { name: "Game", exes: [] },
    { name: "Chat", exes: ["discord.exe"] },
    { name: "Media", exes: ["spotify.exe", "chrome.exe", "vlc.exe", "msedge.exe"] },
    { name: "Aux", exes: [] },
  ];

  it("orders game, devices, mics, channels as the saved file does", () => {
    const { tracks } = planTracks({
      perWindow: true,
      gameOnly: true,
      channels,
      outputs: ["Sonar Chat"],
      inputs: ["Yeti Classic"],
      appLabel: label,
    });
    expect(tracks.map((t) => t.name)).toEqual(["Game", "Sonar Chat", "Yeti Classic", "Chat", "Media"]);
    expect(tracks.find((t) => t.name === "Media")?.source).toBe("spotify, chrome, vlc +1");
    expect(tracks.find((t) => t.name === "Chat")?.whenAudible).toBe(true);
  });

  it("flags a Sonar device that carries a channel's apps", () => {
    const { tracks, devicesRecordEverything } = planTracks({
      perWindow: true,
      gameOnly: true,
      channels,
      outputs: ["Sonar Chat", "Speakers"],
      inputs: [],
      appLabel: label,
    });
    expect(tracks.find((t) => t.name === "Sonar Chat")?.overlaps).toEqual(["Chat"]);
    expect(tracks.find((t) => t.name === "Chat")?.overlaps).toEqual(["Sonar Chat"]);
    expect(tracks.find((t) => t.name === "Speakers")?.overlaps).toEqual([]);
    expect(devicesRecordEverything).toBe(true);
  });

  it("falls back to the default output when nothing records the game", () => {
    const { tracks } = planTracks({
      perWindow: true,
      gameOnly: false,
      channels: [],
      outputs: [],
      inputs: [],
      appLabel: label,
    });
    expect(tracks.map((t) => t.name)).toEqual(["Default output"]);
  });

  it("adds apps routed to Game to the game track", () => {
    const { tracks } = planTracks({
      perWindow: true,
      gameOnly: true,
      channels: [{ name: "Game", exes: ["battle.net.exe"] }],
      outputs: [],
      inputs: [],
      appLabel: label,
    });
    expect(tracks).toEqual([
      { name: "Game", source: "the game you're playing + battle.net", whenAudible: false, overlaps: [] },
    ]);
  });

  it("in monitor mode, the game track is the running tracked games", () => {
    const { tracks } = planTracks({
      perWindow: false,
      gameOnly: true,
      channels: [],
      outputs: ["Speakers"],
      inputs: [],
      appLabel: label,
    });
    expect(tracks[0]).toEqual({
      name: "Game",
      source: "tracked games that are running",
      whenAudible: true,
      overlaps: [],
    });
  });
});

describe("planTracks naming order", () => {
  it("names higher-ranked apps first", () => {
    const { tracks } = planTracks({
      perWindow: true,
      gameOnly: true,
      channels: [{ name: "Chat", exes: ["discordcanary.exe", "discordptb.exe", "discord.exe", "mumble.exe", "zoom.exe"] }],
      outputs: [],
      inputs: [],
      appLabel: label,
      rank: (exe) => (exe === "discord.exe" ? 0 : 2),
    });
    expect(tracks.find((t) => t.name === "Chat")?.source).toBe("discord, discordcanary, discordptb +2");
  });
});
