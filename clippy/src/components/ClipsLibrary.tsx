import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { logErr } from "../logErr";
import { useDismissPopover } from "../hooks/use-dismiss-popover";
import { BufferStatusCard, Hero } from "./EmptyState";
import {
  clipGame,
  clipTitle,
  fileStem,
  fmtBytes,
  fmtDuration,
  gameCounts,
  groupClips,
  parseClipName,
  type ClipFilter,
  type SavedReplay,
} from "./clips";

type ClipMeta = { duration_secs: number | null; thumb_url: string | null };

// Thumbnails and lengths fetched this session, by path + mtime (a changed
// file gets a fresh entry). The backend caches on disk; this saves the IPC.
const metaCache = new Map<string, ClipMeta>();

type Props = {
  onOpenDialog: () => void;
  onLoadPath: (path: string) => void;
  onOpenSettings: () => void;
  /** The clip open in the editor, if any — shown with a way back to it. */
  openPath: string | null;
  onBackToEditor: () => void;
  /** Called before a clip is renamed or recycled, so the editor can let go
   *  of it if it's the open one. */
  onReleasePath: (path: string) => void;
};

/**
 * The clips library: every saved replay, grouped by game, with thumbnails,
 * a star that protects a clip from automatic cleanup, and rename / show in
 * folder / Recycle Bin. Shown whenever no clip is open, and from the editor
 * via the Clippy logo. First launch with no clips shows the hero instead.
 */
