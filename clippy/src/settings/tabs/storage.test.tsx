import { beforeEach, describe, expect, it } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { LS, StorageSettingsTab } from "./storage";
import { setTauriInvokeHandler } from "../../test/setup";

const GB = 1_073_741_824;

type PruneArgs = { capBytes: number | null; unkeptMaxDays: number | null; dryRun: boolean };
let prunes: PruneArgs[];
/** How many clips the backend says the policy would remove. */
let wouldRemove: number;

beforeEach(() => {
  prunes = [];
  wouldRemove = 3;
  setTauriInvokeHandler((cmd, args) => {
    switch (cmd) {
      case "storage_usage":
        return {
          save_dir: "C:\\Replays",
          saved_replays_bytes: 80 * GB,
          saved_replays_count: 40,
          cache_bytes: 0,
          other_bytes: 0,
          total_bytes: 80 * GB,
        };
      case "export_get_dir":
        return { path: "C:\\Replays\\Exports", is_default: true };
      case "storage_prune": {
        const a = args as PruneArgs;
        prunes.push(a);
        return {
          freed_bytes: wouldRemove * GB,
          removed_count: wouldRemove,
          removed_paths: [],
          failed_count: 0,
          dry_run: a.dryRun,
        };
      }
      default:
        return null;
    }
  });
});

const PROMPT = /Move 3 replays to\s+the Recycle Bin\?/;
const realPrunes = () => prunes.filter((p) => !p.dryRun);

describe("StorageSettingsTab — cleanup policy", () => {
  it("is off until the user turns it on", () => {
    render(<StorageSettingsTab />);
    expect(screen.getByText("Off")).toBeInTheDocument();
    expect(screen.getByLabelText("Delete unkept replays after")).toHaveValue("0");
    expect(prunes).toEqual([]);
  });

  it("Cancel leaves the policy off, so the next launch deletes nothing", async () => {
    render(<StorageSettingsTab />);
    fireEvent.click(screen.getByLabelText("Increase"));
    await screen.findByText(PROMPT);
    // The declined value must not be what the startup prune reads.
    expect(localStorage.getItem(LS.capGb)).toBe("0");

    fireEvent.click(screen.getByText("Cancel"));
    expect(screen.queryByText(PROMPT)).not.toBeInTheDocument();
    expect(screen.getByText("Off")).toBeInTheDocument();
    expect(localStorage.getItem(LS.capGb)).toBe("0");
    expect(realPrunes()).toEqual([]);
  });

  it("Delete applies the policy and runs it", async () => {
    render(<StorageSettingsTab />);
    fireEvent.click(screen.getByLabelText("Increase"));
    await screen.findByText(PROMPT);
    fireEvent.click(screen.getByText("Move to Recycle Bin"));

    await waitFor(() => expect(localStorage.getItem(LS.capGb)).toBe("50"));
    expect(realPrunes()).toEqual([{ capBytes: 50 * GB, unkeptMaxDays: null, dryRun: false }]);
    expect(screen.queryByText(PROMPT)).not.toBeInTheDocument();
  });

  it("a policy that deletes nothing takes effect without a prompt", async () => {
    wouldRemove = 0;
    render(<StorageSettingsTab />);
    fireEvent.change(screen.getByLabelText("Delete unkept replays after"), {
      target: { value: "30" },
    });
    await waitFor(() => expect(localStorage.getItem(LS.unkeptDays)).toBe("30"));
    expect(screen.queryByText(PROMPT)).not.toBeInTheDocument();
    expect(realPrunes()).toEqual([]);
  });

  it("a declined age limit is not persisted either", async () => {
    render(<StorageSettingsTab />);
    fireEvent.change(screen.getByLabelText("Delete unkept replays after"), {
      target: { value: "7" },
    });
    await screen.findByText(PROMPT);
    fireEvent.click(screen.getByText("Cancel"));
    expect(localStorage.getItem(LS.unkeptDays)).toBe("0");
    expect(screen.getByLabelText("Delete unkept replays after")).toHaveValue("0");
  });
});
