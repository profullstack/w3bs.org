# W3BS OS in virtual machines

Three ways to get W3BS OS 1.2 (Debian 13 "trixie") in a VM. All three run the same script,
`convert.sh`. They are documented on [w3bs.org/os](https://w3bs.org/os#vm), and CI tests them
in `.github/workflows/os-vm.yml`.

| File | Served at | What it is |
| --- | --- | --- |
| `convert.sh` | `https://w3bs.org/os/convert.sh` | Turns a running Debian-based system into W3BS OS |
| `lima/w3bs-os.yaml` | `https://w3bs.org/os/lima.yaml` | [Lima](https://lima-vm.io) template |
| `devvm/w3bs.sh`, `devvm/w3bs.policy` | `https://w3bs.org/os/devvm/w3bs.{sh,policy}` | [devvm](https://devvm.dev) layer and its allowlist |

## Lima (macOS, Linux; arm64, x86-64)

```sh
limactl start --name w3bs https://w3bs.org/os/lima.yaml
limactl shell w3bs
```

The template starts from Lima's Debian 13 image, because Lima needs cloud-init and the
installer ISO leaves it out. It then runs `convert.sh` in two steps: root first (packages,
`/etc/w3bs-os-release` with `EDITION=lima`, motd, PATH, zsh as your login shell), then you
(the `w3bs` CLI, mise with node, bun and pnpm, readm3, hqterm and ThreatCrush). Its probe
waits until both are done. A log is in `/var/log/w3bs-os-convert.log` in the guest.

## devvm

devvm gives each project folder its own Lima VM. The `w3bs` layer makes that VM W3BS OS:

```sh
mkdir -p ~/.config/devvm/layers && cd ~/.config/devvm/layers
curl -fsSLO https://w3bs.org/os/devvm/w3bs.sh
curl -fsSLO https://w3bs.org/os/devvm/w3bs.policy
cd ~/some-project && devvm --from debian:13 --layers w3bs
```

devvm already gives VMs mise and the toolchains and agents as shared tools
(`devvm --tools node,bun`), so the layer adds only W3BS: the release file
(`EDITION=devvm`), motd, PATH and the `w3bs` CLI. It keeps bash, because devvm's
`(devvm)` prompt lives there. `w3bs.policy` lets the VM reach `w3bs.org` on devvm's
allowlist tier. A package you `w3bs install` downloads from its publisher's host, so allow
that host as well (`devvm network allow <host>`).

The Docker edition works as a devvm base too. It is Alpine, so the layer adds only the
`w3bs` CLI's musl build:

```sh
devvm --from w3bs.org/os:server --layers w3bs
```

## Any other Debian 13 machine or VM

```sh
curl -fsSL https://w3bs.org/os/convert.sh | sudo bash          # for $SUDO_USER
curl -fsSL https://w3bs.org/os/convert.sh | sudo bash -s -- --help
```

`convert.sh` leaves the disk, boot loader, network and SSH alone, because the VM's manager
owns them. For those, and for the desktop (W3BS DE on Hyprland), use the
[installer ISO](../debian/README.md). Nothing runs until the script's last line, so a
download cut short does nothing.
