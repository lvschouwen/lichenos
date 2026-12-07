#!/usr/bin/env python3
"""lichen-bench's flash-host helper (#661), ported from tools/load_ram_run.py (#608). lichen-bench uploads this fixed
file to ~/badge/v3/capture.py and runs it with the serial logger paused; it never takes a free-form argument.

    capture.py load-ram <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs> <image.bin>
    capture.py reset    <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs>
    either form may end with:  send <reply_secs> <word> [<word> ...]

send (#674): diag console commands for the running kernel (v3/kcore/src/console.rs). The first is written once the
kernel printed 'kernel ready' (or SEND_GRACE_S after its 'lichen-v3 ' banner, for a kernel without that line); each
next one only after the reply to the one before ended (its head record first, its own records, then 'ok'; or 'err
reason=...'; log lines ignored). A word without a reply within reply_secs is written once more; silent again, it is
no_reply and nothing after it is written. Every word is [a-z0-9] words joined by single spaces, 1..32 bytes, at most
16 of them, and the only bytes ever written to the UART are a word and CR LF.
Each exchange is framed in the output as '--- send <word>' [... '--- resend <word>'] ... then the accepted reply
as '--- got <line>' lines and '--- reply <word> ok|err|no_reply'; the run ends
(exit 0) after the last reply.

c6 words (#732, the #720 C6 dev commands of kernel-c6-dev: 'c6 status', 'c6 info', 'c6 write c6img', 'c6 sdio'): a
reply is any of the records C6_END (c6status c6info c6read c6write c6fail c6sdio, each 'tag key=value ...'), then
'ok', or 'err reason=...' (also after a record: c6fail, c6sdio); c6prog, c6retry and c6log lines are progress, never
part of the reply. A c6 word is written exactly once (a resent 'c6 write c6img' would write the C6 twice) and waits
for its own deadline (c6_wait: a write's from the bundle's bytes at the ROM's slowest rate, every try); without a reply
by then it is no_reply, marked '--- c6 reply missing <word>', and nothing after it is written. While a 'c6 write' waits
for its reply the run outlives secs and an EN-less caller (stdin EOF) until that deadline: the hard reset at the end
of a load-ram run never lands in the middle of a C6 write.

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
# words of [a-z0-9] joined by single spaces, 1..32 bytes (review-674 L2: no blank, leading or trailing space)
WORD = re.compile(r"(?=.{1,32}$)[a-z0-9]+( [a-z0-9]+)*")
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


# The console's reply schema (v3/kcore/src/console.rs; the same table as tools/v3_bench_report.py's parse_console,
# #660): per command, its record tags with their exact keys in order; the first tag is the head record.
SCHEMA = {
    "ver": {"ver": ["kernel", "stage", "build"]},
    "boot": {"boot": ["slot", "reset", "count"]},
    "up": {"up": ["ms"]},
    "clk": {"clk": ["cpu_hz", "psram_hz"]},
    "ipc": {
        "ipc": ["sent", "recv", "dropped", "syscalls"],
        "idle": ["core", "kcycles", "tick", "bell", "other", "held", "masked"],
    },
    "wdt": {"wdt": ["enabled", "timeout_ms", "feeds", "since_feed_ms"]},
    "help": {"help": ["cmds"]},
    "mem": {"mem": ["pools", "procs"], "pool": ["name", "total", "used", "peak"], "memproc": ["pid", "name", "used"]},
    "ps": {"ps": ["count"], "proc": ["pid", "name", "state", "cycles"]},
    "faults": {"faults": ["count"], "fault": ["idx", "pid", "cause", "pc", "tval", "cycle"]},
    "run": {"run": ["app", "state"]},
    "kill": {"kill": ["pid", "state"]},
}
KV = re.compile(r"(\w+)=(\S*)")
# commands that change state (review-674 L4): a silent one may still have run, so it is never written twice; the c6
# dev commands (#732) are never written twice either
NO_RETRY = {"run", "kill", "c6"}

# The #720 C6 dev commands (#732): the records that are a reply, and the progress lines that are not.
C6_END = {"c6status", "c6info", "c6read", "c6write", "c6fail", "c6sdio"}
C6_PROGRESS = {"c6prog", "c6retry", "c6log"}
# 'c6 write c6img' at its slowest (the same sum as lichen-bench's remote::c6_write_secs; a test pins both): every one
# of WRITE_TRIES tries writes the whole c6img partition at the ROM's 115200 (1 KB FLASH_DATA blocks, about 1100 bytes
# on the wire each), with the ROM's FLASH_BEGIN (40 s/MB) and MD5 (8 s/MB) allowances, plus 15 s for the bundle check, the
# ROM entry and the C6's boot log.
C6_BUNDLE_MAX = 0x200000
C6_ROM_BAUD = 115200
C6_WRITE_TRIES = 3


def c6_write_secs():
    mb = C6_BUNDLE_MAX // (1 << 20)
    wire = -(-(C6_BUNDLE_MAX * 1100 // 1024 * 10) // C6_ROM_BAUD)
    return C6_WRITE_TRIES * (wire + 40 * mb + 8 * mb + 15)


# The other c6 words: the ROM entry, its probe reads at 115200 and the 3 s boot log (info); the 700 ms wait and the
# card init's bound of about 2.2 s (sdio).
C6_SECS = {"c6 write c6img": c6_write_secs(), "c6 info": 30, "c6 sdio": 15}


def is_c6(word):
    return word.split(" ", 1)[0] == "c6"


def c6_wait(word, reply_secs):
    """How long a word waits for its reply: reply_secs, or a c6 word's own deadline when that is longer."""
    return max(reply_secs, C6_SECS.get(word, 0)) if is_c6(word) else reply_secs


