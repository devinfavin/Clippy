import { useEffect, useMemo, useRef, useState, type Dispatch, type SetStateAction } from "react";
import { invoke } from "@tauri-apps/api/core";
import { logErr } from "../logErr";
import { useDismissPopover } from "../hooks/use-dismiss-popover";
import { resolveTrackColor } from "../types";
import { Hero } from "./EmptyState";
import {
  clipGame,
  clipTitle,
  clockTime,
  dayLabel,
  filterClips,
  fileStem,
  fmtBytes,
  fmtDuration,
  groupSessions,
  parseClipName,
  relativeTime,
  sessionMeta,
  sortClips,
  type ClipFilter,
  type SavedReplay,
  type Sort,
  type SortKey,
} from "./clips";

type ClipMeta = { duration_secs: number | null; thumb_url: string | null; audio_tracks: string[] };

// Thumbnails and lengths fetched this session, by path + mtime (a changed
// file gets a fresh entry). The backend caches on disk; this saves the IPC.
const metaCache = new Map<string, ClipMeta>();
const metaKey = (c: SavedReplay) => `${c.path}|${c.modified_secs}`;

type View = "cards" | "list";
const VIEW_KEY = "clippy.library.view";

function loadView(): View {
  try {
    return localStorage.getItem(VIEW_KEY) === "list" ? "list" : "cards";
  } catch {
    return "cards";
  }
}

type Props = {
  clips: SavedReplay[] | null;
  setClips: Dispatch<SetStateAction<SavedReplay[] | null>>;
  refresh: () => void;
  filter: ClipFilter;
  onOpenDialog: () => void;
  onLoadPath: (path: string) => void;
  onOpenSettings: () => void;
  /** The clip open in the editor, if any. */
  openPath: string | null;
  onBackToEditor: () => void;
  /** Called before a clip is renamed or recycled, so the editor can let go
   *  of it if it's the open one. */
  onReleasePath: (path: string) => void;
};

/**
 * The clips library: every saved replay, as cards (the latest save, then
 * play sessions) or as a sortable list with multi-select. The sidebar picks
 * the filter. Shown whenever no clip is open, and from the editor via the
 * Clippy logo or the sidebar. First launch with no clips shows the hero.
 */
