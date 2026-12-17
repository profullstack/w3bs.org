#!/usr/bin/env python3
"""QEMU test for the W3BS OS 1.2 (Debian) ISO: live boot (network, DNS, SSH password), an
unattended install, then the installed system (login, sudo, tools, no failed user units).

  dtest.py --iso X --disk D.qcow2 --firmware uefi|bios [--encrypt] --out DIR
Uses os/iso/test/vmtest.py's VM class (KVM when available). Exits non-zero on any failure.
"""
import argparse, os, re, sys, time
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "..", "iso", "test"))
from vmtest import VM, log  # noqa: E402

p = argparse.ArgumentParser()
p.add_argument("--iso", required=True); p.add_argument("--disk", required=True)
p.add_argument("--firmware", default="uefi"); p.add_argument("--encrypt", action="store_true")
p.add_argument("--desktop", action="store_true", help="install the Hyprland desktop and log in at the greeter")
p.add_argument("--gui", action="store_true", help="install through the graphical installer (implies --desktop)")
p.add_argument("--cidata", action="store_true", help="a VPS without DHCP: the static address comes on a cloud-init NoCloud CD")
p.add_argument("--wifi", action="store_true", help="simulated Wi-Fi (mac80211_hwsim + hostapd): an open network is joined by itself, one with a password by name")
p.add_argument("--out", default="out"); p.add_argument("--timeout", type=int, default=3000)
a = p.parse_args()
if a.gui:
    a.desktop = True
os.makedirs(a.out, exist_ok=True)
fails = []

def check(name, ok, detail=""):
    log(f"{name}: {'PASS' if ok else 'FAIL'} {detail.strip()[-200:]}")
    if not ok:
        fails.append(name)

# --cidata: like Luxvps and other Proxmox hosts, the address is only on a "cidata" CD (network-config
# v1, matched by MAC). QEMU's user network still offers DHCP (.15): the checks want the seed's .77.
extra, CIDATA_IP = [], "10.0.2.77"
if a.cidata:
    import subprocess
    seed = os.path.join(a.out, "seed"); os.makedirs(seed, exist_ok=True)
    open(os.path.join(seed, "meta-data"), "w").write("instance-id: dtest\n")
    open(os.path.join(seed, "user-data"), "w").write("#cloud-config\n")
    open(os.path.join(seed, "network-config"), "w").write(
        "version: 1\nconfig:\n  - type: physical\n    name: eth0\n    mac_address: '52:54:00:12:34:56'\n    subnets:\n"
        f"    - type: static\n      address: '{CIDATA_IP}'\n      netmask: '255.255.255.0'\n      gateway: '10.0.2.2'\n"
        "  - type: nameserver\n    address:\n    - '10.0.2.3'\n")
    subprocess.check_call(["genisoimage", "-quiet", "-output", os.path.join(a.out, "seed.iso"), "-volid", "cidata", "-joliet", "-rock",
                           os.path.join(seed, "meta-data"), os.path.join(seed, "user-data"), os.path.join(seed, "network-config")])
    extra = ["-drive", f"file={os.path.join(a.out, 'seed.iso')},media=cdrom,index=3"]

