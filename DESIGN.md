# virtdev Design Document

## Purpose

`virtdev` is an automated Arch Linux ISO that installs a minimal headless
development VM on KVM/QEMU. The core motivation is hypervisor-level isolation
between JavaScript projects as a defense against npm supply chain attacks. Each
project gets its own thin qcow2 delta VM rather than relying on directory
separation or language-level sandboxing.

---

## Threat Model

The primary attack surface is npm (and similar language package registries).
Supply chain attacks in this space routinely exfiltrate credentials, read
source trees, and establish persistence. The mitigations available at the
language or OS level — sandboxed installs, permission systems, directory
separation — all share the same kernel and user session as the host. A
compromised package can break out of all of them.

Running each project in a separate KVM virtual machine raises the bar to a
hardware-assisted hypervisor escape, which is a qualitatively different and
much harder attack than escaping a namespace or a permission boundary.

The tradeoff accepted is operational overhead: virtual machines cost more to
create and manage than directories. `virtdev` exists to reduce that overhead to
the point where the isolation is practical for day-to-day development.

**Isolation scope:** host and inter-project isolation are hard boundaries. A
compromised guest must not reach the host or another project. Internet and LAN
egress are explicit user policy rather than an absolute security boundary:
projects start in zone `none`, and the user may grant `wan`, `lan`, `full`, or a
custom host-port zone when the workload needs it. Policy failure is fail-closed.

**Network backend:** every VM, including the installer, uses a per-VM rootless
`virtdev-net` process. The static `no_std` executable uses liblinux for Linux
syscalls, smoltcp for TCP/link control, and bounded datagram/echo pools. It owns
all host sockets and admits complete protocol/address-family/endpoint keys
before opening them. There is no TAP, SLIRP or alternate guest network path.

Zones retain their public meanings: `none` allows only local configuration and
host-initiated SSH; `wan` allows public non-host destinations; `lan` allows the
host and existing private/link-local/CGNAT LAN ranges; `full` allows both. Custom
zones add protocol-specific host ports. Built-ins retain disabled host-loopback
mapping; custom host holes enable it before applying the base policy. Host
classification queries the kernel, including publicly numbered local addresses.
IPv4-mapped IPv6 addresses are normalized before admission and host connects.

Unknown/invalid configuration, route-discovery failures, malformed frames and
resource exhaustion fail closed. Link/address/route notifications terminate the
backend and close admitted host sockets; QEMU remains offline until VM restart.
Host-to-guest SSH replies are tied to the accepted connection and never grant
new guest egress. Each VM has independent state and no shared flow authority.

The host-controlled runtime directory has mode 0700. It contains the network,
QMP, monitor and console sockets; none are exposed through guest devices. The
backend accepts one QEMU stream and never reconnects to reuse old flow state.

---

## Architecture Overview

The backend behavior and release gate are tracked in
[`network/CONTRACT.md`](network/CONTRACT.md).

### Two-Disk Design

Every VM uses two separate qcow2 disk images:

- `vda` — system disk. Contains the OS, bootloader, and installed packages.
- `vdb` — home disk. Contains `/home/dev` and all project work.

Separating the disks enables independent lifecycle management: the system disk
can be updated or shared without touching project state, and the home disk can
be detached from one VM and attached to another. This split is foundational to
the inheritance and update strategies described below.

### Partition Layout

**vda (system)**

| Partition | Size     | Filesystem | Mount    | Notes                          |
|-----------|----------|------------|----------|--------------------------------|
| vda1      | 512 MiB  | fat32      | `/efi`   | ESP                            |
| vda2      | 1024 MiB | fat32      | `/boot`  | XBOOTLDR, GPT type EA00        |
| vda3      | remainder | ext4      | `/`      | Dynamic: 100% of remaining disk |

**vdb (home)**

| Partition | Size     | Filesystem | Mount    | Notes                          |
|-----------|----------|------------|----------|--------------------------------|
| vdb1      | remainder | ext4      | `/home`  | Dynamic: 100% of disk, LABEL=home |

The home partition is mounted by label (`LABEL=home`) rather than UUID. This
makes it portable: any qcow2 home disk labelled `home` can be attached to any
project VM without modifying fstab.

### Boot

- Bootloader: systemd-boot
- Boot entry is written to XBOOTLDR (`/boot/loader/entries/arch.conf`)
- XBOOTLDR partition type EA00 is set at partitioning time via `sgdisk`

### Networking

- Live environment (ISO): `systemd-networkd` + `systemd-resolved`, Quad9 DNS
- Installed system: same stack, with `UseDNS=false` in the `[DHCPv4]` section
  so the guest ignores the DNS server advertised over DHCP and
  resolves via the fixed `systemd/resolved.conf.d/dns.conf` instead — Quad9 by
  default, set from an IPv4 or IPv6 literal in `VIRTDEV_INSTALL_DNS` at install
  time (`VIRTDEV_DNS` remains a compatibility alias)

### User

- Username: `dev`
- Passwordless sudo (`NOPASSWD: ALL`)
- All accounts locked (`passwd -l`) — no password-based login is possible
- SSH public key injected at install time via QEMU fw_cfg, installed to
  `/home/dev/.ssh/authorized_keys`

---

## Image Hierarchy and Inheritance

### Principle

qcow2 supports backing images: a child image records only the writes that
differ from its parent. This is the mechanism used to derive project VMs from
a sealed base without duplicating the full disk contents.

The architecture is intentionally flat: one sealed base, any number of project
VMs derived from it, no deeper chains. Each project VM is a single qcow2 delta
layer over the base on both disks.

**Note on backing file paths:** `qemu-img create -b` stores the absolute path
to the backing file inside the delta image. If `VIRTDEV_HOME` is moved or
renamed after project VMs have been created, all delta images will fail to
open. Recovery requires `qemu-img rebase` to update the stored paths.

**Note on backing file content:** qcow2 records only a path to the backing
file, not a checksum, generation counter, or any other integrity seal of its
content. At open time QEMU resolves the path, reads whatever file is there,
and serves the composed view. If the file behind the path has been replaced
between the delta's creation and its next open (the exact thing
`virtdev-maintain` does), QEMU will not detect it. The generation counter
described under "Base System Maintenance" is virtdev's own integrity seal
layered on top of qcow2 to close this gap.

### The Base Image

The base image is produced by `virtdev-install` followed by `virtdev-seal`.
After sealing, the images are marked read-only (mode 444) and live in
`${VIRTDEV_HOME}/system/`:

```
system/
  system.qcow2   (read-only)
  home.qcow2     (read-only)
  nvram          (read-only)
```

No project VM writes to these files. Project VMs hold delta images that record
divergences from the base.

### Project VMs

Each project VM created by `virtdev-create` holds:

```
projects/<name>/
  system.qcow2   (delta over system/system.qcow2)
  home.qcow2     (delta over system/home.qcow2)
  nvram          (per-project UEFI variable store copy)
  port           (SSH forwarding port, present while running)
  monitor.sock   (QEMU HMP monitor socket, present while running)
  qmp.sock       (QEMU QMP control socket, present while running)
  console.sock   (serial console socket, present while running)
  network.sock   (QEMU network transport socket, present while running)
  qemu.state     (QEMU PID/start ticks bound to the supervisor identity)
```