export function ClipsLibrary(props: Props) {
  const { clips, filter } = props;
  const [view, setViewState] = useState<View>(loadView);
  const [search, setSearch] = useState("");
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);
  const [renaming, setRenaming] = useState<string | null>(null);

  const setView = (v: View) => {
    setViewState(v);
    try {
      localStorage.setItem(VIEW_KEY, v);
    } catch {
      // Not remembered this time.
    }
  };

  const shown = useMemo(() => (clips ? filterClips(clips, filter, search) : []), [clips, filter, search]);

  if (clips != null && clips.length === 0 && !props.openPath) {
    return <Hero onOpenDialog={props.onOpenDialog} onOpenSettings={props.onOpenSettings} />;
  }

  const total = shown.reduce((s, c) => s + c.size_bytes, 0);
  const heading =
    filter.kind === "all" ? "Clips" : filter.kind === "starred" ? "Starred" : filter.game;

  const setStar = (targets: SavedReplay[], starred: boolean) => {
    const paths = new Set(targets.map((c) => c.path));
    props.setClips((cs) => cs?.map((x) => (paths.has(x.path) ? { ...x, starred } : x)) ?? cs);
    Promise.all(targets.map((c) => invoke("storage_set_starred", { path: c.path, starred }))).catch((e) => {
      setNotice({ text: `Couldn't ${starred ? "star" : "unstar"}: ${e}`, error: true });
      props.refresh();
    });
  };
  // Close the clip in the editor first if it's one of these, and give the
  // player a moment to let go of the file.
  const release = async (paths: string[]) => {
    if (!props.openPath || !paths.includes(props.openPath)) return;
    props.onReleasePath(props.openPath);
    await new Promise((r) => setTimeout(r, 150));
  };
  const rename = async (c: SavedReplay, name: string | null) => {
    setRenaming(null);
    if (name == null || name.trim() === fileStem(c.name)) return;
    await release([c.path]);
    try {
      await invoke<string>("library_rename", { path: c.path, name });
      setNotice(null);
    } catch (e) {
      setNotice({ text: String(e), error: true });
    }
    props.refresh();
  };
  const recycle = async (targets: SavedReplay[]) => {
    await release(targets.map((c) => c.path));
    let moved = 0;
    let failure: string | null = null;
    for (const c of targets) {
      try {
        await invoke("library_trash", { path: c.path });
        moved += 1;
      } catch (e) {
        failure = String(e);
      }
    }
    if (failure) setNotice({ text: failure, error: true });
    else if (moved === 1) setNotice({ text: `Moved "${clipTitle(targets[0])}" to the Recycle Bin.`, error: false });
    else setNotice({ text: `Moved ${moved} clips to the Recycle Bin.`, error: false });
    props.refresh();
  };
  const reveal = (path: string) => {
    invoke("reveal_in_folder", { path }).catch((e) => setNotice({ text: String(e), error: true }));
  };
  const open = (c: SavedReplay) =>
    c.path === props.openPath ? props.onBackToEditor() : props.onLoadPath(c.path);

  const actions: ClipActions = {
    open,
    star: (c, s) => setStar([c], s),
    startRename: (c) => setRenaming(c.path),
    finishRename: (c, name) => void rename(c, name),
    reveal: (c) => reveal(c.path),
    recycle: (c) => void recycle([c]),
  };

  return (
    <div className="library">
      <header className="library-head">
        <div className="library-title-block">
          <h2 className="library-title">{heading}</h2>
          {clips && (
            <span className="library-summary">
              {shown.length} clip{shown.length === 1 ? "" : "s"} · {fmtBytes(total)}
            </span>
          )}
        </div>
        <div className="library-view-toggle" role="group" aria-label="View">
          <button
            type="button"
            className={view === "cards" ? "is-active" : undefined}
            aria-pressed={view === "cards"}
            onClick={() => setView("cards")}
          >
            <CardsIcon /> Cards
          </button>
          <button
            type="button"
            className={view === "list" ? "is-active" : undefined}
            aria-pressed={view === "list"}
            onClick={() => setView("list")}
          >
            <ListIcon /> List
          </button>
        </div>
        <input
          className="settings-text library-search"
          placeholder="Search clips"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          aria-label="Search clips"
        />
        {clips && clips.length > 0 && (
          <button type="button" className="ghost" onClick={() => reveal(clips[0].path)}>
            Open folder
          </button>
        )}
      </header>

      {notice && (
        <div className={`library-notice${notice.error ? " is-error" : ""}`} role="status">
          <span>{notice.text}</span>
          <button type="button" className="library-notice-close" onClick={() => setNotice(null)} aria-label="Dismiss">
            ×
          </button>
        </div>
      )}

      {clips && shown.length === 0 ? (
        <p className="library-empty">
          {search
            ? "No clips match."
            : filter.kind === "starred"
              ? "No starred clips. Star a clip to keep it through automatic cleanup."
              : "No clips here yet."}
        </p>
      ) : view === "cards" ? (
        <CardsView
          shown={shown}
          showLatest={!search}
          byGame={filter.kind === "game"}
          openPath={props.openPath}
          renaming={renaming}
          actions={actions}
        />
      ) : (
        <ListView
          shown={shown}
          openPath={props.openPath}
          renaming={renaming}
          actions={actions}
          onStar={setStar}
          onReveal={reveal}
          onRecycle={(cs) => void recycle(cs)}
        />
      )}
    </div>
  );
}

type ClipActions = {
  open: (c: SavedReplay) => void;
  star: (c: SavedReplay, starred: boolean) => void;
  startRename: (c: SavedReplay) => void;
  /** null = cancelled. */
  finishRename: (c: SavedReplay, name: string | null) => void;
  reveal: (c: SavedReplay) => void;
  recycle: (c: SavedReplay) => void;
};

// ---------------------------------------------------------------- cards

function CardsView(props: {
  shown: SavedReplay[];
  showLatest: boolean;
  /** Filtered to one game, so the game isn't news. */
  byGame: boolean;
  openPath: string | null;
  renaming: string | null;
  actions: ClipActions;
}) {
  const latest = props.showLatest ? props.shown[0] : undefined;
  // Sessions count every clip; the latest is shown above them, not twice.
  const sessions = useMemo(() => groupSessions(props.shown), [props.shown]);

  return (
    <div className="library-body">
      {latest && (
        <LatestClip
          clip={latest}
          byGame={props.byGame}
          isOpen={latest.path === props.openPath}
          renaming={props.renaming === latest.path}
          actions={props.actions}
        />
      )}
      {sessions.map((s) => {
        const cards = s.clips.filter((c) => c !== latest);
        if (cards.length === 0) return null;
        const mixed = s.games.length > 1;
        return (
          <section key={s.key} className="library-session">
            <h3 className="library-session-title">
              {dayLabel(s.end)} <span className="library-session-meta">{sessionMeta(s)}</span>
            </h3>
            <div className="library-grid">
              {cards.map((c) => (
                <ClipCard
                  key={c.path}
                  clip={c}
                  sub={mixed ? `${clipGame(c)} · ${fmtBytes(c.size_bytes)}` : fmtBytes(c.size_bytes)}
                  isOpen={c.path === props.openPath}
                  renaming={props.renaming === c.path}
                  actions={props.actions}
                />
              ))}
            </div>
          </section>
        );
      })}
    </div>
  );
}