export function ClipsLibrary(props: Props) {
  const [clips, setClips] = useState<SavedReplay[] | null>(null);
  const [filter, setFilter] = useState<ClipFilter>({ kind: "all" });
  const [search, setSearch] = useState("");
  const [notice, setNotice] = useState<{ text: string; error: boolean } | null>(null);

  const refresh = useCallback(() => {
    invoke<SavedReplay[]>("storage_list_replays", {})
      .then(setClips)
      .catch((e) => {
        logErr("storage_list_replays", e);
        setClips([]);
      });
  }, []);
  useEffect(() => {
    refresh();
    // A save made while the library is showing should appear in it.
    const unlisten = listen("replay://saved", () => refresh());
    return () => {
      void unlisten.then((u) => u());
    };
  }, [refresh]);

  const groups = useMemo(() => (clips ? groupClips(clips, filter, search) : []), [clips, filter, search]);
  const games = useMemo(() => (clips ? gameCounts(clips) : []), [clips]);

  // A filter whose game has no clips left falls back to All.
  useEffect(() => {
    if (filter.kind === "game" && !games.some((g) => g.game === filter.game)) setFilter({ kind: "all" });
  }, [games, filter]);

  if (clips != null && clips.length === 0 && !props.openPath) {
    return <Hero onOpenDialog={props.onOpenDialog} onOpenSettings={props.onOpenSettings} />;
  }

  const total = clips?.reduce((s, c) => s + c.size_bytes, 0) ?? 0;
  // "World of Warcraft · Today, 21:14" for the clip open in the editor.
  const openClip = clips?.find((c) => c.path === props.openPath);
  const openLabel = openClip
    ? parseClipName(openClip.name).custom
      ? clipTitle(openClip)
      : `${clipGame(openClip)} · ${clipTitle(openClip)}`
    : fileStem(props.openPath?.split(/[\\/]/).pop() ?? "the editor");
  const starredCount = clips?.filter((c) => c.starred).length ?? 0;

  const setStar = (c: SavedReplay, starred: boolean) => {
    setClips((cs) => cs?.map((x) => (x.path === c.path ? { ...x, starred } : x)) ?? cs);
    invoke("storage_set_starred", { path: c.path, starred }).catch((e) => {
      setNotice({ text: `Couldn't ${starred ? "star" : "unstar"} the clip: ${e}`, error: true });
      refresh();
    });
  };
  // Close the clip in the editor first if it's the open one, and give the
  // player a moment to let go of the file.
  const release = async (path: string) => {
    if (path !== props.openPath) return;
    props.onReleasePath(path);
    await new Promise((r) => setTimeout(r, 150));
  };
  const rename = async (c: SavedReplay, name: string) => {
    if (name.trim() === fileStem(c.name)) return;
    await release(c.path);
    try {
      await invoke<string>("library_rename", { path: c.path, name });
      setNotice(null);
    } catch (e) {
      setNotice({ text: String(e), error: true });
    }
    refresh();
  };
  const recycle = async (c: SavedReplay) => {
    await release(c.path);
    try {
      await invoke("library_trash", { path: c.path });
      setNotice({ text: `Moved "${clipTitle(c)}" to the Recycle Bin.`, error: false });
    } catch (e) {
      setNotice({ text: String(e), error: true });
    }
    refresh();
  };
  const reveal = (path: string) => {
    invoke("reveal_in_folder", { path }).catch((e) => setNotice({ text: String(e), error: true }));
  };

  return (
    <div className="library">
      <header className="library-head">
        <div className="library-title-block">
          <h2 className="library-title">Clips</h2>
          {clips && (
            <span className="library-summary">
              {clips.length} clip{clips.length === 1 ? "" : "s"} · {fmtBytes(total)}
            </span>
          )}
        </div>
        <input
          className="settings-text library-search"
          placeholder="Search clips"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
          aria-label="Search clips"
        />
        <div className="library-actions">
          {clips && clips.length > 0 && (
            <button type="button" className="ghost" onClick={() => reveal(clips[0].path)}>
              Open folder
            </button>
          )}
          <button type="button" className="primary" onClick={props.onOpenDialog}>
            Open video…
          </button>
        </div>
      </header>

      <div className="library-status-row">
        {props.openPath && (
          <button type="button" className="library-back" onClick={props.onBackToEditor}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor"
                 strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
              <path d="M15 18l-6-6 6-6" />
            </svg>
            Back to {openLabel}
          </button>
        )}
        <BufferStatusCard />
      </div>

      {notice && (
        <div className={`library-notice${notice.error ? " is-error" : ""}`} role="status">
          <span>{notice.text}</span>
          <button type="button" className="library-notice-close" onClick={() => setNotice(null)} aria-label="Dismiss">
            ×
          </button>
        </div>
      )}

      {clips && clips.length > 0 && (
        <nav className="library-filters" aria-label="Filter clips">
          <FilterChip active={filter.kind === "all"} onClick={() => setFilter({ kind: "all" })}>
            All <span className="library-chip-count">{clips.length}</span>
          </FilterChip>
          {starredCount > 0 && (
            <FilterChip active={filter.kind === "starred"} onClick={() => setFilter({ kind: "starred" })}>
              ★ Starred <span className="library-chip-count">{starredCount}</span>
            </FilterChip>
          )}
          {games.map((g) => (
            <FilterChip
              key={g.game}
              active={filter.kind === "game" && filter.game === g.game}
              onClick={() => setFilter({ kind: "game", game: g.game })}
            >
              {g.game} <span className="library-chip-count">{g.count}</span>
            </FilterChip>
          ))}
        </nav>
      )}

      <div className="library-body">
        {clips && groups.length === 0 && (
          <p className="library-empty">
            {clips.length === 0 ? "No saved replays yet." : "No clips match."}
          </p>
        )}
        {groups.map((g) => (
          <section key={g.game} className="library-group">
            {filter.kind !== "game" && (
              <h3 className="library-group-title">
                {g.game} <span className="library-group-count">{g.clips.length}</span>
              </h3>
            )}
            <div className="library-grid">
              {g.clips.map((c) => (
                <ClipCard
                  key={c.path}
                  clip={c}
                  isOpen={c.path === props.openPath}
                  onOpen={() => (c.path === props.openPath ? props.onBackToEditor() : props.onLoadPath(c.path))}
                  onStar={(s) => setStar(c, s)}
                  onRename={(n) => void rename(c, n)}
                  onReveal={() => reveal(c.path)}
                  onRecycle={() => void recycle(c)}
                />
              ))}
            </div>
          </section>
        ))}
      </div>
    </div>
  );
}

function FilterChip(props: { active: boolean; onClick: () => void; children: React.ReactNode }) {
  return (
    <button
      type="button"
      className={`library-chip${props.active ? " is-active" : ""}`}
      aria-pressed={props.active}
      onClick={props.onClick}
    >
      {props.children}
    </button>
  );
}

