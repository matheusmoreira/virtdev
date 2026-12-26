# virtdev design

See the [command guide](README.md) for examples and the authoritative
[configuration table](README.md#configuration). The two persistent objects
are a named VM and a history of complete restore points. VM identity and
host configuration have different lifetimes.

## Data layout

```text
$VIRTDEV_HOME/
  .virtdev-store
  lock
  ssh/id
  ssh/id.pub
  installation-stage/                 temporary installer workspace
  projects/
    NAME/
      system.qcow2
      home.qcow2
      nvram
      guest-contract
      ssh-host/
        host_key
        host_key.pub
        known_hosts
      port                            published only after launch checks
      network.state
      qemu.state
      monitor.sock
      console.sock
      qmp.sock
      network.sock
    .NAME.stage/                      private candidate or displaced VM
    .NAME.pending                     publication record
  archives/
    .id
    NAME/
      YYYY-MM-DD/
        HH-MM-SS/                     same persistent VM files plus point.json
        .HH-MM-SS.stage/
        .HH-MM-SS.pending
$VIRTDEV_CACHE/
  virtdev.iso
  pacman/
$XDG_CONFIG_HOME/virtdev/
  gpu
  zones/ZONE
  triggers/
  ssh_config
  projects/NAME/
    zone
    triggers/
    ssh_config
```

A working directory contains the two writable qcow2 images and mutable
UEFI variables. Neither disk may have a backing file, external data file,
internal snapshot or another hard link. A stopped clone copies disks
and metadata, uses reflinks where possible and compares the result. It
gets its own host-generated SSH server identity before publication, even
if it never boots. The guest mounts the supplied key under `/run` during
boot. The client's key stays on the host. The guest receives its public
part on installation.

Installation takes a new name and creates the store and matching archive
ID automatically on a clean first use. The host validates the installer
capability, completion report and child exit before accepting the VM.
Unconfirmed children leave staging for inspection. A missing, unreadable
or mismatched archive blocks operations requiring history. Existing VMs
can boot without accessing the archive. Store IDs detect a missing or
substituted archive root. An operator must keep the entire archive tree
together. IDs cannot prove that an individual date was never removed
outside virtdev.

## Archive dependencies

A capture takes one UTC timestamp after locking and checking the source.
It must sort later than the newest retained date. Each point records
the VM name, date, capture ID, parent date and ID, both virtual sizes
and the SHA-256 digest of each stored file. A full point has no parent.
A differential points to the newest full point. An incremental points
to the newest point. A flattened date counts as full in date order.

For each disk, a full capture converts to an independent qcow2. A delta
starts as a temporary overlay on the stopped source. Safe `qemu-img
rebase` copies changed clusters while changing the backing file to
the corresponding archived disk. Published paths are relative. Only a
private, incomplete stage can refer to the live VM. The writer checks
each disk's structure, exact virtual size and guest-visible bytes before
recording the stored representation. Metadata is copied and compared.

Restore and flatten follow strictly older dates up to 32 images per disk.
The reader validates the parent IDs, exact backing filenames, disk formats,
sizes, metadata and stored checksums from the root forward. It can read
an intact branch independently of a broken sibling. A metadata listing
does not validate disk contents. Date deletion requires a complete
dependency inventory and refuses a referenced parent.

Restore converts both disks to standalone images, compares them with the
selected point and validates the entire staged VM against the final name.
Flatten keeps the path, capture ID and logical contents. Descendants can
continue to refer to the same point. Checksums detect accidental changes
relative to the recorded metadata. They provide no authenticity against
a writer who can replace the data and metadata together.

## Publication and recovery

Only stopped VMs may be captured, cloned, replaced or destroyed.
`virtdev-publish` synchronizes the affected filesystems before and after a
single Linux rename. New entries use `RENAME_NOREPLACE`. Replacement
and flatten use `RENAME_EXCHANGE`. For deletion the working path or
date moves to the private stage before removal. A per-target `.pending`
file stores the old and new directory device and inode pairs, including
absence. The mount-aware remover refuses to descend across mounts.

After an interrupted operation, keep the entire parent directory intact.
A subsequent operation on that target can prove the layout before or after
rename, sync it, retire only the identified stage and report `unchanged` or
`committed`. It stops with status 106 after reconciliation. Inspect the reported target
before deciding whether to repeat the requested operation. A second
exchange would reverse a successful first exchange.

If recovery cannot match the identities, preserve **both directories and
the record**. A stage without a record can be unfinished work. Verify
all relevant processes and mounts are gone, inspect its contents and set
it aside before retrying. A `.draft` is an incomplete journal from
before publication. Set it aside with any unfinished stage. Do not use `nuke` to recover a partial store.
For installer interruption inspect `installation-stage` and the final VM
directory. For a failed transfer inspect the target and the reported
`.virtdev-transfer.*` directory in its parent. Downloads never displace
an existing host entry.

## Runtime and trust boundaries

The host trusts its kernel, hypervisor, firmware, local configuration,
hooks and virtdev binaries. Treat the guest, network input and transferred
archives as untrusted. QEMU and the network backend run as the launching
user. The ordinary data path uses KVM, local Unix control sockets, a
virtio stream NIC and a loopback SSH listener. There is no host graphics
renderer in this path. Device assignment is explicit per launch.
`--gpu` additionally involves VFIO, the IOMMU, PCI topology and device
firmware. A successful check cannot establish device reset behavior or
guest driver compatibility. See [GPU setup](README.md#dedicated-gpu).

The exclusive canonical store lock covers admission through publication.
Install holds the cache lock from ISO checks through teardown so another
store cannot delete the shared pacman cache mid-install. The canonical
cache path selects a lock in `/run/user/UID/virtdev/locks`. VM name
locks live in `/run/user/UID/virtdev/units`. Both locations stay fixed
even across different `VIRTDEV_LOCK_DIRECTORY` settings. This setting
controls store and transfer target locks. Lock collisions fail immediately
with 75. Long conversions can
delay unrelated mutations in that store. Observation and SSH sessions
do not hold the store lock.

The user service `virtdev-NAME.service` carries a canonical store digest
and a fresh launch ID. The CLI verifies ownership for live operations.
A different or uncertain owner cannot be stopped by a second store.
The supervisor records process IDs with start times. Start publishes the
port only after QMP, backend and any requested GPU checks succeed.
A live port also needs a matching backend record and live process.
A backend failure leaves QEMU available via the console. The service
stop hook sends ACPI once. Confirming a terminal unit alone does not
prove a clean guest filesystem shutdown.

SSH connections share the name lock while each checks the owner,
launch ID and live endpoint and opens its TCP socket. OpenSSH receives
the connected descriptor with `ProxyUseFdpass`. It authenticates the
server on every connection. The lock ends before the session. `wait`
prepares the SSH options once and checks elapsed time and the original
launch before accepting a successful probe. Interactive SSH supervises
hooks. Both transfer directions use batch mode without pane hooks.

Network policy, limits and the frame protocol are described in
[the network contract](network/CONTRACT.md). Downloads bound input,
diagnostics, file counts, disk use and elapsed time. A descriptor-based
copy verifies the extracted tree before publishing the new entry.
Uploads rely on rsync's receiver and compare checksums. They may update
the destination incrementally.

### Current libraries

| Library | Responsibility |
|---|---|
| `arguments` | CLI grammar and help |
| `confirm` | Typed confirmations |
| `deadline` | Absolute deadlines and subprocess timeouts |
| `diagnostic` | Bounded subprocess diagnostics |
| `enumerate` | Checked directory enumeration |
| `error` | Error exits |
| `gpu` | VFIO preflight and live attachment checks |
| `import` | Locate and load shell libraries |
| `integer` | Bounded integers |
| `ip` | IP literal validation |
| `lifecycle` | Launch readiness, stop and cleanup |
| `lock` | Store, cache, unit and transfer locks |
| `machine` | VM resolution, unit ownership and state |
| `mount` | Mount checks and bounded deletion |
| `network` | Zone configuration and backend arguments |
| `port` | Port selection and endpoint verification |
| `project` | VM enumeration and directory checks |
| `qemu` | QEMU, NIC and firmware arguments |
| `qmp` | Launch and GPU queries |
| `runtime` | Runtime paths and live process identities |
| `ssh` | Login keys, SSH policy, polling and rsync adapter |
| `store` | Offline preconditions and storage helper dispatch |
| `terminal` | Output styling |
| `trigger` | Hook order and supervision |
| `trigger-runner` | Execute a hook in its supervised process group |
| `validate` | VM names and reservations |
