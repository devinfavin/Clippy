import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderHook } from "@testing-library/react";
import { useAudioTracks } from "./useAudioTracks";
import type { AudioTrack, TrackMix } from "./types";

// jsdom has no WebAudio. This stands in for just enough of it to see what
// the hook wires to what.
class FakeNode {
  connectedTo: FakeNode | null = null;
  connect(dest: FakeNode) {
    this.connectedTo = dest;
    return dest;
  }
  disconnect() {
    this.connectedTo = null;
  }
}
class FakeGain extends FakeNode {
  gain = {
    value: 1,
    cancelScheduledValues() {},
    setTargetAtTime(v: number) {
      this.value = v;
    },
  };
}
class FakeSource extends FakeNode {
  constructor(public element: HTMLMediaElement) {
    super();
  }
}

let sources: FakeSource[];
let gains: FakeGain[];

beforeEach(() => {
  sources = [];
  gains = [];
  vi.stubGlobal(
    "AudioContext",
    class {
      destination = new FakeNode();
      currentTime = 0;
      resume = () => Promise.resolve();
      createGain() {
        const g = new FakeGain();
        gains.push(g);
        return g;
      }
      createMediaElementSource(el: HTMLMediaElement) {
        // The real one throws if an element is captured twice.
        if (sources.some((s) => s.element === el)) throw new Error("already captured");
        const s = new FakeSource(el);
        sources.push(s);
        return s;
      }
    },
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
});

const oneTrack: AudioTrack[] = [{ index: 0 } as AudioTrack];
type Props = { videoElement: HTMLVideoElement | null; srcPath: string | null; tracks: AudioTrack[]; mix: TrackMix };

describe("useAudioTracks — single-track clips", () => {
  it("routes each file's own <video> through the mixer", () => {
    const first = document.createElement("video");
    const second = document.createElement("video");
    const { rerender } = renderHook((p: Props) => useAudioTracks(p), {
      initialProps: { videoElement: first, srcPath: "a.mp4", tracks: oneTrack, mix: {} },
    });
    expect(sources.map((s) => s.element)).toEqual([first]);

    // Another single-track file: a new element is mounted for it.
    rerender({ videoElement: second, srcPath: "b.mp4", tracks: oneTrack, mix: {} });
    expect(sources.map((s) => s.element)).toEqual([first, second]);
    const live = sources[1];
    expect(live.connectedTo, "the new element reaches a gain node").toBeInstanceOf(FakeGain);
    expect(sources[0].connectedTo, "the old capture is let go").toBeNull();

    // And the mixer moves the gain that element is actually playing through.
    rerender({
      videoElement: second,
      srcPath: "b.mp4",
      tracks: oneTrack,
      mix: { 0: { volume: 0.25, muted: false } },
    });
    expect((live.connectedTo as FakeGain).gain.value).toBe(0.25);
  });

  it("captures an element once, however often the hook re-runs for it", () => {
    const video = document.createElement("video");
    const { rerender } = renderHook((p: Props) => useAudioTracks(p), {
      initialProps: { videoElement: video, srcPath: "a.mp4", tracks: oneTrack, mix: {} },
    });
    // Same element, new track list object (a re-probe).
    rerender({ videoElement: video, srcPath: "a.mp4", tracks: [...oneTrack], mix: {} });
    expect(sources).toHaveLength(1);
    expect(sources[0].connectedTo).toBeInstanceOf(FakeGain);
  });
});
