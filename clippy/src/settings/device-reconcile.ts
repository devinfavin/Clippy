/** A device as Windows reports it now. */
export type DeviceRef = { id: string; name: string };

export type Reconciled = {
  /** Selection after migrations, original order preserved. */
  selected: string[];
  /** Custom track labels, carried over to migrated IDs. */
  customNames: Record<string, string>;
  /** Windows device name per selected ID (the whole map, updated). */
  osNames: Record<string, string>;
  /** Selected IDs still not connected — the UI lists these for removal. */
  missing: string[];
  /** Whether anything above differs from the input. */
  changed: boolean;
};

/**
 * Reconcile saved device selections with the devices Windows reports now.
 *
 * Endpoint IDs aren't stable: reinstalling SteelSeries GG recreated every
 * Sonar virtual device under a new ID, and the old IDs stayed selected —
 * invisible in the list (which only shows connected devices) and failing on
 * every worker start. So:
 *  - each connected selection's Windows name is recorded, so a later ID
 *    change can be recovered (here, and by the worker at replay start);
 *  - a selection whose ID vanished but whose recorded name matches exactly
 *    one connected device moves to that device, keeping its custom label;
 *  - if that device is already selected under its new ID, the stale entry is
 *    dropped rather than recording the device twice;
 *  - anything else stays selected and is reported as missing.
 *
 * Same rules as `resolve_saved_devices` on the Rust side.
 */
export function reconcileDevices(
  selected: string[],
  present: DeviceRef[],
  customNames: Record<string, string>,
  osNames: Record<string, string>,
): Reconciled {
  const presentIds = new Set(present.map((d) => d.id));
  const nextCustom = { ...customNames };
  const nextOs = { ...osNames };
  // Exact ID matches claim their devices before any remap.
  const taken = new Set(selected.filter((id) => presentIds.has(id)));
  const nextSelected: string[] = [];
  const missing: string[] = [];
  let changed = false;

  for (const id of selected) {
    if (presentIds.has(id)) {
      const name = present.find((d) => d.id === id)!.name;
      if (nextOs[id] !== name) {
        nextOs[id] = name;
        changed = true;
      }
      nextSelected.push(id);
      continue;
    }
    const name = osNames[id];
    const matches = name ? present.filter((d) => d.name === name) : [];
    if (matches.length !== 1) {
      nextSelected.push(id);
      missing.push(id);
      continue;
    }
    const to = matches[0].id;
    changed = true;
    if (!taken.has(to)) {
      taken.add(to);
      nextSelected.push(to);
      nextOs[to] = name;
      if (nextCustom[id] && !nextCustom[to]) nextCustom[to] = nextCustom[id];
    }
    // Migrated or a duplicate either way: the old ID is gone for good.
    delete nextOs[id];
    delete nextCustom[id];
  }

  return { selected: nextSelected, customNames: nextCustom, osNames: nextOs, missing, changed };
}