function LatestClip(props: {
  clip: SavedReplay;
  byGame: boolean;
  isOpen: boolean;
  renaming: boolean;
  actions: ClipActions;
}) {
  const { clip, actions } = props;
  const meta = useClipMeta(clip, null);
  const custom = parseClipName(clip.name).custom;
  const title = custom || props.byGame ? clipTitle(clip) : clipGame(clip);
  const details = [
    relativeTime(clip.modified_secs),
    meta?.duration_secs != null ? fmtDuration(meta.duration_secs) : null,
    fmtBytes(clip.size_bytes),
  ].filter(Boolean);

  return (
    <section className="library-latest" aria-label="Latest save">
      <button type="button" className="clip-thumb library-latest-thumb" onClick={() => actions.open(clip)} aria-label={`Open ${title}`}>
        <Thumb meta={meta} />
        <span className="clip-play" aria-hidden>
          <svg width="18" height="18" viewBox="0 0 24 24" fill="currentColor"><path d="M8 5l11 7-11 7z" /></svg>
        </span>
        {meta?.duration_secs != null && <span className="clip-duration mono">{fmtDuration(meta.duration_secs)}</span>}
        {props.isOpen && <span className="clip-badge is-accent">Open in editor</span>}
      </button>
      <div className="library-latest-info">
        <div className="library-latest-label">Latest save</div>
        {props.renaming ? (
          <RenameInput clip={clip} onDone={(n) => actions.finishRename(clip, n)} />
        ) : (
          <div className="library-latest-title">{title}</div>
        )}
        <div className="library-latest-sub">
          {custom ? `${clipGame(clip)} · ` : ""}
          {details.join(" · ")}
        </div>
        {meta && meta.audio_tracks.length > 0 && (
          <div className="library-latest-tracks">
            {meta.audio_tracks.map((name, i) => (
              <span key={i} className="track-chip">
                <span className="track-chip-dot" style={{ background: resolveTrackColor(i, undefined) }} />
                {name || `Track ${i + 1}`}
              </span>
            ))}
          </div>
        )}
        <div className="library-latest-actions">
          <button type="button" className="primary" onClick={() => actions.open(clip)}>
            {props.isOpen ? "Back to editor" : "Edit clip"}
          </button>
          <button
            type="button"
            className={`ghost library-star-btn${clip.starred ? " is-on" : ""}`}
            onClick={() => actions.star(clip, !clip.starred)}
            aria-pressed={clip.starred}
            title={clip.starred ? "Starred — never removed by automatic cleanup" : "Star to keep it through automatic cleanup"}
          >
            ★ {clip.starred ? "Starred" : "Star"}
          </button>
          <ClipMenu clip={clip} actions={actions} />
        </div>
      </div>
    </section>
  );
}

function ClipCard(props: {
  clip: SavedReplay;
  sub: string;
  isOpen: boolean;
  renaming: boolean;
  actions: ClipActions;
}) {
  const { clip, actions } = props;
  const cardRef = useRef<HTMLDivElement | null>(null);
  const meta = useClipMeta(clip, cardRef);
  const custom = parseClipName(clip.name).custom;
  // The session heading gives the day, so a replay is titled by its time.
  const title = custom ? clipTitle(clip) : clockTime(clip.modified_secs);

  return (
    <div ref={cardRef} className={`clip-card${props.isOpen ? " is-open" : ""}`} title={clip.name}>
      <button type="button" className="clip-thumb" onClick={() => actions.open(clip)} aria-label={`Open ${clipTitle(clip)}`}>
        <Thumb meta={meta} />
        {meta?.duration_secs != null && <span className="clip-duration mono">{fmtDuration(meta.duration_secs)}</span>}
        {props.isOpen ? (
          <span className="clip-badge is-accent">Open in editor</span>
        ) : (
          clip.edited && <span className="clip-badge">Edited</span>
        )}
      </button>
      <button
        type="button"
        className={`clip-star${clip.starred ? " is-on" : ""}`}
        onClick={() => actions.star(clip, !clip.starred)}
        title={clip.starred ? "Starred — never removed by automatic cleanup" : "Star to keep it through automatic cleanup"}
        aria-pressed={clip.starred}
        aria-label={clip.starred ? "Unstar" : "Star"}
      >
        ★
      </button>
      <div className="clip-meta">
        {props.renaming ? (
          <RenameInput clip={clip} onDone={(n) => actions.finishRename(clip, n)} />
        ) : (
          <div className="clip-title">{title}</div>
        )}
        <div className="clip-sub">{props.sub}</div>
      </div>
      <ClipMenu clip={clip} actions={actions} />
    </div>
  );
}

