# Handoff: W3BS OS installer on farley (HP Envy), 2026-12-17

## Done
- ISO 1.2.11 (PR #370) and 1.2.12 (PR #371) released: Wi-Fi in the live ISO and both installers.
  Anthony confirmed Wi-Fi is detected and works on farley with 1.2.12.
- House rule "new projects: Tavi on all ten targets, deployed on c0mpute" written to the manifesto,
  profullstack.com/stack, the stack-requirements skill, CLAUDE.md and memory (all live).

## Blockers
- farley's install failed: "Failed to format drive", after about 2 hours. I have no log
  (/var/log/w3bs-os-install.log lives in RAM on the live system) and do not know the disk type.
- Usage limit reached while starting the fix.

## Next steps (branch `os-disk-step`, worktree .claude/worktrees/os-wifi-first-screen)
File: os/debian/config/includes.chroot/usr/local/sbin/w3bs-os-install, section "partition, format".
1. Before wipefs/sfdisk, release the target disk: swapoff every swap on it, umount everything mounted
   from it, `cryptsetup close` any dm-crypt on it (a failed earlier attempt leaves w3bs-root open),
   `vgchange -an` for LVM on it, `mdadm --stop` arrays. A retry after a failed install must work.
2. Replace `sleep 1` after sfdisk with a wait (up to 20 s) for the partition nodes to exist
   (partprobe, udevadm settle, blockdev --rereadpt), then mkfs.
3. `fail()` must print the last ~12 lines of the log on screen, and the GUI done page must show
   them, so "cannot format X" comes with the tool's real error.
4. Log `lsblk` and the disk's size/model/rotational before partitioning.
5. Verify with `gh workflow run os-debian.yml --ref os-disk-step -f publish=false` (do not build on
   dev2), then PR, merge, wait for os-v1.2.13, check w3bs.org/os. Cancel the branch run before
   merging: it shares the concurrency group with the release run.
6. Ask Anthony for the on-screen error text from 1.2.13 if it fails again.