### System Disk Mode

Virtdev currently implements delta mode only.

The project's `system.qcow2` is a writable delta over the sealed base. The
guest can install packages, modify system files, and generally treat the system
disk as writable. Updates to the base image do not propagate to existing
project VMs automatically.

### Proposed Shared Read-Only Mode

Shared read-only mode is not implemented or selectable. The intended design is
recorded here so future CLI, guest-image, and QEMU work has one contract.

The project VM opens the sealed `system/system.qcow2` directly, without a
writable delta layer. The guest mounts `/` read-only. Mutable system paths
(`/var`, `/tmp`, etc.) are handled via tmpfs, enabled by passing
`systemd.volatile=state` on the kernel command line.

In this mode:
- Writes to the system disk are not possible from within the VM
- An update to the base image is picked up on the next boot of any VM using
  this mode, with no migration or rebasing required
- The tradeoff is that `pacman -S` and similar operations cannot persist;
  all software provisioning must happen via the home disk or be baked into
  the base image

The base image is intended to support this mode without modification.

**Note on `/etc/machine-id`:** in shared read-only mode, all VMs sharing the
same base will present the same machine ID. This is acceptable for development
use but worth knowing if any tool relies on it for namespacing.

**Note on unclean shutdown:** ext4 requires journal replay on unclean shutdown,
which needs write access. The base image must be cleanly shut down before
sealing. Maintenance QEMU runs with `-no-shutdown` and `-action panic=pause`;
`virtdev-maintain` requires QMP `query-status` to report `status=shutdown` and
`running=false`, then asks QEMU to quit and proves its systemd unit terminated
successfully. A bare QEMU exit status—including zero from monitor `quit`—is not
accepted as guest-shutdown evidence.

This is positive **guest-originated shutdown evidence**, not attestation that a
particular userspace finalizer ran: a privileged guest can request emergency
poweroff without completing normal systemd shutdown services. The maintenance
guest is trusted; a future stronger contract can add a per-boot, nonce-bound
finalizer acknowledgement after its last sync step.

### Home Disk

The home disk always has a writable delta per project VM. The home disk is not
shared directly across VMs; home disk portability is achieved by the
`LABEL=home` fstab entry, which allows a home disk from one project to be
detached and attached to another.

---

## Base System Maintenance

`virtdev-maintain` boots the sealed base for maintenance:

1. Copies `system/` to a staging area, makes files writable
   (`cp --reflink=auto` for instant COW clones on btrfs/XFS)
2. Boots the staging images as a systemd user service
3. Runs the provision hook if present (non-fatal)
4. Takes inventory if present (captures diffable state for later comparison)
5. User performs maintenance in a separate terminal: `pacman -Syu`, etc.
6. User powers off the virtual machine: `sudo poweroff`
7. After QMP positively confirms guest shutdown and QEMU exits successfully,
   if inventory was captured: boots a second time, captures inventory again,
   and requires the same shutdown proof before showing a diff
8. User confirms reseal; `virtdev-exchange` flushes the staged filesystem,
   atomically swaps `system/` and `maintenance/` via `renameat2(2)` with
   `RENAME_EXCHANGE`, then flushes the exchanged namespace before the old tree
   is eligible for cleanup

The namespace commit point is the `renameat2` syscall — a single atomic
operation that swaps the two directory names. Durability is a separate part of
the protocol: `syncfs` commits staged image bytes and metadata before the
exchange and commits the exchanged namespace afterward. The generation counter
increment and `chmod 444` are applied to `maintenance/` before those barriers.
A pre-exchange failure leaves the old `system/` authoritative; a
post-exchange-sync failure preserves both trees and refuses cleanup so the
operator can inspect them. After successful barriers, `system/` contains the
new images, generation, and read-only permissions even across power loss.

### Maintenance hooks

Two optional hooks live in `${XDG_CONFIG_HOME}/virtdev/maintenance/`:

- **`provision`** — runs inside the guest after SSH is up. Sets up
  dotfiles, tools, and other environment configuration that should be
  baked into the sealed base. Executed via `virtdev-ssh maintenance --
  bash -s < provision`. Non-fatal: a failure prints a warning and
  continues to the interactive session.

- **`inventory`** — runs inside the guest to capture diffable system
  state (e.g., `pacman -Q`, file trees). Executed twice: once before
  the interactive session (Boot 1) and once via a second boot after
  the user powers off. The diff of the two captures is shown before
  the reseal prompt. Non-fatal when the hook is absent, when the
  before-capture itself fails, or when the second boot fails to
  start (the images were never opened and stay clean): in those cases
  the second boot and diff are skipped and the reseal proceeds
  normally. However, if the second (inventory) boot launches and then
  lacks shutdown proof (e.g. SSH never came up and the boot was force-stopped,
  whether QEMU reports exit 0 or a signal-derived status), the reseal is
  refused (`error 24`) to avoid sealing a
  potentially dirty image into the base; the maintenance staging is
  preserved so the session can be retried.

Both hooks can be suppressed per-invocation: `--no-provision`,
`--no-inventory`.

After resealing, current project VMs do not pick up changes. Rebuild them with
`virtdev-destroy` + `virtdev-create` followed by the provision script.

**Warning:** after a reseal, existing delta-mode project VMs hold deltas
created against the old base content. qcow2 does not validate backing file
content identity — QEMU would silently compose the delta against the new
base, which may produce filesystem corruption. `virtdev-start` detects this
via a generation counter (`system/generation` vs `projects/<name>/generation`)
and refuses to boot a project VM whose generation does not match the current
base. Back up coupled projects before resealing, then recreate them from those
exact snapshots; `virtdev-upgrade` performs that sequence. Never destroy a
mismatched project when its disks are the only remaining copy of needed data.
Detached projects (see `virtdev-detach`) are exempt — their standalone images
have no backing file dependency and `virtdev-start` skips the generation check.

**Note on NVRAM:** each project VM owns a copy of `nvram` taken from
`system/nvram` at `virtdev-create` time. A subsequent `virtdev-maintain`
can update `system/nvram`, but project NVRAMs are not refreshed — they
continue to hold their original copy. This is intentional for UEFI
variable state (boot entry selection, secure-boot variables on hosts that
use them), which should be per-VM rather than inherited; but it does
mean an NVRAM-level change made during maintenance (e.g. a new default
boot entry in systemd-boot) is only picked up by projects on
destroy-and-recreate, not by a plain restart. In practice this is a
non-issue for the current headless configuration, where nothing writes
to NVRAM after install.

---

## Provisioning

Project VMs are designed to be expendable. The intended workflow is:

1. `virtdev-create <project>` — derive a new VM from the sealed base
2. `virtdev-start <project>` — start the VM
3. Run a user-supplied provision script via `virtdev-ssh` — install
   project-specific tools, clone repos, set up dotfiles
4. Develop

