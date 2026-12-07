import { useEffect, useRef, useState } from "react";
import {
  LANE_DEFAULT,
  TIMELINE_MIN,
  clamp,
  laneHeightFor,
  laneLayout,
  timelineHeight,
  timelineMax,
  toggledLaneHeight,
} from "../timeline-lanes";

const LANE_KEY = "clippy.editor.laneH";
/** The player area (with its padding) never gets shorter than this. */
const MIN_STAGE = 240;
/** Arrow keys on the bar move it this far. */
const KEY_STEP = 12;

function loadLaneH(): number {
  try {
    const n = Number(localStorage.getItem(LANE_KEY));
    return Number.isFinite(n) && n > 0 ? n : LANE_DEFAULT;
  } catch {
    return LANE_DEFAULT;
  }
}

function saveLaneH(v: number) {
  try {
    localStorage.setItem(LANE_KEY, String(Math.round(v * 10) / 10));
  } catch {
    // Not remembered this time.
  }
}

/**
 * The bar between the player and the timeline. Dragging it (or the arrow
 * keys) moves height between them; double-click splits or folds the audio
 * lanes. The timeline gives up height first when the window is too short
 * to keep the player at MIN_STAGE.
 */
export function useTimelineResize(args: {
  tracks: number;
  /** The editor is on screen (its elements exist). */
  enabled: boolean;
  stageRef: React.RefObject<HTMLElement | null>;
  timelineRef: React.RefObject<HTMLElement | null>;
}) {
  const { tracks, enabled, stageRef, timelineRef } = args;
  const [laneH, setLaneH] = useState(loadLaneH);
  // Most the timeline can have while the player keeps MIN_STAGE. The two
  // trade height, so their sum only changes with the window.
  const [room, setRoom] = useState(Number.POSITIVE_INFINITY);
  const [dragging, setDragging] = useState(false);
  const drag = useRef<{ y: number; h: number } | null>(null);

  useEffect(() => {
    const stage = stageRef.current;
    if (!enabled || !stage) return;
    const measure = () => {
      const s = stage.offsetHeight;
      // Zero while the library covers the editor.
      if (s === 0) return;
      const next = (timelineRef.current?.offsetHeight ?? 0) + s - MIN_STAGE;
      setRoom((r) => (Math.abs(r - next) < 1 ? r : next));
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(stage);
    return () => ro.disconnect();
  }, [enabled, stageRef, timelineRef]);

  const height = Math.round(clamp(timelineHeight(laneH, tracks), TIMELINE_MIN, room));
  const layout = laneLayout(height, tracks);
  const limit = (h: number) => clamp(h, TIMELINE_MIN, Math.min(room, timelineMax(tracks)));
  const commit = (h: number) => {
    const next = laneHeightFor(limit(h), tracks);
    setLaneH(next);
    saveLaneH(next);
  };

  const dividerProps = {
    role: "separator",
    "aria-orientation": "horizontal" as const,
    "aria-label": "Resize the player and timeline",
    "aria-valuenow": height,
    "aria-valuemin": TIMELINE_MIN,
    "aria-valuemax": Math.round(Math.min(room, timelineMax(tracks))),
    tabIndex: 0,
    title: "Drag to resize the player · double-click to split or merge the audio tracks",
    onPointerDown: (e: React.PointerEvent<HTMLElement>) => {
      if (e.button !== 0) return;
      e.preventDefault();
      try {
        e.currentTarget.setPointerCapture(e.pointerId);
      } catch {
        // The pointer is already gone; the drag still follows moves over the bar.
      }
      drag.current = { y: e.clientY, h: height };
      setDragging(true);
    },
    onPointerMove: (e: React.PointerEvent<HTMLElement>) => {
      const d = drag.current;
      if (!d) return;
      setLaneH(laneHeightFor(limit(d.h + (d.y - e.clientY)), tracks));
    },
    onPointerUp: (e: React.PointerEvent<HTMLElement>) => {
      const d = drag.current;
      if (!d) return;
      drag.current = null;
      setDragging(false);
      commit(d.h + (d.y - e.clientY));
    },
    onPointerCancel: () => {
      drag.current = null;
      setDragging(false);
    },
    onDoubleClick: () => commit(timelineHeight(toggledLaneHeight(height, tracks), tracks)),
    onKeyDown: (e: React.KeyboardEvent<HTMLElement>) => {
      if (e.key === "ArrowUp") commit(height + KEY_STEP);
      else if (e.key === "ArrowDown") commit(height - KEY_STEP);
      else if (e.key === "Enter") commit(timelineHeight(toggledLaneHeight(height, tracks), tracks));
      else return;
      e.preventDefault();
      e.stopPropagation();
    },
  };

  return { height, split: layout.split, laneH: layout.laneH, dragging, dividerProps };
}
