import { useEffect, useLayoutEffect, useState } from "react";
import { formatKeybind, type Keybinds } from "./keybinds";

const SEEN_KEY = "clippy.onboarded.v1";
/** How far the arrow sits from the bubble's right edge. */
const ARROW_INSET = 48;

/**
 * One-shot coachmark shown on first launch (per machine, via localStorage).
 * First launch lands on the empty state, so it introduces Clippy's two jobs
 * — recording replays and editing clips — and points at the topbar's "?"
 * button for everything else.
 *
 * Dismissible by clicking "Got it" or anywhere outside the bubble. Once
 * dismissed it never shows again. Resetting requires deleting the
 * localStorage key (or clearing site data).
 */
export function OnboardingHint(props: { keybinds: Keybinds }) {
  // Don't render at all if the user has seen it. Stays out of the tree.
  const [visible, setVisible] = useState(() => {
    try {
      return localStorage.getItem(SEEN_KEY) !== "1";
    } catch {
      return false;
    }
  });

  // Animate-in slightly delayed so the user sees the app load first, then
  // the coachmark appears — feels like an introduction rather than a popup
  // ambushing them.
  const [shown, setShown] = useState(false);
  useEffect(() => {
    if (!visible) return;
    const t = window.setTimeout(() => setShown(true), 600);
    return () => window.clearTimeout(t);
  }, [visible]);

  // Where the "?" button is: the topbar's right side shifts with the
  // Export label and the replay pill, so measure instead of hard-coding.
  const [anchor, setAnchor] = useState<{ x: number; y: number } | null>(null);
  useLayoutEffect(() => {
    if (!visible) return;
    const place = () => {
      const r = document.querySelector(".help-button")?.getBoundingClientRect();
      setAnchor(r ? { x: r.left + r.width / 2, y: r.bottom } : null);
    };
    place();
    window.addEventListener("resize", place);
    return () => window.removeEventListener("resize", place);
  }, [visible]);

  if (!visible) return null;

  const dismiss = () => {
    try {
      localStorage.setItem(SEEN_KEY, "1");
    } catch {}
    setVisible(false);
  };

  const fromRight = anchor ? window.innerWidth - anchor.x : 0;
  const bubbleRight = anchor ? Math.max(12, fromRight - ARROW_INSET) : undefined;
  const k = props.keybinds;

  return (
    <div
      className={`onboarding-overlay${shown ? " shown" : ""}`}
      onClick={dismiss}
    >
      <div
        className="onboarding-bubble"
        style={anchor ? { top: anchor.y + 12, right: bubbleRight } : undefined}
        onClick={(e) => e.stopPropagation()}
      >
        <div
          className="onboarding-arrow"
          style={anchor && bubbleRight !== undefined ? { right: fromRight - bubbleRight - 7 } : undefined}
          aria-hidden
        />
        <div className="onboarding-title">Welcome to Clippy</div>
        <div className="onboarding-body">
          Clippy does two things:
          <ul>
            <li>
              <b>Records replays.</b> Turn on the replay buffer in{" "}
              <b>Settings → Replay buffer</b>, play a tracked game, and press{" "}
              <kbd>{formatKeybind(k.saveReplay)}</kbd> to save the last few
              minutes.
            </li>
            <li>
              <b>Edits clips.</b> Drag a video onto the window or press{" "}
              <kbd>{formatKeybind(k.openFile)}</kbd>, mark regions with{" "}
              <kbd>{formatKeybind(k.setIn)}</kbd> / <kbd>{formatKeybind(k.setOut)}</kbd>,
              then export.
            </li>
            <li>
              The <b>?</b> button has every tip and shortcut; the gear next to
              it opens Settings.
            </li>
          </ul>
        </div>
        <div className="onboarding-footer">
          <button className="primary" onClick={dismiss}>
            Got it
          </button>
        </div>
      </div>
    </div>
  );
}