// ---------------------------------------------------------------- list

const COLUMNS: Array<{ key: SortKey | null; label: string; className?: string }> = [
  { key: "name", label: "Clip" },
  { key: "game", label: "Game" },
  { key: "saved", label: "Saved" },
  { key: "length", label: "Length", className: "is-num" },
  { key: "size", label: "Size", className: "is-num" },
  { key: null, label: "Tracks" },
  { key: null, label: "Opened" },
];

function ListView(props: {
  shown: SavedReplay[];
  openPath: string | null;
  renaming: string | null;
  actions: ClipActions;
  onStar: (cs: SavedReplay[], starred: boolean) => void;
  onReveal: (path: string) => void;
  onRecycle: (cs: SavedReplay[]) => void;
}) {
  const [sort, setSort] = useState<Sort>({ key: "saved", desc: true });
  const [selected, setSelected] = useState<Set<string>>(new Set());
  // Where a shift-click's range starts: the last row clicked, by path. A
  // row number went stale whenever the list changed under it — a re-sort, a
  // filter, a replay saved while the library was open — and the range then
  // took in rows the user never pointed at, one click away from Recycle.
  const anchor = useRef<string | null>(null);

  // Lengths known so far; a length sort puts the rest last until re-sorted.
  const rows = useMemo(
    () => sortClips(props.shown, sort, (c) => metaCache.get(metaKey(c))?.duration_secs),
    [props.shown, sort]
  );
  const chosen = rows.filter((c) => selected.has(c.path));
  const allChosen = rows.length > 0 && chosen.length === rows.length;

  const toggle = (index: number, on: boolean, range: boolean) => {
    const next = new Set(selected);
    // The anchor row as the list stands now; gone from it, there is no range.
    const anchorIndex = range ? rows.findIndex((c) => c.path === anchor.current) : -1;
    const from = anchorIndex >= 0 ? Math.min(anchorIndex, index) : index;
    const to = anchorIndex >= 0 ? Math.max(anchorIndex, index) : index;
    for (let i = from; i <= to; i++) {
      if (on) next.add(rows[i].path);
      else next.delete(rows[i].path);
    }
    anchor.current = rows[index].path;
    setSelected(next);
  };
  const clear = () => setSelected(new Set());
  const headerSort = (key: SortKey) =>
    setSort((s) => (s.key === key ? { key, desc: !s.desc } : { key, desc: key === "saved" || key === "size" || key === "length" }));

  return (
    <div
      className="library-body library-list-body"
      onKeyDown={(e) => {
        if (e.key === "Escape" && chosen.length > 0) clear();
      }}
    >
      <div className="lib-table" role="table" aria-label="Clips">
        <div className="lib-row lib-head" role="row">
          <span role="columnheader">
            <input
              type="checkbox"
              className="lib-check"
              checked={allChosen}
              ref={(el) => {
                if (el) el.indeterminate = chosen.length > 0 && !allChosen;
              }}
              onChange={() => (allChosen ? clear() : setSelected(new Set(rows.map((c) => c.path))))}
              aria-label="Select all"
            />
          </span>
          <span role="columnheader" aria-label="Starred" />
          <span role="columnheader" aria-label="Thumbnail" />
          {COLUMNS.map((col) =>
            col.key ? (
              <span key={col.label} role="columnheader" className={col.className}
                    aria-sort={sort.key === col.key ? (sort.desc ? "descending" : "ascending") : undefined}>
                <button type="button" className="lib-sort" onClick={() => headerSort(col.key!)}>
                  {col.label}
                  {sort.key === col.key && <span aria-hidden>{sort.desc ? " ▾" : " ▴"}</span>}
                </button>
              </span>
            ) : (
              <span key={col.label} role="columnheader">{col.label}</span>
            )
          )}
          <span role="columnheader" aria-label="Actions" />
        </div>
        {rows.map((c, i) => (
          <ClipRow
            key={c.path}
            clip={c}
            isOpen={c.path === props.openPath}
            selected={selected.has(c.path)}
            renaming={props.renaming === c.path}
            onSelect={(on, range) => toggle(i, on, range)}
            actions={props.actions}
          />
        ))}
      </div>

      {chosen.length > 0 && (
        <div className="lib-batch" role="region" aria-label="Selected clips">
          <span className="lib-batch-count">
            {chosen.length} selected
            <span className="lib-batch-size"> · {fmtBytes(chosen.reduce((s, c) => s + c.size_bytes, 0))}</span>
          </span>
          <span className="lib-batch-spacer" />
          {chosen.every((c) => c.starred) ? (
            <button type="button" onClick={() => props.onStar(chosen, false)}>Unstar</button>
          ) : (
            <button type="button" onClick={() => props.onStar(chosen.filter((c) => !c.starred), true)}>★ Star</button>
          )}
          <button type="button" onClick={() => props.onReveal(chosen[0].path)}>Show in folder</button>
          <button
            type="button"
            className="is-danger"
            onClick={() => {
              props.onRecycle(chosen);
              clear();
            }}
          >
            Move to Recycle Bin
          </button>
          <button type="button" className="ghost" onClick={clear}>Clear</button>
        </div>
      )}
    </div>
  );
}

