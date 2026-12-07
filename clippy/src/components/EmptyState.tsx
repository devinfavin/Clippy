import { LS, lsNum } from "../settings/replay-ls";

/** The first-launch hero, shown in place of the clips library until the
 *  first clip exists. */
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

/** "3 min" / "1.5 min" — the persisted buffer duration, formatted the same
 *  way as the Settings status card's minutes readout. Read from localStorage
 *  on each render so a Settings change shows up on the next status poll. */
function bufferLengthLabel(): string {
  const secs = lsNum(LS.duration, 180);
  if (secs < 60) return `${secs}s`;
  return `${(secs / 60).toFixed(1).replace(/\.0$/, "")} min`;
}
