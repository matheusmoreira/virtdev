# virtdev

Run development VMs on Arch Linux with KVM, QEMU and a systemd user
service. Each VM owns its system and home disks, UEFI variables and SSH
server identity. Work inside it with `virtdev ssh NAME`. Stop it to clone
it or take a whole-VM backup.

**Upgrading an existing installation** — Keep the old tools, disks,
network setup and file backups together. This release changes the store
and guest SSH setup. Read [Migration](MIGRATION.md) before switching.
There is no automatic conversion.

## Getting started

Use Bash 5.3+, Python 3.11+, QEMU with `qemu-img`, KVM, OVMF, OpenSSH,
socat and jq. Install archiso to build media and rsync on both sides for
uploads. You need an active systemd user manager. Enable lingering if a VM
should survive your last logout.

Build from source with `base-devel`, Rust and scdoc. Cargo builds offline
against the sibling liblinux checkout. Use the revision pinned by
`packaging/arch/PKGBUILD`. Build and verify as your regular user.
For `make check`, install ShellCheck, rsync and bubblewrap. Run the suite
in a systemd user session with unified cgroup v2 and unprivileged user
namespaces enabled. Use a short executable `TMPDIR` outside `/run/user`.
The suite isolates VM locks by mounting a private login tree. It uses
temporary user units.

```bash
make
make check
sudo make PREFIX=/opt/virtdev install-built
export PATH="/opt/virtdev/bin:$PATH"
```

`make install` builds before copying. Both install targets support `DESTDIR`
and default to `PREFIX=/usr`. Use a separate prefix when keeping an older
release. Keep legacy writers off PATH.

### Install and connect

For a new store, generate the login key once. If you supply your own,
use an unencrypted Ed25519 private key and the matching `.pub` file.
The installer uses the `wan` zone. Ordinary starts default to `none`,
which still lets the host connect over SSH.

```bash
virtdev key
virtdev iso
virtdev install work
virtdev start work --zone wan
virtdev wait work
virtdev ssh work
# After leaving the SSH session
virtdev stop work
```

`install` takes a permanent VM name. Set `VIRTDEV_ISO=/path/to/virtdev.iso`
to select custom media. Use the current profile so the guest accepts a
host-supplied server identity. Choose 1–64 ASCII letters, digits, underscores
or hyphens. `base`, `maintenance` and `firewall` remain reserved. Use
`--` before positional names that start with a hyphen. The full path
`STORE/projects/NAME/network.sock` must fit in 107 bytes after resolving
the store root. Installation also needs room for
`STORE/installation-stage/console.sock`. Use a shorter name or store path
if needed.

### Templates and updates

A template is an ordinary VM. Install and update its packages over SSH,
then stop it before cloning.

```bash
virtdev install template
virtdev start template --zone wan
virtdev wait template
virtdev ssh template
virtdev stop template
virtdev clone template flight
virtdev start flight
```

The copy gets independent disks and a new SSH server key. Guest files,
accounts, authorized login keys, machine IDs, application secrets and NVRAM
are copied. Prepare the template accordingly. Later changes to either VM
stay local. Update each guest with its own package manager.

## Commands

Use `virtdev help COMMAND` for syntax. The dispatcher also recognizes
`virtdev-COMMAND` extensions on PATH. Retired writers and private helpers
are excluded from discovery and dispatch.

| Command | Purpose |
|---|---|
| `key`, `iso` | Prepare the login key and installer media |
| `install NAME`, `clone SOURCE NAME` | Create an independent stopped VM |
| `start NAME [PORT] [--zone ZONE] [--gpu] [--inspect SOCKET]` | Launch a user service. Port selection starts at 2222 |
| `wait NAME` | Require an authenticated SSH probe |
| `ssh NAME [--client-option=TOKEN]... [-- COMMAND...]` | Open a shell or execute a command |
| `transfer NAME SOURCE DEST` | Copy files. Prefix the guest side with `:` |
| `list`, `status NAME`, `pid NAME`, `port NAME` | Inspect VMs and live endpoints |
| `disk NAME`, `path NAME [RESOURCE]` | Inspect disk usage and locate data, runtime, system-image, home-image or backups |
| `log NAME [--follow]` | Show the user unit journal. Launches with the same name share this journal |
| `console NAME`, `monitor NAME` | Open the serial console or QEMU monitor |
| `gpu template NAME ADDRESS`, `gpu check NAME`, `gpu status NAME` | Prepare, check or inspect GPU assignment |
| `inspect --socket SOCKET [--pcap FILE]` | Collect packets from a launch |
| `stop NAME` | Request shutdown through systemd. The service sends ACPI, with termination on timeout |
| `backup NAME`, `restore NAME DATE` | Save or restore a stopped VM |
| `destroy NAME [--yes]` | Permanently remove a stopped working VM. Keep all saved dates |
| `nuke` | After confirmation, delete the store and cache including keys and backups |

