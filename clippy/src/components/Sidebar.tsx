import { memo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { formatKeybind, loadKeybinds } from "../keybinds";
import { logErr } from "../logErr";
import { useReplayStatus } from "../useReplayState";
import { LS as STORAGE_LS } from "../settings/tabs/storage";
import type { SettingsTabId } from "../settings";
import {
  clipGame,
  clipTitle,
  fmtBytes,
  gameCounts,
  parseClipName,
  type ClipFilter,
  type SavedReplay,
} from "./clips";

type Props = {
  clips: SavedReplay[] | null;
  /** What the main area is showing. */
  showing: "library" | "editor";
  filter: ClipFilter;
  /** Show the library with this filter. */
  onFilter: (f: ClipFilter) => void;
  openPath: string | null;
  onBackToEditor: () => void;
  onOpenSettings: (tab?: SettingsTabId) => void;
  /** Re-read the storage cap when Settings closes. */
  settingsOpen: boolean;
};

/**
 * The app's left column, beside both the library and the editor: where to
 * look (all clips, starred, a game), the clip being edited, Settings, and
 * the replay buffer with its Save button.
 */
export const Sidebar = memo(function Sidebar(props: Props) {
  const { clips, filter, showing } = props;
  const games = clips ? gameCounts(clips) : [];
  const starred = clips?.filter((c) => c.starred).length ?? 0;
  const used = clips?.reduce((s, c) => s + c.size_bytes, 0) ?? 0;
  const inLibrary = showing === "library";
  const openClip = clips?.find((c) => c.path === props.openPath);
  const openTitle = openClip
    ? parseClipName(openClip.name).custom
      ? clipTitle(openClip)
      : clipGame(openClip)
    : props.openPath?.split(/[\\/]/).pop() ?? "";

  return (
    <aside className="sidebar" aria-label="Clippy">
      <nav className="sidebar-nav">
        <NavItem
          icon={<GridIcon />}
          label="Clips"
          count={clips?.length}
          active={inLibrary && filter.kind === "all"}
          onClick={() => props.onFilter({ kind: "all" })}
        />
        <NavItem
          icon={<StarIcon />}
          label="Starred"
          count={starred || undefined}
          active={inLibrary && filter.kind === "starred"}
          onClick={() => props.onFilter({ kind: "starred" })}
        />
        {props.openPath && (
          <NavItem
            icon={<EditIcon />}
            label="Editing"
            detail={openTitle}
            active={!inLibrary}
            onClick={props.onBackToEditor}
          />
        )}
        <NavItem icon={<GearIcon />} label="Settings" active={false} onClick={() => props.onOpenSettings()} />
      </nav>

      {games.length > 0 && (
        <>
          <div className="sidebar-heading">Games</div>
          <nav className="sidebar-nav sidebar-games" aria-label="Games">
            {games.map((g) => (
              <NavItem
                key={g.game}
                icon={<GameMark game={g.game} />}
                label={g.game}
                count={g.count}
                active={inLibrary && filter.kind === "game" && filter.game === g.game}
                onClick={() => props.onFilter({ kind: "game", game: g.game })}
              />
            ))}
          </nav>
        </>
      )}

      <div className="sidebar-foot">
        <RecordingCard onOpenSettings={() => props.onOpenSettings("replay")} />
        <StorageMeter used={used} onClick={() => props.onOpenSettings("storage")} />
      </div>
    </aside>
  );
});

function NavItem(props: {
  icon: React.ReactNode;
  label: string;
  detail?: string;
  count?: number;
  active: boolean;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      className={`sidebar-item${props.active ? " is-active" : ""}`}
      aria-current={props.active ? "page" : undefined}
      onClick={props.onClick}
      title={props.detail ? `${props.label} · ${props.detail}` : props.label}
    >
      <span className="sidebar-item-icon" aria-hidden>{props.icon}</span>
      <span className="sidebar-item-text">
        <span className="sidebar-item-label">{props.label}</span>
        {props.detail && <span className="sidebar-item-detail">{props.detail}</span>}
      </span>
      {props.count != null && <span className="sidebar-item-count">{props.count}</span>}
    </button>
  );
}

/** A tinted square with the game's initial; the hue comes from its name so
 *  a game keeps its colour. */
function GameMark({ game }: { game: string }) {
  let h = 0;
  for (const ch of game) h = (h * 31 + ch.codePointAt(0)!) % 360;
  return (
    <span className="game-mark" style={{ background: `oklch(0.42 0.07 ${h})` }}>
      {game.trim().charAt(0).toUpperCase()}
    </span>
  );
}

/** Replay-buffer state and the Save button the hotkey also triggers. */
function RecordingCard(props: { onOpenSettings: () => void }) {
  const status = useReplayStatus(1000);
  const [requested, setRequested] = useState(false);
  const hotkey = formatKeybind(loadKeybinds().saveReplay);

  const save = () => {
    setRequested(true);
    // Errors arrive as replay://save-error and show in the status strip.
    invoke("replay_save")
      .catch((e) => logErr("replay_save", e))
      .finally(() => setRequested(false));
  };

  const state = status.state.toLowerCase();
  const title =
    status.state === "Idle" ? "Replay buffer is off" :
    status.state === "Watching" ? "Watching for games" :
    status.state === "Saving" ? "Saving…" :
    "Recording";
  const sub =
    status.state === "Idle" ? "Turn it on in Settings" :
    status.state === "Watching" ? "Start a game to record" :
    status.state === "Active" ? status.window_title.trim() || "Focused game" :
    "Writing the clip";

  return (
    <div className={`rec-card is-${state}`}>
      <button
        type="button"
        className="rec-card-head"
        onClick={props.onOpenSettings}
        title="Replay buffer settings"
      >
        <span className="rec-dot" aria-hidden />
        <span className="rec-card-text">
          <span className="rec-card-title">
            {title}
            {status.state === "Active" && (
              <span className="rec-card-time mono" title="Ready to save">{fmtBuffered(status.buffered_secs)}</span>
            )}
          </span>
          <span className="rec-card-sub">{sub}</span>
        </span>
      </button>
      {status.state !== "Idle" && (
        <button
          type="button"
          className="rec-card-save"
          onClick={save}
          disabled={status.state !== "Active" || requested}
          title={`Save the last stretch of gameplay (${hotkey} in-game)`}
          aria-label="Save replay"
        >
          <SaveIcon />
          <span className="rec-card-save-label">Save replay</span>
          <span className="rec-card-save-key">{hotkey}</span>
        </button>
      )}
    </div>
  );
}

function StorageMeter(props: { used: number; onClick: () => void }) {
  let capGb = 0;
  try {
    capGb = Number(localStorage.getItem(STORAGE_LS.capGb) ?? 0) || 0;
  } catch {
    // No storage: show usage without a cap.
  }
  const cap = capGb * 1_073_741_824;
  const pct = cap > 0 ? Math.min(100, (props.used / cap) * 100) : 0;
  return (
    <button type="button" className="storage-meter" onClick={props.onClick} title="Storage settings">
      <span className="storage-meter-row">
        <span>Storage</span>
        <span className="storage-meter-value">
          {cap > 0 ? `${fmtBytes(props.used)} of ${fmtBytes(cap)}` : `${fmtBytes(props.used)} · no cap`}
        </span>
      </span>
      {cap > 0 && (
        <span className="storage-meter-bar">
          <span className={pct >= 90 ? "is-full" : undefined} style={{ width: `${pct}%` }} />
        </span>
      )}
    </button>
  );
}

function fmtBuffered(s: number): string {
  if (!Number.isFinite(s) || s <= 0) return "0:00";
  const m = Math.floor(s / 60);
  return `${m}:${String(Math.floor(s - m * 60)).padStart(2, "0")}`;
}

const svg = {
  width: 16,
  height: 16,
  viewBox: "0 0 24 24",
  fill: "none",
  stroke: "currentColor",
  strokeWidth: 1.8,
  strokeLinecap: "round" as const,
  strokeLinejoin: "round" as const,
};

function GridIcon() {
  return (
    <svg {...svg}>
      <rect x="3.5" y="3.5" width="7" height="7" rx="1.5" />
      <rect x="13.5" y="3.5" width="7" height="7" rx="1.5" />
      <rect x="3.5" y="13.5" width="7" height="7" rx="1.5" />
      <rect x="13.5" y="13.5" width="7" height="7" rx="1.5" />
    </svg>
  );
}
function StarIcon() {
  return (
    <svg {...svg}>
      <path d="M12 3.5l2.6 5.3 5.9.9-4.3 4.1 1 5.8L12 16.9l-5.2 2.7 1-5.8-4.3-4.1 5.9-.9z" />
    </svg>
  );
}
function EditIcon() {
  return (
    <svg {...svg}>
      <path d="M4 7h16M4 12h10M4 17h7" />
      <path d="M16 14l4 2.5-4 2.5z" fill="currentColor" stroke="none" />
    </svg>
  );
}
function GearIcon() {
  return (
    <svg {...svg}>
      <circle cx="12" cy="12" r="3" />
      <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 0 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 0 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 0 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 0 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
    </svg>
  );
}
function SaveIcon() {
  return (
    <svg {...svg} width={14} height={14} strokeWidth={2.2}>
      <path d="M12 4v11M7 10l5 5 5-5M5 20h14" />
    </svg>
  );
}
