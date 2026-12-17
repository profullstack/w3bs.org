//! Attached volumes for the fleet agent's report: the extra disks a machine has mounted
//! next to its root filesystem (a block volume at /mnt/vdb, a second drive, a USB disk).
//!
//! A volume is a real filesystem on a block device that is not the root filesystem's
//! device and not a system mount. Linux reads `/proc/self/mounts`; macOS asks
//! `getmntinfo` for what is mounted under /Volumes. Sizes come from statvfs. Nothing here
//! shells out or needs root. The list is capped and every string is bounded: the server
//! treats the report as untrusted anyway.

use serde_json::{Value, json};

/// Smaller filesystems (an EFI partition, a recovery image) are not worth a line.
pub const MIN_BYTES: u64 = 10 * 1024 * 1024 * 1024;
pub const MAX_VOLUMES: usize = 16;
const MAX_MOUNT: usize = 256;
const MAX_DEVICE: usize = 128;
const MAX_FS: usize = 32;

#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub device: String,
    pub mount: String,
    pub fs: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Volume {
    pub mount: String,
    pub device: String,
    pub fs: String,
    pub total: u64,
    pub available: u64,
}

impl Volume {
    pub fn to_json(&self) -> Value {
        json!({ "mount": self.mount, "device": self.device, "fs": self.fs, "total": self.total, "available": self.available })
    }
}

/// The kernel writes space, tab, newline and backslash in a mount line as `\040`, `\011`,
/// `\012` and `\134`.
fn unescape(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let n = (b[i + 1] - b'0') as u32 * 64 + (b[i + 2] - b'0') as u32 * 8 + (b[i + 3] - b'0') as u32;
            if n <= 255 {
                out.push(n as u8);
                i += 4;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `/proc/self/mounts` (or /proc/mounts, /etc/mtab): `device mountpoint fstype options 0 0`.
/// Lines that do not have those three fields are skipped.
pub fn parse_mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let mut it = line.split_ascii_whitespace();
            let (device, mount, fs) = (it.next()?, it.next()?, it.next()?);
            Some(Mount { device: unescape(device), mount: unescape(mount), fs: fs.to_owned() })
        })
        .collect()
}

/// Mount points that belong to the system, never to a person's data.
fn system_mount(path: &str) -> bool {
    const EXACT: [&str; 6] = ["/", "/efi", "/run", "/sys", "/proc", "/dev"];
    const UNDER: [&str; 7] = ["/boot", "/snap/", "/var/lib/docker/", "/run/", "/sys/", "/proc/", "/dev/"];
    EXACT.contains(&path) || UNDER.iter().any(|p| path.starts_with(p)) || path.starts_with("/efi/")
}

/// Filesystems with no disk of their own behind them (also caught by the device test;
/// listed so a pseudo filesystem that names a /dev path still stays out).
fn pseudo_fs(fs: &str) -> bool {
    const PSEUDO: [&str; 22] = [
        "tmpfs", "devtmpfs", "overlay", "squashfs", "efivarfs", "proc", "sysfs", "devpts", "cgroup", "cgroup2", "ramfs", "autofs", "debugfs", "tracefs",
        "securityfs", "pstore", "bpf", "configfs", "fusectl", "mqueue", "hugetlbfs", "iso9660",
    ];
    PSEUDO.contains(&fs) || fs.starts_with("nfs") || fs.starts_with("fuse.") || matches!(fs, "cifs" | "smbfs" | "9p" | "ceph" | "afs" | "nsfs" | "binfmt_misc")
}

/// A disk, partition or mapped device; loop devices (snaps, images) and RAM disks are not.
fn block_device(device: &str) -> bool {
    let Some(name) = device.strip_prefix("/dev/") else { return false };
    !(name.is_empty() || name.starts_with("loop") || name.starts_with("ram") || name.starts_with("zram") || name.starts_with("sr") || name.starts_with("fd"))
}

