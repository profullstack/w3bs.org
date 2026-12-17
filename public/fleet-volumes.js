// Attached volumes on w3bs.org/fleet: the pure part (what each line says), kept apart from
// fleet.js so it can be tested without a browser. fleet.js turns each row into DOM with
// textContent, so nothing here is ever parsed as markup.
export const LARGE_VOLUME_BYTES = 100 * 1024 ** 3;

// 1024-based with the short unit names the rest of the page uses: "3.6 TB", "120 GB".
export const bytes = (n) => {
  if (!Number.isFinite(n) || n < 0) return '?';
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB'];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  return `${n.toFixed(n < 10 && i ? 1 : 0)} ${units[i]}`;
};

// What a clean freed, one row per filesystem: the root, the home and every attached volume
// (`applied.volumes`, from diskpush 0.19; an older diskpush sends none and the page shows
// the total only). A filesystem that is not an attached volume and freed nothing is left out.
export function cleanVolumeRows(applied) {
  const list = Array.isArray(applied?.volumes) ? applied.volumes : [];
  const num = (n) => (Number.isFinite(n) && n >= 0 ? n : null);
  return list
    .filter((v) => v && typeof v.mount === 'string' && v.mount.startsWith('/'))
    .map((v) => ({
      mount: v.mount.slice(0, 256),
      attached: v.attached === true,
      freed: num(v.freedBytes) ?? 0,
      before: num(v.beforeAvailBytes),
      after: num(v.afterAvailBytes),
      items: num(v.items) ?? 0,
    }))
    .filter((v) => v.attached || v.freed > 0)
    .slice(0, 20)
    .map((v) => ({
      ...v,
      text: `${v.mount}${v.attached ? ' (attached volume)' : ''}: freed ${bytes(v.freed)} in ${v.items} item${v.items === 1 ? '' : 's'}; free space ${bytes(v.before ?? NaN)} → ${bytes(v.after ?? NaN)}`,
    }));
}

// The attached volume a report item is on, or null for the usual filesystems (and for a
// report from a diskpush that does not say).
export function itemVolume(report, item) {
  const mounts = Array.isArray(report?.attachedVolumes)
    ? report.attachedVolumes.map((v) => v?.mount).filter((m) => typeof m === 'string')
    : [];
  return typeof item?.volume === 'string' && mounts.includes(item.volume) ? item.volume : null;
}

// One line per attached volume of a report: free space, and what is never touched on it.
export function reportVolumeLines(report) {
  const list = Array.isArray(report?.attachedVolumes) ? report.attachedVolumes : [];
  return list
    .filter((v) => v && typeof v.mount === 'string' && v.mount.startsWith('/'))
    .slice(0, 16)
    .map((v) => {
      const kept = (Array.isArray(v.kept) ? v.kept : [])
        .filter((k) => k && typeof k.path === 'string')
        .slice(0, 64)
        .map((k) => k.path.slice(v.mount.length + 1) || k.path);
      return `Attached volume ${v.mount.slice(0, 256)}: ${bytes(v.availBytes)} free of ${bytes(v.sizeBytes)}, cleaned too.${kept.length ? ` Never touched there: ${kept.join(', ')}.` : ''}`;
    });
}

// One row per attached volume of a machine, in mount order. `machine.volumes` is what the
// API lists; `info.volumes` is the same data on a server from before it did. Entries that
// are not a mount point with a size are left out rather than shown half empty.
export function volumeRows(machine) {
  const list = Array.isArray(machine?.volumes)
    ? machine.volumes
    : Array.isArray(machine?.info?.volumes)
      ? machine.info.volumes
      : [];
  return list
    .filter(
      (v) =>
        v &&
        typeof v.mount === 'string' &&
        v.mount &&
        Number.isFinite(v.total) &&
        v.total > 0 &&
        Number.isFinite(v.available) &&
        v.available >= 0,
    )
    .map((v) => {
      const available = Math.min(v.available, v.total);
      const large = v.total >= LARGE_VOLUME_BYTES;
      const fs = typeof v.fs === 'string' && v.fs ? v.fs : null;
      const device = typeof v.device === 'string' && v.device ? v.device : null;
      return {
        mount: v.mount,
        device,
        fs,
        total: v.total,
        available,
        used_pct: Math.round(((v.total - available) / v.total) * 100),
        large,
        size: bytes(v.total),
        free: bytes(available),
        detail: `${bytes(available)} free of ${bytes(v.total)}${fs ? ` · ${fs}` : ''}`,
        title: [v.mount, device, fs, large ? 'large volume (100 GB or more)' : null]
          .filter(Boolean)
          .join(' · '),
      };
    })
    .sort((a, b) => (a.mount < b.mount ? -1 : a.mount > b.mount ? 1 : 0));
}
