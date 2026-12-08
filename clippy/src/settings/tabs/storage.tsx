import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import {
  SelectField,
  SettingsGroup,
  SettingsLabel,
  SettingsRow,
  Stepper,
} from "../primitives";

// ---- backend payloads ----
type StorageUsage = {
  save_dir: string;
  saved_replays_bytes: number;
  saved_replays_count: number;
  cache_bytes: number;
  other_bytes: number;
  total_bytes: number;
};
type ExportDir = { path: string; is_default: boolean };
type StoragePruneResult = {
  freed_bytes: number;
  removed_count: number;
  removed_paths: string[];
  failed_count: number;
  dry_run: boolean;
};

// ---- persisted settings ----
export const LS = {
  capGb: "clippy.storage.cap_gb",     // 0 = no cap
  unkeptDays: "clippy.storage.unkept_days", // 0 = never
} as const;
const UNKEPT_OPTIONS = [
  { value: 0,  label: "Never" },
  { value: 7,  label: "After 7 days" },
  { value: 30, label: "After 30 days" },
  { value: 90, label: "After 90 days" },
] as const;
const GB = 1_073_741_824;

type PendingPolicy = { capGb: number; unkeptDays: number; dry: StoragePruneResult };

/** `storage_prune` arguments for a policy, or null when both parts are off. */
function policyArgs(
  capGb: number,
  unkeptDays: number,
): { capBytes: number | null; unkeptMaxDays: number | null } | null {
  const capBytes = capGb > 0 ? Math.round(capGb * GB) : null;
  const unkeptMaxDays = unkeptDays > 0 ? unkeptDays : null;
  return capBytes == null && unkeptMaxDays == null ? null : { capBytes, unkeptMaxDays };
}

function loadNum(key: string, dflt: number): number {
  const raw = localStorage.getItem(key);
  if (raw == null) return dflt;
  const n = Number(raw);
  return Number.isFinite(n) ? n : dflt;
}

function fmtBytes(b: number): string {
  if (b >= GB) return `${(b / GB).toFixed(b >= 10 * GB ? 1 : 2)} GB`;
  if (b >= 1_048_576) return `${(b / 1_048_576).toFixed(1)} MB`;
  if (b >= 1024) return `${(b / 1024).toFixed(0)} KB`;
  if (b === 0) return "—";
  return `${b} B`;
}

/** Storage tab — usage breakdown, cap policy, auto-cleanup. Storage cap +
 *  unkept-cleanup are user-tunable here; the backend prune runs on every
 *  cap or unkept-days change (and also at app startup, from App.tsx). */