fn fits(m: &Mount) -> bool {
    !m.mount.is_empty()
        && m.mount.starts_with('/')
        && m.mount.len() <= MAX_MOUNT
        && m.device.len() <= MAX_DEVICE
        && m.fs.len() <= MAX_FS
        && !m.mount.chars().chain(m.device.chars()).chain(m.fs.chars()).any(char::is_control)
}

/// The volumes among `mounts`. `size` gives (total, available) bytes for a mount point, or
/// None when it should not count (it could not be read, or it is on the root filesystem).
/// The same device mounted twice is one volume, at its shortest mount point. Sorted by mount
/// point; at most MAX_VOLUMES.
pub fn pick(mounts: &[Mount], size: impl Fn(&str) -> Option<(u64, u64)>) -> Vec<Volume> {
    // Later lines shadow earlier ones, so the last `/` is the root in use.
    let root = mounts.iter().rev().find(|m| m.mount == "/").map(|m| m.device.as_str());
    let mut out: Vec<Volume> = Vec::new();
    for m in mounts {
        if system_mount(&m.mount) || pseudo_fs(&m.fs) || !block_device(&m.device) || Some(m.device.as_str()) == root || !fits(m) {
            continue;
        }
        let Some((total, available)) = size(&m.mount) else { continue };
        if total < MIN_BYTES {
            continue;
        }
        let v = Volume { mount: m.mount.clone(), device: m.device.clone(), fs: m.fs.clone(), total, available: available.min(total) };
        match out.iter_mut().find(|o| o.device == v.device) {
            Some(seen) => {
                if (v.mount.len(), &v.mount) < (seen.mount.len(), &seen.mount) {
                    *seen = v;
                }
            }
            None => out.push(v),
        }
    }
    out.sort_by(|a, b| a.mount.cmp(&b.mount));
    out.truncate(MAX_VOLUMES);
    out
}

/// (total, available) of the filesystem at a directory mount point, unless it is the root
/// filesystem seen through another path (a bind mount, a btrfs subvolume).
#[cfg(unix)]
fn size_of(mount: &str) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(mount).ok()?;
    // A container's /etc/hosts is a file bind-mounted from the host's disk: not a volume.
    if !meta.is_dir() || std::fs::metadata("/").is_ok_and(|root| root.dev() == meta.dev()) {
        return None;
    }
    crate::fleet::disk(mount)
}
#[cfg(not(unix))]
fn size_of(_: &str) -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn mounts() -> Vec<Mount> {
    std::fs::read_to_string("/proc/self/mounts").map(|s| parse_mounts(&s)).unwrap_or_default()
}