vm = VM(f"live-{a.firmware}", a.firmware, iso=a.iso, disks=[a.disk], mem=4096, outdir=a.out, extra=extra)
try:
    vm.expect(r"root@w3bs-os:~# |# ", 600); time.sleep(20)
    rc, o = vm.sh("cat /etc/w3bs-os-version; curl -s -o /dev/null -w 'MIRROR=%{http_code}\\n' http://deb.debian.org/debian/dists/trixie/Release; "
                  "systemctl is-active systemd-networkd ssh; cat /run/w3bs-live-ssh-password; "
                  "who | grep -c '^root *tty1' | sed 's/^/TTY1ROOT=/'", 120)
    check("live network + DNS", "MIRROR=200" in o, o)
    check("live tty1: root, the installer menu", "TTY1ROOT=1" in o, o)
    if a.cidata:
        _, n = vm.sh("ip -4 -br addr | grep -c ' 10.0.2.77/24' | sed 's/^/CIDATA_LIVE=/'; cat /run/w3bs-net.env", 60)
        check("live static network from the cloud-init seed", "CIDATA_LIVE=1" in n, n)
    _, n = vm.sh("systemctl is-enabled ifup@.service networking.service 2>&1 | grep -c masked | sed 's/^/IFUPDOWN_MASKED=/'; pgrep -c 'dhclient|dhcpcd' | sed 's/^/DHCPCLIENTS=/'", 60)
    check("live network is systemd-networkd only (no ifupdown DHCP client)", "IFUPDOWN_MASKED=2" in n and "DHCPCLIENTS=0" in n, n)
    # A .network file networkd (its own user) cannot read is skipped with one log line, and the card is "unmanaged".
    _, n = vm.sh("journalctl -b -u systemd-networkd --no-pager | grep -c 'Failed to open' | sed 's/^/NETWORKD_UNREADABLE=/'", 60)
    check("live networkd reads every .network file (modes)", "NETWORKD_UNREADABLE=0" in n, n)
    check("live ssh one-time password", re.search(r"\b[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}\b", o) is not None, o)
    vm.screenshot(os.path.join(a.out, f"live-{a.firmware}.png"))
    _, n = vm.sh("systemctl is-enabled iwd w3bs-live-wifi | tr '\\n' ' ' | sed 's/^/WIFI_UNITS=/'; echo; "
                 "ls /lib/firmware/iwlwifi-* /lib/firmware/rtw88/* /lib/firmware/ath10k/*/*/* 2>/dev/null | wc -l | sed 's/^/WIFI_FW=/'", 60)
    check("live Wi-Fi: iwd + the open-network service enabled, firmware on the ISO",
          "WIFI_UNITS=enabled enabled" in n and re.search(r"WIFI_FW=[1-9]\d\d", n) is not None, n)
    if a.wifi:
        # Three simulated radios: wlan0 an open access point, wlan1 one with a password (hostapd,
        # which iwd must leave alone), wlan2 the machine's own Wi-Fi card.
        vm.sh("mkdir -p /etc/systemd/system/iwd.service.d && printf '[Service]\\nExecStart=\\nExecStart=/usr/libexec/iwd -I wlan0,wlan1\\n' "
              "> /etc/systemd/system/iwd.service.d/test.conf && systemctl daemon-reload && systemctl stop iwd; "
              "modprobe mac80211_hwsim radios=3; sleep 3; systemctl start iwd; systemctl restart w3bs-live-wifi", 120)
        rc, o = vm.sh("apt-get update -qq >/dev/null 2>&1; DEBIAN_FRONTEND=noninteractive apt-get install -y -qq hostapd >/dev/null 2>&1; "
                      "systemctl stop hostapd 2>/dev/null; rfkill unblock all; "
                      "printf 'interface=wlan0\\ndriver=nl80211\\nssid=W3BS Open Test\\nhw_mode=g\\nchannel=1\\n' > /tmp/open.conf; "
                      "printf 'interface=wlan1\\ndriver=nl80211\\nssid=W3BS-Secure\\nhw_mode=g\\nchannel=6\\nwpa=2\\nwpa_key_mgmt=WPA-PSK\\nrsn_pairwise=CCMP\\nwpa_passphrase=w3bs-wifi-pass\\n' > /tmp/psk.conf; "
                      "hostapd -B /tmp/open.conf /tmp/psk.conf >/tmp/hostapd.log 2>&1; echo HOSTAPD=$?", 600)
        check("wifi rig: hostapd runs an open and a password network", "HOSTAPD=0" in o, o)
        # Wi-Fi is on from the start: the service itself (nobody runs a command) joins the open
        # network, with the cable in.
        _, o = vm.sh("for i in $(seq 1 60); do w3bs-wifi status | cut -f2 | grep -qx connected && break; sleep 2; done; "
                     "w3bs-wifi list | tr '\\t' '|' | sed 's/^/NET=/'; w3bs-wifi status | tr '\\t' '|' | sed 's/^/ST=/'; systemctl is-active w3bs-live-wifi | sed 's/^/SVC=/'; "
                     "sed 's/^/JOINED=/' /run/w3bs-wifi.auto; w3bs-wifi summary | sed 's/^/SUM=/'; w3bs-wifi doctor > /tmp/doc 2>&1; echo DOCTOR=$?; grep -c 'W3BS Open Test' /tmp/doc | sed 's/^/DOCNETS=/'", 300)
        check("wifi list: both networks, open and password told apart",
              re.search(r"NET=\d\|open\|[^|]*\|W3BS Open Test", o) is not None and re.search(r"NET=\d\|psk\|[^|]*\|W3BS-Secure", o) is not None, o)
        check("wifi: the service joins the open network by itself (cable in)",
              "SVC=active" in o and "ST=wlan2|connected|open|W3BS Open Test" in o and "JOINED=W3BS Open Test" in o, o)
        check("wifi: the first-screen line names the network", 'SUM=Wi-Fi: connected to "W3BS Open Test" (open network)' in o, o)
        check("wifi doctor runs and lists what the card sees", "DOCTOR=0" in o and re.search(r"DOCNETS=[1-9]", o) is not None, o)
        _, o = vm.sh("printf 'not-the-password\\n' > /tmp/wbad; printf 'w3bs-wifi-pass\\n' > /tmp/wpw; "
                     "w3bs-wifi connect W3BS-Secure --passphrase-file /tmp/wbad; echo BAD=$?; ls /var/lib/iwd | grep -c Secure | sed 's/^/BADKEPT=/'", 240)
        check("wifi: a wrong password fails and is not remembered", "BAD=1" in o and "BADKEPT=0" in o, o)
    if a.gui:

        # The real first screen on tty1: 1 = the graphical installer; it clicks through by itself
        # (W3BS_GUI_AUTOWALK, read by w3bs-os-install-gui) with the test password.
        env = "W3BS_GUI_AUTOWALK=7 W3BS_GUI_TEST_PASSWORD=w3bs-test-pass" + (" W3BS_GUI_TEST_PASSPHRASE=w3bs-luks-pass" if a.encrypt else " W3BS_GUI_TEST_NOENCRYPT=1")
        # The checks after the reboot read ttyS0: the test asks for that console like the text path does.
        vm.sh(f"printf 'export {env} W3BS_GUI_TEST_ARGS=\\x27--serial-console --domain ci.example.test\\x27\\n' > /run/w3bs-gui.env", 30)
        vm.sendkeys("1\n")
        rc, o = vm.sh("for i in $(seq 1 90); do pidof cage >/dev/null && break; sleep 2; done; echo GUI=$(pidof cage)", 240)
        check("graphical installer starts", re.search(r"GUI=\d", o) is not None, o)
        for n in range(1, 6):
            time.sleep(8); vm.screenshot(os.path.join(a.out, f"gui-{n}.png"))
        rc, o = vm.sh("for i in $(seq 1 400); do grep -q -E 'W3BS_GUI_INSTALLED|cage exited' /var/log/w3bs-os-install-gui.log && break; sleep 5; done; "
                      "grep -c W3BS_GUI_INSTALLED /var/log/w3bs-os-install-gui.log | sed 's/^/GUI_OK=/'; tail -3 /var/log/w3bs-os-install.log", a.timeout)
        time.sleep(3); vm.screenshot(os.path.join(a.out, "gui-done.png"))
        check("install", "GUI_OK=1" in o, o)
        if "GUI_OK=1" not in o:
            _, t = vm.sh("tail -40 /var/log/w3bs-os-install.log; tail -20 /var/log/w3bs-os-install-gui.log", 60); print(t)
    else:
        vm.sh("printf 'w3bs-test-pass\\n' > /tmp/pw; printf 'w3bs-luks-pass\\n' > /tmp/lk", 30)
        if a.encrypt:
            # A disk that is in use, like a machine that had an OS or an install that stopped
            # halfway: swap on, a mounted filesystem, an open LUKS volume. The installer must
            # let go of all three and install anyway.
            _, d = vm.sh("printf 'label: gpt\\nsize=1GiB\\nsize=1GiB\\nsize=4GiB\\n' | sfdisk -q /dev/vda; udevadm settle; sleep 2; "
                         "mkswap -q /dev/vda1 && swapon /dev/vda1; mkfs.ext4 -q -F /dev/vda2 && mkdir -p /mnt/old && mount /dev/vda2 /mnt/old; "
                         "printf 'old-pass' | cryptsetup luksFormat --batch-mode --key-file=- /dev/vda3 && printf 'old-pass' | cryptsetup open --key-file=- /dev/vda3 oldroot; "
                         "lsblk -o NAME,TYPE,MOUNTPOINTS /dev/vda | grep -c -E 'crypt|SWAP|/mnt/old' | sed 's/^/DIRTY=/'", 300)
            check("disk rig: swap on, a mount and an open LUKS volume on the target disk", "DIRTY=3" in d, d)
        flags = "--passphrase-file /tmp/lk" if a.encrypt else "--no-encrypt"
        flags += " --desktop hyprland" if a.desktop else " --server"
        if a.wifi:
            flags += " --wifi W3BS-Secure --wifi-passphrase-file /tmp/wpw"
        rc, o = vm.sh(f"w3bs-os-install --defaults --disk /dev/vda --yes --no-reboot --serial-console --password-file /tmp/pw "
                      f"--domain ci.example.test {flags} > /tmp/o 2>&1; echo RC=$?; grep -E 'warning|FAILED|installed on' /tmp/o", a.timeout)
        # The console echoes the command (which itself says 'warning'): count the installer's lines only.
        check("install", re.search(r"RC=0\b", o) is not None and re.search(r"warning: ", o) is None, o)
        if "RC=0" not in o:
            _, t = vm.sh("tail -40 /var/log/w3bs-os-install.log", 60); print(t)
        if a.wifi:
            _, o = vm.sh("w3bs-wifi status | tr '\\t' '|' | sed 's/^/ST=/'; grep -c 'Wi-Fi  *\"W3BS-Secure\" (password saved)' /tmp/o | sed 's/^/REVIEW=/'", 60)
            check("wifi: the installer joins the named network with its password", "ST=wlan2|connected|psk|W3BS-Secure" in o and "REVIEW=1" in o, o)
