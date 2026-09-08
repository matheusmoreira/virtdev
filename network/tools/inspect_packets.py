#!/usr/bin/env python3
"""Receive one development backend's inspection stream and optionally save PCAP.

Uses only Python's standard library. The collector may block on terminal/disk
output; the backend sends nonblocking datagrams and reports capture drops.
"""

import argparse
import ipaddress
import os
from pathlib import Path
import socket
import struct
import sys
import time


HEADER = struct.Struct("<4sQQQBBH")
MAX_FRAME = 1514
DISPOSITIONS = ("queued", "denied", "invalid-destination", "invalid-source")


def decode(data):
    if len(data) < HEADER.size:
        raise ValueError("short inspection header")
    magic, sequence, micros, drops, direction, disposition, length = HEADER.unpack_from(data)
    if (magic != b"VDN1" or length > MAX_FRAME or len(data) != HEADER.size + length
            or direction not in (0, 1) or disposition >= len(DISPOSITIONS)
            or (direction == 1 and disposition != 0)):
        raise ValueError("invalid inspection record")
    return sequence, micros, drops, direction, disposition, data[HEADER.size:]


def summary(frame):
    """Best-effort header display only; it does not grant or validate traffic."""
    if len(frame) < 14:
        return "short Ethernet frame"
    ethertype = int.from_bytes(frame[12:14], "big")
    packet = frame[14:]
    if ethertype == 0x0806:
        return "ARP"
    if ethertype == 0x0800 and len(packet) >= 20 and packet[0] >> 4 == 4:
        header_len = (packet[0] & 15) * 4
        total = int.from_bytes(packet[2:4], "big")
        if not 20 <= header_len <= total <= len(packet):
            return "malformed IPv4"
        source, target = (str(ipaddress.IPv4Address(packet[n:n + 4])) for n in (12, 16))
        protocol = packet[9]
        fragment = int.from_bytes(packet[6:8], "big") & 0x1fff
        payload = packet[header_len:total] if not fragment else b""
    elif ethertype == 0x86dd and len(packet) >= 40 and packet[0] >> 4 == 6:
        total = 40 + int.from_bytes(packet[4:6], "big")
        if total > len(packet):
            return "malformed IPv6"
        source, target = (f"[{ipaddress.IPv6Address(packet[n:n + 16])}]" for n in (8, 24))
        protocol, payload = packet[6], packet[40:total]
        # Extension headers stay opaque in this summary; the full frame goes
        # into PCAP for a protocol analyzer to decode.
    else:
        return f"Ethernet type=0x{ethertype:04x}"
    label = {1: "ICMP", 6: "TCP", 17: "UDP", 58: "ICMPv6"}.get(protocol, f"IP/{protocol}")
    if protocol in (6, 17) and len(payload) >= 4:
        sport, dport = struct.unpack_from("!HH", payload)
        return f"{label} {source}:{sport} -> {target}:{dport}"
    return f"{label} {source} -> {target}"


class Pcap:
    def __init__(self, path, limit):
        # Exclusive creation preserves existing files and symlinks. Packet
        # payloads are user-private, independent of the caller's umask.
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_CLOEXEC, 0o600)
        self.file = os.fdopen(descriptor, "wb")
        self.limit = limit
        self.used = 24
        self.full = False
        self.offset_us = (time.time_ns() - time.monotonic_ns()) // 1000
        self.file.write(struct.pack("<IHHIIII", 0xa1b2c3d4, 2, 4, 0, 0, MAX_FRAME, 1))

    def frame(self, micros, frame):
        if self.full:
            return
        if self.used + 16 + len(frame) > self.limit:
            self.full = True
            print("PCAP size limit reached; inspection continues", file=sys.stderr)
            return
        seconds, fraction = divmod(micros + self.offset_us, 1_000_000)
        if not 0 <= seconds <= 0xffffffff:
            raise ValueError("timestamp outside PCAP range")
        self.file.write(struct.pack("<IIII", seconds, fraction, len(frame), len(frame)))
        self.file.write(frame)
        self.used += 16 + len(frame)

    def close(self):
        self.file.close()


def collect(args):
    path = Path(args.socket)
    if not path.is_absolute() or len(os.fsencode(path)) >= 108:
        raise ValueError("use an absolute Unix socket path shorter than 108 bytes")
    capture = None
    with socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM) as receiver:
        try:
            # No pre-bind unlink: live/stale/indeterminate owners are preserved.
            receiver.bind(str(path))
            if args.pcap:
                capture = Pcap(args.pcap, args.max_bytes)
            print(f"inspection listening on {path}", file=sys.stderr, flush=True)
            count = 0
            while not args.max_packets or count < args.max_packets:
                data, _, flags, _ = receiver.recvmsg(HEADER.size + MAX_FRAME)
                if flags & socket.MSG_TRUNC:
                    print("oversized inspection datagram dropped", file=sys.stderr)
                    continue
                try:
                    sequence, micros, drops, direction, disposition, frame = decode(data)
                except ValueError as error:
                    print(error, file=sys.stderr)
                    continue
                event = "to-guest" if direction else "from-guest"
                outcome = "sent" if direction else DISPOSITIONS[disposition]
                print(f"{sequence} {micros / 1_000_000:.6f} {event} {outcome} "
                      f"{len(frame)}B capture-drops={drops} {summary(frame)}", flush=True)
                if capture:
                    capture.frame(micros, frame)
                count += 1
        finally:
            if capture:
                capture.close()
            # As with the backend, pathname cleanup belongs to the owner of
            # the private directory after all its processes have exited.


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--socket", required=True, help="new socket inside a private per-VM directory")
    parser.add_argument("--pcap", help="create a new PCAP file for Wireshark/tcpdump")
    parser.add_argument("--max-bytes", type=int, default=16 * 1024 * 1024, help="PCAP size cap, default 16 MiB")
    parser.add_argument("--max-packets", type=int, default=0, help="stop after this many records; 0 keeps listening")
    args = parser.parse_args()
    if args.max_bytes < 24 or args.max_packets < 0:
        parser.error("max-bytes must be >= 24 and max-packets must be >= 0")
    try:
        collect(args)
    except KeyboardInterrupt:
        pass
    except (OSError, ValueError) as error:
        print(f"inspection: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