function ClipRow(props: {
  clip: SavedReplay;
  isOpen: boolean;
  selected: boolean;
  renaming: boolean;
  onSelect: (on: boolean, range: boolean) => void;
  actions: ClipActions;
}) {
  const { clip, actions } = props;
  const rowRef = useRef<HTMLDivElement | null>(null);
  const meta = useClipMeta(clip, rowRef);
  const title = clipTitle(clip);
  const tracks = meta?.audio_tracks ?? [];

  return (
    <div
      ref={rowRef}
      role="row"
      className={`lib-row${props.selected ? " is-selected" : ""}${props.isOpen ? " is-open" : ""}`}
      onClick={(e) => {
        // The row opens the clip; its own controls do their own thing.
        if ((e.target as HTMLElement).closest("button, input, a, [role=menu]")) return;
        actions.open(clip);
      }}
    >
      <span role="cell">
        <input
          type="checkbox"
          className="lib-check"
          checked={props.selected}
          onChange={() => {}}
          onClick={(e) => props.onSelect(!props.selected, e.shiftKey)}
          aria-label={`Select ${title}`}
        />
      </span>
      <span role="cell">
        <button
          type="button"
          className={`lib-star${clip.starred ? " is-on" : ""}`}
          onClick={() => actions.star(clip, !clip.starred)}
          aria-pressed={clip.starred}
          aria-label={clip.starred ? "Unstar" : "Star"}
          title={clip.starred ? "Starred — never removed by automatic cleanup" : "Star to keep it through automatic cleanup"}
        >
          ★
        </button>
      </span>
      <span role="cell" className="lib-thumb">
        <Thumb meta={meta} />
      </span>
      <span role="cell" className="lib-name">
        {props.renaming ? (
          <RenameInput clip={clip} onDone={(n) => actions.finishRename(clip, n)} />
        ) : (
          <button type="button" className="lib-name-btn" onClick={() => actions.open(clip)} title={clip.name}>
            <span className="lib-name-title">
              {title}
              {props.isOpen && <span className="lib-open-tag">Open</span>}
            </span>
            <span className="lib-name-file mono">{clip.name}</span>
          </button>
        )}
      </span>
      <span role="cell" className="lib-dim lib-ellipsis">{clipGame(clip)}</span>
      <span role="cell" className="lib-dim">{relativeTime(clip.modified_secs)}</span>
      <span role="cell" className="mono is-num">{meta?.duration_secs != null ? fmtDuration(meta.duration_secs) : ""}</span>
      <span role="cell" className="mono lib-dim is-num">{fmtBytes(clip.size_bytes)}</span>
      <span role="cell" className="lib-tracks" title={tracks.map((t, i) => t || `Track ${i + 1}`).join("\n")}>
        {tracks.map((_, i) => (
          <span key={i} className="lib-track-dot" style={{ background: resolveTrackColor(i, undefined) }} />
        ))}
      </span>
      <span role="cell" className={clip.edited ? "lib-opened is-edited" : "lib-opened"}
            title={clip.opened || clip.edited ? undefined : "Not opened yet"}>
        {clip.edited ? "Edited" : clip.opened ? "Opened" : "—"}
      </span>
      <span role="cell">
        <ClipMenu clip={clip} actions={actions} />
      </span>
    </div>
  );
}