Automatic color follows the stream receiving styled output. `virtdev disk`
uses stdout. Diagnostics use stderr. `virtdev list` emits a plain table.

## Backup and restore

The working VM always boots its own full disks. Only backups can depend on
other dates. Each date includes both disks, NVRAM, the guest contract and
the VM's SSH server key. RAM, host login keys, dotfiles, GPU approvals and
runtime files are excluded. Protect the archive like the guest's private
data. A local history shares the failure modes of its storage.

```bash
virtdev stop work
virtdev backup work
virtdev backup --list work
# Substitute an exact UTC date from the first column
date=2026-12-25/14-30-00
virtdev backup --flatten work "$date"
virtdev restore --replace work "$date"
```

| Operation | Effect |
|---|---|
| `backup [--differential] NAME` | Save differences from the newest full date. This is the default |
| `backup --incremental NAME` | Save differences from the newest retained date |
| `backup --full NAME` | Save an independent full copy |
| `backup --list NAME` | Print each UTC date and its parent or `full` |
| `backup --flatten NAME DATE` | Convert that date to full, retaining its identity and dependents |
| `backup --delete NAME DATE` | Permanently remove one date if no date depends on it |
| `restore NAME DATE` | Recreate a missing VM with its original name and server key |
| `restore --replace NAME DATE` | Also allow discarding an existing stopped VM and its unsaved changes |

The first capture is full. Restore takes an explicit `YYYY-MM-DD/HH-MM-SS`
and leaves the VM stopped. Restoring an earlier date leaves the history
in capture order. No two captures for one name can share a second. A chain
can contain up to 32 dates including its full root. Use `--full` or flatten
a parent before extending a chain at the limit.

Space savings depend on changed sectors. Expect a full comparison even
for a small delta. Allow temporary space for a complete disk pair alongside
the current pair during restore or flatten. Flatten dependent branches
you want to keep before deleting a parent. Listing checks metadata.
Restore verifies every file along the chosen branch.

