#!/usr/bin/env python3
"""lichen-bench's flash-host helper (#661), ported from tools/load_ram_run.py (#608). lichen-bench uploads this fixed
file to ~/badge/v3/capture.py and runs it with the serial logger paused; it never takes a free-form argument.

    capture.py load-ram <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs> <image.bin>
    capture.py reset    <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs>
    either form may end with:  send <reply_secs> <word> [<word> ...]

send (#674): diag console commands for the running kernel (v3/kcore/src/console.rs). The first is written once the
kernel printed 'kernel ready' (or SEND_GRACE_S after its 'lichen-v3 ' banner, for a kernel without that line); each
next one only after the reply to the one before ended (its own tagged lines closed by 'ok', or 'err reason=...'); a
command without a reply within reply_secs is sent once more, then recorded as no_reply. Every
word matches [a-z0-9 ]{1,32}, at most 16 of them, and the only bytes ever written to the UART are a word and CR LF.
Each exchange is framed in the output as '--- send <word>' [... '--- resend <word>'] ... then the accepted reply
as '--- got <line>' lines and '--- reply <word> ok|err|no_reply'; the run ends
(exit 0) after the last reply.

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
# a diag console word (#674): the console's own grammar is narrower; this is the byte set that may reach the UART
WORD = re.compile(r"[a-z0-9 ]{1,32}")
MAX_WORDS = 16
# no 'kernel ready' this long after the banner: send anyway (a kernel that does not print it)
SEND_GRACE_S = 3.0


def split_send(argv):
    """(fixed args, (reply_secs, words)); (argv, (0, [])) without 'send'; None when the send part is malformed."""
    if "send" not in argv:
        return argv, (0, [])
    i = argv.index("send")
    fixed, rest = argv[:i], argv[i + 1:]
    if len(rest) < 2 or not rest[0].isdigit() or not 1 <= int(rest[0]) <= 60:
        return None
    words = rest[1:]
    if len(words) > MAX_WORDS or not all(WORD.fullmatch(w) for w in words):
        return None
    return fixed, (int(rest[0]), words)


# the record tags of the console's replies (v3/kcore/src/console.rs); a command's own reply carries its tags
REPLY_TAGS = {"mem": ("mem", "pool", "memproc"), "ps": ("ps", "proc"), "faults": ("faults", "fault")}
KNOWN_TAGS = {"ver", "boot", "up", "clk", "mem", "pool", "memproc", "ps", "proc", "faults", "fault", "ipc", "wdt",
              "run", "kill", "help"}


def own_tags(word):
    first = word.split(" ", 1)[0]
    return REPLY_TAGS.get(first, (first,))


def record_tag(text):
    """The tag of a console record line ('tag key=value ...'), or None for anything else (log noise)."""
    tag, _, rest = text.partition(" ")
    return tag if tag.isalpha() and tag.islower() and "=" in rest else None


class Sender:
    """Writes the send words one at a time and frames each reply (see the module text).

    Pairing (review-660b L2/L4): a reply is the record lines tagged with the command just sent, closed by 'ok' or
    'err reason=<x>'; other lines (log output) are ignored. A group of another command's tagged lines (a late reply)
    is skipped up to its own terminator, and an 'ok' with none of our tagged lines before it is not ours either. The
    console drops a request silently when its ring is nearly full, so a command without a reply is sent once more;
    after a second silence it is recorded as no_reply and the next one goes out. Only then may a late answer to the
    first try still arrive: an untagged 'err' that could be that duplicate is skipped once."""

    def __init__(self, ser, words, reply_secs, out, clock=time.monotonic):
        self.ser, self.words, self.reply_secs, self.out, self.clock = ser, list(words), reply_secs, out, clock
        self.seen, self.banner_at, self.cur, self.deadline, self.line = bytearray(), None, None, 0.0, b""
        self.tries, self.mine, self.foreign, self.stray_err, self.got = 0, False, False, False, []

    @property
    def done(self):
        return not self.words and self.cur is None

    def note(self, text):
        self.out(("\n--- " + text + "\n").encode())

    def write(self, word, how):
        if not WORD.fullmatch(word):  # checked at parse time too: nothing else ever reaches the UART
            raise ValueError("not a send word")
        self.note(f"{how} {word}")
        self.ser.write(word.encode("ascii") + b"\r\n")
        self.deadline, self.mine, self.got = self.clock() + self.reply_secs, False, []

    def send_next(self):
        self.cur, self.tries = self.words.pop(0), 1
        self.write(self.cur, "send")

    def finish(self, how, terminator=None):
        # the reply as accepted, so lichen-bench parses exactly these lines, never the log around them
        for line in self.got + ([terminator] if terminator else []):
            self.note(f"got {line}")
        self.note(f"reply {self.cur} {how}")
        self.cur = None
        if self.words:
            self.send_next()

    def line_in(self, text):
        """One whole UART line while a reply is awaited."""
        terminator = text == "ok" or text.startswith("err reason=")
        if not terminator:
            tag = record_tag(text)
            if tag in own_tags(self.cur):
                self.mine = True
                self.got.append(text)
            elif tag in KNOWN_TAGS:
                self.foreign = True  # another command's (late) reply
            return
        if self.foreign:
            self.foreign = False  # the end of that other reply
        elif text == "ok" and self.mine:
            self.finish("ok", text)
        elif text != "ok" and not self.mine and self.stray_err:
            self.stray_err = False  # maybe the late answer to a retried command
        elif text != "ok":
            self.finish("err", text)

    def step(self, chunk):
        """Feed what the UART gave (may be empty); sends and frames as due."""
        now = self.clock()
        if self.cur is None:
            self.seen += chunk
            if self.banner_at is None and b"lichen-v3 " in self.seen:
                self.banner_at = now
            ready = READY.search(self.seen) is not None
            late = self.banner_at is not None and now - self.banner_at >= SEND_GRACE_S
            if self.words and (ready or late):
                self.send_next()
            return
        *lines, self.line = (self.line + chunk).split(b"\n")
        for raw in lines:
            if self.cur is None:
                break
            self.line_in(raw.rstrip(b"\r").decode("ascii", "replace"))
        if self.cur is not None and self.clock() >= self.deadline:
            if self.tries == 1:
                self.tries, self.stray_err = 2, True
                self.write(self.cur, "resend")
            else:
                self.finish("no_reply")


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


def read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller=None, sender=None):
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
        if sender is not None:
            sender.step(chunk)
            if sender.done:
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

    split = split_send(sys.argv[1:])
    args = parse_args(split[0]) if split else None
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
        reply_secs, words = split[1]

        def out(b):
            sys.stdout.buffer.write(b)
            sys.stdout.buffer.flush()
            if mirror:
                mirror.feed(b)

        sender = Sender(ser, words, reply_secs, out) if words else None
        rc = read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller, sender)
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