If the VM accumulates unwanted state or needs to pick up a base system update,
the correct response is `virtdev-recreate <project>`, which orchestrates
backup → stop → destroy → create → start → wait → provision → restore in one
command. The provision script lives at
`~/.config/virtdev/projects/<name>/provision` (or is passed explicitly with
`virtdev-recreate --provision <path>`) and is invoked via
`virtdev-ssh <name> -- bash -s` on the fresh VM. The provision script makes the
destroy-recreate cycle fast and repeatable.

Dotfiles are not a special case in this model. A symlink farm applied by a
Makefile in the provision script is the recommended pattern. Intermediate qcow2
layers for dotfiles add chain depth for no meaningful benefit unless setup is
slow enough to be worth amortizing, which a symlink farm is not.

---

## SSH Configuration

The installed system runs a hardened `sshd`:

- ed25519 host key only
- Pubkey authentication only; password, keyboard-interactive, GSSAPI,
  Kerberos, and host-based authentication all disabled
- `AuthenticationMethods publickey`
- CBC ciphers disabled (`-*-cbc`)
- NIST ECDH kex algorithms removed
- Weak MACs removed
- `AllowUsers dev`
- `AcceptEnv VIRTDEV_*` — allows the host to set `VIRTDEV_*` environment
  variables in the guest session (used by pre-ssh triggers to pass
  per-session context like socket paths)
- `StreamLocalBindUnlink yes` — removes stale unix socket files before
  binding `RemoteForward` sockets (defense in depth for crash recovery)
- `PermitRootLogin no`
- `UsePAM yes` (required on Arch)
- Passes ssh-audit with all green (verified 2026-04-02; re-verify after
  adding `AcceptEnv` and `StreamLocalBindUnlink`)

The installer scrubs persistent host keys after customization. On the host,
each project has a private ed25519 key and an exact `virtdev-<project>`
known-host entry under `projects/<name>/ssh-host/`. QEMU injects that key with
fw_cfg; `virtdev-ssh-hostkeys` validates it, installs it under `/run`, scrubs
any persistent keys, and blocks `sshdgenkeys` from recreating them. A project
keeps its identity across restarts. Move rebinds only the alias inside its
journaled rename; recreate gets a new identity. Maintenance creates and removes
a fresh host-side identity around each proven-terminal boot.

This binding matters even on loopback: ports are reused, so a listener at the
right numeric endpoint is not proof that it is the intended VM. Every SSH path
uses the shared `ssh_transport_argv` policy: strict checking, project-local
known-host state, exact alias, ed25519 host algorithms, fixed client key and
port, disabled agent/GSSAPI credential forwarding, and no global known hosts,
host-IP lookup, DNS lookup, update, or control socket. Command-line policy takes
precedence over the assembled config.

`virtdev-ssh` still assembles per-project trigger output, system trigger output,
per-project config, and system config through `ssh -F`; `~/.ssh/config` is
excluded. Identity-source and include directives are rejected before the
connection so the fixed client key remains exclusive. Explicit client options
use a bounded, one-token `--client-option=<option>` channel before the
destination. Only selected forwarding/session options are accepted. Remote
argv follows `--` unchanged;
policy overrides, backgrounding, and modes that bypass the connection are
rejected. Polling, rsync, backup, restore, transfer, and maintenance use the
same transport builder.

Host and guest helpers are a matched transport contract. The installer emits
`capability:ssh-host-identity=1` before `complete`; the host records an exact
`guest-contract` marker, seal promotes it, and create copies it into each
project. Start requires the project marker (including detached projects), while
maintain, recreate, and upgrade preflight the base marker. Older helpers ignore
the injected key—and old maintenance chooses a random key—so no authenticated
automatic bootstrap exists. Migration uses the previous host version for
backup, then a current ISO/base and project recreation or restoration; insecure
host-key fallback is never attempted.

**Serial console autologin:** the serial console (`console.sock`)
auto-logs in as `dev` via a systemd drop-in on `serial-getty@ttyS0`.
This provides emergency access when SSH is unavailable (e.g., broken
networking or sshd misconfiguration inside the guest). The socket is
host-local and requires `socat` to attach, so autologin does not
weaken the security boundary.

---

## VM Runtime

Project VMs run as transient systemd user services:

```
systemd-run --user --unit=virtdev-<project> -- \
  /usr/libexec/virtdev/virtdev-netexec --runtime-dir <project-directory> \
  --zone <resolved-zone> --forward <ssh-port> -- qemu-system-x86_64 ...
```

Because VMs are `--user` units, they live under the user's systemd manager.
Without lingering enabled (`loginctl enable-linger`), systemd tears down
the user manager — and every unit it owns — when the last login session
ends. An SSH disconnect, a closed terminal, or a network drop kills every
running VM. `virtdev-start` warns when lingering is not enabled.

QEMU flags of note:

- `-enable-kvm -cpu host` — hardware-assisted virtualisation
- `-machine q35` — modern PCIe machine type
- `-drive if=pflash ...` — OVMF firmware; OVMF_CODE read-only, per-project NVRAM copy writable
- `-netdev stream,id=net0,server=off,addr.type=unix,addr.path=<network.sock>` — connects QEMU to the
  per-VM backend through its private Unix socket. The shared network argv disables
  all virtio checksum/segmentation offloads and advertises MTU 1500. Installer,
  project and maintenance paths all use the same constructor.
