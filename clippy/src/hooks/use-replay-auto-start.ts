import { useEffect } from "react";
import { logErr } from "../logErr";
import { getAutoStart, startReplay } from "../settings/replay-ls";

/// Auto-start the replay buffer at app launch if the user opted in. Runs
/// once after the component mounts; failures are logged but never block
/// the rest of startup.
export function useReplayAutoStart(): void {
  useEffect(() => {
    if (!getAutoStart()) return;
    const t = setTimeout(() => {
      startReplay().catch((e) => {
        logErr("replay auto-start", e);
      });
    }, 400);
    return () => clearTimeout(t);
  }, []);
}
