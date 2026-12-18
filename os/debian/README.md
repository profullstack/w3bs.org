# W3BS OS 1.2 on Debian 13 "trixie"

W3BS OS moves from Alpine to Debian 13 (current stable, LTS after that), with systemd and
without what Ubuntu servers add (no snap, no cloud-init). Versions are semver: 1.2.0, 1.2.1, ...
CI (`.github/workflows/os-debian.yml`) builds, tests and publishes `os-v1.2.<n>` on every merge.

## Live installer ISO (this directory)

    os/debian/build.sh 1.2.2        # -> os/debian/out/w3bs-os-1.2.2-amd64.iso (live-build, privileged container)

- amd64 hybrid ISO, BIOS (isolinux) + UEFI (grub), boot menu auto-boots after 5 s
- systemd-networkd on every wired card: DHCPv4 + IPv6 RA/DHCPv6, DNS through systemd-resolved
  (libnss-resolve: names resolve even though live-boot rewrites /etc/resolv.conf)
- Wi-Fi (1.2.11): iwd plus firmware for the common cards (Intel, Realtek, Atheros/Qualcomm,
  Broadcom, MediaTek). `w3bs-live-wifi.service` (`w3bs-wifi auto`) joins the strongest **open
  (public) network** in range by itself, cable or no cable (1.2.12: Wi-Fi is on from the start,
  the radio is unblocked), and checks that the Debian mirror really answers through it (a sign-in
  page does not count: that network is left and the next one tried). The first screen always
  says where Wi-Fi stands (`w3bs-wifi summary`: connected, looking, switched off by the laptop's
  key, or a card with no driver), and the second screen of both installers is where a network is
  switched or its password typed. `w3bs-wifi doctor` prints the card, driver, firmware errors,
  radio switch, networks in range and the joiner's log. Off: `w3bs.wifi=off`, or `--no-wifi`
- Graphics firmware (1.2.16): the installed system gets the firmware its display adapter loads
  (`firmware-amd-graphics`, `firmware-intel-graphics`, `firmware-nvidia-graphics`, by PCI
  vendor) and the CPU's microcode. Without it amdgpu never starts, the screen stays on the boot
  framebuffer (simpledrm) and the desktop is drawn on the CPU: it looks like a virtual machine.
  On a system installed before 1.2.16:
  `sudo apt install firmware-amd-graphics firmware-intel-graphics`, then reboot
- SSH on by default: random one-time root password (w3bs-live-ssh.service), shown on tty1 with
  `ssh root@<address>`; tty1 and ttyS0 log root in on the machine's own consoles
- tty1 asks how to install: **1 graphical** (default when there is a display adapter), 2 text,
  3 shell

## Installers

`w3bs-os-install` (text, also every flag for unattended installs: `--help`) does the install;
`w3bs-os-install-gui` is a GTK 4 front end (`/usr/share/w3bs-os/installer-gui.py`) run full
screen under cage with software rendering (wlroots pixman, GSK cairo), so it works on any
display a kernel driver drives, VMs included. Every GUI choice becomes an installer flag, so the
two installs are the same install. GUI pages: install type (desktop or server), region (XKB
layout + variant, time zone, computer name, web domain), network (automatic, or static IPv4 /
IPv6 / DNS on a chosen card; with a Wi-Fi card, the network in use and a list to join another,
password asked for the secured ones), accounts (root password first, then the user), disk + encryption,
review with an "I understand" check, progress with the live log, done (ejects the DVD, reboots).

What an install gets: GPT (bios_grub + EFI + /boot + root), LUKS2 by default, debootstrap
trixie, GRUB BIOS + UEFI (first in BootOrder, plus the removable path), locale, keyboard,
timezone, hostname/domain, root then users (sudo, zsh), systemd-networkd or the static address,
the W3BS landing page, curl wget git, w3bs CLI, mise (node, bun, pnpm), readm3, and cli-tools
root-ubuntu.sh at first boot (nginx pages, firewall, oh-my-zsh, tmux).

**Wi-Fi in the installers.** Both use `w3bs-wifi` (iwd over D-Bus: `list`, `connect SSID
[--passphrase-file F]`, `status`, `disconnect`, `auto`). The text installer waits for the open
network the live system joins, then offers a numbered list (password asked for secured ones)
before it falls back to the static-address question; unattended: `--wifi SSID
[--wifi-passphrase-file FILE]`, `--no-wifi`. A machine with a Wi-Fi card gets iwd, its card's
firmware package, a Wi-Fi DHCP profile (wired stays first) and the networks the install used
(`/var/lib/iwd`), so it is online at first boot; `iwctl` joins others later. The installed
system does not join open networks it was never on.

## Desktop

`--desktop hyprland` (the default with a display adapter) installs **W3BS DE** (`de/` in this
repo, w3bs.org/de) on Hyprland 0.55 from trixie-backports, in one apt transaction with the rest
(backports preferred: Hyprland needs backports' PipeWire and libxkbcommon). The ISO carries the
DE from the same commit (`build.sh` copies `de/`); the installer sets it up in each user's home
(`~/.local/share/w3bs-de`, `w3bs-de update` later) and seeds `~/.config/w3bs-de/hypr/user.lua`
with the chosen keyboard. greetd + tuigreet on tty1 run `w3bs-hyprland`, which starts
`w3bs-de session` and handles VMs (scale 1, software cursors via a per-login `session.lua`),
a llvmpipe retry, and a Sway (pixman) fallback with the same keys. Firefox ESR and TronBrowser
come with it, and the **Agentic Desktop Layer** (`w3bs-desktop`, glibc build in /usr/local/bin):
`w3bs-de autostart` starts its broker and tray, and agent access stays OFF until the user turns it
on.

**Virtual machines (1.2.10).** `qemu-guest-agent` is in the base system: in a QEMU/KVM guest whose host
offers the agent channel (hqvm does for every VM) the host can read and set the desktop's clipboard,
so copy and paste work between the hqvm console and the machine you sit at. The service does not
start on real hardware.

**Login and fleet screen (1.2.7).** At boot greetd's `initial_session` logs the first user in on
its own with `W3BS_LOCK_AT_START=1`: `w3bs-hyprland` runs hyprlock as soon as Hyprland is up, so
the console shows a lock screen, never an open desktop (`--no-autologin` keeps the tuigreet
greeter). Every Hyprland session also runs wayvnc on `$XDG_RUNTIME_DIR/w3bs-vnc.sock` (0700, no TCP
port; restarted when it exits, which it does when the lock screen goes away). `w3bs fleet screen on
--control --vnc unix:/run/user/<uid>/w3bs-vnc.sock` relays it to w3bs.org/fleet, where the owner
sees the lock screen and can type the password. `--fleet-token fj_...` does that join at first boot
(`w3bs-fleet-join.service`, lingering user service of the first user).

## Tests

`test/dtest.py` boots the ISO in QEMU (KVM when available) and checks the live system, an
install, and the installed system (login, sudo, tools, user units; for a desktop: Hyprland,
Waybar, config errors, the Agentic Desktop Layer broker + tray, agent access off). CI runs five:
UEFI server, BIOS `--encrypt`, UEFI `--wifi` (simulated radios, mac80211_hwsim + hostapd: the open
network is joined by itself, a wrong password is refused, `--wifi` joins the secured one, the
installed system keeps both), UEFI `--desktop`, and UEFI `--gui` (the graphical installer clicks
through by itself via its test hooks, then the desktop checks run on the result).
