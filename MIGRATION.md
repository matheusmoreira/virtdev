# Moving a legacy VM to the standalone layout

This release cannot launch an unverified legacy guest. Keep the old
release, its original store, a working serial console and old network
setup available until the new pair has passed rehearsal. The procedure
below is a migration plan. There is no automatic guest upgrader.

## Preserve the original

1. Record the exact old tool paths and versions, store and cache roots,
   login key fingerprint, server fingerprint, zone, host hooks, forwards
   and any recovery media. Save the old configuration. Use an isolated
   prefix for the new tools. Keep both sets of launchers off each other's
   PATH.
2. Record any legacy file backup date and its manifest. Verify representative
   contents using the matching old tools. Old selected-file backups remain
   in the old store. They cannot serve as a whole-VM rollback image.
3. Stop the VM using its old launcher. Confirm no user service, QEMU,
   installer or disk writer remains. Resolve pending moves, detach journals,
   interrupted upgrades and unexplained recovery copies with the old tools
   at their original paths. A journal can refer to particular inodes.
4. Preserve the complete stopped original, including NVRAM, metadata,
   the original disk pair and all backing files. Do not boot it while
   rehearsing the candidate under the same name. If either disk is an
   overlay, keep its entire backing chain together. Before flattening,
   use the old tools and records to verify that its generation matches
   the original base and both backing files contain the exact original
   data. Paths and generation numbers can be reused after a reseal.
   Without that evidence, stop and recover the matching base first.
   Flatten only into an independent copy. Comparing against the same
   chain cannot detect a stale base.

## Rehearse on an independent copy

Use a new, short `VIRTDEV_HOME` path and separate cache. Install a disposable
VM with the new tools to initialize a matching store and archive. Keep
the original login key available through `VIRTDEV_SSH_KEY` if its public
key is already authorized. The store identity files belong together.

Work on a private candidate outside `projects/`. For each disk inspect
`qemu-img info --output=json`, verify format, exact virtual size and
dependencies, and run `qemu-img check`. Verify the source and candidate
with `qemu-img compare` before the candidate's first write. A standalone
disk must be self-contained, with no external data file, backing file or
internal snapshots. Check both files independently. Verify the copied
NVRAM and metadata byte for byte. Check device and inode numbers with
`stat`. Reject hard links or symlinks to any original mutable state.
Independent reflinks are fine. Retain the old generation metadata and
local manifests with the original.

If the guest predates injected SSH identities, update its **copied**
system disk from trusted rescue media. Use the reviewed ISO profile as
the reference for the installed host-key helper, systemd dependencies,
`qemu_fw_cfg` loading, sshd runtime key include, key-generator overrides
and key scrubbing. Preserve the login account's authorized keys. Verify
sshd configuration, unit dependencies and the console recovery path.
Run a separate isolated boot with a disposable server key and check its
fingerprint from the console. Do not record `guest-contract` or boot
through the normal launcher until this works. If the old guest cannot
satisfy these checks, retain it on the old release.

After the guest checks pass and the candidate is stopped, record
`ssh-host-identity=1` followed by one newline in `guest-contract`.
Prepare the server identity inside the private candidate directory.
Set `name` to the final VM name. The guest requires an empty key comment.
Use a fresh directory so the commands stop if an identity is already present.

```bash
(
  set -eu
  umask 077
  mkdir -m 0700 ssh-host
  ssh-keygen -qt ed25519 -N '' -C '' -f ssh-host/host_key
  ssh-keygen -y -f ssh-host/host_key > ssh-host/host_key.pub
  printf 'virtdev-%s %s\n' "${name:?set the final name}" "$(< ssh-host/host_key.pub)" > ssh-host/known_hosts
)
```

Include only the persistent files in [the layout](DESIGN.md#data-layout).
Check that the longest socket path fits before publishing. In Bash,
with the new store and final name selected, run the following check.

```bash
(
  set -eu
  export LC_ALL=C
  socket="$(realpath -e -- "${VIRTDEV_HOME:?}")/projects/${name:?}/network.sock"
  (( ${#socket} <= 107 )) || { echo 'Choose a shorter store path' >&2; exit 1; }
)
```

Publish the validated candidate under its original name in the new
store while launchers are quiescent. Preserve any existing working VM
or saved history at that name. Never overwrite either to make room.

## Acceptance and rollback

Start with `--zone none` and no GPU. Verify the login account, console,
files and expected host fingerprint. Repeat on a different port after a
clean shutdown. Test upload, download, ordinary login, remote commands,
two simultaneous pane hooks, listener cleanup and a failed forward bind.
Check the real downstream client through the tunnel. Exercise backup and
restore with disposable data. Recheck the intended network zone and any
custom configuration. Review [network migration](network/MIGRATION.md)
before retiring old firewall rules.

Switch the launcher prefix, store, cache, client settings and any external
scripts together. Keep a record of which pair is active outside both stores.
Test again at the final paths. On failure, stop the candidate, confirm it
is unused and select the preserved old pair. Preserve changes made since
cutover separately before any rollback. Never point an old writer at the
new store or delete the old store as part of migration.
