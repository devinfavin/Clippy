import { useMemo, useRef } from "react";
import { useWaveformDraw } from "../hooks/use-waveform-draw";
import { resolveTrackColor, resolveTrackName } from "../types";
import type { AudioTrack, Region, TrackColorOverrides, TrackMix, TrackNameOverrides } from "../types";

/**
 * The timeline's audio: one lane per track when there's room (each in its
 * colour, muted ones as a grey ghost), else every track layered in one lane.
 * Lane i sits at i × laneH inside the timeline; regions, markers and the
 * playhead are drawn over all of them by the timeline itself.
 */
export function WaveLanes(props: {
  split: boolean;
  laneH: number;
  tracks: AudioTrack[];
  waveforms: Map<number, Float32Array>;
  regions: Region[];
  trackMix: TrackMix;
  trackColors: TrackColorOverrides;
  duration: number;
}) {
  // One single-track map per lane, kept stable so lanes only redraw when
  // their own waveform arrives.
  const perTrack = useMemo(
    () =>
      props.tracks.map((t) => {
        const bins = props.waveforms.get(t.index);
        return new Map(bins ? [[t.index, bins]] : []);
      }),
    [props.tracks, props.waveforms]
  );

  if (!props.split) {
    return <WaveLane {...props} waves={props.waveforms} top={0} height={null} />;
  }
  return (
    <>
      {props.tracks.map((t, i) => (
        <WaveLane key={t.index} {...props} waves={perTrack[i]} top={i * props.laneH} height={props.laneH} />
      ))}
    </>
  );
}

function WaveLane(props: {
  waves: Map<number, Float32Array>;
  top: number;
  /** null = the whole timeline. */
  height: number | null;
  regions: Region[];
  trackMix: TrackMix;
  trackColors: TrackColorOverrides;
  duration: number;
}) {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  useWaveformDraw({
    canvasRef,
    containerRef: boxRef,
    waveforms: props.waves,
    regions: props.regions,
    trackMix: props.trackMix,
    trackColors: props.trackColors,
    duration: props.duration,
    mode: "tracks",
  });
  return (
    <div
      ref={boxRef}
      className={`wave-lane${props.height == null ? " is-folded" : ""}`}
      style={props.height == null ? undefined : { top: props.top, height: props.height }}
    >
      <canvas ref={canvasRef} className="waveform" />
    </div>
  );
}

/**
 * Names beside the lanes, with a mute per track. Mutes edit the same mix as
 * the Audio panel: the selected region's, else the whole clip's. Folded,
 * one "All tracks" head stands for the layered lane.
 */
export function LaneHeads(props: {
  split: boolean;
  laneH: number;
  height: number;
  tracks: AudioTrack[];
  trackNames: TrackNameOverrides;
  trackColors: TrackColorOverrides;
  mix: TrackMix;
  onMixChange: (next: TrackMix) => void;
  /** The region whose mix a mute changes, or null for the whole clip. */
  regionLabel: string | null;
}) {
  const where = props.regionLabel ? ` in ${props.regionLabel}` : "";
  const toggle = (index: number) => {
    const cur = props.mix[index];
    props.onMixChange({ ...props.mix, [index]: { volume: cur?.volume ?? 1, muted: !cur?.muted } });
  };

  if (!props.split) {
    const one = props.tracks.length === 1 ? props.tracks[0] : null;
    return (
      <div className="lane-heads" style={{ height: props.height }}>
        <div className="lane-head is-folded">
          {one ? (
            <TrackHead track={one} {...props} where={where} onToggle={toggle} />
          ) : (
            <>
              <span className="lane-head-name">
                {props.tracks.length === 0 ? "No audio" : "All tracks"}
              </span>
              <span className="lane-head-dots" aria-hidden>
                {props.tracks.map((t) => (
                  <span
                    key={t.index}
                    className={`lane-head-dot${props.mix[t.index]?.muted ? " is-muted" : ""}`}
                    style={{ background: resolveTrackColor(t.index, props.trackColors) }}
                  />
                ))}
              </span>
            </>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="lane-heads" style={{ height: props.height }}>
      {props.tracks.map((t) => (
        <div key={t.index} className="lane-head" style={{ height: props.laneH }}>
          <TrackHead track={t} {...props} where={where} onToggle={toggle} />
        </div>
      ))}
    </div>
  );
}

function TrackHead(props: {
  track: AudioTrack;
  trackNames: TrackNameOverrides;
  trackColors: TrackColorOverrides;
  mix: TrackMix;
  where: string;
  onToggle: (index: number) => void;
}) {
  const { track } = props;
  const name = resolveTrackName(track, props.trackNames);
  const muted = !!props.mix[track.index]?.muted;
  return (
    <>
      <span
        className={`lane-head-dot${muted ? " is-muted" : ""}`}
        style={{ background: resolveTrackColor(track.index, props.trackColors) }}
        aria-hidden
      />
      <span className={`lane-head-name${muted ? " is-muted" : ""}`} title={name}>{name}</span>
      <button
        type="button"
        className={`lane-mute${muted ? " is-on" : ""}`}
        onClick={() => props.onToggle(track.index)}
        aria-pressed={muted}
        aria-label={`${muted ? "Unmute" : "Mute"} ${name}`}
        title={`${muted ? "Unmute" : "Mute"} ${name}${props.where}`}
      >
        <SpeakerIcon muted={muted} />
      </button>
    </>
  );
}

function SpeakerIcon({ muted }: { muted: boolean }) {
  return (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"
         strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <path d="M4 9v6h4l5 4V5L8 9z" fill="currentColor" stroke="none" />
      {muted ? <path d="M17 9l5 6M22 9l-5 6" /> : <path d="M16.5 8.5a5 5 0 0 1 0 7M19 6a8.5 8.5 0 0 1 0 12" />}
    </svg>
  );
}
