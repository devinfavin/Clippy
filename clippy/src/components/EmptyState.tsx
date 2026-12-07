import { formatKeybind, loadKeybinds } from "../keybinds";
import { LS, lsNum } from "../settings/replay-ls";
import { useReplayStatus, isReplayRunning } from "../useReplayState";

/**
 * Start-screen pieces shared with the clips library: the first-launch hero
 * (no clips yet) and the replay-buffer status card.
 */

export function Hero(props: { onOpenDialog: () => void; onOpenSettings: () => void }) {
  return (
    <div className="empty-hero">
      <div className="empty-hero-inner">
        <div className="empty-hero-logo" aria-hidden>
          <svg width="48" height="48" viewBox="0 0 32 32">
            <path d="M11 10.5v11l9-5.5z" fill="currentColor" />
          </svg>
        </div>
        <div className="empty-hero-title">
          Capture the play.<br />
          <span className="empty-hero-title-dim">Edit it in seconds.</span>
        </div>
        <p className="empty-hero-blurb">
          Clippy keeps the last {bufferLengthLabel()} of focused gameplay in memory.
          Press your save hotkey to flush, then trim and ship.
        </p>
        <div className="empty-hero-actions">
          <button className="btn primary empty-hero-cta" onClick={props.onOpenDialog} type="button">
            Open video…
          </button>
          {/* Settings link — without it, a first-launch user with the buffer
              off can't configure the buffer without first opening a clip
              (the topbar gear only renders inside the editor layout). */}
          <button className="btn ghost empty-hero-cta" onClick={props.onOpenSettings} type="button">
            Settings
          </button>
          <span className="empty-hero-hint">or drag a video here</span>
        </div>
      </div>
    </div>
  );
}

/** "Replay buffer is running · Watching for games" status card. Polls the
 *  same `get_replay_status` IPC the topbar pill uses. Only renders content
 *  when the buffer is actually armed — empty placeholder keeps the column
 *  layout stable while Idle. */
export function BufferStatusCard() {
  const status = useReplayStatus(1000);
  if (!isReplayRunning(status)) {
    return (
      <div className="empty-recent-buffer is-idle">
        <span className="empty-recent-buffer-dot" aria-hidden />
        <div className="empty-recent-buffer-text">
          <div className="empty-recent-buffer-title">Replay buffer is off</div>
          <div className="empty-recent-buffer-sub">Enable in Settings · Replay buffer</div>
        </div>
      </div>
    );
  }
  const title =
    status.state === "Saving"  ? "Saving last replay…" :
    status.state === "Active"  ? `Capturing · ${status.window_title || "focused game"}` :
                                 "Watching for games";
  const sub =
    status.state === "Active"
      ? `${formatBufferedSecs(status.buffered_secs)} buffered`
      : `Press ${formatKeybind(loadKeybinds().saveReplay)} in-game to save the last ${bufferLengthLabel()}`;
  return (
    <div className={`empty-recent-buffer is-${status.state.toLowerCase()}`}>
      <span className="empty-recent-buffer-dot" aria-hidden />
      <div className="empty-recent-buffer-text">
        <div className="empty-recent-buffer-title">{title}</div>
        <div className="empty-recent-buffer-sub">{sub}</div>
      </div>
    </div>
  );
}

/** "3 min" / "1.5 min" — the persisted buffer duration, formatted the same
 *  way as the Settings status card's minutes readout. Read from localStorage
 *  on each render so a Settings change shows up on the next status poll. */
function bufferLengthLabel(): string {
  const secs = lsNum(LS.duration, 180);
  if (secs < 60) return `${secs}s`;
  return `${(secs / 60).toFixed(1).replace(/\.0$/, "")} min`;
}

function formatBufferedSecs(s: number): string {
  if (!Number.isFinite(s) || s <= 0) return "0s";
  if (s < 60) return `${Math.round(s)}s`;
  const m = Math.floor(s / 60);
  const r = Math.round(s - m * 60);
  return `${m}m ${r}s`;
}