- `-fw_cfg name=opt/virtdev/project,string=<name>` — injects the project name into the guest via QEMU firmware configuration; used for hostname setting. `validate_project_name` applies the stable 64-byte guest `HOST_NAME_MAX`; VM creation and launch separately check exact Unix-socket paths for the current `VIRTDEV_HOME`.
- `-fw_cfg name=opt/virtdev/ssh_key,file=<path>` — SSH public key (install time)
- `-fw_cfg name=opt/virtdev/timezone,string=<tz>` — timezone (install time)
- `-fw_cfg name=opt/virtdev/locale,string=<locale>` — locale (install time)
- `-fw_cfg name=opt/virtdev/keymap,string=<keymap>` — console keymap (install time)
- `-fw_cfg name=opt/virtdev/dns,string=<ip>` — DNS server (install time)
- `-fw_cfg name=opt/virtdev/packages,file=<path>` — extra packages (install time, optional)
- `-fw_cfg name=opt/virtdev/script,file=<path>` — custom install script (install time, optional)
- `-fw_cfg name=opt/virtdev/inventory,file=<path>` — user inventory script (install time, optional)
- `-device virtio-rng-pci` — entropy for the guest
- `-device virtio-serial` + `-device virtserialport` — progress channel (install time)
- `-virtfs local,...` — 9p pacman cache sharing (install and maintenance)
- `-display none` — headless
- Optional `start --gpu` adds one virtual PCIe root port and two
  `vfio-pci` functions on the same slot. See [dedicated GPU](#dedicated-gpu).
- `-chardev socket ... -monitor` — QEMU HMP monitor via Unix socket (virtdev-stop's
  ACPI `system_powerdown`, interactive `virtdev-monitor`)
- `-chardev socket,id=qmp,...,server=on,wait=off -mon chardev=qmp,mode=control` — host-side
  QMP control channel; `virtdev-start` probes it with `query-status` to confirm QEMU actually
  launched before publishing the port. Maintenance additionally launches with
  `-no-shutdown` and `-action panic=pause`, requires QMP's durable `shutdown`
  runstate, and only then sends QMP `quit`. Host-only, guest-unreachable (bound
  only to `-mon`, no guest `-device`), same exposure class as the HMP monitor
- `-chardev socket ... -serial` — serial console via Unix socket

Stopping a VM sends `system_powerdown` via the monitor socket (ACPI power
button), waits for the systemd unit to exit, and falls back to SIGTERM if the
guest does not halt within the configured timeout.

The monitor write is unidirectional (`socat -u`) so a guest that receives the
ACPI event but fails to act on it — wedged kernel, masked `poweroff.target` —
cannot cause `virtdev-stop` to hang waiting for QEMU to close the socket.
`VIRTDEV_STOP_TIMEOUT` bounds the is-active polling loop, and SIGTERM is
always reachable.

The paragraph above is the foreground `virtdev-stop` path. A virtual machine
can also stop without a foreground `virtdev-stop` — a guest-initiated
`poweroff`, or an external `systemctl --user stop virtdev-<project>`. Systemd
passes its authoritative `$MAINPID` and the launch-time monitor path to the
private hook. The lock-free helper requires the unit to be `deactivating`,
sends one best-effort ACPI `system_powerdown`, and waits for that same process
to exit without touching runtime controls. Escalation is driven by systemd's
own `TimeoutStopSec`, which `virtdev-start` pins to `VIRTDEV_STOP_TIMEOUT` on the
transient unit (`--property=TimeoutStopSec=`) so the hook path and the
foreground path escalate on the same bound. Port and socket cleanup is
deferred to the next
`virtdev-start` sweep or a later foreground `virtdev-stop` (see Port
Allocation).

The transient unit is **not** launched with `--collect`. Leaving the default
`CollectMode=inactive` in place means that a failed unit persists until
`systemctl reset-failed` is called, so `virtdev-stop` can reliably query
`ExecMainStatus` and `ActiveState` after the wait completes. `virtdev-stop`
reports QEMU's final exit status alongside the stop confirmation and asserts
that the unit has reached a terminal state (`inactive` or `failed`) before
removing sockets. A host SIGTERM may surface as a signal-derived status or as
0 when QEMU handles the signal; neither value proves guest shutdown.
`virtdev-start` calls `reset-failed` before `systemd-run` to clear any residual
state from a previous failed start.

### Dedicated GPU

Of the VM launch paths, only an ordinary project's explicit `start --gpu`
consults the host policy. The emulated VGA device stays available to OVMF.
The Python helper reads at most 4096 bytes from an owner-controlled JSON
file, rejects duplicate or unknown fields and compares the entire profile
with a fresh inventory. No value from the file becomes a free-form QEMU
option. The approved owner is a canonical store and project name. Reusing
that name requires the same trust in the replacement guest. The operator
controls the policy and the whole host account can access any delegated
device. Keep the device on VFIO between launches.

The supported topology is a secondary display controller at function 0
with HDA at function 1 on a dedicated downstream bus. Their native IOMMU
group may include the upstream bridge. The checks require a translated
default domain, at most MSI reservations, a reported reset method, remapped
x86 IRQs and the safe VFIO type1 backend. The reset method only establishes
what the kernel can attempt. A guest can change device state across boots.
Direct assignment avoids a host graphics renderer but retains the platform
firmware, PCI, IOMMU, VFIO, KVM and QEMU trust boundaries.

Under the store lock, before removing stale runtime controls, the launcher
freezes the PCI identities and live group. A disposable service probes the
actual MEMLOCK allowance, available memory, QEMU device support and
[VFIO group viability](https://docs.kernel.org/driver-api/vfio.html).
The supervisor repeats the checks using the same selection in the actual
unit before starting either child. The probe closes the group descriptor
without attaching a container. The kernel arbitrates competing QEMU opens.
Failure during preflight exits 25. Ordinary launches keep the original
resource limits, deadlines and command line.

After network and QMP readiness, the GPU path checks the live supervisor
and QEMU identities around a bounded QMP observation. It verifies the
virtual port and both VFIO types, realized properties and host addresses.
An unconfirmed attachment exits 26 through the normal failed-start cleanup
before publishing the port. `gpu status` uses the same observation even if
the policy has been removed. Guest driver readiness is a separate check.

### Per-VM networking and lifecycle

The private Bash `virtdev-netexec` supervisor starts the static Rust backend,
waits for `listening` on an inherited pipe, then starts QEMU. After the backend
has installed the connected stream reactor it sends `connected`. Only this
child owns the pipe writer. A diagnostic message or existing socket never
proves readiness. `network.state` records the backend PID, kernel start ticks,
state and SSH port; readers check live process identity and reject malformed
or stale records. Project start combines that proof with QMP running state
before atomically publishing `port`. Maintenance checks it after each SSH boot.

The supervisor remains systemd's main process and returns QEMU's exit status.
`qemu.state` records QEMU's PID and kernel start ticks alongside the supervisor's
PID and start ticks. `virtdev pid` validates both live identities against the
unit's current main process before returning the QEMU child PID.
Its children occupy the same unit. A backend death after readiness closes the
sole Ethernet transport and leaves QEMU offline; status/list report
`running-offline`. VM restart recreates all state. Startup failures are bounded
and do not publish an SSH port. The `launch.phase` marker distinguishes reserved
supervisor failures from identical numeric QEMU exit codes.

Systemd unit termination remains the authority for project/maintenance control
cleanup. Direct installer cleanup additionally compares `network.owner` with
`network.stopped`, which the supervisor publishes only after reaping both
children. Missing proof after SIGKILL preserves installation state. The
supervisor's TERM/KILL/reap path is bounded and treats unreadable process state
as indeterminate.

DHCPv4 leases `10.0.0.2/24`, gateway `10.0.0.1`, MTU 1500 for one hour; IPv6 RA
supplies `fd00:7664::/64` via `fe80::1`, with SLAAC and NDP. TCP shares one
smoltcp interface with local control traffic. UDP maintains connected host
sockets, one full-datagram reassembly slot and one reply slot, including IPv4
and IPv6 fragmentation. Echo uses unprivileged Linux ping sockets with bounded
pending sequences. UDP refusal/unreachable/MTU errors are translated back to
valid guest ICMP/ICMPv6 quotes. See the backend guide for packet-form limits.

Zone files are read as bounded complete text from the user's config directory;
there is no root manifest or reload service. Each backend retains its policy
for its lifetime. `virtdevnet-<zone>.slice` records the launch zone for display
and rebuilds, outside the old firewall's `virtdev.slice`. Slices confer no
network admission authority. The compatibility `--unfiltered` option selects
`full` through the same backend.

`virtdev inspect` receives versioned complete-frame datagrams and optionally
writes a size-capped PCAP. Captures include directions, denial outcomes and
loss counts. The backend makes one nonblocking observation attempt per frame;
a stalled collector cannot grow queues, stall forwarding or widen admission.

## Concurrency and Locking

Locks live outside the data they protect:

```
${XDG_RUNTIME_DIR}/virtdev/locks/store-<sha256>.lock
${XDG_RUNTIME_DIR}/virtdev/locks/cache-<sha256>.lock
${XDG_RUNTIME_DIR}/virtdev/locks/transfer-target-<sha256>.lock
```

The fallback is `${XDG_STATE_HOME:-~/.local/state}/virtdev/locks`; an
explicit `VIRTDEV_LOCK_DIRECTORY` overrides both. Each hash includes its lock
domain and canonical protected path, so aliases collide while distinct stores,
caches, and host publication targets remain independent. Stable lock files
survive deletion of the protected data.

Store locks use fd 9. A compatibility lock on `${VIRTDEV_HOME}/lock` uses
fd 7 for compatibility with older clients. Cache operations
use fd 8. Download publication uses fd 6 and a per-canonical-target
`transfer-target-<sha256>.lock`. `virtdev-iso` and `virtdev-nuke` therefore
cannot mutate the same build tree concurrently, and two downloads cannot
publish concurrently to one host target.

`flock -n` fails immediately with exit 75. Setup failures use exit 76.
Holder records are one bounded PID line, and maintenance detection reads at
most 512 bytes from `/proc/<pid>/cmdline`. The contention message prints the
exact primary path.

`virtdev-recreate` and `virtdev-upgrade` hold one store lock across their
whole transaction. Lock-aware children verify and reuse the inherited
descriptors, covering backup, restore, provisioning, maintenance, and every
inter-step boundary without self-deadlock.

Store-lock users are install, seal, maintain, create, start, stop, destroy,
detach, move, key, recreate, upgrade, and nuke. ISO uses only the cache lock;
nuke takes store then cache. Direct list/status/SSH/wait/console/transfer/
backup/restore commands do not acquire a store lock; a download transfer does
acquire its target lock. `virtdev-stop
maintenance` keeps its explicit lock exception so it can stop the session
whose parent holds the store lock.

`virtdev-start` retains its lock until systemd reports the transient unit
active. `virtdev-maintain` retains it for the full maintenance session.

---

## Implementation: Shared Library System

`bin/virtdev-*` are the entry points; cross-cutting helpers used by
more than one entry point live in `lib/virtdev/*` and are sourced
into the script's shell at start-up rather than reimplemented per-script.
This is mechanical deduplication of identical boilerplate, not an
extension point: the libraries are internal-only and have no stable API.

The mechanism is bash 5.3's `source -p <colon-search-path> <name>`,
which lets a script source a library by name without computing or
hardcoding its path. Each script in `bin/` opens with a 2-line
bootstrap that sources `lib/virtdev/import`, which provides
`virtdev_library_directory`, `virtdev_bin_directory`,
`virtdev_loaded_libraries`, and the `import()` function. The script
then issues `import` calls for the libraries it uses.

The same `<bin>/../lib/virtdev` relative path resolves correctly for
both the dev tree (`~/dev/virtdev/bin → ~/dev/virtdev/lib/virtdev`)
and the pacman-installed package (`/usr/bin → /usr/lib/virtdev`),
because `readlink -f` follows symlinks and normalises to the script's
actual location. PKGBUILD installs `lib/virtdev/*` as a sibling of
`/usr/bin/`, mode 644, and declares `bash>=5.3` in `depends`.

### Current libraries

| Library | Purpose | Reserved exit codes |
|---------|---------|---------------------|
| `import` | bootstrap module sourced by every script; provides `virtdev_library_directory`, `virtdev_bin_directory`, `virtdev_loaded_libraries`, and `import()` | none |
| `error` | terminal failure helper used by every script (`error <code>` with message via stdin/heredoc) | none (caller-supplied) |
| `validate` | input validation (`validate_project_name`) | 2 |
| `arguments` | declarative flag parsing and usage generation (`arguments_parse`, `arguments_usage`); universal `--help` and `--color` handling | 64 |
| `integer` | canonical bounded-positive-decimal predicate (`integer_is_bounded_positive`) | none (predicate status) |
| `deadline` | shared absolute-monotonic-deadline subprocess execution and capture with TERM/KILL supervision | 124, 125 (returned; otherwise child status) |
| `ip` | IPv4/IPv6 literal predicate (`ip_literal_is_valid`) | none (predicate status) |
| `lock` | canonical store, cache, and transfer-target `flock(2)` domains, including `lock_acquire_transfer_target`, inherited composition, and bounded diagnostics | 75, 76 |
| `ssh` | Guest-contract checks, project host identities, strict shared transport argv, rsync wrapper, and bounded polling | 77, 78, 103, 104, 105 |
| `diagnostic` | bounded, sanitized stderr capture and emission for untrusted subprocesses, including guest transport and host tar/rsync (`bounded_stderr_run`, `bounded_stderr_emit`) | 1, 2, 125 (returned; otherwise child status) |
| `enumerate` | strict bounded NUL-record capture and sorting (`enumerate_nul_sorted`) | 2, 3, 4 (returned) |
| `snapshot` | enumerate, count, and select virtdev-backup snapshot directories (`snapshot_directory`, `snapshot_list*`, `snapshot_count`, `snapshot_any`, `snapshot_latest`, `snapshot_validate_format`) | 79 |
| `trigger` | run user-supplied trigger scripts at explicit lifecycle points (`trigger_fire`); bounds execution and stdout before returning text through namerefs | 80 |
| `trigger-runner` | internal bounded trigger pipeline and status reporting to its supervisor | none |
| `port` | SSH forwarding port file reading and validation (`port_require`, `port_read_lenient`, `port_in_use`) | 81, 87 |
| `manifest` | resolve and normalize backup manifests; reject parent escapes and intermediate restore symlinks | none (caller-supplied) |
| `backup-guest` | guest-side backup archive producer; rejects intermediate symlinks while preserving a final symlink object | 40 (returned) |
| `frozen-input` | bounded durable copies and digest revalidation for inputs crossing irreversible phases | 40, 41, 42, 43, 44 (returned) |
| `gpu` | host GPU policy, VFIO service checks and explicit project launch settings | none |
| `mount` | locate containing and nested mounts before recursive operations | none (caller-supplied) |
| `machine` | resolve project and maintenance machine targets into explicit kind, unit, data-root, and runtime-root descriptors; owns authoritative single-machine state mapping and fail-closed predicates | 2, 3 (returned) |
| `project` | enumerate projects and enforce ordinary-project data operations (`project_require_ordinary`, batch state, generation and detached-state readers); compatibility state predicates delegate to `machine` | 3, 82 |
| `network` | Bounded rootless zone configuration, immutable backend policy argv, zone slice naming and live-machine enumeration | 83, 84, 86 |
| `runtime` | single source of truth for a machine's ephemeral host-side artifacts — the monitor/console/network/qmp sockets, atomic `port` readiness signal, `launch.phase` provenance, and backend identity/termination records | none |
| `lifecycle` | nonterminating machine lifecycle service: activation/QMP readiness with unit ownership checks, atomic readiness publication, terminal proof, and fail-closed runtime cleanup; callers map structured statuses to CLI exits | structured return statuses |
| `recreate-result` | stable recreate results and phase/state mappings shared with orchestrators | 20–29 |
| `stop-result` | shared stopped-with-incomplete-cleanup result | 7 |
| `qemu` | shared QEMU argv construction; the network-isolation security boundary keeping `start` and `maintain` flags byte-identical | none |
| `qmp` | bounded QMP client for running state, VFIO device identity, guest shutdown and quit. Lifecycle ownership decisions remain outside the transport | none |
| `confirm` | interactive confirmation prompts (`confirm_word`, `confirm_proceed`) | none (caller-supplied) |
| `terminal` | terminal-aware output via terminfo/tput (`terminal_init`, `terminal_write`, `terminal` array); lazy-inits on first `terminal_write` call using the color mode from `arguments_parse` | none |

Libraries are self-contained: each imports its own dependencies
(e.g., `validate` imports `error` because it calls `error()` on
invalid input) and self-defaults the env vars it reads (e.g., `lock`
defaults `VIRTDEV_HOME`). The bootstrap's idempotency guard makes
redundant imports harmless. Library-owned exit codes are reserved by
the library and documented in its header; consumers do not override
them, so the same error condition produces the same exit code in
every script. `port_require`, for instance, raises the absent-port
condition as a fixed `87` (and a corrupt file as `81`) rather than
accepting a per-script code, so "no port assigned" reports identically
from `virtdev-ssh`, `virtdev-port`, `virtdev-wait`, `virtdev-transfer`,
`virtdev-backup`, and `virtdev-restore`.

The full discipline rules (no top-level side effects, function
naming convention, `local` everywhere, `readonly` for true
constants only, header comment format) are documented in
`CLAUDE.md`.

---

## Port Allocation

SSH forwarding ports are assigned at virtual-machine start time and recorded
in `projects/<name>/port`. The port file is written LAST, only after QEMU is
confirmed running (the mandatory QMP `query-status` liveness probe; a host
missing the declared `socat` or `jq` dependency refuses launch first) and the
backend's `network.state` proves readiness with a matching live PID/start
identity and SSH port. The backend reports readiness only after accepting
QEMU's network stream. This applies in every zone; slice membership carries
zone metadata, with no readiness authority. Thus
`port file exists ⟹ QEMU and its backend were confirmed ready`, never a false green
from a launch that failed after the unit went active. A foreground
`virtdev-stop` removes the port file (and the per-project sockets) once the
unit reaches a terminal state, and `virtdev-start`'s cleanup-on-failure trap
removes it on failed activation. A guest-initiated `poweroff` or an external
`systemctl --user stop`, however, stops the unit through the `ExecStop`
private ACPI hook, which deliberately skips that cleanup (see Stopping a VM),
so the port file can linger past an inactive unit until it is swept.

The port file is therefore the running signal only *while the unit is
active*: every consumer (`virtdev-ssh`, `virtdev-port`, `virtdev-list`) gates
on the systemd unit's active state before it uses the port to reach the
guest, so a port file that outlives its unit is never acted on. A port file
left behind by the deferred-cleanup path is harmless stale state — the next
`virtdev-start` clears it (and stale sockets) only after observing `inactive` or
`failed`, then rechecks that terminal state at submission. A stale wrong port
therefore never survives into the launch window; it
then writes the correct port only after confirming liveness, and a failed
start removes it via the cleanup trap. A foreground `virtdev-stop` removes it
too. Auto-assignment finds the lowest port >= 2222 not currently bound
on the host. Explicit port assignment is
supported via `virtdev-start <project> <port>`; `virtdev-start`
verifies the port is free before launching QEMU.

`virtdev-maintain` hardcodes its forwarding port to 2222, the same
value the auto-assignment loop starts from. This is safe because
`virtdev-maintain` holds the exclusive virtdev lock and refuses to
run while any project VM is active, so no project can hold 2222
during a maintenance session.

---

## Command Reference

| Command            | Description                                                  |
|--------------------|--------------------------------------------------------------|
| `virtdev-key`      | Generate ed25519 key pair for VM authentication              |
| `virtdev-iso`      | Build the Arch Linux installation ISO via mkarchiso          |
| `virtdev-install`  | Boot ISO in QEMU, install base system to fresh qcow2 disks   |
| `virtdev-seal`     | Promote installation images to read-only sealed base         |
| `virtdev-maintain` | Boot sealed base for maintenance, reseal after poweroff       |
| `virtdev-move`     | Rename a project (directory rename, backups, markers)         |
| `virtdev-create`   | Derive a project VM from the sealed base                     |
| `virtdev-gpu`      | Generate a host policy, check VFIO prerequisites or query live attachment |
| `virtdev-start`    | Start a project VM as a transient systemd user service; assigns SSH port |
| `virtdev-stop`     | Clean ACPI shutdown; SIGTERM fallback                        |
| `virtdev-ssh`      | SSH with strict project identity; separates bounded client options from remote argv |
| `virtdev-transfer` | Copy files; bounded downloads are atomically published on the host |
| `virtdev-console`  | Attach to the serial console via socat                       |
| `virtdev-wait`     | Poll until SSH is accepting connections post-start            |
| `virtdev-list`     | List all projects with port, status, and generation          |
| `virtdev-status`   | Print `running`, `running-offline`, `stopped`, `starting`, `stopping`, or `unknown` |
| `virtdev-port`     | Print the SSH port of a running project VM                   |
| `virtdev-pid`      | Print the QEMU process ID of a running project VM            |
| `virtdev-path`     | Print the path to an existing, type-checked machine resource |
| `virtdev-disk`     | Show disk usage information for a project VM                 |
| `virtdev-log`      | Show journal logs for a project's systemd unit               |
| `virtdev-monitor`  | Attach to the QEMU monitor of a running project VM           |
| `virtdev-generation` | Print the base or project generation counter               |
| `virtdev-stale`    | List projects with stale base generation                     |
| `virtdev-destroy`  | Delete a project VM and its disks (requires typing name)     |
| `virtdev-nuke`     | Delete all virtdev data (requires typing "nuke")             |
| `virtdev-backup`   | Snapshot user-curated guest-side paths to a host-side timestamped directory |
| `virtdev-restore`  | Restore a snapshot into a running project VM                |
| `virtdev-recreate` | Backup, destroy, recreate, optionally provision, and restore in one command |
| `virtdev-upgrade`  | Back up all projects, maintain the base, rebuild all projects on the new base |
| `virtdev-detach`   | Convert a project's delta images into standalone images, removing base dependency |

---

## Environment Variables

The public environment interface is:

| Variable | Default | Accepted values or purpose |
|----------|---------|----------------------------|
| `VIRTDEV_HOME` | `${XDG_DATA_HOME:-~/.local/share}/virtdev` | Data directory |
| `VIRTDEV_SSH_KEY` | `${VIRTDEV_HOME}/ssh/id` | SSH private-key path |
| `VIRTDEV_CACHE` | `${XDG_CACHE_HOME:-~/.cache}/virtdev` | Cache directory |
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

Downloads reserve transaction capacity before capture, extraction, copying,
and merging. Their total timeout covers symlink streaming, manifests, and
publication; a committed target gets one bounded recovery window if validation
uses the deadline. Host publication strips guest set-id bits, preserves
hardlink groups and nanosecond metadata, and rejects an existing-directory
merge containing extended attributes or ACLs that cannot be preserved.

---

## Data Layout

```
${XDG_RUNTIME_DIR}/virtdev/locks/
  store-<sha256>.lock  canonical store lock (state-directory fallback)
  cache-<sha256>.lock  canonical cache lock (state-directory fallback)
  transfer-target-<sha256>.lock  canonical host publication-target lock

<host-download-stage-parent>/
  .virtdev-transfer.XXXXXXXX/  active transaction; preserved as ambiguous-publication evidence
    publication          NUL-delimited target, identity, and phase manifest
    publication.tmp      manifest publication temporary

<host-target-parent>/
  .virtdev-transfer-recovery.XXXXXXXX/  successful-overwrite recovery sibling
    publication          NUL-delimited target, identity, and phase manifest
    publication.tmp      manifest publication temporary
    previous             displaced target retained for open-handle safety

${VIRTDEV_HOME}/
  lock                  compatibility lock for older clients
  move.transaction      durable exact source/target journal for move recovery
  move.transaction.tmp.<pid>  move-journal publication temporary
  transactions/         private workflow transaction directories (mode 0700)
    recreate.<project>.<random>/
      provision         frozen provision input; preserved after some failures
    upgrade.<random>/
      <project>.provision  per-project frozen provision input
    maintain.<random>/  frozen hook inputs and bounded output captures
  ssh/
    id                  ed25519 private key (mode 600)
    id.pub              ed25519 public key (injected at install time via fw_cfg)
  system/               sealed read-only base images (mode 444)
    system.qcow2
    home.qcow2
    nvram
    generation          monotonic counter, incremented by each reseal
    guest-contract      proven guest/host transport version
  installation/         transient; present between virtdev-install and virtdev-seal
    system.qcow2
    home.qcow2
    nvram
    guest-contract      written only after the installer capability and clean exit
  maintenance/          transient; present while virtdev-maintain is active
    system.qcow2
    home.qcow2
    nvram
    guest-contract      copy of the sealed-base marker
  projects/maintenance/  transient maintenance virtual machine runtime directory (mode 0700)
    network.state        backend PID/start ticks, state and SSH port
    qemu.state           QEMU and supervisor PID/start identities
    network.owner        supervisor identity before any child starts
    network.stopped      matching identity after both children are reaped
    port                 hardcoded port 2222
    monitor.sock         QEMU HMP monitor socket (present while maintenance virtual machine is running)
    qmp.sock             QEMU QMP control socket (present while maintenance virtual machine is running)
    console.sock         serial console socket (present while maintenance virtual machine is running)
    network.sock         QEMU network transport socket (present while maintenance virtual machine is running)
  projects/
    <name>/
      system.qcow2      delta over system/system.qcow2
      home.qcow2        delta over system/home.qcow2
      nvram             per-project UEFI variable store
      generation        copy of system/generation at create time
      guest-contract    copied at create time; independent after detach
      ssh-host/         private host key, public key, exact-alias known_hosts
      .detach.transaction      identity-bound detach recovery journal
      .detach.transaction.tmp  detach-journal publication temporary
      system.qcow2.bak         journal-bound original system disk
      home.qcow2.bak           journal-bound original home disk
      system.qcow2.detach      uncommitted converted system disk
      home.qcow2.detach        uncommitted converted home disk
      generation.detach.tmp    detached-marker publication temporary
      port              SSH forwarding port (present while running)
      monitor.sock      QEMU HMP monitor socket (present while running)
      qmp.sock          QEMU QMP control socket (present while running)
      console.sock      serial console socket (present while running)
      network.sock      QEMU network transport socket (present while running)
      network.state     backend PID/start ticks, state and SSH port
      network.owner     supervisor identity before any child starts
      network.stopped   matching identity after both children are reaped
      qemu.state        QEMU and supervisor PID/start identities
      manifest       optional; user-curated manifest for virtdev-backup
                        (falls back to
                        ${XDG_CONFIG_HOME:-~/.config}/virtdev/projects/<name>/manifest
                        if absent here - config path survives virtdev-nuke)
  backups/
    <project>/
      <YYYY-MM-DD>/
        <HH-MM-SS>/
          project       source project name; virtdev-restore refuses
                        to apply a snapshot to a different project
          manifest      frozen manifest used for capture
          generation    mandatory canonical base generation at backup time
          tree/         extracted user content
        <HH-MM-SS>.partial/  transient; present during an in-flight backup

${XDG_CACHE_HOME:-~/.cache}/virtdev/
  virtdev.iso
  work/                 mkarchiso work tree (cleared on each build)
  profile/              assembled ISO profile (cleared on each build)

${XDG_CONFIG_HOME:-~/.config}/virtdev/
  ssh_config              system-level SSH config for all virtdev-ssh
                          connections. Lowest-priority static source.
  triggers/
    pre-ssh               system-level trigger fired before virtdev-ssh
                          connects. Stdout is SSH config lines.
    post-ssh              system-level trigger fired after virtdev-ssh
                          disconnects. Used for cleanup.
  maintenance/
    provision           optional bash script run by virtdev-maintain
                        after SSH is up (before the interactive session).
                        Sets up dotfiles, tools, etc. for the sealed base.
                        Non-fatal; suppressible with --no-provision.
    inventory           optional bash script run by virtdev-maintain
                        to capture diffable system state (e.g., pacman -Q).
                        Executed twice: before the interactive session and
                        via a second boot after poweroff. The diff is shown
                        before the reseal prompt. Non-fatal when absent,
                        when the before-capture fails, or when the second
                        boot fails to start (images stay clean). If the
                        second boot launches but lacks positive QMP shutdown
                        evidence or exits unclean, the reseal is refused to
                        protect the base (exit 24); the
                        staging is preserved for retry. Suppressible with
                        --no-inventory.
  projects/
    <name>/
      ssh_config          per-project SSH config. Overrides system-level.
      triggers/
        pre-ssh           per-project pre-ssh trigger; runs after system hook
        post-ssh          per-project post-ssh trigger; runs after system hook
      manifest       user-curated manifest, dotfile-friendly fallback;
                        used by virtdev-backup when a project-local
                        manifest is absent. Survives virtdev-nuke.
      provision         optional bash script run by virtdev-recreate
                        between start/wait and restore via
                        `virtdev-ssh <name> -- bash -s < provision`.
                        XDG-only (project-local would be wiped by
                        destroy before provision runs). Survives
                        virtdev-nuke. Overridable per-invocation
                        with `virtdev-recreate --provision <path>`.
```

Move and detach recovery is authorized only by a matching
`move.transaction` or `.detach.transaction` journal. Detach additionally binds
the original disk identities; a bare `.bak` file has no recovery authority.
Workflow directories under `transactions/` are normally removed. Recreate and
upgrade may preserve frozen provision inputs after failures in irreversible
phases, and abrupt host loss can leave any in-flight transaction directory for
inspection.

A successful transfer overwrite retains its recovery sibling so the previous
target remains named for open handles. Remove that directory manually only
after the new target is validated and all users or processes holding old
handles have stopped. An active `.virtdev-transfer.XXXXXXXX/` retained after an
ambiguous publication is evidence; inspect it and the target before any change.
Exit 16 during retention can leave both the active transaction and a partial
recovery sibling, whose manifests must be inspected together.

`virtdev-iso` refuses cleanup when mountinfo contains a mount at or below
`work/` or `profile/`. It atomically moves each tree to a root-owned quarantine
on the same filesystem, checks mounts again, and performs privileged deletion
only inside that locked directory. `virtdev-destroy` and `virtdev-nuke` also
refuse nested mounts and restrict recursive removal to one filesystem.

Networking creates no host-root state. New units use `virtdevnet-<zone>.slice`
for zone display; older slice names remain recognizable when rebuilding old
machines. Legacy service retirement is documented in `network/MIGRATION.md`.

`virtdev-backup` consults `projects/<name>/manifest` under
`${VIRTDEV_HOME}` first, falling back to the same relative path
under `${XDG_CONFIG_HOME}`. The first existing file wins.
Project-local wins because it is the more specific location; a
user who wants to experiment with a different manifest for one
VM can drop it there without touching dotfiles, and the edit
disappears with the VM on `virtdev-destroy` or `virtdev-nuke`.
Every backup run echoes the loaded manifest path to stderr so
there is no silent shadowing when both files exist.

---

## Known Limitations and Open Questions

- **Silent backing file divergence after maintenance.** After
  `virtdev-maintain` reseals the base, existing delta-mode project VMs hold
  deltas that were created against the old base content but whose backing file
  path now resolves to the new base. qcow2 does not detect this — QEMU
  silently composes the delta against the new content. The composed filesystem
  may be inconsistent if the delta contains any writes: ext4 metadata in
  the delta (block bitmaps, inode tables, extent trees, journal) references
  specific sector contents in the base that may have moved or changed during
  `pacman -Syu`, which can produce dangling references, fsck errors, or in
  the worst case a kernel panic at mount. The pacman database is a common
  trigger — if the project VM ever ran `pacman`, its database in the delta
  will disagree with the package files served from the updated base.
  **Mitigated:** a generation counter written by `virtdev-seal` and incremented
  by `virtdev-maintain` is recorded at `virtdev-create` time and checked at
  `virtdev-start` time. A mismatch causes a hard refusal with an actionable
  error message. The refusal is the right default even though it is
  technically over-broad: a project VM that has never written to its system
  disk has an empty delta and is functionally equivalent to a fresh
  `virtdev-create` against the new base, and any sectors the project did
  write are stored in the delta and returned as-is regardless of what the
  backing file contains at that offset. The risk is specifically the
  *intersection* of unmodified-by-project sectors that *did* change in the
  base — and there is no cheap way to compute that intersection at start
  time, so the generation mismatch is treated as conclusive.

- **System disk rebase after base update.** Project VMs in delta mode do not
  automatically pick up base system updates. The recommended path is destroy
  and recreate. Unsafe rebase (`qemu-img rebase -u`) is technically possible
  for VMs with minimal system-level writes, but is not officially supported and
  has no tooling. An alternative is `virtdev-detach`, which converts the
  project to standalone images — this preserves the current system state but
  requires the project to be updated independently going forward.

  `virtdev-detach` supports in-place rebase (`qemu-img rebase -b ""`) and
  convert-then-swap (the default). Both first durably write an identity-bound
  `.detach.transaction` journal. Convert recovery either finishes a proven
  swap or restores matching original/`.bak` inodes. In-place recovery cannot
  roll back rewritten images; it publishes `detached` only after both matching
  disk inodes are proven backing-free, and otherwise preserves the journal for
  inspection. A `.bak` file without the journal is untrusted.

- **Read-only root setup in base image.** The `systemd.volatile=state` kernel
  parameter is the intended mechanism. The base image configuration for this
  mode has not yet been implemented or tested end-to-end.

- **Home disk portability tooling.** The architecture supports detaching a home
  disk from one project and attaching it to another (LABEL=home fstab). No
  commands implement this yet.

- **Destroy-recreate loses state in delta-mode project VMs.** After
  `virtdev-maintain` reseals the base, delta-mode project VMs must be
  destroyed and recreated to absorb the update. Home-disk state that
  is not reproduced by a user-supplied provision script is preserved
  across this cycle by `virtdev-recreate`, which chains
  `backup + stop + destroy + create + start + wait + provision +
  restore` into a single command. The chain consults a per-project
  `manifest` (project-local first, XDG config fallback) for
  what to back up, and an optional XDG provision script
  (`~/.config/virtdev/projects/<name>/provision`, overridable with
  `--provision <path>`) for what to re-install. Each chain step is
  fail-fast with a step-specific recovery hint; the snapshot from
  step 1 is preserved across all failures except concurrent
  `virtdev-nuke`. Ephemeral projects without a manifest opt
  out via `virtdev-recreate --no-backup`.

- **Backup system scope.** `virtdev-backup` captures a bounded uncompressed tar
  stream and extracts it only after validating logical bytes and every explicit
  or implicit output path. `virtdev-restore` counts unique regular-file bytes
  and entries before transfer, rejects nested mounts and intermediate symlinks,
  and gives rsync the same filesystem boundary. Every snapshot owns its inodes
  independently, so editing one restore point cannot rewrite another. Guest
  capture likewise rejects an intermediate symlink beneath `/home/dev` while
  preserving a final selected symlink as an object.
  Snapshot publication is atomic no-replace and preserves the completed partial or
  committed final when publication cannot be confirmed. Not planned:
  compression, encryption at rest, automated
  retention or rotation policy, cross-project restore, system-disk
  backup, or glob/brace expansion in manifests. Per `DESIGN.md`'s threat model the host is trusted, so
  encryption adds complexity without matching a real adversary. The
  manifest is literal (`--files-from`) to keep the contract auditable.

- **Network limits.** State is deliberately bounded: 16 TCP flows (one reserved
  for SSH), 16 UDP peers, a fixed echo pool, and one fragmented UDP assembly.
  Exhaustion drops new traffic; it cannot grant broader access. External echo
  requires the host's unprivileged ping-socket policy. IPv4 options, IPv6
  extension chains other than the UDP fragment header, and fragmented external
  echo are currently rejected. Multicast payload forwarding and per-domain policy are not exposed.
  Host route changes take the backend offline until VM restart. These are
  availability and compatibility limits; denied traffic has no fallback path.