**Exit 106 means inspect the storage result before retrying.** A command
can finish an interrupted publication, report `committed` or `unchanged`,
and stop without doing the new work. Even `backup --list` can reconcile
a pending date and remove its displaced files. To preserve recovery
evidence, copy the entire stopped store before invoking commands.
See [Publication and recovery](DESIGN.md#publication-and-recovery).

After `destroy`, `backup --list`, `path NAME backups` and `restore` remain
available. Any retained date reserves the name. Once the working VM and
last backup are gone, the name is free. Host configuration follows the name
and is reused automatically. A new install or clone gets a fresh server key.

## File transfer

```bash
virtdev transfer work ./assets :assets
mkdir -p exports
virtdev transfer work :build exports/
virtdev transfer work :build/ exported-contents
```

The first command uploads via rsync with checksums. Guest files can change
and failures may leave partial updates. The second command creates
`exports/build`. The third requires a directory source and creates
`exported-contents`. A host download only creates a **new** entry.
Existing entries, including dangling symlinks, block publication. Both
directions use batch SSH and skip interactive hooks.

Downloads stage and validate a bounded GNU tar stream on the destination
filesystem. The import preserves hardlink groups within the tree, rejects
escaping links and strips guest set-id bits. Extended attributes and ACLs
are outside the transfer format. Exit 16 means publication or sync could
not be confirmed. Inspect the target and the reported private stage before
retrying.

## SSH and hooks

`virtdev ssh` logs in as `dev` using the configured login key and pins the
guest's Ed25519 server key to `virtdev-NAME`. It uses its own configuration
and a fixed loopback connection. Raw `ssh -p` omits these checks. Port
numbers can be reused. If the backend exits, `status` shows `running-offline`
and the port is withheld. Use the console or stop and start the VM.

```bash
virtdev ssh work -- printf '%s\n' 'one argument' '--literal'
virtdev ssh work --client-option=-L127.0.0.1:8787:127.0.0.1:8787 \
  --client-option=-N --client-option=-oExitOnForwardFailure=yes
```

The second command stays in the foreground and fails if the forward cannot
bind. Client options must be self-contained. Only the exact `-o` option
above is accepted. Put command arguments after `--`.

Executable hooks live in `~/.config/virtdev/triggers/` and
`~/.config/virtdev/projects/NAME/triggers/`. The global hook runs first.
Both receive `VIRTDEV_PROJECT`, `VIRTDEV_PORT` and `VIRTDEV_SSH_KEY`.
`pre-ssh` emits SSH configuration on stdout. A failed pre-hook aborts with
80. If the project hook fails after global setup, the global `post-ssh`
runs for cleanup. After successful setup both post-hooks receive
`VIRTDEV_SSH_EXIT`, including on a failed SSH connection. Post-hook errors
produce warnings. Each invocation has its own timeout and stdout limit.
Keep diagnostics on stderr. Avoid leaving background jobs in the hook's
process group. Manage persistent listeners separately.

Configuration order is project hook output, global hook output,
`projects/NAME/ssh_config` and `ssh_config` under the configuration
root. This supports per-pane Unix socket forwarding and `SetEnv`. The
wrapper rejects `IdentityFile`, `CertificateFile`, `IdentityAgent`,
`PKCS11Provider`, `SecurityKeyProvider` and `Include` in the assembled
configuration. It disables agent forwarding and multiplexing. The normal
user `~/.ssh/config` is excluded.

## Networking

The installer uses `wan`. For ordinary starts, `--zone` takes precedence
over `~/.config/virtdev/projects/NAME/zone`. Missing or invalid default
files select `none`. An invalid explicit zone fails. `--unfiltered` is a
deprecated spelling for `--zone full`.

| Zone | Guest-initiated access |
|---|---|
| `none` | No egress |
| `wan` | Public destinations outside the host |
| `lan` | LAN and host destinations |
| `full` | Both LAN and WAN |

To expose one host service, save this as `~/.config/virtdev/zones/debug`
and start with `--zone debug`.

```text
base none
port 1234 tcp
```

The guest reaches the service via `10.0.0.1:1234` or `[fd00:7664::1]:1234`.
Custom host ports enable host-loopback mapping. A base of `lan` or `full`
already permits the host and exposes **all** loopback ports when mapping
is enabled. Use `none` or `wan` to limit access to listed ports. Changes
apply on the next start. See [network policy](network/CONTRACT.md),
[backend limits](network/linux/README.md) and the `virtdev-network(7)` manual.

### Packet inspection

Run `virtdev inspect --socket /private/inspect.sock --pcap /private/traffic.pcap`
in a private directory. After the collector reports readiness, pass
`--inspect /private/inspect.sock` to `start` or `install`. The default PCAP
limit is 16 MiB. Slow collectors can lose observations. Keep captures private.

### Dedicated GPU

Experimental on x86-64. Use `--gpu` on an individual project start for
headless rendering with a dedicated device. Ordinary starts keep the existing software path. An unsuccessful GPU request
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
if the store location changes. A check without this file lists display candidates.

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

## Configuration

Configuration lives under `${XDG_CONFIG_HOME:-~/.config}/virtdev`. Each
store keeps its own archive. One user can run a given name in only one
store at a time.

| Variable | Default | Accepted values or purpose |
|----------|---------|----------------------------|
| `VIRTDEV_HOME` | `~/.local/share/virtdev` | Store root. Defaults follow XDG_DATA_HOME |
| `VIRTDEV_SSH_KEY` | `${VIRTDEV_HOME}/ssh/id` | SSH private-key path |
| `VIRTDEV_CACHE` | `~/.cache/virtdev` | Defaults follow XDG_CACHE_HOME |
| `VIRTDEV_LOCK_DIRECTORY` | `${XDG_RUNTIME_DIR}/virtdev/locks`, else `${XDG_STATE_HOME:-~/.local/state}/virtdev/locks` | Use the same directory for commands sharing a store or transfer target. Cache and VM name locks have fixed per-user locations. |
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
| `VIRTDEV_TRIGGER_OUTPUT_MAX_BYTES` | `65536` bytes | Integer `1..1048576` bytes of stdout |
| `VIRTDEV_TRANSFER_MAX_BYTES` | `8589934592` bytes (8 GiB) | Integer `1..1099511627776`. Download logical-data ceiling |
| `VIRTDEV_TRANSFER_MAX_ALLOCATED_BYTES` | `10737418240` bytes (10 GiB) | Integer `1..2199023255552`. Preventive cap per materialized tree. Must also cover archive overhead |
| `VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES` | `53687091200` bytes (50 GiB) | Integer `1..10995116277760`. Preventive aggregate host transaction cap |
| `VIRTDEV_TRANSFER_MAX_ENTRIES` | `200000` entries | Integer `1..10000000`. Download-tree entries |
| `VIRTDEV_TRANSFER_TIMEOUT` | `3600` seconds total | Integer `1..86400` seconds |
| `VIRTDEV_TRANSFER_KILL_AFTER` | `5` seconds | Integer `1..60` seconds from TERM to KILL |
| `VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES` | `65536` bytes | Integer `1..1048576`. Bounded untrusted subprocess diagnostics for guest transport and host tar/rsync |

The transaction limit covers the archive and coexisting transfer stages.
It does not reserve disk space. `OVMF_CODE` and `OVMF_VARS` default to
firmware under `/usr/share/edk2/x64/`. See [Design](DESIGN.md) for disk
layout, recovery and lifecycle details.

## License

GNU Affero General Public License v3.0 — see [LICENSE.AGPLv3](LICENSE.AGPLv3).
