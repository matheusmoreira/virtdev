# Migrating from passt and the host firewall

New project, maintenance and installer VMs use the packaged `virtdev-net`
backend. No passt, nftables rules, root network service, cgroup pins or `firewall
apply` step is required. The user-owned zone files retain their syntax. They
are parsed at each launch, and changes take effect on VM restart.

New systemd units use `virtdevnet-<zone>.slice`; this keeps obsolete nft cgroup
rules from restricting the new backend. A running VM from an older installation
still uses its original passt process and firewall. Stop those old VMs and
confirm their units are inactive/failed before retiring the old firewall.
Installing this version does not stop existing VMs or alter live host rules.

After the old VMs have stopped, the administrator can retire the old holder:

```sh
sudo systemctl disable --now virtdev-firewall.service
sudo nft destroy table inet virtdev
```

The table may already be absent. This command targets only virtdev's old table.
List the old user's pin instances with
`systemctl --user list-units --all 'virtdev-firewall-pin@*.service'`, then disable
and stop the listed instances with `systemctl --user disable --now <instance>`.
Afterward the old generated `/etc/virtdev/firewall/{nft,cgroupv2,zones}` and
admin copies `/etc/systemd/system/virtdev-firewall.service` and
`/etc/systemd/user/virtdev-firewall-pin@.service` may be removed. Reload the
corresponding systemd managers after removing their unit files. Keep the user's
`~/.config/virtdev/zones` and project `zone` files.

`--unfiltered` remains a compatibility alias for the full zone. Host-loopback
mapping stays disabled for built-in zones; a custom zone with host ports enables
it, preserving the prior public behavior. The host gateway aliases are now
`10.0.0.1` and `fd00:7664::1`; port 53 is an ordinary host-port rule.

Backend death or a host link/address/route change leaves QEMU running offline.
`virtdev status` / `virtdev list` report `running-offline`; restart the VM to
recover. The port file alone is not backend liveness proof. Interrupted
installation with missing `network.stopped` proof preserves its files for
inspection instead of deleting images that might still be in use.

The package includes a static executable; liblinux is a build dependency, not
a runtime shared library. Development builds use the sibling liblinux checkout.
The Arch recipe pins its source revision and installs through the same Makefile
layout that the staging and real-VM tests exercise.
