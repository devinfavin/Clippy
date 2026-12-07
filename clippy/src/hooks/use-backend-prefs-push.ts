import { useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { logErr } from "../logErr";
import { LS, lsBool } from "../settings/replay-ls";

/// Push the preferences that are stored in localStorage but take effect in
/// the backend — close to tray, verbose diagnostics — once at startup.
/// Settings pushes them again on every change; without this they only took
/// effect once Settings → Replay buffer had been opened that session.
export function useBackendPrefsPush(): void {
  useEffect(() => {
    invoke("set_hide_on_close", { enabled: lsBool(LS.hideOnClose, false) }).catch((e) =>
      logErr("set_hide_on_close", e)
    );
    invoke("set_diag_verbose", { enabled: lsBool(LS.diagVerbose, false) }).catch((e) =>
      logErr("set_diag_verbose", e)
    );
  }, []);
}