/// macOS: what is mounted under /Volumes (external and extra disks; the system volume is
/// mounted at / and only linked from there).
#[cfg(target_os = "macos")]
fn mounts() -> Vec<Mount> {
    fn text(raw: &[libc::c_char]) -> String {
        let bytes: Vec<u8> = raw.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }
    let mut list: *mut libc::statfs = std::ptr::null_mut();
    // SAFETY: getmntinfo points `list` at a buffer it owns, holding `n` entries.
    let n = unsafe { libc::getmntinfo(&mut list, libc::MNT_NOWAIT) };
    if n <= 0 || list.is_null() {
        return Vec::new();
    }
    // SAFETY: as above; the buffer stays valid until the next getmntinfo call on this thread,
    // and it is copied out before returning.
    let entries = unsafe { std::slice::from_raw_parts(list, n as usize) };
    entries
        .iter()
        .map(|e| Mount { device: text(&e.f_mntfromname), mount: text(&e.f_mntonname), fs: text(&e.f_fstypename) })
        .filter(|m| m.mount.starts_with("/Volumes/"))
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn mounts() -> Vec<Mount> {
    Vec::new()
}

/// This machine's attached volumes, for the agent's report.
pub fn collect() -> Vec<Volume> {
    pick(&mounts(), size_of)
}

/// "3.6 TB", "120 GB": 1024-based with the short unit names the fleet page uses.
pub fn human(bytes: f64) -> String {
    const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];
    if !bytes.is_finite() || bytes < 0.0 {
        return "?".into();
    }
    let (mut n, mut i) = (bytes, 0);
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if n < 10.0 && i > 0 { format!("{n:.1} {}", UNITS[i]) } else { format!("{n:.0} {}", UNITS[i]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    // A Vienna storage box: LVM root, a 3.7 TB block volume at /mnt/vdb that Docker also
    // bind-mounts, snaps on loop devices, containers on overlay.
    const MOUNTS: &str = "\
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
udev /dev devtmpfs rw,nosuid,relatime,size=8104384k,nr_inodes=2026096,mode=755,inode64 0 0
devpts /dev/pts devpts rw,nosuid,noexec,relatime,gid=5,mode=620,ptmxmode=000 0 0
tmpfs /run tmpfs rw,nosuid,nodev,noexec,relatime,size=1629816k,mode=755,inode64 0 0
/dev/vda1 / ext4 rw,relatime,discard,errors=remount-ro 0 0
tmpfs /dev/shm tmpfs rw,nosuid,nodev,inode64 0 0
efivarfs /sys/firmware/efi/efivars efivarfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/loop0 /snap/core22/2292 squashfs ro,nodev,relatime,errors=continue 0 0
/dev/loop1 /snap/snapd/25935 squashfs ro,nodev,relatime,errors=continue 0 0
/dev/vda16 /boot ext4 rw,relatime 0 0
/dev/vda15 /boot/efi vfat rw,relatime,fmask=0077,dmask=0077 0 0
/dev/vdb /var/lib/c0mpute/storage ext4 rw,relatime 0 0
/dev/vdb /mnt/vdb ext4 rw,relatime 0 0
/dev/vdc1 /mnt/My\\040Backups xfs rw,relatime 0 0
/dev/vdd1 /mnt/small ext4 rw,relatime 0 0
/dev/vda1 /mnt/rootbind ext4 rw,relatime 0 0
/dev/vde /var/lib/docker/volumes/pg/_data ext4 rw,relatime 0 0
overlay /var/lib/docker/overlay2/3f1c/merged overlay rw,relatime,lowerdir=/var/lib/docker/overlay2/l/A,upperdir=/x,workdir=/y 0 0
nsfs /run/docker/netns/5b1e nsfs rw 0 0
tmpfs /run/user/1000 tmpfs rw,nosuid,nodev,relatime,size=1629812k,mode=700,uid=1000 0 0
10.0.0.5:/export /mnt/nfs nfs4 rw,relatime 0 0
/dev/loop7 /mnt/image ext4 rw,relatime 0 0
/dev/fuse /run/user/1000/doc fuse rw,nosuid,nodev,relatime,user_id=1000,group_id=1000 0 0
garbage line
";

    fn sizes(mount: &str) -> Option<(u64, u64)> {
        match mount {
            "/mnt/vdb" | "/var/lib/c0mpute/storage" => Some((3_700 * GIB, 3_100 * GIB)),
            "/mnt/My Backups" => Some((500 * GIB, 20 * GIB)),
            "/mnt/small" => Some((5 * GIB, 4 * GIB)),
            "/mnt/unreadable" => None,
            _ => Some((900 * GIB, 100 * GIB)),
        }
    }

    #[test]
    fn parses_mount_lines_and_escapes() {
        let all = parse_mounts(MOUNTS);
        assert_eq!(all.len(), 24, "the line without three fields is skipped");
        assert_eq!(all[5], Mount { device: "/dev/vda1".into(), mount: "/".into(), fs: "ext4".into() });
        assert!(all.iter().any(|m| m.mount == "/mnt/My Backups"));
        assert_eq!(unescape("a\\040b\\011c\\134d\\012"), "a b\tc\\d\n");
        assert_eq!(unescape("plain\\"), "plain\\");
        assert_eq!(unescape("\\04"), "\\04");
        assert!(parse_mounts("").is_empty());
    }

    #[test]
    fn picks_only_attached_volumes() {
        let got = pick(&parse_mounts(MOUNTS), sizes);
        let names: Vec<&str> = got.iter().map(|v| v.mount.as_str()).collect();
        // No root, /boot, snaps (loop), overlay, tmpfs, nfs, docker internals, the root
        // device mounted elsewhere, a loop image or the 5 GiB disk. /dev/vdb appears once.
        assert_eq!(names, ["/mnt/My Backups", "/mnt/vdb"]);
        assert_eq!(got[1], Volume { mount: "/mnt/vdb".into(), device: "/dev/vdb".into(), fs: "ext4".into(), total: 3_700 * GIB, available: 3_100 * GIB });
        assert_eq!(got[0].to_json(), json!({ "mount": "/mnt/My Backups", "device": "/dev/vdc1", "fs": "xfs", "total": 500 * GIB, "available": 20 * GIB }));
    }

    #[test]
    fn duplicate_device_keeps_the_shortest_mount_point_in_either_order() {
        let a = parse_mounts("/dev/sda1 / ext4 rw 0 0\n/dev/vdb /mnt/vdb ext4 rw 0 0\n/dev/vdb /srv/long/path ext4 rw 0 0\n/dev/vdb /data ext4 rw 0 0\n");
        assert_eq!(pick(&a, sizes).iter().map(|v| v.mount.as_str()).collect::<Vec<_>>(), ["/data"]);
        // Same length: the first in name order, whatever the mount order.
        let b = parse_mounts("/dev/vdb /mnt/b ext4 rw 0 0\n/dev/vdb /mnt/a ext4 rw 0 0\n");
        assert_eq!(pick(&b, sizes)[0].mount, "/mnt/a");
    }

    #[test]
    fn skips_unreadable_small_and_odd_entries_and_caps_the_list() {
        let m = |device: &str, mount: &str, fs: &str| Mount { device: device.into(), mount: mount.into(), fs: fs.into() };
        let long = format!("/mnt/{}", "x".repeat(300));
        let odd = vec![
            m("/dev/sdb1", "/mnt/unreadable", "ext4"),
            m("/dev/sdc1", "/mnt/small", "ext4"),
            m("/dev/sdd1", &long, "ext4"),
            m("/dev/sde1", "relative", "ext4"),
            m("/dev/sdf1", "/mnt/ctl\u{7}", "ext4"),
            m("tank/data", "/tank", "zfs"),
            m("/dev/sr0", "/media/cdrom", "udf"),
            m("/dev/zram0", "/mnt/z", "ext4"),
            m("/dev/sdg1", "/boot2", "ext4"),
            m("/dev/sdh1", "/efi", "vfat"),
            m("/dev/sdi1", "/snap/x/1", "ext4"),
        ];
        assert!(pick(&odd, sizes).is_empty());
        // available never exceeds total.
        let capped = pick(&[m("/dev/sdb1", "/data", "ext4")], |_| Some((20 * GIB, 30 * GIB)));
        assert_eq!(capped[0].available, 20 * GIB);
        let many: Vec<Mount> = (0..40).map(|i| m(&format!("/dev/sd{i}"), &format!("/mnt/d{i:02}"), "ext4")).collect();
        let got = pick(&many, sizes);
        assert_eq!(got.len(), MAX_VOLUMES);
        assert_eq!(got[0].mount, "/mnt/d00");
        // No `/` line at all (odd container): nothing is treated as the root device.
        assert_eq!(pick(&[m("/dev/sdb1", "/data", "ext4")], sizes).len(), 1);
    }

    #[test]
    fn collect_runs_here_and_reports_sane_volumes() {
        for v in collect() {
            assert!(v.mount.starts_with('/') && v.mount != "/");
            assert!(v.total >= MIN_BYTES && v.available <= v.total);
        }
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(0.0), "0 B");
        assert_eq!(human(1536.0), "1.5 KB");
        assert_eq!(human((100 * GIB) as f64), "100 GB");
        assert_eq!(human(3.7 * 1024.0 * GIB as f64), "3.7 TB");
        assert_eq!(human(f64::NAN), "?");
    }
}
