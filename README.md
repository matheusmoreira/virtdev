# virtdev

Per-project KVM/QEMU virtual machines for isolated development.

Each project gets its own Arch Linux virtual machine backed by a thin qcow2
delta over a shared sealed base. The isolation boundary is a hardware-assisted
hypervisor, not a namespace or permission system.

**Isolation scope:** project virtual machines **start fully
locked by default** — zone `none`, no network at all beyond your own SSH
session. A rootless `virtdev-net` process owns every VM's network traffic and
enforces its selected zone across IPv4/IPv6 TCP, UDP and echo:

| zone   | guest can reach                        | host + LAN |
|--------|----------------------------------------|------------|
| `none` | nothing (just your SSH session)        | blocked    |
| `wan`  | the internet                           | blocked    |
| `lan`  | your local environment, no internet    | allowed    |
| `full` | the internet + your local environment  | allowed    |

`wan` is the usual working zone (package managers, Claude Code); `lan` is the
local-only zone (a LAN mirror or NAS, no internet); `full` is the explicit opt-out
of host isolation (host and LAN move together — the host is a LAN device). You can
also define **custom zones** that open a single host port — e.g. a host gdbserver
the guest drives — on top of a base, without opening the whole LAN/WAN (see
[Custom zones](#custom-zones)). Filtering is built into the backend and needs no
root service or firewall setup. A project's default zone comes from its host-side
`zone` file; `--zone` overrides it per launch. Missing or invalid defaults select
`none`. Host SSH works in every zone.

## Getting started

### Requirements

- Arch Linux host, bash >= 5.3
- KVM-capable CPU, QEMU (`qemu-system-x86`), OVMF (`edk2-ovmf`)
- OpenSSH (`openssh`), socat, jq, rsync, archiso. Python 3 for packet inspection
  and optional [dedicated GPU checks](#dedicated-gpu)

### Install

From the AUR (`virtdev-git`):

```
yay -S virtdev-git
```

From source (build requirements: `base-devel`, Rust and `scdoc`):

```
git clone https://github.com/matheusmoreira/liblinux.git
git clone https://github.com/matheusmoreira/virtdev.git
cd virtdev
make
sudo make install
```

The install defaults to `/usr`; `PREFIX` and `DESTDIR` may be overridden.
The current development build uses the sibling liblinux checkout directly;
Cargo.lock does not pin that path. The Arch recipe in `packaging/arch` pins the
liblinux revision for reproducible package builds. Existing AUR packages may
precede this migration; verify their backend version before relying on it.

### One-time setup

Build the base system that all project VMs derive from:

```bash
virtdev key                       # generate SSH key pair
virtdev iso                       # build Arch Linux installer ISO
virtdev install                   # install base system to qcow2 disks
virtdev seal                      # mark base read-only
```

Enable lingering (`loginctl enable-linger "$USER"`) if VMs should survive your
last login session. No network setup needs root. Set a project's default zone
by writing `none`, `wan`, `lan`, `full`, or a custom zone name to
`~/.config/virtdev/projects/<name>/zone` (absent or invalid → `none`). Installer
and maintenance VMs use `wan`. The compatibility `--unfiltered` option selects
`full`; it still uses the same backend.

For upgrades from the passt/nftables version, stop old VMs before retiring its
firewall service. New VMs use separate `virtdevnet-<zone>.slice` units and need
neither the old table nor its resident pins. This source change does not alter
live host firewall state; see [migration notes](network/MIGRATION.md).

### Custom zones

Beyond the four built-ins you can define a **custom zone** that opens one or more
host ports on top of a base — to reach a service on the host (e.g. a gdbserver the
guest drives) without granting the whole LAN/WAN. Create a file at
`~/.config/virtdev/zones/<name>` (commit it to your dotfiles — solve once, reuse):

```
# ~/.config/virtdev/zones/gdb
base wan           # none | wan | lan | full
port 1234 tcp udp  # one or more; at least one protocol is required (tcp and/or udp)
```

The **base decides how much host the hole exposes.** Use `base none` or `base wan`
for a *per-port* hole: those bases deny the host by default, so the listed `port`s
are the only host access the guest gets. `base lan` and `base full` already grant
the host wholesale, so on those bases the `port` lines are redundant and the guest
reaches the **entire** host loopback, not just the listed ports — choose them only
when you intend full host access.

Launch into the zone directly:

```bash
virtdev start myproject --zone gdb
```

The host service is reachable from the guest at `10.0.0.1:1234` or
`[fd00:7664::1]:1234`. A port 53 hole also reaches the host resolver; the backend
has no implicit DNS proxy or exception. Built-in zones keep host-loopback
mapping disabled; a custom zone with a host-port line enables the mapping and
then applies its base policy. Opening a host service grants whatever that
service permits, so select ports deliberately.

Zone files allow one `base` and up to 64 `port` lines, within 4096 bytes. Names
start with a lowercase letter and contain at most 32 letters, digits or `_`.
Edits and deletion affect future launches; running backends retain their parsed
policy until restart. No apply/reload step is needed.

### Packet inspection

Start a collector, then pass its socket to `start`, `maintain` or `install`:

```bash
capture_dir=$(mktemp -d)
virtdev inspect --socket "$capture_dir/inspect.sock" --pcap "$capture_dir/traffic.pcap"
# In another terminal, use the same path after the collector prints readiness:
virtdev start myproject --zone wan --inspect /path/from/above/inspect.sock
```

The collector displays both directions, denied frames and capture loss. PCAP
output is capped at 16 MiB by default (`--max-bytes` changes the cap). Slow
collectors lose observations without blocking networking. Encrypted traffic
remains encrypted. Keep capture files private.

### Create a project

```bash
virtdev create myproject          # derive a thin delta VM
virtdev start myproject           # boot it (systemd user service)
virtdev wait myproject            # wait for SSH
virtdev ssh myproject             # connect
```

### Day-to-day

```bash
virtdev ssh myproject             # develop
virtdev stop myproject            # shut down (ACPI, SIGTERM fallback)
virtdev start myproject           # boot again later
```

### Dedicated GPU

Experimental on x86-64. Use `--gpu` on an individual project start for
headless rendering with a dedicated device. Ordinary starts and automated
rebuilds keep the existing software path. An unsuccessful GPU request
fails the launch.

Reserve a secondary PCIe GPU and its HDA audio function on `vfio-pci`
at boot. Keep a separate host boot display and
leave the physical upstream bridge with the host. Verify DMA and interrupt
remapping in the boot log and keep the reservation on recovery boots too.
Choose one project you trust with the whole device. Firmware and device
state can survive guest shutdown.

Generate a candidate host policy from the actual display address. These
examples use a project named `flight`. Run them in the same Bash session.

```bash
candidate=$(virtdev gpu template flight 0000:01:00.0) && printf '%s\n' "$candidate"
```

Inspect the JSON before saving it. The following commands refuse to
overwrite an existing policy.

```bash
config="${XDG_CONFIG_HOME:-$HOME/.config}/virtdev"
mkdir -p "$config"
(umask 077; set -C; printf '%s\n' "${candidate:?missing GPU policy}" > "$config/gpu")
```

The single `gpu` file binds the canonical store and project name to the
addresses, vendor, device and subsystem IDs of both functions and their
bridge. Keep it outside VM images and backups. Update it deliberately
after a move. A check without this file lists display candidates.

Before granting access each boot, verify that the native IOMMU group
contains only the pair and possibly its upstream bridge, and that no
other device is downstream of the bridge. Never use ACS overrides,
unsafe interrupts or no-IOMMU mode. For example, inspect the current
group on the host with

```bash
group=$(readlink -e /sys/bus/pci/devices/0000:01:00.0/iommu_group) &&
    ls -l "$group/devices"
sudo journalctl -kb -g 'DMAR|IOMMU|remapping'
```

After review, an administrator can delegate this boot's group node to
the launching account. This grants access to other processes of that
account too. Leave the control device alone.

```bash
node="/dev/vfio/${group##*/}"
[[ -c "$node" ]] && sudo setfacl -m "u:$(id -u):rw" "$node"
```

Run `gpu check` while the project is stopped. It tests access and VFIO group viability in a
temporary systemd user service. It checks the effective locked memory
limit and available RAM against guest RAM plus 1024 MiB. If the manager's
hard limit is too low, configure the specific `user@UID.service` instance
on the host and restart the manager at a safe time. This interrupts
running VMs. The check does not pin RAM, start a VM, reset the GPU or
change permissions.

```bash
export VIRTDEV_VM_MEMORY=16384
virtdev gpu check flight
virtdev start flight --gpu
virtdev gpu status flight
virtdev wait flight
virtdev ssh flight
```

The example requests 16 GiB guest RAM and a 17 GiB lock limit. Choose
sizes that leave room for the host. `attached` means that the running QEMU
instance has both VFIO devices. Check driver initialization and the selected
application renderer inside the guest. Keep SSH and your existing network
zone. No host render node or display server is needed by virtdev.

After `virtdev stop flight`, both functions stay on `vfio-pci`. Remove
the grant with `sudo setfacl -x "u:$(id -u)" "${node:?}"`. A later
`virtdev start flight` omits the pair. If a reset fails, leave the GPU
reserved and investigate before retrying with the same owner.

### Provisioning

Project VMs are expendable. Automate setup with a provision script:

```bash
# ~/.config/virtdev/projects/myproject/provision
sudo pacman -S --noconfirm --needed neovim ripgrep fd
git clone https://github.com/me/dotfiles ~/dotfiles
make -C ~/dotfiles install
```

Run it manually on a fresh VM:

```bash
virtdev ssh myproject -- bash -s < ~/.config/virtdev/projects/myproject/provision
```

Or let `virtdev-recreate` run it automatically (see below).

### Backup and restore

Preserve state that provisioning cannot reproduce (project memories,
untracked files, dotfiles, shell history).

Write a backup manifest at `~/.config/virtdev/projects/myproject/manifest`:

```
.claude/
project-a/notes.md
project-a/.env.local
.bashrc
.config/nvim/
```

Paths are lexical roots relative to `/home/dev/` in the guest. Absolute paths
and `..` components are rejected; repeated separators, `.` components, and
trailing slashes are normalized. An intermediate symlink is rejected, while a
symlink selected as the final root is archived as a symlink object. Blank lines
and lines beginning with `#` are ignored. Then:

```bash
virtdev backup myproject          # snapshot listed paths to host
virtdev backup --list myproject   # list existing snapshots
virtdev restore myproject         # restore latest snapshot
virtdev restore myproject 2026-04-25/14-30-22  # restore a specific one
```

Backups survive `virtdev-destroy` but are removed by `virtdev-nuke`.
A project-local manifest at `${VIRTDEV_HOME}/projects/myproject/manifest`
takes precedence when present (for one-off experiments; discarded with the VM).
Snapshot publication is atomic no-replace. A racing final name is never
overwritten, and a completed partial or committed final is retained whenever
publication cannot be confirmed.

### Recreate

Rebuild a project VM on the current sealed base without losing state:

```bash
virtdev recreate myproject
```

This chains: backup, stop, destroy, create, start, wait, provision, restore.
It prompts once (type the project name), then drives each step. On failure,
it prints the command to resume from the failed step.

If there is a provision script at
`~/.config/virtdev/projects/myproject/provision`, recreate discovers and
runs it automatically between start and restore.

Flags: `--no-backup`, `--snapshot <YYYY-MM-DD/HH-MM-SS>` (pin an existing
snapshot when resuming with `--no-backup`), `--no-restore`, `--no-provision`,
`--provision <path>`, `--zone <zone>` (override the captured or project zone for
the rebuilt launch), `--unfiltered` (use the full zone for the rebuilt
launch), `--yes`/`-y`, `--verbose`/`-v`.

### Base system maintenance

Update the sealed base (system packages, dotfiles, etc.):

```bash
virtdev maintain                  # copies base to staging, boots writable VM
virtdev ssh maintenance           # connect from another terminal
sudo pacman -Syu                  # update packages inside the maintenance VM
# ... perform any other maintenance inside the VM ...
sudo poweroff                     # triggers reseal prompt
```

The maintenance virtual machine defaults to zone `wan`, allowing internet
access for package updates while blocking the host and LAN. Run
`sudo pacman -Syu` yourself inside the guest, or include it in your provision
hook; resealing does not update packages automatically.

Optional hooks in `~/.config/virtdev/maintenance/`:

- **`provision`** — runs inside the guest after SSH is up (dotfiles, tools)
- **`inventory`** — captures system state before and after; diff shown before reseal

Flags: `--yes`/`-y`, `--no-provision`, `--no-inventory`, `--unfiltered`
(skip the egress lockdown for both maintenance boots).

Before standalone maintenance, back up every coupled project. After resealing,
those projects refuse to boot against the changed base. Rebuild each from its
verified snapshot:

```bash
virtdev recreate --no-backup --snapshot YYYY-MM-DD/HH-MM-SS myproject
```

Or use `virtdev upgrade` to do everything in one command — back up all
projects, maintain the base, and rebuild them all on the new base:

```bash
virtdev upgrade
```

Flags: `--only=a,b`, `--except=c,d`, `--zone <zone>` (override every rebuilt
project launch), `--unfiltered` (forwarded across start, maintenance, and
recreate), `--yes`/`-y`, `--verbose`/`-v`.

The host tools and guest control helpers are a matched contract. A base made by
an older installer lacks the strict SSH host-identity marker, so current
`start`, `maintain`, `recreate`, and `upgrade` refuse before launching or
changing data. There is no insecure bootstrap for this transition: make needed
backups with the previous virtdev version, then build the current ISO, install
and seal a new base, and recreate/restore projects. Detached projects carry
their own marker and must be migrated independently.

Because every coupled qcow2 delta depends on the exact current base bytes, a
reseal cannot safely leave a coupled project behind. Filtering options may
exclude detached projects only; otherwise `virtdev upgrade` fails before it
stops a VM or changes the base. Include and rebuild every coupled project, or
detach it before maintenance.

### Detaching a project

A project can be detached from the sealed base, converting its delta images
into standalone images. Detached projects boot without a generation check, are
skipped by `virtdev upgrade`, and must be updated independently:

```bash
virtdev stop myproject
virtdev detach myproject
virtdev start myproject
```

Use `--in-place` to modify images directly instead of convert-then-swap
(less disk usage, no rollback on interruption). Recreating a detached
project reattaches it to the current base.

## Commands

All commands are available as `virtdev <command>` (dispatcher) or
`virtdev-<command>` (direct). `virtdev help <command>` shows usage.

### Setup

| Command | Description |
|---------|-------------|
| `virtdev-key` | Generate ed25519 SSH key pair |
| `virtdev-iso` | Build the Arch Linux installation ISO |
| `virtdev-install [flags] [iso]` | Install base system to qcow2 disks |
| `virtdev-seal` | Seal installation as read-only base |
| `virtdev-maintain [flags]` | Boot sealed base for maintenance, reseal after confirmed guest poweroff (`--unfiltered` selects the full zone) |

### Project lifecycle

| Command | Description |
|---------|-------------|
| `virtdev-create <project>` | Derive a project VM from the sealed base |
| `virtdev-start <project> [--gpu] [--zone <zone>] [--unfiltered] [port]` | Start VM as a systemd user service. `--gpu` requests the approved device pair. `<zone>` is `none`/`wan`/`lan`/`full` or a custom zone. The project's `zone` file supplies the default (else `none`). `--zone` overrides it. `--unfiltered` selects the full zone |
| `virtdev-stop <machine>` | ACPI shutdown with SIGTERM fallback (`machine` is a project or `maintenance`) |
| `virtdev-move <old-name> <new-name>` | Rename a project (must be stopped) |
| `virtdev-destroy [-y] <project>` | Delete a project VM (confirmation required) |
| `virtdev-detach [--in-place] [-y] <project>` | Convert delta images to standalone, removing base dependency |
| `virtdev-recreate [flags] <project>` | Backup, destroy, rebuild, provision, restore |
| `virtdev-upgrade [flags]` | Back up, maintain base, rebuild all projects |
| `virtdev-nuke` | Delete all virtdev data (confirmation required) |

### Access

| Command | Description |
|---------|-------------|
| `virtdev-ssh <project> [--client-option=<option>]... [-- [command...]]` | SSH into a running VM; client options and remote argv are separate |
| `virtdev-console <machine>` | Serial console (detach: Ctrl-]) |
| `virtdev-wait <project>` | Poll until SSH is available |
| `virtdev-transfer <project> <src> <dest>` | Copy files; downloads are bounded and atomically published (prefix remote path with `:`) |
| `virtdev-list` | List projects with port, runtime state, zone, and generation (colored) |

### Inspection

| Command | Description |
|---------|-------------|
| `virtdev-status <machine>` | Print `running`, `running-offline`, `stopped`, `starting`, `stopping`, or `unknown` |
| `virtdev-port <machine>` | Print SSH port of a running virtual machine |
| `virtdev-gpu template <project> <device>` | Print a candidate dedicated GPU policy |
| `virtdev-gpu check <project>` | Check VFIO launch prerequisites |
| `virtdev-gpu status <project>` | Print `stopped`, `none`, `attached` or `unknown` (exit 1 for unknown) |
| `virtdev-pid <machine>` | Print QEMU process ID |
| `virtdev-path <machine> [resource]` | Print an existing machine data/runtime resource path |
| `virtdev-disk <project>` | Show disk usage info |
| `virtdev-log [-f] <machine>` | Show journal logs (shorthand for journalctl) |
| `virtdev-monitor <machine>` | Attach to QEMU monitor |
| `virtdev-generation [project]` | Print base or project generation |
| `virtdev-stale` | List projects with stale base generation |

### Backup

| Command | Description |
|---------|-------------|
| `virtdev-backup [--list] [--latest] [--verbose] <project>` | Snapshot guest paths to host |
| `virtdev-restore [--verbose] <project> [snapshot]` | Restore a snapshot into a running VM |

## Configuration

Environment variables (defaults shown):

| Variable | Default | Accepted values or purpose |
|----------|---------|----------------------------|
| `VIRTDEV_HOME` | `~/.local/share/virtdev` | Data directory |
| `VIRTDEV_SSH_KEY` | `${VIRTDEV_HOME}/ssh/id` | SSH private-key path |
| `VIRTDEV_CACHE` | `~/.cache/virtdev` | Cache directory |
| `VIRTDEV_LOCK_DIRECTORY` | `${XDG_RUNTIME_DIR}/virtdev/locks`, else `${XDG_STATE_HOME:-~/.local/state}/virtdev/locks` | Private lock directory override for all lock domains |
| `VIRTDEV_TIMEZONE` | host timezone (UTC fallback) | IANA timezone name |
| `VIRTDEV_LOCALE` | host locale (`en_US.UTF-8` fallback) | Guest locale |
| `VIRTDEV_KEYMAP` | host keymap (`us` fallback) | Guest console keymap |
| `VIRTDEV_INSTALL_DNS` | `9.9.9.9` | Install-time IPv4 or IPv6 literal |
| `VIRTDEV_DNS` | unset | Legacy fallback for `VIRTDEV_INSTALL_DNS` |
| `VIRTDEV_PACKAGES` | unset | Readable extra-packages file |
| `VIRTDEV_SCRIPT` | unset | Readable custom install script |
| `VIRTDEV_INVENTORY` | unset | Readable inventory script |
| `VIRTDEV_ISO_PROFILE` | auto-detected | ISO profile directory |
| `VIRTDEV_ISO` | `${VIRTDEV_CACHE}/virtdev.iso` | Installer ISO path |
| `VIRTDEV_SYSTEM_DISK_SIZE` | `24G` | `qemu-img` size syntax |
| `VIRTDEV_HOME_DISK_SIZE` | `48G` | `qemu-img` size syntax |
| `VIRTDEV_VM_MEMORY` | `4096` MB | Positive integer MB |
| `VIRTDEV_VM_CPUS` | `4` | Positive integer CPU count |
| `VIRTDEV_INSTALL_SOCKET_TIMEOUT` | `120` seconds | Integer `1..86400` seconds |
| `VIRTDEV_INSTALL_PROGRESS_TIMEOUT` | `1200` seconds | Integer `1..86400` seconds |
| `VIRTDEV_INSTALL_SHUTDOWN_TIMEOUT` | `120` seconds | Integer `1..86400` seconds |
| `VIRTDEV_STOP_TIMEOUT` | `60` seconds | Integer `1..86400` seconds |
| `VIRTDEV_WAIT_TIMEOUT` | `120` seconds | Integer `1..86400` seconds |
| `VIRTDEV_TRIGGER_TIMEOUT` | `10` seconds per trigger | Integer `1..3600` seconds |
| `VIRTDEV_TRIGGER_KILL_AFTER` | `2` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_TRIGGER_OUTPUT_MAX_BYTES` | `65536` bytes | Integer `1..1048576` bytes per output stream |
| `VIRTDEV_MAINTENANCE_HOOK_TIMEOUT` | `3600` seconds per hook | Integer `1..86400` seconds |
| `VIRTDEV_MAINTENANCE_HOOK_KILL_AFTER` | `5` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_MAINTENANCE_HOOK_OUTPUT_MAX_BYTES` | `1048576` bytes | Integer `1..67108864` bytes per output stream |
| `VIRTDEV_BACKUP_MAX_BYTES` | `8589934592` bytes (8 GiB) | Integer `1..1099511627776`; archive and regular logical-data ceiling |
| `VIRTDEV_BACKUP_MAX_ENTRIES` | `200000` entries | Integer `1..10000000`; extracted paths including implicit parents |
| `VIRTDEV_BACKUP_TIMEOUT` | `3600` seconds total | Integer `1..86400` seconds |
| `VIRTDEV_BACKUP_KILL_AFTER` | `5` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_RESTORE_MAX_BYTES` | `8589934592` bytes (8 GiB) | Integer `1..1099511627776`; regular logical-data ceiling |
| `VIRTDEV_RESTORE_MAX_ENTRIES` | `200000` entries | Integer `1..10000000`; snapshot-tree entries |
| `VIRTDEV_RESTORE_TIMEOUT` | `3600` seconds total | Integer `1..86400` seconds |
| `VIRTDEV_RESTORE_KILL_AFTER` | `5` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_TRANSFER_MAX_BYTES` | `8589934592` bytes (8 GiB) | Integer `1..1099511627776`; download logical-data ceiling |
| `VIRTDEV_TRANSFER_MAX_ALLOCATED_BYTES` | `10737418240` bytes (10 GiB) | Integer `1..2199023255552`; preventive cap per materialized tree; must also cover archive overhead |
| `VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES` | `53687091200` bytes (50 GiB) | Integer `1..10995116277760`; preventive aggregate host transaction cap |
| `VIRTDEV_TRANSFER_MAX_ENTRIES` | `200000` entries | Integer `1..10000000`; download-tree entries |
| `VIRTDEV_TRANSFER_TIMEOUT` | `3600` seconds total | Integer `1..86400` seconds |
| `VIRTDEV_TRANSFER_KILL_AFTER` | `5` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES` | `65536` bytes | Integer `1..1048576`; bounded untrusted subprocess diagnostics for guest transport and host tar/rsync |
| `OVMF_CODE` | `/usr/share/edk2/x64/OVMF_CODE.4m.fd` | OVMF code-image path |
| `OVMF_VARS` | `/usr/share/edk2/x64/OVMF_VARS.4m.fd` | OVMF variables-template path |

Restore staging accepts at most 128 path components and 4095 relative-path
bytes, and caps its source-validation ledger at 512 MiB.

Downloads reserve transaction capacity before capture, extraction, copying,
and merging. Their total timeout covers symlink streaming, manifests, and
publication; a committed target gets one bounded recovery window if validation
uses the deadline. Host publication strips guest set-id bits, preserves
hardlink groups and nanosecond metadata, and rejects an existing-directory
merge containing extended attributes or ACLs that cannot be preserved.

`VIRTDEV_HOME` and `VIRTDEV_CACHE` follow XDG defaults
(`${XDG_DATA_HOME}` and `${XDG_CACHE_HOME}` respectively).

All commands support `--color=yes|no|auto` (default: auto). Auto enables
color when the stream receiving styled output is a terminal, `NO_COLOR` is
unset, and `TERM` is not `dumb`. Most commands style stderr; `virtdev-list`
and `virtdev-disk` style stdout and therefore probe stdout. Colors come from
terminfo via `tput`, not hardcoded ANSI escapes.

Output convention: user-facing messages go to stderr, machine-readable
output (ports, paths, PIDs, status words) goes to stdout.

## Triggers

Triggers are user-supplied scripts that run at defined points in a
command's lifecycle. Currently supported events: `pre-ssh` and `post-ssh`.

```
~/.config/virtdev/triggers/pre-ssh                     # system (all projects)
~/.config/virtdev/projects/myproject/triggers/pre-ssh   # per-project
```

System triggers fire first, then per-project. Each must be an executable
file. Triggers inherit the calling process's environment. virtdev exports
`VIRTDEV_PROJECT`, `VIRTDEV_PORT`, and `VIRTDEV_SSH_KEY` before firing
pre-ssh triggers; post-ssh triggers also receive `VIRTDEV_SSH_EXIT`.

For pre-ssh, stdout is treated as SSH config lines and incorporated into
the SSH config assembly (see below). A non-zero exit aborts the
connection (exit code 80). For post-ssh, stdout is ignored and a non-zero
exit produces a warning. Each trigger has its own wall-clock and stdout
budget; timeout or overflow follows the same pre/post failure policy. Limits
are configurable within 1–3600 seconds, 1–60 seconds of TERM grace, and
1–1048576 output bytes. A trigger and its stdout reader share a supervised
process group; leaving background processes is a failure and terminates that
group. Triggers must not change process group, create a separate session, or
daemonize.

## SSH configuration

`virtdev-ssh` assembles its SSH configuration from four sources (highest
priority first):

1. Per-project pre-ssh trigger output
2. System pre-ssh trigger output
3. `~/.config/virtdev/projects/<name>/ssh_config`
4. `~/.config/virtdev/ssh_config`

The assembled config is written to a temporary file and passed via
`ssh -F`. The user's `~/.ssh/config` is intentionally excluded — virtdev
connects to untrusted virtual machines and dangerous global settings
(`ForwardAgent`, `ControlMaster`) should not leak in.

Every VM receives a host-generated, project-specific ed25519 host key through
QEMU fw_cfg. The guest uses it only from `/run`; disks retain no host private
key. The client pins the key to the exact alias `virtdev-<project>` in
project-local known-host state. Strict checking, alias, key algorithm,
public-key-only authentication, client identity, port, and disabled connection
sharing are fixed command-line policy shared by interactive ssh, polling,
rsync, backup, restore, and maintenance. Agent and GSSAPI credential forwarding
are disabled. OpenSSH's implicit adjacent `<key>-cert.pub` lookup is disabled,
so only the configured private key can authenticate. User config cannot weaken
those settings.

Use `virtdev ssh` for SSH connections. `virtdev-port` exposes the forwarded
number for integrations, but raw `ssh -p ...` omits project identity unless the
caller reproduces every fixed transport option.

Assembled config cannot set `IdentityFile`, `CertificateFile`, `IdentityAgent`,
`PKCS11Provider`, `SecurityKeyProvider`, or `Include`; these could add client
credentials outside `VIRTDEV_SSH_KEY` and are rejected before connection.

Repeatable client options use `--client-option=<one-token-option>` before the
remote delimiter. Remote command arguments follow `--` unchanged:

```bash
virtdev ssh myproject --client-option=-L3000:localhost:3000 --client-option=-N
virtdev ssh myproject -- printf '%s\n' '--literal-remote-argument'
```

Only bounded, self-contained forwarding/session options are accepted. Policy
options (`-F`, `-i`, `-p`, `-o`), credential forwarding (`-A`, `-K`),
backgrounding (`-f`), and connection-bypassing modes (`-G`, `-V`) are rejected.

## Architecture

See `DESIGN.md` for the full architecture, threat model, locking model,
SSH hardening, and known limitations.

### Image hierarchy

```
system/                    sealed base (mode 444)
  system.qcow2             OS, bootloader, packages
  home.qcow2               /home/dev template
  nvram                    UEFI variable store
  generation               monotonic counter, bumped on reseal
  guest-contract           proven guest/host transport version

projects/<name>/           per-project (writable deltas)
  system.qcow2  --backs--> system/system.qcow2
  home.qcow2    --backs--> system/home.qcow2
  nvram                    copy of system/nvram
  generation               must match system/generation to boot
  guest-contract           retained when a project is detached
  ssh-host/                host key and exact-alias known-host state
```

Project VMs are thin deltas. Only divergent writes consume disk space.

### Two-disk design

- **vda** (system) — OS, bootloader, installed packages
- **vdb** (home) — `/home/dev` and all project work

The system disk can be updated or replaced without touching project state.

### Runtime

All launch paths use the static Rust backend. Startup confirms its private
listener and QEMU connection, then verifies QMP before publishing a project's
SSH port. If the backend dies or host routing changes, QEMU continues offline;
`virtdev status` and `virtdev list` show `running-offline`. Restart the VM to
recover. Invalid policy and exhausted pools deny traffic. Protocol limits and
resource bounds are documented in [the backend guide](network/linux/README.md).

Virtdev SSH connections use `ServerAliveInterval=60` and
`ServerAliveCountMax=3`. These SSH keepalives keep healthy quiet sessions and
long-running commands active across the backend's 300-second TCP idle timeout.

VMs run as transient systemd user services (`virtdev-<project>.service`):

```bash
systemctl --user status virtdev-myproject
journalctl --user -u virtdev-myproject
```

Each virtual machine's hostname is set to the project name at boot
(via QEMU `fw_cfg`), so the guest prompt shows `dev@myproject`. Project
names are restricted to `[a-zA-Z0-9_-]` and capped at the guest's 64-byte
`HOST_NAME_MAX`. Commands that create or launch a VM separately verify the
exact Unix-socket paths under the current `VIRTDEV_HOME`; relocating a store
cannot make its project identities invalid for management and recovery.

### Concurrency

Store mutations use a canonical-path-keyed lock outside `VIRTDEV_HOME`, so
`virtdev-nuke` cannot unlink the rendezvous it holds. ISO builds and nuke also
share a cache lock. Downloads lock each canonical host publication target.
Contention fails fast with exit 75 and prints the lock path and holder PID.

## Data layout

```
${XDG_RUNTIME_DIR}/virtdev/locks/   (falls back to $XDG_STATE_HOME)
  store-<sha256>.lock                per-canonical-store rendezvous
  cache-<sha256>.lock                per-canonical-cache rendezvous
  transfer-target-<sha256>.lock      per-canonical-host-target rendezvous

<host-download-stage-parent>/
  .virtdev-transfer.XXXXXXXX/        active transaction; preserved as ambiguous-publication evidence
    publication                     NUL-delimited target, identity, and phase manifest
    publication.tmp                 manifest publication temporary

<host-target-parent>/
  .virtdev-transfer-recovery.XXXXXXXX/  successful-overwrite recovery sibling
    publication                      NUL-delimited target, identity, and phase manifest
    publication.tmp                  manifest publication temporary
    previous                         displaced target retained for open-handle safety

${VIRTDEV_HOME}/                    (~/.local/share/virtdev)
  lock                              compatibility lock for older clients
  move.transaction                  durable interrupted-move recovery journal
  move.transaction.tmp.<pid>        move-journal publication temporary
  transactions/                     private workflow transactions
    recreate.<project>.<random>/
      provision                     frozen provision input
    upgrade.<random>/
      <project>.provision           per-project frozen provision input
    maintain.<random>/              frozen hooks and bounded captures
  ssh/id, ssh/id.pub                SSH key pair
  system/                           sealed base (mode 444)
  maintenance/                      transient staging for virtdev-maintain
  projects/<name>/
    system.qcow2, home.qcow2       delta disks
    nvram, generation               UEFI state, base generation
    guest-contract                  guest/host SSH compatibility marker
    ssh-host/                        host-owned key and known-host state
    .detach.transaction             identity-bound detach recovery journal
    .detach.transaction.tmp         detach-journal publication temporary
    system.qcow2.bak                 journal-bound original system disk
    home.qcow2.bak                   journal-bound original home disk
    system.qcow2.detach              converted-system-disk temporary
    home.qcow2.detach                converted-home-disk temporary
    generation.detach.tmp           detached-marker publication temporary
    port, monitor.sock, qmp.sock, console.sock, network.sock  runtime (while running)
    network.state, network.owner, network.stopped  backend readiness and cleanup proof
    qemu.state                      QEMU and supervisor PID/start identities
    manifest                     optional project-local manifest
  backups/<project>/<date>/<time>/
    project, manifest, generation   metadata
    tree/                           user content

${VIRTDEV_CACHE}/                   (~/.cache/virtdev)
  virtdev.iso                       built ISO
  work/, profile/                   mkarchiso artifacts

~/.config/virtdev/
  ssh_config                          system-level SSH config for all projects
  triggers/
    pre-ssh, post-ssh                 system-level trigger scripts
  zones/<name>                        custom network zone definition (base + host port holes)
  maintenance/
    provision                       auto-run by virtdev-maintain (dotfiles, tools)
    inventory                       before/after diff by virtdev-maintain
  projects/<name>/
    ssh_config                        per-project SSH config (overrides system)
    zone                              default network zone: none|wan|lan|full or a custom zone (default none)
    triggers/
      pre-ssh, post-ssh              per-project scripts (run after system hooks)
    manifest                       canonical backup manifest (survives nuke)
    provision                         auto-run by virtdev-recreate
```

Move and detach recovery is authorized only by a matching
`move.transaction` or `.detach.transaction` journal. A bare `.bak` file has no
recovery authority. Workflow directories under `transactions/` are normally
removed, but may remain after abrupt host loss or a recovery-preserving failure.

A successful transfer overwrite retains its recovery sibling so the previous
target remains named for open handles. Remove that directory manually only
after the new target is validated and all users or processes holding old
handles have stopped. An active `.virtdev-transfer.XXXXXXXX/` retained after an
ambiguous publication is evidence; inspect it and the target before any change.
Exit 16 during retention can leave both the active transaction and a partial
recovery sibling, whose manifests must be inspected together.

An interrupted ISO build can leave privileged mounts below `work/`.
`virtdev iso` refuses to clean a mounted build tree; unmount the exact stale
path it reports, then rerun the command. Cleanup otherwise moves stale build
trees into a root-owned same-filesystem quarantine before privileged removal.
`virtdev destroy` and `virtdev nuke` likewise refuse nested mounts rather than
crossing them during recursive deletion.

## License

GNU Affero General Public License v3.0 — see [LICENSE.AGPLv3](LICENSE.AGPLv3).
