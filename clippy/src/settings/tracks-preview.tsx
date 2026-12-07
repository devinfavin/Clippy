import type { PlannedTrack } from "./audio-tracks";

/** "Tracks in your clips": the audio tracks a saved replay will have, in
 *  order, with what's on each and where two will carry the same sound. */
export function TracksPreview(props: { tracks: PlannedTrack[]; devicesRecordEverything: boolean }) {
  return (
    <div className="tracks-preview">
      <ol className="tracks-preview-list">
        {props.tracks.map((t, i) => (
          <li key={`${t.name}-${i}`} className="tracks-preview-row">
            <span className="tracks-preview-num mono">{i + 1}</span>
            <span className="tracks-preview-name">{t.name}</span>
            <span className="tracks-preview-source">{t.source}</span>
            {t.whenAudible && (
              <span
                className="tracks-preview-chip"
                title="Left out of a clip when nothing on it was audible"
              >
                when audible
              </span>
            )}
            {t.overlaps.length > 0 && (
              <span
                className="tracks-preview-chip is-warn"
                title={`Likely the same sound as ${t.overlaps.join(", ")}`}
              >
                same as {t.overlaps.join(", ")}
              </span>
            )}
          </li>
        ))}
      </ol>
      {props.devicesRecordEverything && (
        <p className="tracks-preview-note">
          An output device track holds everything played on that device — including the game
          and the apps on Chat, Media or Aux — so some sound will be on more than one track.
          That's useful as a full-mix backup; drop the device if you don't want it.
        </p>
      )}
    </div>
  );
}
