import type { SettingsTabMeta } from "./index";

/**
 * Tiny icon set for the Settings sidebar. One inline SVG per tab — kept here
 * rather than in a generic Icon component because (a) it's a handful of glyphs,
 * (b) the colored block wrapper is settings-specific, and (c) keeps the
 * settings module self-contained.
 */
export function SettingsIcon(props: { meta: SettingsTabMeta }) {
  const { iconKey, iconColor } = props.meta;
  return (
    <span
      className="settings-tab-icon"
      style={{ background: iconColor }}
      aria-hidden
    >
      {renderGlyph(iconKey)}
    </span>
  );
}

function renderGlyph(k: SettingsTabMeta["iconKey"]) {
  const stroke = 1.8;
  const common = {
    width: 12,
    height: 12,
    viewBox: "0 0 24 24",
    fill: "none",
    stroke: "currentColor",
    strokeWidth: stroke,
    strokeLinecap: "round" as const,
    strokeLinejoin: "round" as const,
  };
  switch (k) {
    case "general":
      // Two slider tracks.
      return (
        <svg {...common}>
          <path d="M4 8h16M4 16h16" />
          <circle cx="9" cy="8" r="2.2" fill="currentColor" />
          <circle cx="15" cy="16" r="2.2" fill="currentColor" />
        </svg>
      );
    case "audio":
      // Speaker with one wave.
      return (
        <svg {...common}>
          <path d="M4 10v4h4l5 4V6L8 10H4z" fill="currentColor" />
          <path d="M16.5 9a4 4 0 010 6" />
        </svg>
      );
    case "video":
      // Film frame.
      return (
        <svg {...common}>
          <rect x="3" y="5" width="18" height="14" rx="2" />
          <path d="M10 9.5v5l4-2.5-4-2.5z" fill="currentColor" />
        </svg>
      );
    case "games":
      // Gamepad.
      return (
        <svg {...common}>
          <path d="M7 8h10a4 4 0 014 4v1a3 3 0 01-5.2 2L14 13h-4l-1.8 2A3 3 0 013 13v-1a4 4 0 014-4z" />
          <path d="M8 11v2M7 12h2" />
        </svg>
      );
    case "overlay":
      // Toast card in a corner of a screen.
      return (
        <svg {...common}>
          <rect x="3" y="4" width="18" height="16" rx="2" />
          <rect x="11" y="12" width="7" height="5" rx="1" fill="currentColor" stroke="none" />
        </svg>
      );
    case "replay":
      // Filled record dot with halo ring.
      return (
        <svg {...common}>
          <circle cx="12" cy="12" r="9" />
          <circle cx="12" cy="12" r="3.5" fill="currentColor" stroke="none" />
        </svg>
      );
    case "keyboard":
      // Four-pointed sparkle to match the design — keyboard shortcuts as the
      // "spark" of productivity. Filled so it reads from across the sidebar.
      return (
        <svg {...common}>
          <path d="M12 3l2 5 5 2-5 2-2 5-2-5-5-2 5-2 2-5z" fill="currentColor" />
        </svg>
      );
    case "storage":
      // Folder.
      return (
        <svg {...common}>
          <path d="M3 7a2 2 0 012-2h4l2 2h8a2 2 0 012 2v9a2 2 0 01-2 2H5a2 2 0 01-2-2V7z" />
        </svg>
      );
    case "about":
      // Question mark in a circle.
      return (
        <svg {...common}>
          <circle cx="12" cy="12" r="9" />
          <path d="M9.5 9a2.5 2.5 0 015 0c0 1.5-1.5 2-2.5 3v1M12 17.5h.01" />
        </svg>
      );
  }
}