finally:
    vm.stop()

if "install" not in fails:
    vm = VM(f"installed-{a.firmware}", a.firmware, disks=[a.disk], mem=4096, outdir=a.out, extra=extra)
    try:
        if a.encrypt:
            vm.expect(r"[Pp]assphrase|unlock disk", 300); time.sleep(2); vm.send("w3bs-luks-pass\n")
        vm.expect(r"\S+ login: ", 600); time.sleep(3)
        if a.desktop:
            # The first user is logged in at boot, straight to the lock screen (hyprlock): the
            # password unlocks it.
            time.sleep(90); vm.screenshot(os.path.join(a.out, f"locked-{a.firmware}.png"))
            vm.sendkeys("w3bs-test-pass\n"); time.sleep(15)
            vm.screenshot(os.path.join(a.out, f"desktop-{a.firmware}.png"))
        vm.send("w3bs\n"); vm.expect(r"[Pp]assword: ", 60); vm.send("w3bs-test-pass\n")
        time.sleep(15); vm.send("PS1='> '; PROMPT='> '\n"); time.sleep(2)
        rc, o = vm.sh("grep -E '^(ID|VERSION)=' /etc/w3bs-os-release; echo SHELL=$SHELL; "
                      "curl -s -o /dev/null -w 'NET=%{http_code}\\n' http://deb.debian.org/debian/dists/trixie/Release; "
                      "echo w3bs-test-pass | sudo -S -p '' id -u; "
                      "for c in w3bs mise node bun pnpm readm3 hqterm hqsh threatcrush; do command -v $c >/dev/null && echo HAVE_$c; done; "
                      "systemctl --failed --no-legend --no-pager | grep -c 'user@' | sed 's/^/USER_UNITS_FAILED=/'", 300)
        check("os-release", "ID=w3bs-os" in o, o)
        check("zsh", "SHELL=/usr/bin/zsh" in o, o)
        check("network", "NET=200" in o, o)
        check("sudo", re.search(r"^0\s*$", o, re.M) is not None, o)
        for c in ("w3bs", "mise", "node", "bun", "pnpm", "readm3", "hqterm", "hqsh", "threatcrush"):
            check(f"tool {c}", f"HAVE_{c}" in o, "")
        check("user session units", "USER_UNITS_FAILED=0" in o, o)
        if a.cidata:
            rc, o = vm.sh("ip -4 -br addr | grep -c ' 10.0.2.77/24' | sed 's/^/CIDATA_INST=/'; grep -l 10.0.2.77 /etc/systemd/network/*.network", 60)
            check("installed system keeps the provider's static address", "CIDATA_INST=1" in o, o)
        if a.wifi:
            rc, o = vm.sh("systemctl is-enabled iwd | sed 's/^/IWD=/'; ls /etc/systemd/network | grep -c 25-wireless | sed 's/^/WLNET=/'; "
                          "echo w3bs-test-pass | sudo -S -p '' ls /var/lib/iwd | tr '\\n' ' ' | sed 's/^/KNOWN=/'; echo; "
                          "systemctl is-failed systemd-networkd-wait-online | sed 's/^/WAITONLINE=/'", 120)
            check("installed system: iwd enabled, Wi-Fi DHCP profile", "IWD=enabled" in o and "WLNET=1" in o, o)
            check("installed system keeps the Wi-Fi networks (open and password)", re.search(r"KNOWN=.*W3BS Open Test\.open.*W3BS-Secure\.psk", o) is not None, o)
            check("installed system: network-online with one connected card", "WAITONLINE=failed" not in o, o)
        if a.desktop:
            rc, o = vm.sh("echo HYPR=$(pidof Hyprland) WAYBAR=$(pidof waybar) SWAYNC=$(pidof swaync); "
                          "tr '\\0' ' ' </proc/$(pidof Hyprland | cut -d' ' -f1)/cmdline | grep -c 'w3bs-de/hypr/hyprland.lua' | sed 's/^/DECFG=/'; "
                          "cat /run/user/1000/hypr/*/hyprland.log 2>/dev/null | grep -ciE 'config error|lua.*error|error.*lua' | sed 's/^/CFGERR=/'", 120)
            check("Hyprland session", re.search(r"HYPR=\d", o) is not None, o)
            check("W3BS DE config (Lua)", "DECFG=1" in o, o)
            check("Waybar", re.search(r"WAYBAR=\d", o) is not None, o)
            check("notification center (swaync)", re.search(r"SWAYNC=\d", o) is not None, o)
            check("Hyprland config has no errors", "CFGERR=0" in o, o)
            rc, o = vm.sh("grep -c '^user = \"w3bs\"' /etc/greetd/config.toml | sed 's/^/AUTOLOGIN=/'; "
                          "grep -c 'Unlocked' ~/.local/state/w3bs-os/hyprland-session.log | sed 's/^/UNLOCKED=/'; "
                          "test -S /run/user/1000/w3bs-vnc.sock && echo VNCSOCK=1; stat -c VNCMODE=%a /run/user/1000", 60)
            check("autologin at boot (greetd initial_session)", "AUTOLOGIN=1" in o, o)
            check("boots to the lock screen, unlocked from the keyboard", re.search(r"UNLOCKED=[1-9]", o) is not None, o)
            check("VNC on the session's private socket (fleet screen)", "VNCSOCK=1" in o and "VNCMODE=700" in o, o)
            rc, o = vm.sh("test -x ~/.local/opt/hqterm-desktop/app/hqterm-desktop -o -x ~/.local/opt/hqterm-desktop/hqterm-desktop.AppImage && echo HQDESK=1; grep -c '^Exec' ~/.local/share/applications/hqterm.desktop | sed 's/^/HQENTRY=/'", 60)
            check("hqterm desktop app + launcher entry", "HQDESK=1" in o and "HQENTRY=1" in o, o)
            rc, o = vm.sh("w3bs-de doctor; echo DOCTOR=$?", 120)
            check("w3bs-de doctor", "DOCTOR=0" in o, o)
            rc, o = vm.sh("for i in $(seq 1 30); do [ $(pidof w3bs-desktop | wc -w) -ge 2 ] && break; sleep 2; done; "
                          "echo ADL=$(pidof w3bs-desktop | wc -w); /usr/local/bin/w3bs-desktop status 2>&1 | head -3", 120)
            check("Agentic Desktop Layer (broker + tray)", re.search(r"ADL=([2-9]|\d\d)", o) is not None, o)
            check("agent access off", "DISABLED" in o.upper(), o)
    finally:
        vm.stop()
if fails:
    sys.exit("failed: " + ", ".join(fails))
log("PASS")