// ---------------------------------------------------------------- shared

/** A clip's thumbnail, length and track names. With a ref, fetched once the
 *  element scrolls near the view (the backend makes two at a time);
 *  without one, straight away. */
function useClipMeta(clip: SavedReplay, ref: React.RefObject<HTMLElement | null> | null): ClipMeta | null {
  const key = metaKey(clip);
  const [meta, setMeta] = useState<ClipMeta | null>(() => metaCache.get(key) ?? null);

  useEffect(() => {
    const hit = metaCache.get(key);
    if (hit) {
      setMeta(hit);
      return;
    }
    let alive = true;
    const fetchMeta = () =>
      invoke<ClipMeta>("library_clip_meta", { path: clip.path })
        .then((m) => {
          metaCache.set(key, m);
          if (alive) setMeta(m);
        })
        .catch((e) => logErr("library_clip_meta", e));
    if (!ref) {
      void fetchMeta();
      return () => {
        alive = false;
      };
    }
    if (!ref.current) return;
    const io = new IntersectionObserver((entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      io.disconnect();
      void fetchMeta();
    }, { rootMargin: "200px" });
    io.observe(ref.current);
    return () => {
      alive = false;
      io.disconnect();
    };
  }, [key, clip.path, ref]);

  return meta;
}

function Thumb({ meta }: { meta: ClipMeta | null }) {
  return meta?.thumb_url ? (
    <img src={meta.thumb_url} alt="" loading="lazy" draggable={false} />
  ) : (
    <svg className="clip-thumb-placeholder" width="22" height="22" viewBox="0 0 24 24" fill="none"
         stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
      <rect x="3" y="5" width="18" height="14" rx="2" />
      <path d="M10 9l5 3-5 3z" fill="currentColor" stroke="none" />
    </svg>
  );
}

function RenameInput(props: { clip: SavedReplay; onDone: (name: string | null) => void }) {
  return (
    <input
      className="settings-text clip-rename"
      defaultValue={fileStem(props.clip.name)}
      autoFocus
      onFocus={(e) => e.currentTarget.select()}
      onKeyDown={(e) => {
        if (e.key === "Enter") props.onDone(e.currentTarget.value);
        else if (e.key === "Escape") {
          e.stopPropagation();
          props.onDone(null);
        }
      }}
      onBlur={() => props.onDone(null)}
      aria-label="New name"
    />
  );
}

function ClipMenu(props: { clip: SavedReplay; actions: ClipActions }) {
  const { clip, actions } = props;
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement | null>(null);
  useDismissPopover(open, ref, () => setOpen(false));
  const pick = (fn: () => void) => () => {
    setOpen(false);
    fn();
  };

  return (
    <div className="clip-menu" ref={ref}>
      <button
        type="button"
        className="clip-menu-btn"
        onClick={() => setOpen((v) => !v)}
        aria-label="More actions"
        aria-expanded={open}
      >
        ⋯
      </button>
      {open && (
        <div className="clip-menu-pop" role="menu">
          <button type="button" role="menuitem" onClick={pick(() => actions.open(clip))}>
            Open in editor
          </button>
          <button type="button" role="menuitem" onClick={pick(() => actions.startRename(clip))}>
            Rename…
          </button>
          <button type="button" role="menuitem" onClick={pick(() => actions.reveal(clip))}>
            Show in folder
          </button>
          <button type="button" role="menuitem" className="is-danger" onClick={pick(() => actions.recycle(clip))}>
            Move to Recycle Bin
          </button>
        </div>
      )}
    </div>
  );
}

function CardsIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" aria-hidden>
      <rect x="3" y="3" width="7" height="7" rx="1.5" />
      <rect x="14" y="3" width="7" height="7" rx="1.5" />
      <rect x="3" y="14" width="7" height="7" rx="1.5" />
      <rect x="14" y="14" width="7" height="7" rx="1.5" />
    </svg>
  );
}

function ListIcon() {
  return (
    <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2"
         strokeLinecap="round" aria-hidden>
      <path d="M8 6h13M8 12h13M8 18h13M3.5 6h.01M3.5 12h.01M3.5 18h.01" />
    </svg>
  );
}