export function StorageSettingsTab() {
  const [usage, setUsage] = useState<StorageUsage | null>(null);
  const [busy, setBusy] = useState<"prune" | "open" | null>(null);
  const [capGb, setCapGbState] = useState<number>(() => loadNum(LS.capGb, 0));
  const [unkeptDays, setUnkeptDaysState] = useState<number>(() => loadNum(LS.unkeptDays, 0));
  // A cap / unkept change that would delete files, waiting on the prompt.
  // The setting only takes effect (and is only persisted) on Delete; Cancel
  // leaves the policy as it was.
  const [confirm, setConfirm] = useState<PendingPolicy | null>(null);
  const [policyError, setPolicyError] = useState<string | null>(null);
  const requestSeq = useRef(0);

  const refresh = useCallback(() => {
    invoke<StorageUsage>("storage_usage")
      .then(setUsage)
      .catch(() => setUsage(null));
  }, []);
  useEffect(() => { refresh(); }, [refresh]);
  // Where quick exports go (and the export dialog opens). Its default lives
  // in the save folder, so it's re-read when that changes.
  const [exportDir, setExportDir] = useState<ExportDir | null>(null);
  const refreshExportDir = useCallback(() => {
    invoke<ExportDir>("export_get_dir")
      .then(setExportDir)
      .catch(() => setExportDir(null));
  }, []);
  useEffect(() => { refreshExportDir(); }, [refreshExportDir]);

  // Persist settings locally so the App.tsx startup prune can read them.
  // Only a policy in effect is ever written: the startup prune runs it with
  // no prompt, so a value the user declined must never reach localStorage.
  useEffect(() => { localStorage.setItem(LS.capGb, String(capGb)); }, [capGb]);
  useEffect(() => { localStorage.setItem(LS.unkeptDays, String(unkeptDays)); }, [unkeptDays]);

  const applyPolicy = (nextCapGb: number, nextUnkept: number) => {
    setCapGbState(nextCapGb);
    setUnkeptDaysState(nextUnkept);
  };

  // A cap / unkept change. Ask the backend what the new policy would delete
  // first: nothing → it takes effect; something → it waits on the prompt,
  // because the user shouldn't lose clips to a setting change they didn't
  // explicitly agree to. Whichever way, cleanup only ever touches replays
  // Clippy saved, and moves them to the Recycle Bin.
  const requestPolicy = async (nextCapGb: number, nextUnkept: number) => {
    const seq = ++requestSeq.current;
    setPolicyError(null);
    const args = policyArgs(nextCapGb, nextUnkept);
    if (!args) {
      // Both off: nothing can be deleted.
      setConfirm(null);
      applyPolicy(nextCapGb, nextUnkept);
      return;
    }
    try {
      const dry = await invoke<StoragePruneResult>("storage_prune", { ...args, dryRun: true });
      if (seq !== requestSeq.current) return; // a later change superseded this one
      if (dry.removed_count > 0) {
        setConfirm({ capGb: nextCapGb, unkeptDays: nextUnkept, dry });
      } else {
        setConfirm(null);
        applyPolicy(nextCapGb, nextUnkept);
      }
    } catch (e) {
      // Couldn't preview what it would delete, so don't turn it on.
      if (seq === requestSeq.current) setPolicyError(`Couldn't check what this would delete: ${e}`);
    }
  };

  // What the controls show: the pending change while its prompt is up.
  const shownCapGb = confirm ? confirm.capGb : capGb;
  const shownUnkeptDays = confirm ? confirm.unkeptDays : unkeptDays;
  const setCapGb = (v: number) => void requestPolicy(v, shownUnkeptDays);
  const setUnkeptDays = (v: number) => void requestPolicy(shownCapGb, v);

  const confirmPrune = async () => {
    if (!confirm) return;
    const args = policyArgs(confirm.capGb, confirm.unkeptDays);
    setBusy("prune");
    try {
      if (args) {
        const done = await invoke<StoragePruneResult>("storage_prune", { ...args, dryRun: false });
        if (done.failed_count > 0) {
          setPolicyError(
            `${done.failed_count} replay${done.failed_count === 1 ? "" : "s"} couldn't be moved to the Recycle Bin and ${done.failed_count === 1 ? "was" : "were"} left in place.`,
          );
        }
      }
      applyPolicy(confirm.capGb, confirm.unkeptDays);
    } catch (e) {
      setPolicyError(`Cleanup failed: ${e}`);
    }
    setBusy(null);
    setConfirm(null);
    refresh();
  };
  const cancelPrune = () => {
    requestSeq.current++;
    setConfirm(null);
  };

  const openSaveDir = async () => {
    if (!usage) return;
    setBusy("open");
    try { await invoke("reveal_in_folder", { path: usage.save_dir }); } catch {}
    setBusy(null);
  };

  // The save folder lives here (it used to be duplicated in Replay buffer).
  const [dirError, setDirError] = useState<string | null>(null);
  const changeSaveDir = async () => {
    setDirError(null);
    try {
      const picked = await openDialog({
        directory: true,
        multiple: false,
        defaultPath: usage?.save_dir || undefined,
      });
      if (typeof picked === "string" && picked.length > 0) {
        await invoke("replay_set_save_dir", { path: picked });
        refresh();
        refreshExportDir();
      }
    } catch (e) {
      setDirError(String(e));
    }
  };
  const resetSaveDir = async () => {
    setDirError(null);
    try {
      await invoke<string>("replay_reset_save_dir");
      refresh();
      refreshExportDir();
    } catch (e) {
      setDirError(String(e));
    }
  };
  const changeExportDir = async () => {
    setDirError(null);
    try {
      const picked = await openDialog({
        directory: true,
        multiple: false,
        defaultPath: exportDir?.path || undefined,
      });
      if (typeof picked === "string" && picked.length > 0) {
        setExportDir(await invoke<ExportDir>("export_set_dir", { path: picked }));
      }
    } catch (e) {
      setDirError(String(e));
    }
  };
  const resetExportDir = async () => {
    setDirError(null);
    try {
      setExportDir(await invoke<ExportDir>("export_reset_dir"));
    } catch (e) {
      setDirError(String(e));
    }
  };
  const openExportDir = () => {
    setDirError(null);
    invoke("export_open_dir").catch((e) => setDirError(String(e)));
  };

  // Stacked bar + legend ----------------------------------------------------
  const total = usage?.total_bytes ?? 0;
  const cap = capGb > 0 ? capGb * GB : 0;
  const max = cap > 0 ? Math.max(cap, total) : total;
  const pctSaved = max > 0 ? ((usage?.saved_replays_bytes ?? 0) / max) * 100 : 0;
  const pctCache = max > 0 ? ((usage?.cache_bytes ?? 0) / max) * 100 : 0;
  const pctOther = max > 0 ? ((usage?.other_bytes ?? 0) / max) * 100 : 0;

  return (
    <section className="settings-tab-pane">
      <header>
        <h3 className="settings-tab-pane-title">Storage</h3>
        <p className="settings-tab-pane-blurb">
          Where Clippy saves your replays and exports, and how much disk it's using. Cap +
          auto-cleanup can keep things tidy for you; both are off until you turn them on.
        </p>
      </header>

      {/* Usage card — total + stacked bar + legend. Mirrors the design's
          big GB readout above a colored bar. */}
      <div className="storage-usage-card">
        <div className="storage-usage-top">
          <div>
            <div className="storage-usage-total mono">{fmtBytes(total)}</div>
            <div className="storage-usage-sub">
              {cap > 0
                ? `of ${fmtBytes(cap)} cap · ${fmtBytes(Math.max(0, cap - total))} free`
                : "No cap set"}
            </div>
          </div>
          <button
            className="settings-secondary-btn"
            onClick={openSaveDir}
            disabled={!usage || busy === "open"}
            title="Open the save folder in File Explorer"
          >
            Open folder
          </button>
        </div>

        <div className="storage-usage-bar">
          <span className="storage-bar-seg storage-bar-saved"  style={{ width: `${pctSaved}%` }} />
          <span className="storage-bar-seg storage-bar-cache"  style={{ width: `${pctCache}%` }} />
          <span className="storage-bar-seg storage-bar-other"  style={{ width: `${pctOther}%` }} />
        </div>

        <div className="storage-usage-legend">
          <LegendDot tone="saved" />
          <span>Saved replays</span>
          <span className="mono storage-legend-val">
            {fmtBytes(usage?.saved_replays_bytes ?? 0)}
          </span>
          <span className="storage-legend-spacer" />
          <LegendDot tone="cache" />
          <span>Cache</span>
          <span className="mono storage-legend-val">
            {fmtBytes(usage?.cache_bytes ?? 0)}
          </span>
          <span className="storage-legend-spacer" />
          <LegendDot tone="other" />
          <span>Other</span>
          <span className="mono storage-legend-val">
            {fmtBytes(usage?.other_bytes ?? 0)}
          </span>
        </div>
      </div>

      <div>
        <SettingsLabel>Location</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Save folder"
            subtitle={
              <>
                <span className="mono">{usage?.save_dir ?? "…"}</span>
                {usage && (
                  <> · {usage.saved_replays_count} clip{usage.saved_replays_count === 1 ? "" : "s"}</>
                )}
              </>
            }
          >
            <button
              className="settings-secondary-btn"
              onClick={changeSaveDir}
              title="Pick a different folder for saved replays"
            >
              Change…
            </button>
            <button
              className="settings-secondary-btn"
              onClick={resetSaveDir}
              title="Restore the default folder (Videos\Clippy Replays)"
            >
              Reset
            </button>
          </SettingsRow>
          <SettingsRow
            title="Export folder"
            subtitle={
              <>
                <span className="mono">{exportDir?.path ?? "…"}</span>
                {" · "}
                {exportDir?.is_default
                  ? "quick exports land here, inside the save folder"
                  : "quick exports land here"}
              </>
            }
          >
            <button
              className="settings-secondary-btn"
              onClick={openExportDir}
              title="Show the export folder in File Explorer"
            >
              Open
            </button>
            <button
              className="settings-secondary-btn"
              onClick={changeExportDir}
              title="Pick the folder exports go to. The Export dialog opens here too."
            >
              Change…
            </button>
            <button
              className="settings-secondary-btn"
              onClick={resetExportDir}
              disabled={!exportDir || exportDir.is_default}
              title="Back to the Exports folder inside the save folder"
            >
              Reset
            </button>
          </SettingsRow>
        </SettingsGroup>
        {dirError && <div className="settings-error">{dirError}</div>}
      </div>

      <div>
        <SettingsLabel>Auto-cleanup</SettingsLabel>
        <SettingsGroup>
          <SettingsRow
            title="Storage cap"
            subtitle={
              shownCapGb === 0
                ? "Off — Clippy won't trim saved replays automatically."
                : "Past the cap, the oldest replays you haven't opened or starred go to the Recycle Bin."
            }
          >
            <Stepper
              value={shownCapGb}
              onChange={setCapGb}
              min={0}
              max={2000}
              step={50}
              unit=" GB"
              display={shownCapGb === 0 ? "Off" : undefined}
            />
          </SettingsRow>
          <SettingsRow
            title="Delete unkept replays after"
            subtitle="Only replays you never opened or starred. They go to the Recycle Bin."
          >
            <SelectField
              value={shownUnkeptDays}
              onChange={setUnkeptDays}
              options={UNKEPT_OPTIONS}
              width={140}
              ariaLabel="Delete unkept replays after"
            />
          </SettingsRow>
        </SettingsGroup>
        {policyError && <div className="settings-error">{policyError}</div>}
      </div>

      {/* Confirmation modal — appears whenever a settings change would
          delete files. Stays inside the settings dialog so the user doesn't
          lose context. */}
      {confirm && (
        <div className="storage-prune-confirm">
          <div className="storage-prune-confirm-body">
            <div className="storage-prune-confirm-title">
              Move {confirm.dry.removed_count} replay{confirm.dry.removed_count === 1 ? "" : "s"} to
              the Recycle Bin?
            </div>
            <div className="storage-prune-confirm-sub">
              That's <strong>{fmtBytes(confirm.dry.freed_bytes)}</strong> of replays Clippy saved,
              oldest first. Starred clips, anything you've opened in the editor, and videos
              Clippy didn't save are kept.
            </div>
            <div className="storage-prune-confirm-actions">
              <button
                className="settings-secondary-btn"
                onClick={cancelPrune}
                disabled={busy === "prune"}
              >
                Cancel
              </button>
              <button
                className="storage-prune-confirm-go"
                onClick={confirmPrune}
                disabled={busy === "prune"}
              >
                {busy === "prune" ? "Moving…" : "Move to Recycle Bin"}
              </button>
            </div>
          </div>
        </div>
      )}
    </section>
  );
}

function LegendDot(props: { tone: "saved" | "cache" | "other" }) {
  return <span className={`storage-legend-dot tone-${props.tone}`} aria-hidden />;
}