def retry_ok(word):
    return word.split(" ", 1)[0] not in NO_RETRY
ERR = re.compile(r"err reason=\w+")


def is_record(line, schema):
    """Whether `line` is a record of `schema`: a known tag, then exactly its keys in order."""
    words = line.split(" ")
    keys = schema.get(words[0])
    if keys is None or len(words) != len(keys) + 1:
        return False
    return all((m := KV.fullmatch(w)) and m.group(1) == k for w, k in zip(words[1:], keys))


class Reply:
    """The strict reply grammar (review-674 L1, as parse_console): the command's head record first and once, then
    its other records, closed by 'ok'; or 'err reason=<x>' with no record before it. Any other line (log output, an
    echo, another command's reply) is ignored."""

    def __init__(self, word):
        self.schema = SCHEMA.get(word.split(" ", 1)[0], {})
        self.head = next(iter(self.schema), None)
        self.c6 = is_c6(word)
        self.lines = []

    def feed(self, line):
        """The terminator status ('ok' or 'err') when `line` ends the reply, else None."""
        if self.c6:
            return self.feed_c6(line)
        if is_record(line, self.schema):
            is_head = line.split(" ", 1)[0] == self.head
            if is_head != bool(self.lines):  # the head first, and only once
                self.lines.append(line)
        elif line == "ok" and self.lines:
            self.lines.append(line)
            return "ok"
        elif not self.lines and ERR.fullmatch(line):
            self.lines.append(line)
            return "err"
        return None

    def feed_c6(self, line):
        """A c6 reply (#732): C6_END records in any order, then 'ok' (after at least one) or 'err reason=<x>' (also
        after records: c6fail, c6sdio). Progress (C6_PROGRESS) and any other line is not part of it."""
        words = line.split(" ")
        if words[0] in C6_END and len(words) > 1 and all(KV.fullmatch(w) for w in words[1:]):
            self.lines.append(line)
        elif line == "ok" and self.lines:
            self.lines.append(line)
            return "ok"
        elif ERR.fullmatch(line):
            self.lines.append(line)
            return "err"
        return None


class Sender:
    """Writes the send words one at a time and frames each reply (see the module text).

    Pairing (review-674 M1, review-660b L4): each word waits for its own reply ([`Reply`], schema-checked, so another
    command's late reply never matches). The console drops a request silently when its ring is nearly full, so a word
    without a reply is written once more; when that one is answered, the line is drained for reply_secs before the
    next word, so the answer to the first try cannot reach the next word either. A word silent twice is no_reply and
    ends the sending: the words after it are never written (lichen-bench reports them not_sent, the run fails)."""

    def __init__(self, ser, words, reply_secs, out, clock=time.monotonic):
        self.ser, self.words, self.reply_secs, self.out, self.clock = ser, list(words), reply_secs, out, clock
        self.seen, self.banner_at, self.cur, self.deadline, self.line = bytearray(), None, None, 0.0, b""
        self.tries, self.reply, self.drain_until = 0, None, None

    @property
    def done(self):
        return not self.words and self.cur is None and self.drain_until is None

    def note(self, text):
        self.out(("\n--- " + text + "\n").encode())

    def write(self, word, how):
        if not WORD.fullmatch(word):  # checked at parse time too: nothing else ever reaches the UART
            raise ValueError("not a send word")
        self.note(f"{how} {word}")
        self.ser.write(word.encode("ascii") + b"\r\n")
        self.deadline, self.reply, self.line = self.clock() + c6_wait(word, self.reply_secs), Reply(word), b""

    def hold(self):
        """While a 'c6 write' waits for its reply: its deadline (the run must not end or reset before it), else None."""
        return self.deadline if self.cur is not None and self.cur.startswith("c6 write") else None

    def send_next(self):
        self.cur, self.tries = self.words.pop(0), 1
        self.write(self.cur, "send")

    def finish(self, how):
        # the reply as accepted, so lichen-bench parses exactly these lines, never the log around them
        for line in self.reply.lines if how != "no_reply" else []:
            self.note(f"got {line}")
        self.note(f"reply {self.cur} {how}")
        retried, self.cur = self.tries > 1, None
        if how == "no_reply":
            self.words = []  # stop: nothing after a silent word is ever written
        elif self.words and retried:
            self.drain_until = self.clock() + self.reply_secs
        elif self.words:
            self.send_next()

    def step(self, chunk):
        """Feed what the UART gave (may be empty); sends and frames as due."""
        now = self.clock()
        if self.drain_until is not None:
            self.line = b""
            if now >= self.drain_until:
                self.drain_until = None
                self.send_next()
            return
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
            status = self.reply.feed(raw.rstrip(b"\r").decode("ascii", "replace").strip())
            if status:
                self.finish(status)
                return  # the rest of this chunk is before the next word was written: not its reply
        if self.clock() >= self.deadline:
            if self.tries == 1 and retry_ok(self.cur):
                self.tries = 2
                self.write(self.cur, "resend")
            else:
                if is_c6(self.cur):
                    self.note(f"c6 reply missing {self.cur}")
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
    gone = False

    def writing():
        # a 'c6 write' waiting for its reply (#732): no end, no reset before its own deadline
        hold = sender.hold() if sender is not None else None
        return hold is not None and time.monotonic() < hold

    while time.monotonic() < end or writing():
        if not gone and caller is not None and caller.gone():
            if not writing():
                print("\ncapture: lichen-bench went away (stdin closed), ending the run", file=sys.stderr)
                return 6
            gone = True
            print("\ncapture: lichen-bench went away during a c6 write: waiting for it first", file=sys.stderr)
        if gone and not writing():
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
