#!/bin/sh
# W3BS OS shell edition (w3bs.org/os:shell), run as root by linuxserver's init
# (/custom-cont-init.d) after it made the SSH user from USER_NAME, before sshd starts:
# zsh is that user's login shell, and the official W3BS repository is added for them,
# pinned to its root fingerprint, as w3bs-os-init does in the server edition.
u=${USER_NAME:-linuxserver.io}
if grep -q "^$u:" /etc/passwd; then
	sed -i "s|^\($u:[^:]*:[^:]*:[^:]*:[^:]*:[^:]*:\).*|\1/bin/zsh|" /etc/passwd
	home=$(awk -F: -v u="$u" '$1 == u { print $6 }' /etc/passwd)
	fp=$(cat /usr/share/w3bs-os/FINGERPRINT)
	s6-setuidgid "$u" env HOME="$home" w3bs repo add w3bs https://w3bs.org/repo/ \
		--root-fingerprint "$fp" --yes >/dev/null 2>&1 \
		|| echo "w3bs-os: could not add the W3BS repository for $u (offline?)" >&2
fi
