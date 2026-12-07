import { SelectField, SettingsGroup, SettingsRow } from "./primitives";
import {
  CHANNELS,
  appLabel,
  listedApps,
  routeOf,
  type AudioApp,
  type Route,
  type Routes,
} from "./app-channels";

const OPTIONS: ReadonlyArray<{ value: Route; label: string }> = [
  { value: "none", label: "No channel" },
  ...CHANNELS.map((c) => ({ value: c as Route, label: c })),
];

const STATE_TEXT = {
  playing: "Playing now",
  open: "Open",
  closed: "Not running",
} as const;

/** Sonar-style routing list: one row per app with a channel picker. Lists
 *  apps holding an audio session plus any the user routed by hand. Tracked
 *  games show Game, locked. */
export function AppChannelList(props: {
  apps: AudioApp[];
  routes: Routes;
  tracked: ReadonlySet<string>;
  /** Display names seen so far (exe → name). */
  names: Readonly<Record<string, string>>;
  onRoute: (exe: string, route: Route) => void;
}) {
  const rows = listedApps(props.apps, props.routes, props.tracked, props.names);
  if (rows.length === 0) {
    return (
      <p className="settings-section-blurb">
        No apps have audio open right now — start one and it shows up here.
      </p>
    );
  }
  return (
    <SettingsGroup>
      {rows.map((a) => (
        <SettingsRow
          key={a.exe}
          title={appLabel(a.exe, props.names)}
          subtitle={
            `${a.exe} · ${STATE_TEXT[a.state]}` +
            (a.tracked ? " · tracked game, recorded as the game track" : "")
          }
        >
          <SelectField
            value={routeOf(a.exe, props.routes, props.tracked)}
            onChange={(r) => props.onRoute(a.exe, r)}
            options={OPTIONS}
            width={130}
            ariaLabel={`Channel for ${appLabel(a.exe, props.names)}`}
            disabled={a.tracked}
          />
        </SettingsRow>
      ))}
    </SettingsGroup>
  );
}
