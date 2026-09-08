virtdev-network(7) "virtdev" "virtdev Manual"

# NAME

virtdev-network - per-VM rootless networking and packet inspection

# DESCRIPTION

Every virtdev VM uses a private *virtdev-net* process. It forwards IPv4/IPv6 TCP,
UDP, DNS over UDP/TCP, and echo requests through bounded host socket pools.
DHCPv4 supplies 10.0.0.2/24 through 10.0.0.1; IPv6 router advertisements supply
fd00:7664::/64. Host SSH remains available in every zone.

# ZONES

*virtdev start* _project_ [*--zone* _name_] selects *none*, *wan*, *lan*, *full*,
or a custom zone. The default comes from the host-side project zone file, then
*none*. Missing or malformed defaults select *none*. An invalid explicit zone
fails launch. Installer and maintenance VMs use *wan*. The compatibility
*--unfiltered* option selects *full*.

*none* denies guest egress. *wan* allows public non-host destinations. *lan*
allows host and LAN destinations. *full* allows both. Host-loopback mapping is
disabled for built-ins. Custom zones enable host ports with this syntax:

```
base wan
port 5432 tcp
port 5353 tcp udp
```

Store a custom zone in _$XDG_CONFIG_HOME/virtdev/zones/<name>_ (default
_~/.config/virtdev/zones/<name>_). It must contain one built-in base, at most 64
port lines, and at most 4096 bytes. Custom host ports also expose loopback through
10.0.0.1 or fd00:7664::1. With base *lan* or *full*, enabling this mapping grants
all host-loopback ports. Edits affect future launches; restart to change a live
VM's policy. No root service or firewall apply step is required.

# INSPECTION

Start *virtdev inspect --socket* _path_ [*--pcap* _new-file_], then pass that
socket to *virtdev start*, *virtdev maintain* or *virtdev install* with
*--inspect* _path_. The socket parent must be a private directory. The collector
shows both directions, admission outcomes and capture loss. *--max-bytes*
changes the default 16 MiB PCAP cap. Existing output files are preserved. Python
is required for this optional collector. Slow collectors drop observations
without blocking network forwarding. Encrypted payloads remain encrypted.

# LIFECYCLE

Startup proves the backend's listeners and QEMU connection over a private pipe.
Project launch also proves QMP running state before publishing its SSH port.
Backend death or host routing changes leave QEMU running offline; *virtdev
status* and *virtdev list* display *running-offline*. Restart the VM to recover.
Cleanup requires terminal process/unit proof and preserves indeterminate controls.

# LIMITS

The runtime reserves 16 TCP slots (one for SSH when enabled), 16 UDP slots and
fixed echo/fragment storage. Exhaustion denies traffic. UDP fragments are
reassembled before admission and replies fit the 1500-byte MTU. IPv4 options,
IPv6 extension chains other than the UDP fragment header, fragmented external
echo and multicast payload forwarding are rejected. Echo depends on the host's unprivileged ping-socket
policy. Per-domain rules and automatic reconnection are not implemented.

# SEE ALSO

The installed README, DESIGN and network/MIGRATION.md describe configuration,
resource limits, testing and retirement of the old passt/nftables setup.
