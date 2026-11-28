#!/usr/bin/env python3
"""lichen-bench's flash-host helper (#661), ported from tools/load_ram_run.py (#608). lichen-bench uploads this fixed
file to ~/badge/v3/capture.py and runs it with the serial logger paused; it never takes a free-form argument.

    capture.py load-ram <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <image.bin>
    capture.py reset    <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1>

Both connect through esptool's ROM download mode first (detect_chip, default-reset) and refuse anything that is not an
ESP32-P4. load-ram then loads the image into SRAM and runs it (nothing is written to flash) and hard-resets at the
end into the flashed slot. reset hard-resets (EN through RTS: a system reset, not a power cycle) into the flashed image
and reads its boot; the badge keeps running afterwards. The output is read on the same port handle, because a fresh
open resets the badge, and printed raw; lichen-bench parses it. The run ends at a line 'END ...' (unless follow), when
no 'lichen-v3 ' banner came within boot_secs, or after secs.

The output is also appended to ~/badge-logs/badge-serial.log between '--- v3 <mode>' marker lines (the logger has
the port closed meanwhile), so the owner's log shows what ran.

Exit: 0 END seen (or followed to the limit), 3 no END within secs, 4 not an ESP32-P4, 5 no banner within boot_secs,
2 usage. The only esptool calls are detect_chip, load_ram and hard_reset (lichen-bench's tests pin that).
"""
import os
import re
import signal
import sys
import time

LOG = "~/badge-logs/badge-serial.log"
PORT = re.compile(r"^/dev/serial/by-id/[A-Za-z0-9_.:-]+$")
IMAGE = os.path.expanduser("~/badge/v3/load-ram.bin")


def stamp() -> str:
    return time.strftime("%H:%M:%S ")  # serial_log.py's prefix


class LogMirror:
    """Appends whole UART lines to the logger's file; a partial last line is written by close()."""

    def __init__(self, f, clock=stamp):
        self.f, self.clock, self.part = f, clock, b""

    def marker(self, text: str) -> None:
        self.f.write(f"{self.clock()}--- v3 {text}\n")
        self.f.flush()

    def feed(self, chunk: bytes) -> None:
        *lines, self.part = (self.part + chunk).split(b"\n")
        for line in lines:
            self.f.write(self.clock() + line.rstrip(b"\r").decode("utf-8", "replace") + "\n")
        if lines:
            self.f.flush()

    def close(self, text: str) -> None:
        if self.part:
            self.feed(b"\n")
        self.marker(text)
        self.f.close()


def open_mirror():
    path = os.path.expanduser(LOG)
    if not os.path.isdir(os.path.dirname(path)):
        return None
    try:
        return LogMirror(open(path, "a", encoding="utf-8"))
    except OSError as e:
        print(f"capture: not mirroring to {path}: {e}", file=sys.stderr)
        return None


def parse_args(argv):
    """(mode, port, secs, boot_secs, baud, console_baud, follow, image) or None."""
    if len(argv) < 7 or argv[0] not in ("load-ram", "reset"):
        return None
    mode, port = argv[0], argv[1]
    want = 8 if mode == "load-ram" else 7
    if len(argv) != want or not PORT.match(port) or not all(a.isdigit() for a in argv[2:6]) or argv[6] not in "01":
        return None
    if mode == "load-ram" and argv[7] != IMAGE:
        return None
    secs, boot_secs, baud, console_baud = (int(a) for a in argv[2:6])
    if not (1 <= boot_secs <= secs <= 3600):
        return None
    return mode, port, secs, boot_secs, baud, console_baud, argv[6] == "1", argv[7] if mode == "load-ram" else None


def read_until(ser, secs, boot_secs, follow, mirror):
    """Read the UART; returns the exit code."""
    buf = bytearray()
    start = time.monotonic()
    end = start + secs
    while time.monotonic() < end:
        chunk = ser.read(max(1, ser.in_waiting))
        if chunk:
            buf += chunk
            if mirror:
                mirror.feed(chunk)
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            if not follow and re.search(rb"(^|\n)END( [^\r\n]*)?\r?\n", buf):
                return 0
        if b"lichen-v3 " not in buf and time.monotonic() - start > boot_secs:
            print(f"\ncapture: no 'lichen-v3 ' banner within {boot_secs} s", file=sys.stderr)
            return 5
    if follow:
        print(f"\ncapture: followed for {secs} s", file=sys.stderr)
        return 0
    print(f"\ncapture: no END line within {secs} s (watchdog reset or hang?)", file=sys.stderr)
    return 3


def main() -> int:
    from esptool.cmds import detect_chip, load_ram

    args = parse_args(sys.argv[1:])
    if args is None:
        print(__doc__, file=sys.stderr)
        return 2
    mode, port, secs, boot_secs, baud, console_baud, follow, image = args
    for sig in (signal.SIGHUP, signal.SIGTERM):
        signal.signal(sig, signal.default_int_handler)
    esp = detect_chip(port, baud, "default-reset")
    if esp.CHIP_NAME != "ESP32-P4":
        print(f"refusing: chip on {port} is {esp.CHIP_NAME}, not ESP32-P4", file=sys.stderr)
        esp._port.close()
        return 4
    rc = 3
    mirror = open_mirror()
    if mirror:
        mirror.marker(f"{mode}: start ({secs} s, boot {boot_secs} s{', follow' if follow else ''})")
    ser = esp._port
    try:
        if mode == "load-ram":
            load_ram(esp, image)
        else:
            ser.baudrate = console_baud  # before the reset: the ROM banner comes right after it
            esp.hard_reset()
            print("capture: hard-reset sent (EN), reading the boot", file=sys.stderr)
        ser.timeout = 0.2
        rc = read_until(ser, secs, boot_secs, follow, mirror)
    except KeyboardInterrupt:
        rc = 0 if follow else 3
        print("\ncapture: interrupted", file=sys.stderr)
    finally:
        if mirror:
            mirror.close(f"{mode}: end (rc {rc})")
        if mode == "load-ram":
            time.sleep(0.2)
            esp.hard_reset()
            print("capture: hard-reset sent, the badge boots its flashed slot", file=sys.stderr)
        ser.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
