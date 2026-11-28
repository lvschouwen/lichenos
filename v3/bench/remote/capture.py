#!/usr/bin/env python3
"""lichen-bench's flash-host helper (#661), ported from tools/load_ram_run.py (#608). lichen-bench uploads this fixed
file to ~/badge/v3/capture.py and runs it with the serial logger paused; it never takes a free-form argument.

    capture.py load-ram <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs> <image.bin>
    capture.py reset    <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs>

Both connect through esptool's ROM download mode first (detect_chip, default-reset) and refuse anything that is not an
ESP32-P4. load-ram then loads the image into SRAM and runs it (nothing is written to flash) and hard-resets at the
end into the flashed slot. reset hard-resets (EN through RTS: a system reset, not a power cycle) into the flashed image
and reads its boot; the badge keeps running afterwards. The output is read on the same port handle, because a fresh
open resets the badge, and printed raw; lichen-bench parses it. The run ends at a line 'END ...' (unless follow), when
no 'lichen-v3 ' banner came within boot_secs, or after secs. ready_secs > 0 is the prod profile (#659, a prod kernel
never prints END): the run ends ready_secs after a 'kernel ready' line. The last line printed is
'--- capture banner_ms=<n|-> ready_ms=<n|->', the time from the reset (or the RAM load) to the banner and to
'kernel ready'.

The output is also appended to ~/badge-logs/badge-serial.log between '--- v3 <mode>' marker lines (the logger has
the port closed meanwhile), so the owner's log shows what ran.

lichen-bench keeps this helper's stdin open while it waits for it (#661 review H1): EOF there means lichen-bench is
gone (Ctrl-C, a lost ssh link), and the run ends at once, closing the port, instead of running on to its limit.

Exit: 0 END seen (or followed to the limit), 3 no END within secs, 4 not an ESP32-P4, 5 no banner within boot_secs,
6 the caller went away (stdin EOF), 2 usage. The only esptool calls are detect_chip, load_ram and hard_reset (lichen-bench's tests pin that).
"""
import os
import re
import select
import signal
import sys
import time

LOG = "~/badge-logs/badge-serial.log"
PORT = re.compile(r"^/dev/serial/by-id/[A-Za-z0-9_.:-]+$")
IMAGE = os.path.expanduser("~/badge/v3/load-ram.bin")
# a line that starts with 'kernel ready', the rule lichen-bench's parser uses too (#659's prod end of boot)
READY = re.compile(rb"(^|[\r\n])kernel ready")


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
    """(mode, port, secs, boot_secs, baud, console_baud, follow, ready_secs, image) or None."""
    if len(argv) < 8 or argv[0] not in ("load-ram", "reset"):
        return None
    mode, port = argv[0], argv[1]
    want = 9 if mode == "load-ram" else 8
    if len(argv) != want or not PORT.match(port) or not all(a.isdigit() for a in argv[2:6] + argv[7:8]):
        return None
    if argv[6] not in ("0", "1") or (mode == "load-ram" and argv[8] != IMAGE):
        return None
    secs, boot_secs, baud, console_baud, ready_secs = (int(a) for a in argv[2:6] + argv[7:8])
    if not (1 <= boot_secs <= secs <= 3600) or ready_secs > 3600:
        return None
    image = argv[8] if mode == "load-ram" else None
    return mode, port, secs, boot_secs, baud, console_baud, argv[6] == "1", ready_secs, image


class Times:
    """Milliseconds from the start to the banner and to 'kernel ready', for the last line."""

    def __init__(self, clock=time.monotonic):
        self.clock, self.start, self.banner, self.ready = clock, clock(), None, None

    def see(self, buf: bytes) -> None:
        ms = int((self.clock() - self.start) * 1000)
        if self.banner is None and b"lichen-v3 " in buf:
            self.banner = ms
        if self.ready is None and READY.search(buf):
            self.ready = ms

    def line(self) -> str:
        f = lambda v: "-" if v is None else str(v)
        return f"--- capture banner_ms={f(self.banner)} ready_ms={f(self.ready)}"


class CallerWatch:
    """Tells when the caller's end of our stdin closed: readable with nothing to read is EOF."""

    def __init__(self, fd):
        self.fd = fd

    def gone(self) -> bool:
        if self.fd is None:
            return False
        try:
            ready, _, _ = select.select([self.fd], [], [], 0)
            return bool(ready) and os.read(self.fd, 4096) == b""
        except (OSError, ValueError):
            return True


def read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller=None):
    """Read the UART; returns the exit code."""
    buf = bytearray()
    start = time.monotonic()
    end = start + secs
    while time.monotonic() < end:
        if caller is not None and caller.gone():
            print("\ncapture: lichen-bench went away (stdin closed), ending the run", file=sys.stderr)
            return 6
        chunk = ser.read(max(1, ser.in_waiting))
        if chunk:
            buf += chunk
            seen_ready = times.ready is not None
            times.see(bytes(buf))
            if mirror:
                mirror.feed(chunk)
            sys.stdout.buffer.write(chunk)
            sys.stdout.buffer.flush()
            if ready_secs and not seen_ready and times.ready is not None:
                # prod: the whole settle runs, even past the timeout (a late ready must not pass on a short settle)
                end = time.monotonic() + ready_secs
            if not follow and not ready_secs and re.search(rb"(^|\n)END( [^\r\n]*)?\r?\n", buf):
                return 0
        if b"lichen-v3 " not in buf and time.monotonic() - start > boot_secs:
            print(f"\ncapture: no 'lichen-v3 ' banner within {boot_secs} s", file=sys.stderr)
            return 5
    if ready_secs:
        if times.ready is not None:
            return 0
        print(f"\ncapture: no 'kernel ready' within {secs} s", file=sys.stderr)
        return 3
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
    mode, port, secs, boot_secs, baud, console_baud, follow, ready_secs, image = args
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
            print("capture: hard-reset (EN) sent, reading the boot", file=sys.stderr)
        times = Times()
        ser.timeout = 0.2
        caller = CallerWatch(sys.stdin.fileno() if sys.stdin else None)
        rc = read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller)
        print("\n" + times.line())
        if mirror:
            mirror.feed(("\n" + times.line() + "\n").encode())
    except KeyboardInterrupt:
        rc = 0 if follow else 3
        print("\ncapture: interrupted", file=sys.stderr)
    finally:
        if mirror:
            mirror.close(f"{mode}: end (rc {rc})")
        if mode == "load-ram":
            time.sleep(0.2)
            esp.hard_reset()
            print("capture: hard-reset (EN) sent, the badge boots its flashed slot", file=sys.stderr)
        ser.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
