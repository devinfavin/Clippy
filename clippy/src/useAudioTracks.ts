import { useEffect, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { logDiag, logErr } from "./logErr";
import type { AudioTrack, TrackMix } from "./types";
import { trackEffectiveGain } from "./types";

/**
 * Plays N audio tracks in sync with the main `<video>` element through the
 * WebAudio graph, with a per-track GainNode so the mixer's sliders/mutes
 * affect playback in real time.
 *
 * Two modes depending on track count:
 *
 *   Single-track: route the <video> element itself through a GainNode.
 *     No separate <audio> elements, no sync gap, no drift.
 *     The video stays "muted" from the browser's perspective (its native
 *     output is taken over by createMediaElementSource) but the GainNode
 *     feeds the AudioContext destination.
 *
 *   Multi-track: extract each track to its own cached file, build one
 *     <audio> → GainNode per track, mirror play/pause/seek from the video.
 *     Drift correction every 2 s catches any slip between elements. Until
 *     the extracted tracks can play, the video's own audio (its first
 *     track) stands in at that track's mix gain.
 *
 * Graceful degradation:
 *   • No tracks → video plays unmuted, hook is a no-op.
 *   • Extract failure → that track is silent; others still play.
 *   • Every extract fails → the video's own first track keeps playing.
 */
export function useAudioTracks(opts: {
  videoElement: HTMLVideoElement | null;
  srcPath: string | null;
  tracks: AudioTrack[];
  mix: TrackMix;
}) {
  const { videoElement, srcPath, tracks, mix } = opts;

  const audioCtxRef = useRef<AudioContext | null>(null);
  // Single-track path: GainNode wired directly to the video element's source.
  // `capturedElRef` is the element those two belong to: every file mounts a
  // new <video>, and a capture is good for its own element only.
  const videoGainRef = useRef<GainNode | null>(null);
  const videoSrcRef = useRef<MediaElementAudioSourceNode | null>(null);
  const capturedElRef = useRef<HTMLVideoElement | null>(null);
  /** The gain node `video`'s sound goes through, if it has been captured. */
  const capturedGain = (video: HTMLVideoElement) =>
    capturedElRef.current === video ? videoGainRef.current : null;
  // Multi-track path: one <audio> + GainNode per extracted track.
  const audiosRef = useRef<Map<number, HTMLAudioElement>>(new Map());
  const gainsRef = useRef<Map<number, GainNode>>(new Map());
  const sourcesRef = useRef<Map<number, MediaElementAudioSourceNode>>(new Map());

  // Multi-track path, before the extracted tracks are ready: index of the
  // track the video's own audio stands in for (null once handed over).
  const fallbackIdxRef = useRef<number | null>(null);

  const mixRef = useRef(mix);
  useEffect(() => { mixRef.current = mix; }, [mix]);

  useEffect(() => {
    if (!videoElement || !srcPath || tracks.length < 1) {
      videoElement && (videoElement.muted = false);
      return;
    }

    let cancelled = false;
    const audios = audiosRef.current;
    const gains = gainsRef.current;
    const sources = sourcesRef.current;

    let ctx = audioCtxRef.current;
    if (!ctx) {
      try {
        ctx = new AudioContext();
        audioCtxRef.current = ctx;
      } catch {
        return;
      }
    }

    // ── Single-track: wire the video element directly through a GainNode ──
    // No extraction, no separate element, no sync problem.
    if (tracks.length === 1) {
      // createMediaElementSource can only be called once per element, so
      // the node is kept for as long as this element is. A different element
      // needs its own: reusing the last file's node left this file's video
      // playing straight to the speakers, and the mixer moving a gain that
      // nothing was connected to.
      if (capturedElRef.current !== videoElement) {
        try { videoSrcRef.current?.disconnect(); } catch {}
        try { videoGainRef.current?.disconnect(); } catch {}
        videoSrcRef.current = null;
        videoGainRef.current = null;
        capturedElRef.current = null;
        try {
          videoSrcRef.current = ctx.createMediaElementSource(videoElement);
          capturedElRef.current = videoElement;
        } catch {
          videoElement.muted = false;
          return;
        }
      }
      const vSrc = videoSrcRef.current!;
      const gain = videoGainRef.current ?? ctx.createGain();
      videoGainRef.current = gain;
      const m = mixRef.current[tracks[0].index];
      gain.gain.value = m ? (m.muted ? 0 : m.volume) : 1;
      vSrc.connect(gain).connect(ctx.destination);
      gains.set(tracks[0].index, gain);

      const onPlay = () => ctx!.resume().catch(() => {});
      videoElement.addEventListener("play", onPlay);
      return () => {
        videoElement.removeEventListener("play", onPlay);
        gains.clear();
        // Leave vSrc connected — it persists with the video element across
        // sources. Only disconnect if the video element itself is torn down.
      };
    }

    // ── Multi-track: extract each track, play via separate <audio> elements ──
    // Until the extracted tracks can play, the video's own audio carries
    // playback — the browser plays the first audio track, which in a
    // typical OBS setup is the full mix — so a long source isn't silent for
    // the whole extraction. It plays at that track's mix gain and hands over
    // once the per-track elements are ready; if every extraction fails it
    // simply stays on.
    const fallbackIdx = tracks[0].index;
    fallbackIdxRef.current = fallbackIdx;
    setVideoAudio(videoElement, capturedGain(videoElement), trackEffectiveGain(mixRef.current, fallbackIdx));
    const extractT0 = performance.now();
    let handedOver = false;
    const handOver = () => {
      if (cancelled || handedOver) return;
      handedOver = true;
      fallbackIdxRef.current = null;
      videoElement.muted = true;
      logDiag(
        `[open] per-track audio live ${Math.round(performance.now() - extractT0)}ms · ${audios.size}/${tracks.length} tracks`,
      );
    };
    const cleanups: Array<() => void> = [];

    // Single batched extract = one ffmpeg read pass over the source instead of
    // N parallel stream-copy processes seek-thrashing the same HDD. Cached
    // tracks short-circuit inside the command. Per-track failures come back
    // as result entries with `url: null`, so the others still play.
    const trackIndices = tracks.map((t) => t.index);
    invoke<Array<{ track_index: number; url: string | null; error: string | null }>>(
      "extract_tracks_batch",
      { srcPath, trackIndices },
    )
      .then((results) => {
        if (cancelled) return;
        for (const r of results) {
          if (!r.url) {
            logErr(`extract_tracks_batch track ${r.track_index}`, r.error);
            continue;
          }
          const audio = new Audio();
          audio.crossOrigin = "anonymous";
          audio.preload = "auto";
          audio.src = r.url;
          audios.set(r.track_index, audio);

          const src = ctx!.createMediaElementSource(audio);
          const gain = ctx!.createGain();
          const m = mixRef.current[r.track_index];
          gain.gain.value = m ? (m.muted ? 0 : m.volume) : 1;
          src.connect(gain).connect(ctx!.destination);
          sources.set(r.track_index, src);
          gains.set(r.track_index, gain);

          audio.currentTime = videoElement.currentTime;
          if (!videoElement.paused) audio.play().catch(() => {});
        }
        if (audios.size === 0) return; // nothing extracted — keep the fallback
        if (videoElement.paused) {
          handOver();
        } else {
          // Mid-playback: cut over when the tracks actually start sounding,
          // not before (avoids a gap while they buffer). Capped at 1 s.
          audios.forEach((a) => a.addEventListener("playing", handOver, { once: true }));
          const t = window.setTimeout(handOver, 1000);
          cleanups.push(() => window.clearTimeout(t));
        }
      })
      .catch((err) => {
        // Another file was opened: the backend stopped this extraction.
        if (cancelled) return;
        logErr("extract_tracks_batch", err);
      });

    const syncTime = () => {
      const vt = videoElement.currentTime;
      audios.forEach((a) => {
        if (Math.abs(a.currentTime - vt) > 0.05) a.currentTime = vt;
      });
    };
    const onPlay = () => {
      ctx!.resume().catch(() => {});
      syncTime();
      audios.forEach((a) => a.play().catch(() => {}));
    };
    const onPause = () => audios.forEach((a) => a.pause());
    const onSeeking = () => audios.forEach((a) => a.pause());
    const onSeeked = () => {
      syncTime();
      if (!videoElement.paused) audios.forEach((a) => a.play().catch(() => {}));
    };
    const onRateChange = () => {
      audios.forEach((a) => (a.playbackRate = videoElement.playbackRate));
    };
    videoElement.addEventListener("play", onPlay);
    videoElement.addEventListener("pause", onPause);
    videoElement.addEventListener("seeking", onSeeking);
    videoElement.addEventListener("seeked", onSeeked);
    videoElement.addEventListener("ratechange", onRateChange);
    cleanups.push(() => {
      videoElement.removeEventListener("play", onPlay);
      videoElement.removeEventListener("pause", onPause);
      videoElement.removeEventListener("seeking", onSeeking);
      videoElement.removeEventListener("seeked", onSeeked);
      videoElement.removeEventListener("ratechange", onRateChange);
    });

    const driftTimer = window.setInterval(() => {
      if (videoElement.paused) return;
      const vt = videoElement.currentTime;
      audios.forEach((a) => {
        if (Math.abs(a.currentTime - vt) > 0.15) a.currentTime = vt;
      });
    }, 2000);
    cleanups.push(() => window.clearInterval(driftTimer));

    return () => {
      cancelled = true;
      cleanups.forEach((fn) => fn());
      audios.forEach((a) => {
        try { a.pause(); } catch {}
        try { a.removeAttribute("src"); a.load(); } catch {}
      });
      sources.forEach((s) => { try { s.disconnect(); } catch {} });
      gains.forEach((g) => { try { g.disconnect(); } catch {} });
      audios.clear();
      sources.clear();
      gains.clear();
      fallbackIdxRef.current = null;
      videoElement.muted = false;
    };
  }, [videoElement, srcPath, tracks]);

  // Push mix changes into GainNodes (both paths share gainsRef), and into
  // the video's own audio while it stands in for the multi-track mix.
  useEffect(() => {
    gainsRef.current.forEach((g, idx) => {
      const v = trackEffectiveGain(mix, idx);
      try {
        g.gain.cancelScheduledValues(0);
        g.gain.setTargetAtTime(v, audioCtxRef.current?.currentTime ?? 0, 0.02);
      } catch {
        g.gain.value = v;
      }
    });
    const fallbackIdx = fallbackIdxRef.current;
    if (fallbackIdx !== null && videoElement) {
      setVideoAudio(videoElement, capturedGain(videoElement), trackEffectiveGain(mix, fallbackIdx));
    }
  }, [mix, videoElement]);
}

/** Play the video element's native audio at `gain` (0 = silent). Once a
 *  single-track load has captured the element into WebAudio, its sound only
 *  reaches the speakers through that GainNode; otherwise the element plays
 *  directly and boosts above unity are not representable, so it stays at
 *  unity. */
function setVideoAudio(video: HTMLVideoElement, captured: GainNode | null, gain: number) {
  if (captured) captured.gain.value = gain;
  video.muted = gain === 0;
}
