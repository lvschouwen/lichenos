#!/usr/bin/env python3
"""lichen-bench's flash-host helper (#661), ported from tools/load_ram_run.py (#608). lichen-bench uploads this fixed
file to ~/badge/v3/capture.py and runs it with the serial logger paused; it never takes a free-form argument.

    capture.py load-ram <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs> <image.bin>
    capture.py reset    <port> <secs> <boot_secs> <baud> <console_baud> <follow 0|1> <ready_secs>
    either form may end with:  send <reply_secs> <word> [<word> ...]

send (#674): diag console commands for the running kernel (v3/kcore/src/console.rs). The first is written once the
kernel printed 'kernel ready' (a sys-dev kernel: its 'sysdev: console ready' line, #844), or SEND_GRACE_S after its
'lichen-v3 ' banner for a kernel without that line; each
next one only after the reply to the one before ended (its head record first, its own records, then 'ok'; or 'err
reason=...'; log lines ignored). A `screen` word ends at its 'screen end' line ('cut' when that line never came);
rows that were lost on the way are asked for again, each request framed as '--- again <word>' and '--- again-done
<word> <how>', before the next word is written. A word without a reply within reply_secs is written once more; silent again, it is
no_reply and nothing after it is written. Every word is [a-z0-9] words joined by single spaces, 1..32 bytes, at most
48 of them, and the only bytes ever written to the UART are a word and CR LF.
Each exchange is framed in the output as '--- send <word>' [... '--- resend <word>'] ... then the accepted reply
as '--- got <line>' lines and '--- reply <word> ok|err|no_reply'; the run ends
(exit 0) after the last reply.

c6 words (#732, the #720 C6 dev commands of kernel-c6-dev: 'c6 status', 'c6 info', 'c6 write c6img', 'c6 sdio'): a
reply is any of the records C6_END (c6status c6info c6read c6write c6fail c6sdio c6rom c6reset, each 'tag key=value ...'), then
'ok', or 'err reason=...' (also after a record: c6fail, c6sdio); c6prog, c6retry and c6log lines are progress, never
part of the reply. A c6 word is written exactly once (a resent 'c6 write c6img' would write the C6 twice) and waits
for its own deadline (c6_wait: a write's from the bundle's bytes at the ROM's slowest rate, every try; while the
kernel keeps printing its progress the write's moves on, C6_QUIET past the last progress line, up to C6_WRITE_CAP);
without a reply by then it is no_reply, marked '--- c6 reply missing <word>', and nothing after it is written. While a
'c6 write' waits for its reply nothing ends the run before that deadline: not secs, an END line or the banner check, not
a caller that went away (stdin EOF; its ssh channel is gone too, so fds 1 and 2 go to /dev/null and every write here
swallows EPIPE), and not an exception or SIGTERM (main's finally keeps reading until the deadline): the hard reset at
the end of a load-ram run never lands in the middle of a C6 write.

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
import base64
import binascii
import hashlib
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
# the record prefix of #779 (`[<s>.<us>] <cpu> `) may open any device log line: END and 'kernel ready' accept it
STAMP = rb"(?:\[ *\d+\.\d{6}\] (?:p4\.[01]|c6) +)?"
READY = re.compile(rb"(^|[\r\n])" + STAMP + rb"kernel ready")
# a diag console word (#674): the console's own grammar is narrower; this is the byte set that may reach the UART
# words of [a-z0-9] joined by single spaces, 1..32 bytes (review-674 L2: no blank, leading or trailing space)
WORD = re.compile(r"(?=.{1,32}$)[a-z0-9]+( [a-z0-9]+)*")
# #942: a paced key repeat is many words (64 taps are 22); 48 words at the default 5 s reply wait add 240 s to a run,
# well inside the 1200 s a port command may take. Keep equal to remote.rs SEND_MAX.
MAX_WORDS = 48
# The storage words (#836, remote.rs fs_word_ok: keep both equal): their paths need their own exact grammar.
FS_PATH = r"(?=.{1,80}$)(?:/(?!\.{1,2}(?:/|$))[a-z0-9._-]+)+"
FS_PATH_RE = re.compile(FS_PATH)
FS_WORD = re.compile(r"fs (check( deep)?|format (blank|foreign|corrupt|ok)|wipe (blank|foreign|corrupt)|eject|insert|abort|(sum|upload|rm) [^ ]+)")
# `fs upload <path>` is the helper's own word: the file lichen-bench put at UPLOAD goes out as these console lines.
UPLOAD = os.path.expanduser("~/badge/v3/upload.bin")
UPLOAD_MAX = 5 * 1024 * 1024  # a whole C6 bundle (#734; remote.rs UPLOAD_MAX)
# the kernel's staging block: a larger file goes as one `fs put` piece, then `fs append` pieces (#734)
UPLOAD_PIECE = 512 * 1024
# kcore fscmd DATA_AT_MAX: a data line names its offset, so one whose reply was lost is sent again and lands once
# (#734, #850); with the offset a full line is the console's 96 bytes
UPLOAD_CHUNK = 60
UPLOAD_LINE = re.compile(r"fs (abort|(put|append) [0-9]{1,7} /[a-z0-9._/-]+|data [A-Za-z0-9+/]{2,80}={0,2} [0-9]{1,7}"
                         r"|commit [0-9a-f]{64})"
                         r"|c6up usb [0-9]{1,8}|p4up usb|p4up c6 usb [0-9]{1,8}")
# The C6 install words (#734, remote.rs c6up_word_ok: keep both equal). `c6up upload` is the helper's own: it sends
# `c6up usb <len>` for the UPLOAD file and answers each `c6up want off=<n> len=<m>` with that window's data and commit.
C6UP_WORD = re.compile(r"c6up (status|abort|upload|sd [^ ]+)")
C6UP_WANT = re.compile(r"c6up want off=([0-9]{1,8}) len=([0-9]{1,7})")
# The P4 slot update words (#640, #866; remote.rs p4up_word_ok: keep both equal). `put` carries a chunk of the signed
# manifest (at most 40 bytes, lowercase hex), `verify` checks it. `p4up upload <n>` and `p4up c6 upload <n>` are the
# helper's own, like `c6up upload`: the --upload file is the slot image (its first <n> bytes) followed by the C6 bundle;
# the first is sent as `p4up usb` and the windows the badge asks for (`p4up want`), the second as `p4up c6 usb <len>`.
P4UP_WORD = re.compile(r"p4up (put (?:[0-9a-f]{2}){1,40}|verify|clear|abort|status|sd [^ ]+|c6 sd [^ ]+"
                       r"|upload [1-9][0-9]{0,6}|c6 upload [1-9][0-9]{0,6})")
# The sys-dev-net Wi-Fi words (#871, scenario.rs send_allowed: keep both equal): argument-free, `join` uses the image's own
# network. A reply is `wifi <tag> ...` records (a scan list has several) closed by `ok`, or `err reason=<x>`.
WIFI_WORD = re.compile(r"wifi (scan|list|status|join|leave)")
# The sys-dev-bt Bluetooth words (#873, kcore btcmd), answered the same way: `bt <tag> ...` records, then `ok`.
BT_WORD = re.compile(r"bt (start|info|stop)")
# The app publisher words (#640, remote.rs pkg_word_ok: keep both equal)
PKG_WORD = re.compile(r"pkg (list|clear|add [0-9a-f]{64}|remove [0-9a-f]{16})")
P4UP_WANT = re.compile(r"p4up want off=([0-9]{1,8}) len=([0-9]{1,7})")
UPLOAD_WORDS = ("fs upload ", "c6up upload", "p4up upload ", "p4up c6 upload ")
# how long the helper waits for a piece's write, a window's request or the install's end: a ROM entry, the clearing of the
# slot and the stream of a window come between (remote.rs fs_secs for the words)
C6UP_WAIT = 300
# The settings words and the clock words with caps (#850, remote.rs setting_word_ok and time_caps_ok: keep equal): keys
# are dotted and caps carry '=', which WORD does not allow. The console line is at most 96 bytes (kcore LINE_MAX).
SETTING_WORD = re.compile(r"(?=.{1,96}$)setting (get [A-Za-z0-9._-]{1,32}|set [A-Za-z0-9._-]{1,32} [A-Za-z0-9._-]{1,64})"
                          r"( caps=0x[0-9a-fA-F]{1,8})?")
TIME_CAPS_WORD = re.compile(r"time (get|set [0-9]{1,10} (manual|net|netauth)) caps=(0x)?[0-9a-fA-F]{1,8}")
# a storage word's own deadline, whatever the reply timeout (remote.rs fs_secs)
FS_SECS = 600


def word_ok(w):
    """A console word that may be sent: storage, settings and caps words by their grammar, every other by WORD."""
    first = w.split(" ", 1)[0]
    if first == "setting":
        return SETTING_WORD.fullmatch(w) is not None
    if first == "time" and "=" in w:
        return TIME_CAPS_WORD.fullmatch(w) is not None
    if first == "wifi":
        return WIFI_WORD.fullmatch(w) is not None
    if first == "bt":
        return BT_WORD.fullmatch(w) is not None
    if first == "pkg":
        return PKG_WORD.fullmatch(w) is not None
    if first == "p4up":
        m = P4UP_WORD.fullmatch(w)
        if m is None:
            return False
        path = w.split(" ", 3)[3] if w.startswith("p4up c6 sd ") else w.split(" ", 2)[2] if w.startswith("p4up sd ") else None
        return path is None or FS_PATH_RE.fullmatch(path) is not None
    if first == "c6up":
        if C6UP_WORD.fullmatch(w) is None:
            return False
        return not w.startswith("c6up sd ") or FS_PATH_RE.fullmatch(w.split(" ", 2)[2]) is not None
    if first != "fs":
        return WORD.fullmatch(w) is not None
    m = FS_WORD.fullmatch(w)
    if m is None:
        return False
    return not w.startswith(("fs sum ", "fs upload ", "fs rm ")) or FS_PATH_RE.fullmatch(w.split(" ", 2)[2]) is not None


def fs_secs(word):
    if word.startswith(("c6up sd ", "c6up upload", "p4up sd ", "p4up c6 sd ", "p4up upload ", "p4up c6 upload ")):
        return 3 * FS_SECS  # a whole install: the window reads or the upload, the slot write and the stream
    return FS_SECS if word.startswith(("fs format ", "fs upload ", "fs check deep")) else 0


def window_steps(piece):
    """The data lines and the commit of one staged piece."""
    steps = []
    for at in range(0, len(piece), UPLOAD_CHUNK):
        part = piece[at:at + UPLOAD_CHUNK]
        line = f"fs data {base64.b64encode(part).decode('ascii')} {at}"
        steps.append((line, f"fs data ok off={at + len(part)}", False, 0))
    steps.append(("fs commit " + hashlib.sha256(piece).hexdigest(), f"fs commit ok len={len(piece)}", False, 0))
    return steps


def upload_steps(data, path):
    """[(console line or None, the reply that lets the next go, whether that is a prefix, its own wait or 0)] of one
    upload of `data` to `path`: one `fs put` of the first UPLOAD_PIECE bytes, then `fs append` pieces (#734), each
    after the card has the one before it (a None line: only its reply is waited for)."""
    steps = [("fs abort", "fs abort ok", False, 0)]
    for i, base in enumerate(range(0, len(data), UPLOAD_PIECE)):
        piece, verb = data[base:base + UPLOAD_PIECE], "put" if i == 0 else "append"
        steps.append((f"fs {verb} {len(piece)} {path}", f"fs {verb} ready len={len(piece)}", False, 0))
        steps += window_steps(piece)
        if base + len(piece) < len(data):
            steps.append((None, f"fs {verb} ok ", True, C6UP_WAIT))
    return steps


def take_upload(path=None):
    """The file to upload, or None. It is removed once read: a later run never sends an earlier run's file."""
    path = path or UPLOAD
    try:
        with open(path, "rb") as f:
            data = f.read(UPLOAD_MAX + 1)
        os.remove(path)
    except OSError:
        return None
    return data if 0 < len(data) <= UPLOAD_MAX else None
# Pacing words (#816): host-side only, never written to the UART. `wait <s>` holds the next word <s> seconds after the
# reply before it; `until <text>` holds it until <text> has been printed since the chunk the previous word was
# answered in (its reply_secs bound: a timeout writes nothing after it, like a silent word). The text is printed log
# text (a log line, not a console word), so it may carry '=' and the other punctuation of the device's lines.
# `cut <ms> <text>` (#734) is a power cut at a line: it stands right before the run's last word, and <ms> milliseconds
# after <text> was printed (counted from that word on) the badge is reset through EN, in the middle of a write. When the
# last word is what writes (`fs format`, `c6up upload`), the run ends there. When it is an `until <text>`, because the
# badge writes by itself, the run reads on and the gate waits for its text in the badge's next start: that shows in one
# log how the badge gets over it, and uses up no further start (a trial slot has three). If the last word ends before
# the cut, nothing was cut and the run fails.
PACE_WAIT_MAX_S = 60
PACE_TEXT_MAX = 64
PACE_TEXT = re.compile(r"[A-Za-z0-9_=.:,()\[\]>-]+( [A-Za-z0-9_=.:,()\[\]>-]+)*")
PACE_WAIT = re.compile(r"[1-9][0-9]?")
PACE_CUT = re.compile(r"(0|[1-9][0-9]{0,3}) (.+)")
ROM_BANNER = b"ESP-ROM:"  # the first text of every start


def pace_ok(w):
    """A pacing word (see PACE_*): `wait <1..60>`, `until <1..64 bytes of log text>` or `cut <0..9999> <the same>`."""
    kind, _, arg = w.partition(" ")
    if kind == "cut":
        cut = PACE_CUT.fullmatch(arg)
        return cut is not None and pace_ok("until " + cut[2])
    if kind == "wait":
        return PACE_WAIT.fullmatch(arg) is not None and int(arg) <= PACE_WAIT_MAX_S
    if kind == "until":
        return len(arg) <= PACE_TEXT_MAX and PACE_TEXT.fullmatch(arg) is not None
    return False


def is_pace(w):
    return w.partition(" ")[0] in ("wait", "until", "cut")


def cut_place_ok(words):
    """A `cut` is the last word but one. The last may be any but a `c6` word (a `c6 write` is never cut, #732): a gate
    (`until ...`) for what the badge does by itself, such as the install at its start."""
    at = [i for i, w in enumerate(words) if w.startswith("cut ")]
    return not at or (at == [len(words) - 2] and not is_c6(words[-1]))


# no 'kernel ready' this long after the banner: send anyway (a kernel that does not print it). Longer than a full boot:
# a sys-dev kernel announces its console only about 3.6 s after the banner, and until then it looks like any other (#850)
SEND_GRACE_S = 10.0
# #844: a sys-dev kernel prints this before 'kernel ready' and the second line once its console reads the UART, which is
# after 'kernel ready': the first word waits for it (a word sent earlier is lost and the retry races the next boot)
SYSDEV_ANNOUNCE = b"sysdev: dev console follows"
SYSDEV_READY = b"sysdev: console ready"
# #848: Home holds the keyboard focus (printed ~4.7 s after the console is ready); keys sent before it are dropped, so a
# run that sends `key`/`keys` waits for this line instead of a fixed delay. Past SYSDEV_WAIT_S without it the run fails
# visibly (a `pace until ... timeout` note, nothing written), never hangs.
SYSDEV_FOCUS = b"sysdev: focus ready"
FOCUS_WORDS = {"key", "keys"}
# a sys-dev kernel whose console never reports: send anyway after this long past the banner
SYSDEV_WAIT_S = 20.0


def split_send(argv):
    """(fixed args, (reply_secs, words)); (argv, (0, [])) without 'send'; None when the send part is malformed."""
    if "send" not in argv:
        return argv, (0, [])
    i = argv.index("send")
    fixed, rest = argv[:i], argv[i + 1:]
    if len(rest) < 2 or not rest[0].isdigit() or not 1 <= int(rest[0]) <= 60:
        return None
    words = rest[1:]
    if len(words) > MAX_WORDS or not all(pace_ok(w) if is_pace(w) else word_ok(w) for w in words):
        return None
    if not cut_place_ok(words):
        return None
    return fixed, (int(rest[0]), words)


# The console's reply schema (v3/kcore/src/console.rs; the same table as tools/v3_bench_report.py's parse_console,
# #660): per command, its record tags with their exact keys in order; the first tag is the head record.
SCHEMA = {
    "ver": {"ver": ["kernel", "stage", "build"]},
    "boot": {"boot": ["slot", "reset", "count", "apps", "degraded"]},
    "up": {"up": ["ms"]},
    "clk": {"clk": ["cpu_hz", "psram_hz"], "heat": ["sensor", "mc", "peak_mc", "rise_mc"]},
    "ipc": {
        "ipc": ["sent", "recv", "dropped", "syscalls"],
        "idle": ["core", "kcycles", "tick", "bell", "other", "held", "masked"],
    },
    "wdt": {"wdt": ["enabled", "timeout_ms", "feeds", "since_feed_ms"]},
    "help": {"help": ["cmds"]},
    "mem": {
        "mem": ["pools", "procs"],
        "ecc": ["errors", "addr", "bit"],
        "pool": ["name", "total", "used", "peak"],
        "memproc": ["pid", "name", "used"],
    },
    "ps": {"ps": ["count"], "proc": ["pid", "name", "state", "cycles"]},
    "faults": {"faults": ["count"], "fault": ["idx", "pid", "cause", "pc", "tval", "cycle"]},
    "run": {"run": ["app", "state"]},
    "kill": {"kill": ["pid", "state"]},
}
KV = re.compile(r"(\w+)=(\S*)")
# commands that change state (review-674 L4): a silent one may still have run, so it is never written twice; the c6
# dev commands (#732) are never written twice either
NO_RETRY = {"run", "kill", "c6", "c6link", "c6up", "p4up", "pkg", "svckill", "key", "keys", "power", "setting", "time", "fs", "wifi", "bt", "screen"}

# The dev images' own words (#794 c6-link-bench, #797 svc-kill; #809): no ok/err grammar, one reply line each. A
# `c6link <sub> ...` word is answered by the line `c6link <sub> ...` (or `c6link err ...`), a `svckill <n>` by the
# line `svckill service=...`; `c6link ev=...` events and every other line are not a reply. An `err` token ends it as err.
# The sys-dev words (#844) likewise: `key`/`keys` answer `key ok|err ...`, `power` `power ...`, `setting` `setting ...`, `time` `time ...`,
# and a word the console cannot parse `err reason=<x>`.
LINE_REPLY = {"c6link", "svckill", "key", "keys", "power", "setting", "time", "fs", "screen"}
SYSDEV_PREFIX = {"key": "key ", "keys": "key ", "power": "power ", "setting": "setting ", "time": "time ", "p4up": "p4up ", "pkg": "pkg "}
LINE_ERR = re.compile(r"(^| )err[ =]")
# an install from the card is answered by its end, not by the line that says it began (#930)
P4UP_ENDS = {"p4up sd ": "p4up written ", "p4up c6 sd ": "p4up trial "}

# The #720 C6 dev commands (#732): the records that are a reply, and the progress lines that are not.
C6_END = {"c6status", "c6info", "c6read", "c6write", "c6fail", "c6sdio", "c6rom", "c6reset"}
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


# c6_write_secs is the floor a write waits from its send, not a bound (rev-732 M1: a C6 slow to answer each block
# can take longer): while the kernel keeps printing progress (c6prog every second, c6retry per try) the wait moves to
# C6_QUIET past the last such line, up to C6_WRITE_CAP from the send. The cap is lichen-bench's too (remote.rs
# C6_WRITE_CAP, its capture_secs covers it; both pinned to 1100 by tests) and stays under the flash host's 1230 s
# orphan wait (job_hold: PORT_CMD_MAX_SECS + 30).
C6_QUIET = 30
C6_WRITE_CAP = 1100

# The other c6 words: the ROM entry, its probe reads at 115200 and the 3 s boot log (info); the 700 ms wait and the
# card init's bound of about 2.2 s (sdio).
C6_SECS = {"c6 write c6img": c6_write_secs(), "c6 info": 30, "c6 sdio": 15}


def is_c6(word):
    return word.split(" ", 1)[0] == "c6"


# The `screen` word (#916, kcore/src/fbcap.rs): 'screen begin ...', many data lines, 'screen end <rows> <still>'. It
# waits SCREEN_QUIET past its last line, never longer than SCREEN_CAP from the send (lichen-bench's remote::SCREEN_SECS
# covers that and the repair). The console path loses a few bytes of some captures, so the rows that did not arrive
# whole are asked for again while the screen still shows them (#972), as `lichen-bench screenshot` does: at most
# SCREEN_ROUNDS rounds and SCREEN_ASKS requests. The same plan as screenshot::repair, which puts the picture together
# from this run's log; keep them equal.
SCREEN_QUIET = 20.0
SCREEN_CAP = 280.0
SCREEN_ROUNDS = 3
SCREEN_ASKS = 12
SCREEN_BEGIN = re.compile(r"screen begin (\d+) (\d+) (\d+) (\d+) (\d+) (\d+)$")
SCREEN_DATA = re.compile(r"screen d (\d+) (\d+) ([01]) ([A-Za-z0-9+/=]+) ([0-9a-f]{4})$")


def is_screen(word):
    return word.split(" ", 1)[0] == "screen"


class ScreenTake:
    """The lines of one capture: its region and the rows that arrived whole (every chunk, each with its CRC)."""

    def __init__(self):
        self.begin, self.still, self.chunks, self.last = None, None, {}, {}

    def feed(self, line):
        """Whether `line` is the capture's."""
        at = line.find("screen ")
        if at < 0:
            return False
        line = line[at:]
        if m := SCREEN_BEGIN.match(line):
            self.begin = tuple(int(v) for v in m.groups())
        elif m := SCREEN_DATA.match(line):
            row, idx, last = int(m[1]), int(m[2]), int(m[3])
            try:
                data = base64.b64decode(m[4], validate=True)
            except ValueError:
                return True
            head = row.to_bytes(2, "little") + idx.to_bytes(2, "little") + bytes([last])
            if row <= 0xFFFF and idx < 64 and binascii.crc_hqx(head + data, 0xFFFF) == int(m[5], 16):
                self.chunks.setdefault(row, set()).add(idx)
                if last:
                    self.last[row] = idx
        elif line.startswith("screen end "):
            self.still = line.split(" ")[-1] == "1"
        return True

    def missing(self):
        rows = self.begin[1] if self.begin else 0
        return [
            r for r in range(rows)
            if r not in self.last or not set(range(self.last[r] + 1)) <= self.chunks[r]
        ]


class ScreenFill:
    """Which `screen` words to send for the rows a capture lacks."""

    def __init__(self, take):
        self.begin, self.missing = take.begin, set(take.missing())
        self.going = take.still is True and take.begin is not None and take.begin[4] > 0
        self.rounds, self.left, self.queue, self.top = 0, SCREEN_ASKS, [], 0

    def next_word(self):
        if not self.queue:
            if not self.going or not self.missing or self.rounds == SCREEN_ROUNDS:
                return None
            runs = []
            for row in sorted(self.missing):
                if runs and sum(runs[-1]) == row:
                    runs[-1][1] += 1
                else:
                    runs.append([row, 1])
            if len(runs) > self.left:
                return None
            self.rounds, self.left = self.rounds + 1, self.left - len(runs)
            w, h, x, y, scale, _ = self.begin
            for first, n in runs:
                top, end = max(first - 1, 0), min(first + n + 1, h)
                self.queue.append((top, f"screen {x} {y + top * scale} {w * scale} {(end - top) * scale} {scale}"))
        self.top, word = self.queue.pop(0)
        return word

    def took(self, take):
        """The answer to the last word: its whole rows count only when it shows the same screen."""
        if take.begin is None:
            return  # no capture in the answer: the next round asks again
        w, h, x, y, scale, buf = self.begin
        tw, th, tx, ty, tscale, tbuf = take.begin
        if take.still is not True or (tw, tx, ty, tscale, tbuf) != (w, x, y + self.top * scale, scale, buf):
            self.going, self.queue = False, []
            return
        lacks = set(take.missing())
        held = [i for i in range(th) if self.top + i not in self.missing]
        if held and all(i in lacks for i in held):
            return  # nothing around the run proves it is the same picture
        self.missing -= {self.top + i for i in range(th) if i not in lacks}


def c6_wait(word, reply_secs):
    """How long a word waits for its reply: reply_secs, or a c6, storage or screen word's own deadline when longer."""
    if is_screen(word):
        return max(reply_secs, SCREEN_QUIET)
    return max(reply_secs, C6_SECS.get(word, 0)) if is_c6(word) else max(reply_secs, fs_secs(word))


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
        # the words answered by their own free lines, closed by `ok`
        self.own = next((p for p in ("wifi ", "bt ") if word.startswith(p)), None)
        self.lines = []
        parts = word.split(" ")
        if parts[0] == "fs":
            # `fs <verb> ok|err ...` once fs is done, or `fs err reason=<x>` at once
            self.line_prefixes = (f"fs {parts[1] if len(parts) > 1 else ''} ", "fs err ", "err reason=")
        elif end := next((e for p, e in P4UP_ENDS.items() if word.startswith(p)), None):
            self.line_prefixes = (end, "p4up err ", "err reason=")
        elif parts[0] in SYSDEV_PREFIX:
            self.line_prefixes = (SYSDEV_PREFIX[parts[0]], "err reason=")
        elif parts[0] == "c6up":
            # an install's reply is its result line; `status` answers at once (#734)
            done = ("c6up status ",) if parts[1:2] == ["status"] else ("c6up ok", "c6up err ")
            self.line_prefixes = done + ("c6up err ",)
        elif parts[0] == "screen":
            self.line_prefixes = ("screen end ", "screen err ", "err reason=")
        elif parts[0] == "svckill":
            self.line_prefixes = ("svckill service=",)
        elif parts[0] == "c6link":
            self.line_prefixes = (f"c6link {parts[1] if len(parts) > 1 else ''} ", "c6link err ")
        else:
            self.line_prefixes = ()

    def feed(self, line):
        """The terminator status ('ok' or 'err') when `line` ends the reply, else None."""
        if self.c6:
            return self.feed_c6(line)
        if self.own:
            return self.feed_own(line)
        if self.line_prefixes:
            if line.startswith(self.line_prefixes):
                self.lines.append(line)
                return "err" if LINE_ERR.search(line) else "ok"
            return None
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

    def feed_own(self, line):
        """A wifi or bt reply (#871, #873): `wifi ...` record lines (a scan list has several), then `ok`; or `err reason=<x>` at once.
        Any other line (log output, another word's reply) is ignored."""
        if line.startswith(self.own):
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


def ignore_term():
    """Ignores SIGHUP and SIGTERM; returns the handlers they had, for restore_term."""
    return {sig: signal.signal(sig, signal.SIG_IGN) for sig in (signal.SIGHUP, signal.SIGTERM)}


def restore_term(saved):
    for sig, handler in saved.items():
        signal.signal(sig, handler)


class Sender:
    """Writes the send words one at a time and frames each reply (see the module text).

    Pairing (review-674 M1, review-660b L4): each word waits for its own reply ([`Reply`], schema-checked, so another
    command's late reply never matches). The console drops a request silently when its ring is nearly full, so a word
    without a reply is written once more; when that one is answered, the line is drained for reply_secs before the
    next word, so the answer to the first try cannot reach the next word either. A word silent twice is no_reply and
    ends the sending: the words after it are never written (lichen-bench reports them not_sent, the run fails)."""

    def __init__(self, ser, words, reply_secs, out, clock=time.monotonic, reset=None, pause=time.sleep):
        self.ser, self.words, self.reply_secs, self.out, self.clock = ser, list(words), reply_secs, out, clock
        self.reset, self.pause = reset, pause  # a `cut` word's EN reset, and its wait before it (#734)
        self.cut, self.cut_from, self.was_cut = None, 0, False  # (ms, text) armed for the word that is out
        self.restart_from = None  # after a cut that the run reads on from: where in the output it was
        self.seen, self.banner_at, self.cur, self.deadline, self.line = bytearray(), None, None, 0.0, b""
        self.tries, self.reply, self.drain_until, self.sent_at = 0, None, None, 0.0
        self.prior_term = None  # the SIGHUP/SIGTERM handlers to give back after a c6 write
        self.all, self.chunk_from, self.pace, self.sent = bytearray(), 0, None, False  # pacing (#816)
        self.upload, self.upload_at = None, 0  # an `fs upload` word's lines and where they are (#836)
        self.upload_resent = False  # the current data line went out twice
        self.c6up = None  # a `c6up upload` / `p4up upload` word's data: windows are cut from it as the badge asks (#734)
        self.want = (C6UP_WANT, "c6up ok", "c6up err ")  # the window request and the two ends of that upload
        self.pool = None  # the --upload file, read once: a p4up update takes the slot image, then the C6 bundle from it
        self.take, self.fill, self.again = None, None, False  # a `screen` word's lines and its repair (#972)

    @property
    def done(self):
        return not self.words and self.cur is None and self.drain_until is None and self.pace is None

    def note(self, text):
        self.out(("\n--- " + text + "\n").encode())

    def write(self, word, how):
        if not word_ok(word) or word.startswith(UPLOAD_WORDS):  # checked at parse time too: nothing else ever goes out
            raise ValueError("not a send word")
        self.note(f"{how} {word}")
        # the deadline first, then the write: a SIGTERM landing between them must find hold() already set (#733)
        self.sent_at = self.clock()
        self.deadline, self.reply, self.line = self.sent_at + c6_wait(word, self.reply_secs), Reply(word), b""
        self.take = ScreenTake() if is_screen(word) else None
        if word.startswith("c6 write"):
            prior = ignore_term()
            self.prior_term = self.prior_term or prior  # a resend must not save SIG_IGN as the prior handler
            # from the first byte on: only wait_out_c6_write / the reply end this wait
        self.ser.write(word.encode("ascii") + b"\r\n")

    def hold(self):
        """While a 'c6 write' waits for its reply: its deadline (the run must not end or reset before it), else None."""
        return self.deadline if self.cur is not None and self.cur.startswith("c6 write") else None

    def screen_deadline(self):
        """While a `screen` word is answered: until when the run has to stay open for it, else None."""
        return self.deadline if self.cur is not None and self.take is not None else None

    def screen_line(self, text, now):
        if self.take is not None and self.take.feed(text):
            self.deadline = min(self.sent_at + SCREEN_CAP, max(self.deadline, now + SCREEN_QUIET))

    def ask_again(self):
        """The next request for missing rows, if one is due; framed apart, it is no word of the run's."""
        word = self.fill.next_word() if self.fill else None
        self.again = word is not None
        if word is None:
            self.fill = None
            return False
        self.cur, self.tries = word, 1
        self.write(word, "again")
        return True

    def finish_screen(self, how):
        """Ends one `screen` request; True while the repair goes on."""
        take, self.take = self.take, None
        if self.again:
            self.note(f"again-done {self.cur} {how}")
            self.fill.took(take)
        elif how == "ok":
            self.fill = ScreenFill(take)
        return self.ask_again()

    def send_next(self):
        word = self.words.pop(0)
        if word.startswith("cut "):  # armed for the word after it, which goes out at once
            self.note(f"pace {word}")
            ms, _, text = word[4:].partition(" ")
            self.cut, self.cut_from = (int(ms), text.encode()), len(self.all)
            word = self.words.pop(0)
        if is_pace(word):  # host-side only: the next word waits for the pacing word's end (#816)
            self.start_pace(word)
            return
        self.cur, self.tries, self.sent = word, 1, True
        if word.startswith(UPLOAD_WORDS):
            self.start_upload(word)
        else:
            self.write(word, "send")

    def start_upload(self, word):
        self.note(f"send {word}")
        self.reply, self.line = Reply(word), b""
        if self.pool is None:
            self.pool = take_upload()
        data = self.pool
        if data is not None and word.startswith(("p4up upload ", "p4up c6 upload ")):
            n = int(word.rsplit(" ", 1)[1])
            data = data[:n] if word.startswith("p4up upload ") else data[n:]
            if not 0 < len(data) <= UPLOAD_MAX or n >= len(self.pool) and not word.startswith("p4up upload "):
                data = None
        if data is None:
            self.reply.lines.append("fs err reason=no_upload_file")
            self.finish("err")
            return
        self.note(f"upload {len(data)} bytes sha256 {hashlib.sha256(data).hexdigest()}")
        if word.startswith("p4up upload "):
            self.c6up, self.want = data, (P4UP_WANT, "p4up written ", "p4up err ")
            self.upload, self.upload_at = [("p4up usb", "p4up begin slot=", True, 0)], 0
        elif word.startswith("p4up c6 upload "):
            self.c6up, self.want = data, (C6UP_WANT, "p4up trial ", "p4up err ")
            self.upload, self.upload_at = [(f"p4up c6 usb {len(data)}", "c6up begin slot=", True, 0)], 0
        elif word.startswith("c6up upload"):
            self.c6up, self.want = data, (C6UP_WANT, "c6up ok", "c6up err ")
            self.upload, self.upload_at = [(f"c6up usb {len(data)}", "c6up begin slot=", True, 0)], 0
        else:
            self.upload, self.upload_at = upload_steps(data, word.split(" ", 2)[2]), 0
        self.write_step()

    def write_step(self):
        if self.upload_at == len(self.upload):  # a c6up upload between windows: the badge asks for the next
            self.deadline = self.clock() + C6UP_WAIT
            return
        line, _, _, wait = self.upload[self.upload_at]
        self.deadline = self.clock() + max(self.reply_secs, wait)
        self.upload_resent = False
        if line is None:
            return
        if not UPLOAD_LINE.fullmatch(line):
            raise ValueError("not an upload line")
        self.ser.write(line.encode("ascii") + b"\r\n")

    def step_upload(self, lines):
        """The upload's replies: the next line on the expected one, an end on a refusal or on silence. A c6up upload
        also takes the badge's window requests and ends on its result line."""
        for text in lines:
            if self.c6up is not None and text.startswith((self.want[1], self.want[2])):
                return self.end_upload(text, "ok" if text.startswith(self.want[1]) else "err")
            if self.upload_at < len(self.upload):
                _, expect, prefix, _ = self.upload[self.upload_at]
                if text == expect or (prefix and text.startswith(expect)):
                    self.upload_at += 1
                    if self.upload_at == len(self.upload) and self.c6up is None:
                        return self.end_upload(text, "ok")
                    if self.upload_at % 256 == 0:
                        self.note(f"upload line {self.upload_at} of {len(self.upload)}")
                    self.write_step()
                    continue
                # a c6up window whose digest failed: the badge asks for it again (review-734 L7)
                if self.c6up is not None and text == "fs err reason=digest":
                    del self.upload[self.upload_at:]
                    self.write_step()
                    continue
                # the console said no (an abort with a job running too): the upload ends here
                if text.startswith(("fs err ", "fs put err ", "fs append err ")):
                    return self.end_upload(text, "err")
            elif self.c6up is not None and (m := self.want[0].fullmatch(text)):
                at, n = int(m.group(1)), int(m.group(2))
                if n == 0 or at + n > len(self.c6up):
                    return self.end_upload(text, "err")
                self.note(f"upload window off={at} len={n}")
                self.upload += window_steps(self.c6up[at:at + n])
                self.write_step()
        if self.clock() >= self.deadline and self.resend_data():
            return
        if self.clock() >= self.deadline:
            self.note(f"upload stopped at line {self.upload_at} of {len(self.upload)}")
            self.upload, self.c6up = None, None
            self.finish("no_reply")

    def resend_data(self):
        """A data line without its reply is sent once more (#850: the console may drop a line or its reply); it names
        its offset, so it lands once either way."""
        if self.upload_at >= len(self.upload) or self.upload_resent:
            return False
        line = self.upload[self.upload_at][0]
        if line is None or not line.startswith("fs data "):
            return False
        self.note(f"upload resend line {self.upload_at}")
        self.write_step()
        self.upload_resent = True
        return True

    def end_upload(self, text, how):
        self.upload, self.c6up = None, None
        self.reply.lines.append(text)
        self.finish(how)

    def start_pace(self, word):
        if not pace_ok(word):
            raise ValueError("not a pacing word")
        now = self.clock()
        kind, _, arg = word.partition(" ")
        # an until looks at the output from the chunk the previous reply came in (all of it before the first word)
        gate_from = self.chunk_from if self.sent else 0
        self.pace = (kind, arg, now + (int(arg) if kind == "wait" else self.reply_secs), gate_from)
        self.note(f"pace {word}")

    def step_pace(self, now):
        kind, arg, deadline, gate_from = self.pace
        if kind == "until":
            if self.restart_from is not None:  # what was still in the line at the cut belongs to the old start
                rom = self.all.find(ROM_BANNER, self.restart_from)
                gate_from = rom if rom >= 0 else len(self.all)
            if self.all.find(arg.encode(), gate_from) < 0:
                if now < deadline:
                    return
                self.note(f"pace until {arg} timeout")
                self.words, self.pace = [], None  # nothing after a gate that never opened is written
                self.missed_cut()
                return
            self.note(f"pace until {arg} ok")
        elif now < deadline:
            return
        self.pace = None
        self.missed_cut()
        if self.words:
            self.send_next()

    def step_cut(self):
        """The armed cut (#734): True when its text came and the badge was reset. That ends the run, except before an
        `until`: its gate then waits, as long as before, for its text in the badge's next start."""
        ms, text = self.cut
        at = self.all.find(text, self.cut_from)
        if at < 0:
            self.cut_from = max(self.cut_from, len(self.all) - len(text))
            return False
        self.pause(ms / 1000)
        self.reset()
        self.note(f"cut {ms} ms after {text.decode()}")
        self.cut = None
        if self.pace is not None and self.pace[0] == "until":
            self.restart_from = len(self.all)
            self.pace = ("until", self.pace[1], self.clock() + self.reply_secs, self.restart_from)
            return True
        if self.cur is not None:
            self.note(f"reply {self.cur} cut")
        self.was_cut, self.words = True, []
        self.cur = self.upload = self.c6up = self.take = self.pace = None
        return True

    def missed_cut(self):
        """The word after a `cut` ended and the text had not come."""
        if self.cut is not None:
            self.note(f"pace cut {self.cut[0]} {self.cut[1].decode()} never")
            self.cut = None

    def finish(self, how):
        self.missed_cut()
        if how == "no_reply" and self.take is not None and self.take.begin is not None:
            how = "cut"  # it was answered and then lost its end: the picture is incomplete, the console still serves
        if not self.again:
            self.report(how)
        if self.take is not None and self.finish_screen(how):
            return
        self.next_word(how)

    def report(self, how):
        # the reply as accepted, so lichen-bench parses exactly these lines, never the log around them
        for line in self.reply.lines if how != "no_reply" else []:
            self.note(f"got {line}")
        self.note(f"reply {self.cur} {how}")

    def next_word(self, how):
        if self.prior_term:
            restore_term(self.prior_term)
            self.prior_term = None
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
        self.chunk_from = len(self.all)
        self.all += chunk
        if self.cut is not None and self.step_cut():
            return
        if self.drain_until is not None:
            self.line = b""
            if now >= self.drain_until:
                self.drain_until = None
                self.send_next()
            return
        if self.pace is not None:
            self.step_pace(now)
            return
        if self.cur is None:
            self.seen += chunk
            if self.banner_at is None and b"lichen-v3 " in self.seen:
                self.banner_at = now
            ready = READY.search(self.seen) is not None
            grace = SEND_GRACE_S
            if SYSDEV_ANNOUNCE in self.seen:
                # the console serves after 'kernel ready': wait for its own line
                ready = SYSDEV_READY in self.seen
                grace = SYSDEV_WAIT_S
                needs_focus = any(w.partition(" ")[0] in FOCUS_WORDS for w in self.words)
                if needs_focus:
                    ready = ready and SYSDEV_FOCUS in self.seen
            else:
                needs_focus = False
            late = self.banner_at is not None and now - self.banner_at >= grace
            if self.words and needs_focus and late and not ready:
                self.note(f"pace until {SYSDEV_FOCUS.decode()} timeout")
                self.words = []  # keys sent without a focus owner are dropped: write nothing
            elif self.words and (ready or late):
                self.send_next()
            return
        *lines, self.line = (self.line + chunk).split(b"\n")
        if self.upload is not None:
            self.step_upload([raw.rstrip(b"\r").decode("ascii", "replace").strip() for raw in lines])
            return
        for raw in lines:
            text = raw.rstrip(b"\r").decode("ascii", "replace").strip()
            if self.hold() is not None and text.split(" ", 1)[0] in ("c6prog", "c6retry"):
                # a live write: wait C6_QUIET past its latest progress, never past the cap (rev-732 M1)
                self.deadline = min(self.sent_at + C6_WRITE_CAP, max(self.deadline, now + C6_QUIET))
            self.screen_line(text, now)
            status = self.reply.feed(text)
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
        self.f, self.clock, self.part, self.failed = f, clock, b"", False

    def guarded(self, fn, *args) -> None:
        """The mirror is a convenience: a full disk (ENOSPC) must never end the run, least of all mid c6 write (#733)."""
        try:
            fn(*args)
        except (OSError, ValueError) as e:  # ValueError: a closed file
            if not self.failed:
                self.failed = True
                say(f"capture: log mirror failed, carrying on without it: {e}")

    def marker(self, text: str) -> None:
        self.guarded(self._marker, text)

    def feed(self, chunk: bytes) -> None:
        self.guarded(self._feed, chunk)

    def close(self, text: str) -> None:
        self.guarded(self._close, text)

    def _marker(self, text):
        self.f.write(f"{self.clock()}--- v3 {text}\n")
        self.f.flush()

    def _feed(self, chunk):
        *lines, self.part = (self.part + chunk).split(b"\n")
        for line in lines:
            self.f.write(self.clock() + line.rstrip(b"\r").decode("utf-8", "replace") + "\n")
        if lines:
            self.f.flush()

    def _close(self, text):
        if self.part:
            self._feed(b"\n")
        self._marker(text)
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


def detach_output():
    """Point fds 1 and 2 at /dev/null (#732 H1): lichen-bench's ssh channel is gone (sshd closed our stdout and stderr
    with our stdin), and Python ignores SIGPIPE, so any later write would raise BrokenPipeError, and an exception ends
    the run with the hard reset, mid C6 write. The owner's log mirror keeps everything."""
    try:
        null = os.open(os.devnull, os.O_WRONLY)
        os.dup2(null, 1)
        os.dup2(null, 2)
        os.close(null)
    except OSError:
        pass


def emit(b):
    """Our output for lichen-bench; a broken channel detaches it instead of raising."""
    try:
        sys.stdout.buffer.write(b)
        sys.stdout.buffer.flush()
    except (OSError, ValueError):
        detach_output()


def say(text):
    """A note on stderr; a broken channel detaches it instead of raising."""
    try:
        print(text, file=sys.stderr)
    except (OSError, ValueError):
        detach_output()


def wait_out_c6_write(ser, sender, mirror):
    """main's way out, whatever ended the run (an exception, SIGTERM, a lost caller; #732 H1): while a 'c6 write'
    waits for its reply, keep reading the UART (so its reply or progress is seen) and only return after its deadline,
    so the hard reset that follows never lands mid write. SIGHUP and SIGTERM are ignored meanwhile; the remote limit
    (capture_secs) leaves room for the cap, and `timeout -k` ends a stuck run anyway."""
    if sender is None or sender.hold() is None:
        return
    for sig in (signal.SIGHUP, signal.SIGTERM):
        signal.signal(sig, signal.SIG_IGN)
    while (hold := sender.hold()) is not None and time.monotonic() < hold:
        try:
            chunk = ser.read(max(1, ser.in_waiting))
        except Exception:  # noqa: BLE001 -- the port is gone: nothing to read, still never reset before the deadline
            chunk = b""
            time.sleep(0.2)
        if chunk:
            if mirror:
                mirror.feed(chunk)
            emit(chunk)
        sender.step(chunk)


class BaudFallback:
    """A load-ram capture reads at the download rate; a reset during it (the watchdog) boots the ROM, the stage and the flash
    kernel at the console rate, which reads as garbage at the faster one (#739, #745). `feed` returns the rate to switch to
    once, when a window of the last bytes is mostly not text; the capture then keeps reading at it."""

    WINDOW = 64
    MIN_BYTES = 32
    GARBAGE = 0.4

    def __init__(self, current, console):
        self.current, self.console = current, console
        self.tail = b""

    def feed(self, chunk):
        if self.current == self.console:
            return None
        self.tail = (self.tail + chunk)[-self.WINDOW :]
        if len(self.tail) < self.MIN_BYTES:
            return None
        bad = sum(1 for b in self.tail if not (b in (9, 10, 13) or 32 <= b < 127))
        if bad / len(self.tail) < self.GARBAGE:
            return None
        self.current, self.tail = self.console, b""
        return self.console


def read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller=None, sender=None, fallback=None):
    """Read the UART; returns the exit code. No exit but the sender's own while a c6 write waits (#732)."""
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
                say("\ncapture: lichen-bench went away (stdin closed), ending the run")
                return 6
            gone = True
            detach_output()  # its channel went with it: nothing written from here may raise
            if mirror:
                mirror.marker("c6: lichen-bench went away during a c6 write: waiting for it first")
        if gone and not writing():
            return 6
        chunk = ser.read(max(1, ser.in_waiting))
        if chunk and fallback is not None and (rate := fallback.feed(chunk)):
            ser.baudrate = rate
            note = f"capture: garbled bytes: a reset, the boot prints at {rate} baud, reading at it now"
            say("\n" + note)
            if mirror:
                mirror.marker(note)
            ser.reset_input_buffer()
            continue
        if chunk:
            buf += chunk
            seen_ready = times.ready is not None
            times.see(bytes(buf))
            if mirror:
                mirror.feed(chunk)
            emit(chunk)
            if ready_secs and not seen_ready and times.ready is not None:
                # prod: the whole settle runs, even past the timeout (a late ready must not pass on a short settle)
                end = time.monotonic() + ready_secs
            if not follow and not ready_secs and re.search(rb"(^|\n)" + STAMP + rb"END( [^\r\n]*)?\r?\n", buf) and not writing():
                return 0
        if sender is not None:
            sender.step(chunk)
            # a capture of the screen that runs past the limit is read to its end (#972)
            if (screen := sender.screen_deadline()) is not None:
                end = max(end, screen)
            # a settle (ready_secs, #809 scenarios) keeps the capture running after the last reply, for the events the
            # words cause; without one the run ends there (load-ram --send)
            if sender.done and (sender.was_cut or not ready_secs):
                return 0
            # #816: with a settle the words still to go keep the run open, so the settle counts from the last word's
            # end (a paced or burst word past the settle would otherwise be cut off); the sender always ends
            if ready_secs and times.ready is not None and not sender.done:
                end = max(end, time.monotonic() + ready_secs)
        if b"lichen-v3 " not in buf and time.monotonic() - start > boot_secs and not writing():
            say(f"\ncapture: no 'lichen-v3 ' banner within {boot_secs} s")
            return 5
    if ready_secs:
        if times.ready is not None:
            return 0
        say(f"\ncapture: no 'kernel ready' within {secs} s")
        return 3
    if follow:
        say(f"\ncapture: followed for {secs} s")
        return 0
    say(f"\ncapture: no END line within {secs} s (watchdog reset or hang?)")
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
    sender = None
    try:
        if mode == "load-ram":
            load_ram(esp, image)
        else:
            ser.baudrate = console_baud  # before the reset: the ROM banner comes right after it
            esp.hard_reset()
            say("capture: hard-reset (EN) sent, reading the boot")
        times = Times()
        ser.timeout = 0.2
        caller = CallerWatch(sys.stdin.fileno() if sys.stdin else None)
        reply_secs, words = split[1]

        def out(b):
            emit(b)
            if mirror:
                mirror.feed(b)

        sender = Sender(ser, words, reply_secs, out, reset=esp.hard_reset) if words else None
        fallback = BaudFallback(baud, console_baud) if mode == "load-ram" else None
        rc = read_until(ser, secs, boot_secs, follow, ready_secs, mirror, times, caller, sender, fallback)
        emit(("\n" + times.line() + "\n").encode())
        if mirror:
            mirror.feed(("\n" + times.line() + "\n").encode())
    except KeyboardInterrupt:
        rc = 0 if follow else 3
        say("\ncapture: interrupted")
    finally:
        # whatever ended the run: never the reset below while a c6 write still waits for its reply (#732 H1)
        wait_out_c6_write(ser, sender, mirror)
        if mirror:
            mirror.close(f"{mode}: end (rc {rc})")
        if mode == "load-ram":
            time.sleep(0.2)
            esp.hard_reset()
            say("capture: hard-reset (EN) sent, the badge boots its flashed slot")
        ser.close()
    return rc


if __name__ == "__main__":
    sys.exit(main())