function ClipCard(props: {
  clip: SavedReplay;
  isOpen: boolean;
  onOpen: () => void;
  onStar: (starred: boolean) => void;
  onRename: (name: string) => void;
  onReveal: () => void;
  onRecycle: () => void;
}) {
  const { clip } = props;
  const cardRef = useRef<HTMLDivElement | null>(null);
  const cacheKey = `${clip.path}|${clip.modified_secs}`;
  const [meta, setMeta] = useState<ClipMeta | null>(() => metaCache.get(cacheKey) ?? null);
  const [menuOpen, setMenuOpen] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const menuRef = useRef<HTMLDivElement | null>(null);
  useDismissPopover(menuOpen, menuRef, () => setMenuOpen(false));

  // Ask for the thumbnail only once the card scrolls into view; the backend
  // makes at most two at a time.
  useEffect(() => {
    if (meta || !cardRef.current) return;
    let alive = true;
    const io = new IntersectionObserver((entries) => {
      if (!entries.some((e) => e.isIntersecting)) return;
      io.disconnect();
      invoke<ClipMeta>("library_clip_meta", { path: clip.path })
        .then((m) => {
          metaCache.set(cacheKey, m);
          if (alive) setMeta(m);
        })
        .catch((e) => logErr("library_clip_meta", e));
    }, { rootMargin: "200px" });
    io.observe(cardRef.current);
    return () => {
      alive = false;
      io.disconnect();
    };
  }, [meta, clip.path, cacheKey]);

  const title = clipTitle(clip);

  return (
    <div
      ref={cardRef}
      className={`clip-card${props.isOpen ? " is-open" : ""}`}
      title={clip.name}
    >
      <button type="button" className="clip-thumb" onClick={props.onOpen} aria-label={`Open ${title}`}>
        {meta?.thumb_url ? (
          <img src={meta.thumb_url} alt="" loading="lazy" draggable={false} />
        ) : (
          <svg className="clip-thumb-placeholder" width="22" height="22" viewBox="0 0 24 24" fill="none"
               stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" aria-hidden>
            <rect x="3" y="5" width="18" height="14" rx="2" />
            <path d="M10 9l5 3-5 3z" fill="currentColor" stroke="none" />
          </svg>
        )}
        {meta?.duration_secs != null && (
          <span className="clip-duration mono">{fmtDuration(meta.duration_secs)}</span>
        )}
        {props.isOpen && <span className="clip-open-badge">Open in editor</span>}
      </button>
      <button
        type="button"
        className={`clip-star${clip.starred ? " is-on" : ""}`}
        onClick={() => props.onStar(!clip.starred)}
        title={clip.starred ? "Starred — never removed by automatic cleanup" : "Star to keep it through automatic cleanup"}
        aria-pressed={clip.starred}
        aria-label={clip.starred ? "Unstar" : "Star"}
      >
        ★
      </button>
      <div className="clip-meta">
        {renaming ? (
          <input
            className="settings-text clip-rename"
            defaultValue={fileStem(clip.name)}
            autoFocus
            onFocus={(e) => e.currentTarget.select()}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                setRenaming(false);
                props.onRename(e.currentTarget.value);
              } else if (e.key === "Escape") {
                e.stopPropagation();
                setRenaming(false);
              }
            }}
            onBlur={() => setRenaming(false)}
            aria-label="New name"
          />
        ) : (
          <div className="clip-title">{title}</div>
        )}
        <div className="clip-sub">{fmtBytes(clip.size_bytes)}</div>
      </div>
      <div className="clip-menu" ref={menuRef}>
        <button
          type="button"
          className="clip-menu-btn"
          onClick={() => setMenuOpen((v) => !v)}
          aria-label="More actions"
          aria-expanded={menuOpen}
        >
          ⋯
        </button>
        {menuOpen && (
          <div className="clip-menu-pop" role="menu">
            <button type="button" role="menuitem" onClick={() => { setMenuOpen(false); props.onOpen(); }}>
              Open in editor
            </button>
            <button type="button" role="menuitem" onClick={() => { setMenuOpen(false); setRenaming(true); }}>
              Rename…
            </button>
            <button type="button" role="menuitem" onClick={() => { setMenuOpen(false); props.onReveal(); }}>
              Show in folder
            </button>
            <button
              type="button"
              role="menuitem"
              className="is-danger"
              onClick={() => { setMenuOpen(false); props.onRecycle(); }}
            >
              Move to Recycle Bin
            </button>
          </div>
        )}
      </div>
    </div>
  );
}
