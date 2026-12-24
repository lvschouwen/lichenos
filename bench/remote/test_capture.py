"""Host tests for the flash-host helper capture.py (#661): its own argument check and the log mirror."""
import hashlib
import base64
import binascii
import io
import os
import signal
import sys
import shutil
import tempfile
import types
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import capture  # noqa: E402

P = "/dev/serial/by-id/usb-1a86_USB_Serial-if00-port0"


class ArgTests(unittest.TestCase):
    def test_reset_and_load_ram_parse(self):
        self.assertEqual(capture.parse_args(["reset", P, "30", "10", "460800", "115200", "0", "0"]),
                         ("reset", P, 30, 10, 460800, 115200, False, 0, None))
        got = capture.parse_args(["load-ram", P, "20", "20", "460800", "115200", "1", "0", capture.IMAGE])
        self.assertEqual(got[6:], (True, 0, capture.IMAGE))
        self.assertEqual(capture.parse_args(["reset", P, "60", "10", "460800", "115200", "0", "10"])[7], 10)

    def test_anything_else_is_refused(self):
        bad = [
            ["erase", P, "30", "10", "460800", "115200", "0", "0"],
            ["reset", "/dev/ttyUSB0", "30", "10", "460800", "115200", "0", "0"],
            ["reset", P + ";reboot", "30", "10", "460800", "115200", "0", "0"],
            ["reset", P, "30", "40", "460800", "115200", "0", "0"],
            ["reset", P, "30", "0", "460800", "115200", "0", "0"],
            ["reset", P, "-1", "10", "460800", "115200", "0", "0"],
            ["reset", P, "30", "10", "460800", "115200", "2", "0"],
            ["reset", P, "30", "10", "460800", "115200", "0", "0", "extra"],
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0", "/tmp/other.bin"],
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0"],
        ]
        for argv in bad:
            self.assertIsNone(capture.parse_args(argv), argv)


class FakeSerial:
    def __init__(self, chunks, clock):
        self.chunks, self.clock, self.in_waiting = list(chunks), clock, 0

    def read(self, n):
        self.clock.t += 0.1
        return self.chunks.pop(0) if self.chunks else b""


class Clock:
    def __init__(self):
        self.t = 0.0

    def __call__(self):
        return self.t


class ReadTests(unittest.TestCase):
    def run_read(self, chunks, secs=5, boot=2, follow=False, ready=0, caller=None):
        clock = Clock()
        orig = capture.time.monotonic
        capture.time.monotonic = clock
        out = io.BytesIO()
        old = sys.stdout
        sys.stdout = io.TextIOWrapper(out)
        try:
            times = capture.Times(clock)
            rc = capture.read_until(FakeSerial(chunks, clock), secs, boot, follow, ready, None, times, caller)
        finally:
            sys.stdout.flush()
            sys.stdout = old
            capture.time.monotonic = orig
        return rc, times

    def test_end_and_timing(self):
        rc, t = self.run_read([b"rst:0x1\n", b"lichen-v3 x platform esp32p4\n", b"END ok\n"])
        self.assertEqual(rc, 0)
        self.assertEqual(t.line(), "--- capture banner_ms=200 ready_ms=-")

    def test_endless_is_not_end(self):
        rc, _ = self.run_read([b"lichen-v3 x platform p\n", b"ENDLESS\n"], secs=1)
        self.assertEqual(rc, 3)

    def test_no_banner(self):
        rc, _ = self.run_read([b"noise\n"] * 40, secs=10, boot=2)
        self.assertEqual(rc, 5)

    def test_prod_settles_after_kernel_ready(self):
        rc, t = self.run_read([b"lichen-v3 x platform p\n", b"kernel ready\n"] + [b"tick\n"] * 100, secs=60, ready=1)
        self.assertEqual(rc, 0)
        self.assertEqual(t.ready, 200)
        rc, _ = self.run_read([b"lichen-v3 x platform p\n"] + [b"tick\n"] * 100, secs=3, ready=1)
        self.assertEqual(rc, 3)

    def test_sends_end_the_run_after_the_last_reply_unless_a_settle_is_set(self):
        # #809: with ready_secs the capture runs on to ready + settle, so the events a word causes are captured
        for ready, want_late in ((0, False), (3, True)):
            clock = Clock()
            orig = capture.time.monotonic
            capture.time.monotonic = clock
            out, old = io.BytesIO(), sys.stdout
            sys.stdout = io.TextIOWrapper(out)
            try:
                port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n"})
                sender = capture.Sender(port, ["ver"], 2, lambda b: None, clock)
                chunks = [b"lichen-v3 x platform p\n", b"kernel ready\n"] + [b""] * 5 + [b"late event\n"] + [b""] * 60
                serial = FakeSerial(chunks, clock)
                real = serial.read

                def read(n):
                    c = real(n)
                    return port.pending.pop(0) + c if port.pending else c

                serial.read = read
                rc = capture.read_until(serial, 30, 5, True, ready, None, capture.Times(clock), None, sender)
            finally:
                sys.stdout.flush()
                shown = out.getvalue()
                sys.stdout = old
                capture.time.monotonic = orig
            self.assertEqual(rc, 0)
            self.assertEqual(b"late event" in shown, want_late, f"ready_secs={ready}")

    def test_a_paced_word_past_the_settle_is_still_sent_and_judged(self):
        """#816: with a settle, the words still to go keep the run open; the settle counts from the last word."""
        clock = Clock()
        orig = capture.time.monotonic
        capture.time.monotonic = clock
        out, old = io.BytesIO(), sys.stdout
        sys.stdout = io.TextIOWrapper(out)
        try:
            port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n"})
            log = bytearray()
            sender = capture.Sender(port, ["wait 8", "ver"], 2, log.extend, clock)
            chunks = [b"lichen-v3 x platform p\n", b"kernel ready\n"] + [b""] * 200
            serial = FakeSerial(chunks, clock)
            real = serial.read

            def read(n):
                c = real(n)
                return port.pending.pop(0) + c if port.pending else c

            serial.read = read
            rc = capture.read_until(serial, 120, 5, True, 1, None, capture.Times(clock), None, sender)
        finally:
            sys.stdout.flush()
            sys.stdout = old
            capture.time.monotonic = orig
        self.assertEqual(rc, 0)
        self.assertEqual(port.written, b"ver\r\n", "the word after the wait is written, not cut off by the settle")
        self.assertIn("--- reply ver ok", log.decode())

    def test_a_stamped_end_line_ends_the_run(self):
        """#779: the record prefix may open the END line; a prefix inside the line does not make one."""
        rc, _ = self.run_read([b"lichen-v3 x platform p\n", b"[     3.000001] p4.0 END ok\n"])
        self.assertEqual(rc, 0)
        rc, _ = self.run_read([b"lichen-v3 x platform p\n", b"say [     3.000001] p4.0 END ok\n"], secs=1)
        self.assertEqual(rc, 3)

    def test_a_late_ready_still_gets_its_whole_settle(self):
        chunks = [b"lichen-v3 x platform p\n"] + [b"tick\n"] * 25 + [b"kernel ready\n"] + [b"tick\n"] * 200
        clock_end = []
        rc, t = self.run_read(chunks, secs=3, ready=5)
        self.assertEqual(rc, 0)
        self.assertGreater(t.clock() * 1000, t.ready + 4900, "settled 5 s past a ready at 2.7 s, beyond the 3 s timeout")

    def test_the_run_ends_when_the_caller_goes_away(self):
        r, w = os.pipe()
        try:
            watch = capture.CallerWatch(r)
            self.assertFalse(watch.gone(), "an open pipe with nothing in it: the caller is still there")
            os.close(w)
            w = None
            rc, _ = self.run_read([b"lichen-v3 x platform p\n"] + [b"x\n"] * 100, secs=60, follow=True, caller=watch)
            self.assertEqual(rc, 6)
        finally:
            os.close(r)
            if w is not None:
                os.close(w)

    def test_ready_must_start_a_line(self):
        rc, t = self.run_read([b"lichen-v3 x platform p\n", b"app: not kernel ready yet\n"] + [b"x\n"] * 50, secs=2, ready=1)
        self.assertEqual((rc, t.ready), (3, None))


class MirrorTests(unittest.TestCase):
    def test_whole_lines_with_markers_and_the_partial_tail(self):
        f = io.StringIO()
        f.close = lambda: None
        m = capture.LogMirror(f, clock=lambda: "T ")
        m.marker("reset: start")
        m.feed(b"a\r\nb")
        m.feed(b"c\nd")
        m.close("reset: end (rc 0)")
        self.assertEqual(f.getvalue(), "T --- v3 reset: start\nT a\nT bc\nT d\nT --- v3 reset: end (rc 0)\n")


class FakeEsp:
    def __init__(self, chip, chunks):
        self.CHIP_NAME = chip
        self._port = MainSerial(chunks)
        self.resets = 0

    def hard_reset(self):
        self.resets += 1


class MainSerial:
    def __init__(self, chunks):
        self.chunks, self.in_waiting, self.closed, self.baudrate, self.timeout = list(chunks), 0, False, 0, None

    def read(self, n):
        return self.chunks.pop(0) if self.chunks else b""

    def write(self, b):
        self.written = getattr(self, "written", b"") + b
        self.chunks.append(b"ver kernel=a stage=b build=c\nok\n")

    def close(self):
        self.closed = True


class StillThere:
    def __init__(self, fd):
        pass

    def gone(self):
        return False


class PortRecorder:
    """A fake UART: replies come from a script keyed by the line written, every written byte is kept."""

    def __init__(self, replies):
        self.replies, self.written, self.pending = dict(replies), bytearray(), []

    def write(self, b):
        self.written += b
        word = b.rstrip(b"\r\n").decode()
        if word in self.replies and self.replies[word] is not None:
            self.pending.append(self.replies[word])


class SendTests(unittest.TestCase):
    def test_the_boot_reply_has_apps_and_degraded_931(self):
        reply = capture.Reply("boot")
        self.assertIsNone(reply.feed("boot slot=1 reset=poweron count=3 apps=none degraded=safe"))
        self.assertEqual(reply.feed("ok"), "ok")
        short = capture.Reply("boot")
        self.assertIsNone(short.feed("boot slot=1 reset=poweron count=3"))
        self.assertIsNone(short.feed("ok"), "a reply without today's keys never passes")

    def test_a_c6_write_gives_back_the_prior_signal_handlers(self):
        """rev-733 L1: finish() restores what was installed before, not a hard-coded handler."""
        def mine(signum, frame):
            pass

        saved = {s: signal.getsignal(s) for s in (signal.SIGHUP, signal.SIGTERM)}
        try:
            signal.signal(signal.SIGTERM, mine)
            signal.signal(signal.SIGHUP, mine)
            port = PortRecorder({"c6 write x": b"c6 write ok\n"})
            s = capture.Sender(port, ["c6 write x"], 2, lambda b: None, Clock())
            s.send_next()
            self.assertEqual(signal.getsignal(signal.SIGTERM), signal.SIG_IGN)
            s.finish("no_reply")
            self.assertIs(signal.getsignal(signal.SIGTERM), mine)
            self.assertIs(signal.getsignal(signal.SIGHUP), mine)
        finally:
            for sig, h in saved.items():
                signal.signal(sig, h)

    def run_sends(self, words, replies, boot=(b"lichen-v3 abc platform esp32p4\n", b"kernel ready\n")):
        clock = Clock()
        port = PortRecorder(replies)
        out = bytearray()
        s = capture.Sender(port, words, 2, out.extend, clock)
        s.step(b"noise before the banner\n")
        self.assertEqual(port.written, b"", "nothing before the kernel is up")
        for c in boot:
            s.step(c)
        steps = 0
        while not s.done and steps < 1000:
            clock.t += 0.1
            s.step(port.pending.pop(0) if port.pending else b"")
            steps += 1
        return port, out.decode()

    def test_one_command_at_a_time_each_after_the_reply_before(self):
        port, out = self.run_sends(["ver", "boot"], {"ver": b"ver kernel=a stage=b build=c\nok\n",
                                                     "boot": b"boot slot=1 reset=poweron count=3 apps=all degraded=-\nok\n"})
        self.assertEqual(port.written, b"ver\r\nboot\r\n")
        self.assertEqual(out.split("\n").count("--- reply ver ok"), 1)
        self.assertLess(out.index("--- reply ver ok"), out.index("--- send boot"), "boot only after ver's reply")
        self.assertIn("--- reply boot ok", out)

    def test_an_err_and_a_silent_command_still_move_on(self):
        port, out = self.run_sends(["wdt", "up", "help"], {"wdt": b"err reason=unknown_command\n", "up": None,
                                                           "help": b"help cmds=ver,boot\nok\n"})
        self.assertEqual(port.written, b"wdt\r\nup\r\nup\r\n", "one retry for the silent one, then nothing more")
        for want in ("--- reply wdt err", "--- resend up", "--- reply up no_reply"):
            self.assertIn(want, out)
        self.assertNotIn("send help", out, "review-674 M1: sending stops at a silent word")

    def test_log_noise_between_reply_lines_is_ignored(self):
        port, out = self.run_sends(["ver", "up"], {
            "ver": b"I (12) app: tick n=3\nver kernel=a stage=b build=c\nsched: idle 98%\nok\n",
            "up": b"heartbeat beat=7\nup ms=1234\nok\n"})
        self.assertEqual(port.written, b"ver\r\nup\r\n")
        self.assertIn("--- got ver kernel=a stage=b build=c\n\n--- got ok\n\n--- reply ver ok", out)
        self.assertIn("--- got up ms=1234\n\n--- got ok\n\n--- reply up ok", out)
        self.assertNotIn("--- got heartbeat", out, "log noise is never part of a reply")

    def test_a_dropped_request_is_retried_once_and_never_shifts_the_pairing(self):
        class Dropping(PortRecorder):
            """The console drops the first 'ver' (ring full), answers the retry, and the next command."""

            def write(self, b):
                self.written += b
                if b == b"ver\r\n" and not getattr(self, "dropped", False):
                    self.dropped = True
                    return
                self.pending.append(self.replies[b.rstrip(b"\r\n").decode()])

        clock = Clock()
        port = Dropping({"ver": b"ver kernel=a stage=b build=c\nok\n", "boot": b"boot slot=1 reset=sw count=2 apps=all degraded=-\nok\n"})
        out = bytearray()
        s = capture.Sender(port, ["ver", "boot"], 2, out.extend, clock)
        s.step(b"kernel ready\n")
        while not s.done:
            clock.t += 0.1
            s.step(port.pending.pop(0) if port.pending else b"")
        text = out.decode()
        self.assertEqual(port.written, b"ver\r\nver\r\nboot\r\n")
        self.assertLess(text.index("--- reply ver ok"), text.index("--- send boot"))
        self.assertIn("--- reply boot ok", text)

    def test_a_late_reply_is_never_taken_for_the_next_word(self):
        """review-674 L3: ver's first answer comes after its timeout (the retry is out by then); it counts for ver,
        the retry's duplicate lands in the drain, and boot gets only its own reply."""
        clock = Clock()
        port = PortRecorder({"ver": None, "boot": b"boot slot=1 reset=sw count=2 apps=all degraded=-\nok\n"})
        out = bytearray()
        s = capture.Sender(port, ["ver", "boot"], 1, out.extend, clock)
        s.step(b"kernel ready\n")
        while b"ver\r\nver\r\n" not in port.written:
            clock.t += 0.1
            s.step(b"")
        s.step(b"ver kernel=late stage=b build=c\nok\n")  # the first try's answer, late
        self.assertIsNone(s.cur, "ver is answered; the line drains before boot")
        s.step(b"ver kernel=dup stage=b build=c\nok\nerr reason=busy\n")  # the retry's duplicate, in the drain
        while s.cur is None and not s.done:
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(s.cur, "boot")
        while not s.done:
            clock.t += 0.1
            s.step(port.pending.pop(0) if port.pending else b"")
        text = out.decode()
        self.assertIn("--- got ver kernel=late stage=b build=c\n\n--- got ok\n\n--- reply ver ok", text)
        self.assertIn("--- got boot slot=1 reset=sw count=2 apps=all degraded=-\n\n--- got ok\n\n--- reply boot ok", text)
        self.assertNotIn("dup", text.split("--- send boot")[1], "the duplicate never reaches boot's reply")

    def test_run_and_kill_are_never_written_twice(self):
        for word in ("run heartbeat", "kill 3"):
            port, out = self.run_sends([word, "ver"], {word: None, "ver": b"ver kernel=a stage=b build=c\nok\n"})
            self.assertEqual(port.written, word.encode() + b"\r\n", "no retry for a state-changing command")
            self.assertIn(f"--- reply {word} no_reply", out)
            self.assertNotIn("resend", out)

    def test_dev_words_are_answered_by_their_own_line_and_never_written_twice(self):
        # #809: c6link and svckill have no ok/err grammar; an event line is not a reply; a silent one is not resent
        port, out = self.run_sends(
            ["c6link start", "c6link burst 10", "svckill 3", "ver"],
            {"c6link start": b"c6link ev=up peer_build=0x1\nc6link start ok\n",
             "c6link burst 10": b"c6link burst n=10 ok\n",
             "svckill 3": b"svckill service=3 err=busy\n",
             "ver": b"ver kernel=a stage=b build=c\nok\n"})
        self.assertEqual(port.written, b"c6link start\r\nc6link burst 10\r\nsvckill 3\r\nver\r\n")
        for want in ("--- reply c6link start ok", "--- reply c6link burst 10 ok", "--- reply svckill 3 err", "--- reply ver ok"):
            self.assertIn(want, out)
        self.assertNotIn("--- got c6link ev=up", out)
        port, out = self.run_sends(["c6link status", "ver"], {"c6link status": None, "ver": b"ver kernel=a stage=b build=c\nok\n"})
        self.assertEqual(port.written, b"c6link status\r\n", "silent once: no retry, nothing after")
        self.assertIn("--- reply c6link status no_reply", out)

    def test_sysdev_words_are_answered_by_their_own_line_and_never_written_twice(self):
        # #844: key, keys, power and setting reply with one line and no 'ok' terminator; a resent key is a double press
        port, out = self.run_sends(
            ["key enter", "keys right enter", "setting get brightness", "power reboot", "ver"],
            {"key enter": b"key ok n=2\n",
             "keys right enter": b"key ok n=4\n",
             "setting get brightness": b"setting get key=brightness caps=0x1 value=7\n",
             "power reboot": b"power err errno=-16\n",
             "ver": b"ver kernel=a stage=b build=c\nok\n"})
        self.assertEqual(port.written,
                         b"key enter\r\nkeys right enter\r\nsetting get brightness\r\npower reboot\r\nver\r\n")
        for want in ("--- reply key enter ok", "--- reply keys right enter ok", "--- reply setting get brightness ok",
                     "--- reply power reboot err", "--- reply ver ok"):
            self.assertIn(want, out)
        port, out = self.run_sends(["key enter", "ver"], {"key enter": b"err reason=bad_byte\n", "ver": None})
        self.assertIn("--- reply key enter err", out)
        port, out = self.run_sends(["key enter", "ver"], {"key enter": None, "ver": None})
        self.assertEqual(port.written, b"key enter\r\n", "silent once: no retry, nothing after")

    def test_a_late_reply_after_no_reply_is_ignored_and_nothing_more_is_sent(self):
        clock = Clock()
        port = PortRecorder({"ver": None, "boot": None})
        out = bytearray()
        s = capture.Sender(port, ["ver", "boot"], 1, out.extend, clock)
        s.step(b"kernel ready\n")
        while not s.done:
            clock.t += 0.1
            s.step(b"")
        s.step(b"ver kernel=a stage=b build=c\nok\n")
        self.assertEqual(port.written, b"ver\r\nver\r\n")
        self.assertIn("--- reply ver no_reply", out.decode())

    def test_noise_between_a_head_and_its_ok_and_wrong_shapes_are_ignored(self):
        port, out = self.run_sends(["mem"], {"mem": b"pool name=x total=1 used=1 peak=1\nmem pools=1 procs=1\n"
                                                    b"I (3) app: noise\nmem pools=9 procs=9\nproc pid=1 name=a state=run cycles=1\n"
                                                    b"pool name=dma total=10 used=4 peak=5 extra=1\npool name=dma total=10 used=4 peak=5\n"
                                                    b"err reason=busy\nok\n"})
        got = [l[len("--- got "):] for l in out.split("\n") if l.startswith("--- got ")]
        self.assertEqual(got, ["mem pools=1 procs=1", "pool name=dma total=10 used=4 peak=5", "ok"])

    def test_the_mem_reply_keeps_its_ecc_record_917(self):
        port, out = self.run_sends(["mem"], {"mem": b"mem pools=1 procs=0\necc errors=3 addr=0x00a80b4c bit=9\n"
                                                    b"pool name=psram total=10 used=4 peak=5\nok\n"})
        got = [l[len("--- got "):] for l in out.split("\n") if l.startswith("--- got ")]
        self.assertEqual(got, ["mem pools=1 procs=0", "ecc errors=3 addr=0x00a80b4c bit=9",
                               "pool name=psram total=10 used=4 peak=5", "ok"])

    def test_a_banner_without_kernel_ready_sends_after_the_grace(self):
        port, out = self.run_sends(["ver"], {"ver": b"ver kernel=a stage=b build=c\nok\n"},
                                   boot=(b"lichen-v3 abc platform p\n",))
        self.assertEqual(port.written, b"ver\r\n")

    def test_dotted_setting_and_clock_words_are_sent_and_answered_850(self):
        words = ["setting set display.brightness 30 caps=0x4", "time set 1800000000 manual caps=200", "time get"]
        for w in words:
            self.assertTrue(capture.word_ok(w), w)
        for w in ("setting set a.b c;d", "setting set a.b c caps=zz", "setting set /a b", "time get caps=",
                  "ver caps=1"):
            self.assertFalse(capture.word_ok(w), w)
        port, out = self.run_sends(words, {
            words[0]: b"setting set key=display.brightness caps=0x4 ok\n",
            words[1]: b"time set state=Estimated utc_s=1800000000\n",
            words[2]: b"time err errno=-1\n"})
        self.assertEqual(port.written, "".join(w + "\r\n" for w in words).encode())
        for want in ("--- reply %s ok" % words[0], "--- reply %s ok" % words[1], "--- reply time get err"):
            self.assertIn(want, out)

    def test_a_slow_booting_sysdev_kernel_is_not_sent_to_before_its_announce_850(self):
        clock = Clock()
        port = PortRecorder({"key enter": b"key ok n=2\n"})
        s = capture.Sender(port, ["key enter"], 2, bytearray().extend, clock)
        s.step(b"lichen-v3 abc platform p\n")
        for _ in range(40):  # 4 s: past the old 3 s grace, the console not yet announced
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"")
        for c in (b"sysdev: dev console follows\n", b"kernel ready\n", b"sysdev: console ready\n",
                  b"sysdev: focus ready\n"):
            s.step(c)
        self.assertEqual(port.written, b"key enter\r\n")

    def test_a_sysdev_kernel_is_sent_to_only_once_its_console_serves(self):
        # #844: 'kernel ready' comes before the console reads the UART; a word written then is lost
        clock = Clock()
        port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n"})
        out = bytearray()
        s = capture.Sender(port, ["ver"], 2, out.extend, clock)
        for c in (b"lichen-v3 abc platform p\n", b"sysdev: dev console follows\n", b"kernel ready\n"):
            s.step(c)
        for _ in range(100):  # 10 s later, still nothing from the console: nothing written (the fallback is 20 s)
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"")
        s.step(b"sysdev: console ready\n")
        self.assertEqual(port.written, b"ver\r\n")

    def test_key_words_wait_for_the_focus_line_848(self):
        clock = Clock()
        port = PortRecorder({"key enter": b"key ok n=2\n"})
        s = capture.Sender(port, ["key enter"], 2, bytearray().extend, clock)
        for c in (b"lichen-v3 abc platform p\n", b"sysdev: dev console follows\n", b"kernel ready\n",
                  b"sysdev: console ready\n"):
            s.step(c)
        for _ in range(100):  # 10 s: the console serves but Home holds no focus yet, so the key is not written
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"")
        s.step(b"sysdev: focus ready\n")
        self.assertEqual(port.written, b"key enter\r\n")

    def test_key_words_fail_visibly_when_the_focus_line_never_comes_848(self):
        clock = Clock()
        port = PortRecorder({})
        out = bytearray()
        s = capture.Sender(port, ["key enter"], 2, out.extend, clock)
        for c in (b"lichen-v3 abc platform p\n", b"sysdev: dev console follows\n", b"kernel ready\n",
                  b"sysdev: console ready\n"):
            s.step(c)
        for _ in range(250):
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"")
        self.assertIn(b"pace until sysdev: focus ready timeout", bytes(out))

    def test_a_sysdev_kernel_whose_console_never_reports_is_sent_to_after_the_long_grace(self):
        clock = Clock()
        port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n"})
        s = capture.Sender(port, ["ver"], 2, bytearray().extend, clock)
        for c in (b"lichen-v3 abc platform p\n", b"sysdev: dev console follows\n", b"kernel ready\n"):
            s.step(c)
        for _ in range(150):
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"")
        for _ in range(60):
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"ver\r\n", "sent once, after the 20 s grace")

    def test_only_words_and_crlf_are_ever_written(self):
        port, _ = self.run_sends(["ver", "clk", "ipc"], {"ver": b"ok\n", "clk": b"ok\n", "ipc": b"ok\n"})
        self.assertTrue(set(port.written) <= set(b"abcdefghijklmnopqrstuvwxyz0123456789 \r\n"))
        with self.assertRaises(ValueError):
            capture.Sender(PortRecorder({}), ["ver;reboot"], 2, lambda b: None).send_next()

    def test_the_word_limit_takes_a_paced_repeat_and_no_more_than_the_limit(self):
        """#942: 48 words, the same limit as lichen-bench's SEND_MAX."""
        fixed = ["reset", P, "30", "10", "1", "1", "1", "0"]
        words = ["keys down down down down down", "wait 1"] * 24
        self.assertEqual(capture.MAX_WORDS, 48)
        self.assertIsNotNone(capture.split_send(fixed + ["send", "3"] + words))
        self.assertIsNone(capture.split_send(fixed + ["send", "3"] + words + ["ver"]))

    # ---- #816: pacing words are host-side only ----

    def test_pacing_words_are_never_written_and_gate_the_next_word(self):
        port, out = self.run_sends(
            ["wait 2", "ver", "until log: marker", "clk"],
            {"ver": b"ver kernel=a stage=b build=c\nlog: marker\nok\n", "clk": b"clk cpu_hz=1 psram_hz=2\nok\n"})
        self.assertEqual(port.written, b"ver\r\nclk\r\n")
        self.assertIn("--- pace wait 2", out)
        self.assertIn("--- pace until log: marker ok", out)
        self.assertLess(out.index("--- reply ver ok"), out.index("--- send clk"))

    def test_an_until_waits_for_its_text_and_a_missing_one_writes_nothing_after(self):
        clock = Clock()
        port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n", "clk": b"clk cpu_hz=1 psram_hz=2\nok\n"})
        out = bytearray()
        s = capture.Sender(port, ["ver", "until c6link ev=up peer_build=", "clk"], 2, out.extend, clock)
        s.step(b"lichen-v3 abc platform p\nkernel ready\n")
        for _ in range(20):  # the reply, then the gate is armed; its text has not come
            clock.t += 0.1
            s.step(port.pending.pop(0) if port.pending else b"")
        self.assertEqual(port.written, b"ver\r\n", "the gate holds the next word")
        s.step(b"c6link ev=up peer_build=0xa3350949\n")  # the text lands: the gate opens on this step
        self.assertEqual(port.written, b"ver\r\nclk\r\n", "the clk is due at once")
        steps = 0
        while not s.done and steps < 200:
            clock.t += 0.1
            s.step(port.pending.pop(0) if port.pending else b"")
            steps += 1
        self.assertEqual(port.written, b"ver\r\nclk\r\n")
        self.assertIn("--- pace until c6link ev=up peer_build= ok", out.decode())

    def test_an_until_that_never_opens_ends_the_sending_with_a_timeout_line(self):
        clock = Clock()
        port = PortRecorder({})
        out = bytearray()
        s = capture.Sender(port, ["until never printed", "ver"], 2, out.extend, clock)
        s.step(b"lichen-v3 abc platform p\nkernel ready\n")
        for _ in range(100):
            clock.t += 0.1
            s.step(b"")
        self.assertEqual(port.written, b"", "nothing after a gate that never opened")
        self.assertTrue(s.done)
        self.assertIn("--- pace until never printed timeout", out.decode())

    def test_pacing_word_grammar(self):
        for ok in ("wait 1", "wait 60", "until kernel ready", "until c6link ev=up peer_build=", "until a" * 1 + "b" * 62):
            self.assertTrue(capture.pace_ok(ok), ok)
        for bad in ("wait 0", "wait 61", "wait 05", "wait x", "wait", "until", "until a;b", "until 'x'",
                    "until " + "a" * 65, "until  x", "until x "):
            self.assertFalse(capture.pace_ok(bad), bad)
        self.assertIsNotNone(capture.split_send(["reset", P, "30", "10", "1", "1", "1", "0", "send", "3", "wait 2", "until kernel ready", "ver"]))
        self.assertIsNone(capture.split_send(["reset", P, "30", "10", "1", "1", "1", "0", "send", "3", "wait 0"]))

    # ---- #734: a power cut at a line ----

    def cut_run(self, words, script, ready=30):
        """The words over a full `read_until`, with a settle set; returns (rc, port, out, what the badge got: pauses, resets)."""
        clock, did, port, out = Clock(), [], PortRecorder(script), bytearray()
        orig, capture.time.monotonic = capture.time.monotonic, clock
        old, sys.stdout = sys.stdout, io.TextIOWrapper(io.BytesIO())
        try:
            sender = capture.Sender(port, words, 2, out.extend, clock, reset=lambda: did.append("reset"),
                                    pause=lambda s: did.append(s))
            ser = FakeSerial([b"lichen-v3 x platform p\nc6mgr: > stage\n", b"kernel ready\n"], clock)
            real = ser.read
            ser.read = lambda n: port.pending.pop(0) if port.pending else real(n)
            rc = capture.read_until(ser, 60, 5, True, ready, None, capture.Times(clock), None, sender)
        finally:
            sys.stdout, capture.time.monotonic = old, orig
        return rc, port, out.decode(), did, clock.t

    def test_a_cut_resets_the_badge_in_the_middle_of_the_word_and_ends_the_run(self):
        words = ["ver", "cut 150 c6mgr: > stage", "fs check"]
        rc, port, out, did, t = self.cut_run(words, {
            "ver": b"ver kernel=a stage=b build=c\nok\n",
            "fs check": b"fs check began\nc6mgr: > stage\nfs check ok never read\n"})
        self.assertEqual((rc, did), (0, [0.15, "reset"]), "one wait, one reset; the same line of the start cut nothing")
        self.assertEqual(port.written, b"ver\r\nfs check\r\n")
        self.assertIn("--- pace cut 150 c6mgr: > stage\n", out)
        self.assertIn("--- reply fs check cut\n", out)
        self.assertNotIn("reply fs check ok", out)
        self.assertLess(t, 5, "the run ends at the cut, whatever its settle")

    def test_a_word_that_ends_before_its_line_is_not_cut(self):
        rc, _, out, did, _ = self.cut_run(["cut 0 never printed", "ver"], {"ver": b"ver kernel=a stage=b build=c\nok\n"})
        self.assertEqual((rc, did), (0, []))
        self.assertIn("--- pace cut 0 never printed never\n", out)
        self.assertIn("--- reply ver ok\n", out)

    def test_a_cut_in_what_the_badge_does_by_itself(self):
        # the C6's install at a start (#734): no word causes it, so a gate stands behind the cut
        def run(text, gate, after=()):
            clock, did, out, done_at, after = Clock(), [], bytearray(), [], list(after)
            port = PortRecorder({})
            s = capture.Sender(port, [f"cut 150 {text}", f"until {gate}"], 60, out.extend, clock,
                               reset=lambda: did.append("reset"), pause=did.append)
            chunks = [b"lichen-v3 abc platform p\nkernel ready\n", b"c6mgr: > stream\n", b"c6mgr: > stage-write\n",
                      b"c6mgr: good gate open\n"]
            for i, chunk in enumerate(chunks + after):
                clock.t += 1
                if not s.done:
                    s.step(chunk)
                    done_at.append(i)
            for _ in range(100):
                clock.t += 1
                s.step(b"")
            self.assertEqual(port.written, b"", "nothing goes to the badge")
            self.assertTrue(s.done)
            self.assertFalse(s.was_cut, "the run reads on")
            return did, out.decode(), done_at[-1]

        # the start after the cut: the gate opens there, not at what the old start had still written into the line
        again = [b"ESP-ROM:esp32p4\nlichen-v3 abc platform p\n", b"c6mgr: > stage-write\n", b"c6mgr: good gate open\n"]
        did, out, last = run("c6mgr: > stage-write", "c6mgr: good gate open", again)
        self.assertEqual(did, [0.15, "reset"], "one cut only, also when the line comes again")
        self.assertEqual(last, 6, "the gate of the next start")
        self.assertIn("--- cut 150 ms after c6mgr: > stage-write\n", out)
        self.assertIn("--- pace until c6mgr: good gate open ok\n", out)
        self.assertNotIn("never", out)
        self.assertNotIn("timeout", out)
        self.assertNotIn("reply", out)
        # a badge that does not get over it, and one that says nothing at all any more
        for after in ([b"ESP-ROM:esp32p4\nlichen-v3 abc platform p\n", b"c6mgr: gave up\n"], []):
            did, out, _ = run("c6mgr: > stage-write", "c6mgr: good gate open", after)
            self.assertEqual(did, [0.15, "reset"])
            self.assertIn("--- pace until c6mgr: good gate open timeout\n", out)
            self.assertNotIn("never", out)
        did, out, _ = run("c6mgr: > c6rec-write", "c6mgr: good gate open")
        self.assertEqual(did, [], "the gate opened and the line never came")
        self.assertIn("--- pace cut 150 c6mgr: > c6rec-write never\n", out)
        did, out, _ = run("c6mgr: > c6rec-write", "no such line")
        self.assertEqual(did, [])
        self.assertIn("--- pace until no such line timeout\n", out)
        self.assertIn("--- pace cut 150 c6mgr: > c6rec-write never\n", out)

    def test_a_run_reads_on_after_the_cut_until_the_gate_and_its_settle(self):
        start = b"ESP-ROM:esp32p4\nlichen-v3 x platform p\nkernel ready\nc6mgr: good gate open\n"
        clock, did, out = Clock(), [], bytearray()
        chunks = [b"lichen-v3 x platform p\nkernel ready\n", b"c6mgr: > stage-write\n"]

        def reset():
            did.append(clock.t)
            chunks.append(start)

        orig, capture.time.monotonic = capture.time.monotonic, clock
        old, sys.stdout = sys.stdout, io.TextIOWrapper(io.BytesIO())
        try:
            ser = FakeSerial([], clock)
            idle = ser.read
            ser.read = lambda n: chunks.pop(0) if chunks else idle(n)
            s = capture.Sender(ser, ["cut 0 c6mgr: > stage-write", "until c6mgr: good gate open"], 30, out.extend, clock,
                               reset=reset, pause=lambda s: None)
            rc = capture.read_until(ser, 60, 5, True, 4, None, capture.Times(clock), None, s)
        finally:
            sys.stdout, capture.time.monotonic = old, orig
        self.assertEqual((rc, len(did)), (0, 1))
        self.assertIn("--- pace until c6mgr: good gate open ok\n", out.decode())
        self.assertGreater(clock.t - did[0], 3, "the settle after the gate is read too")

    def test_a_line_that_comes_in_pieces_cuts_too(self):
        clock, did = Clock(), []
        port = PortRecorder({})
        s = capture.Sender(port, ["cut 0 c6mgr: > stage", "fs check"], 2, lambda b: None, clock,
                           reset=lambda: did.append("reset"), pause=lambda s: None)
        s.step(b"lichen-v3 abc platform p\nkernel ready\n")
        for piece in (b"c6m", b"gr: ", b"> st", b"age"):
            self.assertEqual(did, [])
            s.step(piece)
        self.assertEqual((did, s.done, s.was_cut), (["reset"], True, True))

    def test_the_cut_word_and_its_place(self):
        fixed = ["reset", P, "30", "10", "1", "1", "1", "0", "send", "3"]
        for ok in (["cut 0 c6mgr: > stage", "c6up upload"], ["ver", "wait 1", "cut 9999 kernel ready", "fs check"],
                   ["cut 5 c6mgr: > sel-write", "until c6mgr: good gate open"], ["cut 5 a", "wait 60"]):
            self.assertIsNotNone(capture.split_send(fixed + ok), ok)
        for bad in (["cut", "ver"], ["cut 5", "ver"], ["cut x a", "ver"], ["cut 05 a", "ver"], ["cut 10000 a", "ver"],
                    ["cut 5  a", "ver"], ["cut 5 a;b", "ver"], ["cut 5 a"], ["cut 5 a", "ver", "ver"],
                    ["cut 5 a", "cut 5 a", "ver"], ["cut 5 a", "c6 write c6img"]):
            self.assertIsNone(capture.split_send(fixed + bad), bad)

    # ---- #732: the #720 C6 dev commands ----

    def test_c6_replies_parse_with_progress_and_log_lines_left_out(self):
        port, out = self.run_sends(["c6 info", "c6 status"], {
            "c6 info": b"c6prog op=info phase=enter\nc6log ESP-ROM:esp32c6-20220919\nc6log rst:0x1 (POWERON)\n"
                       b"c6info chip=13 flags=0x0 crypt=0 secure_boot=0 flash_crypt=0 secure_download=0 api=0 "
                       b"magic=0x2ce0806f dark_ms=4123\nc6read head=e9030220 rom_md5_4k=aa p4_md5_4k=aa match=1\nok\n",
            "c6 status": b"c6status busy=0 job=- phase=- c6=running dark_ms=4123 log_dropped=0\nok\n"})
        self.assertEqual(port.written, b"c6 info\r\nc6 status\r\n")
        got = [l[len("--- got "):] for l in out.split("\n") if l.startswith("--- got ")]
        self.assertEqual([g.split(" ")[0] for g in got], ["c6info", "c6read", "ok", "c6status", "ok"])
        self.assertIn("--- reply c6 info ok", out)
        self.assertIn("--- reply c6 status ok", out)

    def test_c6_failures_end_with_their_err_after_a_record(self):
        port, out = self.run_sends(["c6 write c6img", "c6 sdio"], {
            "c6 write c6img": b"c6prog op=write phase=enter\nc6retry op=write try=2 reason=md5 phase=write\n"
                              b"c6fail op=write phase=write dark_ms=90000 held=rom\nerr reason=md5\n",
            "c6 sdio": b"c6sdio init=CmdTimeout manfid=- card=- width=- hs=0 hz=0 rca=0 cccr=0 pll_cal_end=0\n"
                       b"err reason=sdio\n"})
        self.assertIn("--- got c6fail op=write phase=write dark_ms=90000 held=rom\n\n--- got err reason=md5\n\n"
                      "--- reply c6 write c6img err", out)
        self.assertIn("--- reply c6 sdio err", out)
        self.assertNotIn("--- got c6retry", out, "a retry line is progress, not the reply")

    def test_a_silent_c6_word_is_written_exactly_once(self):
        for word in ("c6 status", "c6 info", "c6 write c6img", "c6 sdio"):
            port, out = self.run_until_done([word, "ver"], {word: None, "ver": b"ver kernel=a stage=b build=c\nok\n"})
            self.assertEqual(port.written, word.encode() + b"\r\n", f"{word}: never resent, nothing after it")
            self.assertIn(f"--- c6 reply missing {word}", out)
            self.assertIn(f"--- reply {word} no_reply", out)
            self.assertNotIn("resend", out)

    def test_a_c6_write_waits_for_its_own_deadline(self):
        self.assertEqual(capture.c6_write_secs(), 921)
        clock = Clock()
        port = PortRecorder({"c6 write c6img": None})
        s = capture.Sender(port, ["c6 write c6img"], 2, lambda b: None, clock)
        s.step(b"kernel ready\n")
        self.assertEqual(s.hold(), 921)
        while not s.done:
            clock.t += 1.0
            s.step(b"")
        self.assertGreaterEqual(clock.t, 921, "no_reply only after the write's own deadline, not reply_secs")
        self.assertIsNone(s.hold())
        self.assertEqual(capture.c6_wait("c6 status", 2), 2)
        self.assertEqual(capture.c6_wait("ver", 2), 2)
        self.assertEqual(capture.c6_wait("c6 info", 2), 30)

    def run_until_done(self, words, replies):
        clock = Clock()
        port = PortRecorder(replies)
        out = bytearray()
        s = capture.Sender(port, words, 2, out.extend, clock)
        s.step(b"kernel ready\n")
        while not s.done:
            clock.t += 1.0
            s.step(port.pending.pop(0) if port.pending else b"")
        return port, out.decode()

    def test_the_run_never_ends_or_resets_inside_a_c6_write(self):
        """secs (5) and a caller that went away (stdin EOF) both wait for a c6 write's own deadline (#732)."""
        clock = Clock()
        orig = capture.time.monotonic
        capture.time.monotonic = clock
        out = io.BytesIO()
        old = sys.stdout
        sys.stdout = io.TextIOWrapper(out)

        port = PortRecorder({"c6 write c6img": None})

        class Gone:
            """The caller goes away once the write is out."""

            def gone(self):
                return bool(port.written)

        detached = []
        orig_detach, capture.detach_output = capture.detach_output, lambda: detached.append(clock.t)
        try:
            sender = capture.Sender(port, ["c6 write c6img"], 2, lambda b: None, clock)
            chunks = [b"lichen-v3 x platform p\n", b"kernel ready\n"]
            rc = capture.read_until(FakeSerial(chunks, clock), 5, 2, True, 0, None, capture.Times(clock), Gone(), sender)
        finally:
            sys.stdout.flush()
            sys.stdout = old
            capture.time.monotonic = orig
            capture.detach_output = orig_detach
        # the run ends (no_reply at the deadline ends the sends) only once the write's own deadline has passed
        self.assertIn(rc, (0, 6))
        self.assertGreaterEqual(clock.t, 921)
        self.assertEqual(port.written, b"c6 write c6img\r\n")
        self.assertEqual(len(detached), 1, "rev-732 H1: the caller's channel went with it, so fds 1 and 2 are detached")

    def hold_read(self, chunks, follow, boot=2):
        """read_until with a silent 'c6 write' sent after 'kernel ready'; returns (rc, end time, written)."""
        clock = Clock()
        orig = capture.time.monotonic
        capture.time.monotonic = clock
        out = io.BytesIO()
        old = sys.stdout
        sys.stdout = io.TextIOWrapper(out)
        port = PortRecorder({"c6 write c6img": None})
        try:
            sender = capture.Sender(port, ["c6 write c6img"], 2, lambda b: None, clock)
            rc = capture.read_until(FakeSerial(chunks, clock), 5, boot, follow, 0, None, capture.Times(clock), None,
                                    sender)
        finally:
            sys.stdout.flush()
            sys.stdout = old
            capture.time.monotonic = orig
        return rc, clock.t, port.written

    def test_an_end_line_or_a_missing_banner_never_ends_a_c6_write(self):
        # rev-732 L1: follow=0, an 'END' line while the write runs
        rc, t, written = self.hold_read([b"lichen-v3 x platform p\n", b"kernel ready\n", b"END of something\n"], False)
        self.assertGreaterEqual(t, 921)
        self.assertEqual(written, b"c6 write c6img\r\n")
        # 'kernel ready' without the banner: the boot check (boot_secs) waits for the write too
        rc, t, written = self.hold_read([b"kernel ready\n"], True, boot=5)
        self.assertGreaterEqual(t, 921)
        self.assertEqual(written, b"c6 write c6img\r\n")

    def test_progress_moves_a_write_deadline_on_up_to_its_cap(self):
        """rev-732 M1: 921 s is the floor; a write that keeps printing c6prog is waited for, but never past 1100 s."""
        self.assertEqual((capture.C6_WRITE_CAP, capture.C6_QUIET), (1100, 30))
        clock = Clock()
        port = PortRecorder({"c6 write c6img": None})
        s = capture.Sender(port, ["c6 write c6img"], 2, lambda b: None, clock)
        s.step(b"kernel ready\n")
        while not s.done:
            clock.t += 1.0
            s.step(b"c6prog op=write phase=write done=1 total=2\n" if clock.t < 1050 else b"")
        self.assertGreaterEqual(clock.t, 1079, "the last progress line at 1049 s: waited 30 s past it")
        self.assertLessEqual(clock.t, 1080)
        clock = Clock()
        s = capture.Sender(PortRecorder({"c6 write c6img": None}), ["c6 write c6img"], 2, lambda b: None, clock)
        s.step(b"kernel ready\n")
        while not s.done:
            clock.t += 1.0
            s.step(b"c6retry op=write try=2 reason=md5 phase=write\n")
        self.assertLessEqual(clock.t, 1101, "never past the cap, whatever the kernel prints")
        self.assertGreaterEqual(clock.t, 1100)

    def test_send_arguments_are_validated(self):
        fixed = ["reset", P, "30", "10", "460800", "115200", "1", "0"]
        self.assertEqual(capture.split_send(fixed), (fixed, (0, [])))
        self.assertEqual(capture.split_send(fixed + ["send", "3", "ver", "run heartbeat"]),
                         (fixed, (3, ["ver", "run heartbeat"])))
        for bad in (["send"], ["send", "3"], ["send", "0", "ver"], ["send", "61", "ver"], ["send", "3", "Ver"],
                    ["send", "3", "ver;x"], ["send", "3", "a" * 33], ["send", "3"] + ["ver"] * (capture.MAX_WORDS + 1),
                    ["send", "3", ""], ["send", "3", " "], ["send", "3", " ver"], ["send", "3", "ver "],
                    ["send", "3", "run  x"]):
            self.assertIsNone(capture.split_send(fixed + bad), bad)


class MainTests(unittest.TestCase):
    """main() end to end with esptool faked (review-661 L5): the chip check, the reset and load-ram paths, the log
    mirror and the exit codes lichen-bench's judge maps."""

    def run_main(self, argv, chip="ESP32-P4", chunks=(b"lichen-v3 abc platform esp32p4\n", b"END ok\n")):
        esp = FakeEsp(chip, chunks)
        calls = []
        cmds = types.ModuleType("esptool.cmds")
        cmds.detect_chip = lambda port, baud, before: calls.append(("detect", port, baud, before)) or esp
        cmds.load_ram = lambda e, image: calls.append(("load_ram", image))
        saved = {k: sys.modules.get(k) for k in ("esptool", "esptool.cmds")}
        sys.modules["esptool"], sys.modules["esptool.cmds"] = types.ModuleType("esptool"), cmds
        handlers = {s: signal.getsignal(s) for s in (signal.SIGHUP, signal.SIGTERM)}
        old = (sys.argv, sys.stdout, capture.CallerWatch, os.environ.get("HOME"))
        home = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, home, True)
        os.makedirs(os.path.join(home, "badge-logs"))
        out = io.BytesIO()
        try:
            os.environ["HOME"] = home
            sys.argv = ["capture.py"] + argv
            wrapper = io.TextIOWrapper(out)  # kept referenced: a collected wrapper closes `out`
            sys.stdout = wrapper
            capture.CallerWatch = StillThere
            rc = capture.main()
            sys.stdout.flush()
        finally:
            sys.argv, sys.stdout, capture.CallerWatch = old[0], old[1], old[2]
            if old[3] is None:
                del os.environ["HOME"]
            else:
                os.environ["HOME"] = old[3]
            for s, h in handlers.items():
                signal.signal(s, h)
            for k, v in saved.items():
                if v is None:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = v
        log_path = os.path.join(home, "badge-logs", "badge-serial.log")
        log = open(log_path).read() if os.path.exists(log_path) else ""
        wrapper.flush()
        return rc, esp, calls, out.getvalue().decode(), log

    def test_reset_reads_the_boot_and_mirrors_it(self):
        rc, esp, calls, out, log = self.run_main(["reset", P, "30", "10", "460800", "115200", "0", "0"])
        self.assertEqual(rc, 0)
        self.assertEqual(calls, [("detect", P, 460800, "default-reset")])
        self.assertEqual((esp.resets, esp._port.baudrate, esp._port.closed), (1, 115200, True))
        self.assertIn("END ok", out)
        self.assertIn("--- capture banner_ms=", out)
        self.assertIn("--- v3 reset: start", log)
        self.assertIn("--- v3 reset: end (rc 0)", log)

    def test_sends_go_out_after_kernel_ready_and_end_the_run(self):
        rc, esp, calls, out, log = self.run_main(
            ["load-ram", P, "20", "10", "460800", "115200", "1", "0", capture.IMAGE, "send", "2", "ver"],
            chunks=[b"lichen-v3 abc platform esp32p4\n", b"kernel ready\n"])
        self.assertEqual((rc, esp._port.written), (0, b"ver\r\n"))
        self.assertIn("--- send ver", out)
        self.assertIn("--- reply ver ok", out)
        self.assertIn("--- reply ver ok", log, "the owner's log shows the exchange")
        rc, *_ = self.run_main(["reset", P, "30", "10", "460800", "115200", "0", "0", "send", "2", "ver;x"])
        self.assertEqual(rc, 2, "a bad word is a usage error before any port is opened")

    def test_another_chip_is_refused_with_4(self):
        rc, esp, calls, out, log = self.run_main(["reset", P, "30", "10", "460800", "115200", "0", "0"], chip="ESP32-C6")
        self.assertEqual((rc, esp.resets, esp._port.closed), (4, 0, True))

    def test_load_ram_loads_the_fixed_image_and_resets_at_the_end(self):
        rc, esp, calls, out, log = self.run_main(
            ["load-ram", P, "20", "10", "460800", "115200", "0", "0", capture.IMAGE])
        self.assertEqual(rc, 0)
        self.assertEqual(calls[1], ("load_ram", capture.IMAGE))
        self.assertEqual(esp.resets, 1, "the reset back into the flashed slot")

    def test_a_broken_channel_or_an_exception_never_resets_mid_c6_write(self):
        """rev-732 H1: lichen-bench's channel breaks (stdout raises BrokenPipeError) and then the port read raises;
        main's finally keeps waiting for the c6 write's deadline before its hard reset."""
        clock = Clock()

        class Serial:
            def __init__(self):
                self.chunks = [b"lichen-v3 abc platform esp32p4\n", b"kernel ready\n"]
                self.in_waiting, self.closed, self.baudrate, self.timeout, self.written = 0, False, 0, None, b""
                self.fail_once = True

            def read(self, n):
                clock.t += 0.5
                if self.chunks:
                    return self.chunks.pop(0)
                if self.written and self.fail_once:
                    self.fail_once = False
                    raise RuntimeError("the USB serial went away")
                return b""

            def write(self, b):
                self.written += b

            def close(self):
                self.closed = True

        class Esp:
            CHIP_NAME = "ESP32-P4"

            def __init__(self):
                self._port, self.resets = Serial(), []

            def hard_reset(self):
                self.resets.append(clock.t)

        class Broken:
            """lichen-bench's channel: every write raises, as on a closed ssh pipe."""

            class Buf:
                def write(self, b):
                    raise BrokenPipeError(32, "Broken pipe")

                def flush(self):
                    raise BrokenPipeError(32, "Broken pipe")

            buffer = Buf()

            def write(self, s):
                raise BrokenPipeError(32, "Broken pipe")

            def flush(self):
                pass

        esp = Esp()
        cmds = types.ModuleType("esptool.cmds")
        cmds.detect_chip = lambda port, baud, before: esp
        cmds.load_ram = lambda e, image: None
        saved = {k: sys.modules.get(k) for k in ("esptool", "esptool.cmds")}
        sys.modules["esptool"], sys.modules["esptool.cmds"] = types.ModuleType("esptool"), cmds
        handlers = {s: signal.getsignal(s) for s in (signal.SIGHUP, signal.SIGTERM)}
        old = (sys.argv, sys.stdout, sys.stderr, capture.CallerWatch, os.environ.get("HOME"), capture.detach_output,
               capture.time.monotonic, capture.time.sleep)
        detached = []
        home = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, home, True)
        try:
            os.environ["HOME"] = home
            sys.argv = ["capture.py", "load-ram", P, "20", "20", "460800", "115200", "1", "0", capture.IMAGE,
                        "send", "2", "c6 write c6img"]
            sys.stdout, sys.stderr = Broken(), Broken()
            capture.CallerWatch = StillThere
            capture.detach_output = lambda: detached.append(clock.t)
            capture.time.monotonic = clock
            capture.time.sleep = lambda s: setattr(clock, "t", clock.t + s)
            with self.assertRaises(RuntimeError):
                capture.main()
        finally:
            (sys.argv, sys.stdout, sys.stderr, capture.CallerWatch, _, capture.detach_output, capture.time.monotonic,
             capture.time.sleep) = old
            if old[4] is None:
                del os.environ["HOME"]
            else:
                os.environ["HOME"] = old[4]
            for s, h in handlers.items():
                signal.signal(s, h)
            for k, v in saved.items():
                if v is None:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = v
        self.assertEqual(esp._port.written, b"c6 write c6img\r\n")
        self.assertEqual(len(esp.resets), 1)
        self.assertGreaterEqual(esp.resets[0], 921, "the reset comes only after the write's own deadline")
        self.assertTrue(detached, "the broken channel was detached, not raised")

    def run_c6_write(self, on_write, mirror_f=None):
        """main() with one c6 write word that gets no reply; on_write(clock, serial) runs when the word is written.
        Returns (esp, rc_or_exception): the reset times show whether the run waited out the deadline (#733)."""
        clock = Clock()

        class Serial:
            def __init__(self):
                self.chunks = [b"lichen-v3 abc platform esp32p4\n", b"kernel ready\n"]
                self.in_waiting, self.baudrate, self.timeout, self.written = 0, 0, None, b""

            def read(self, n):
                clock.t += 0.5
                return self.chunks.pop(0) if self.chunks else b""

            def write(self, b):
                self.written += b
                on_write(clock, self)

            def close(self):
                pass

        class Esp:
            CHIP_NAME = "ESP32-P4"

            def __init__(self):
                self._port, self.resets = Serial(), []

            def hard_reset(self):
                self.resets.append(clock.t)

        esp = Esp()
        cmds = types.ModuleType("esptool.cmds")
        cmds.detect_chip = lambda port, baud, before: esp
        cmds.load_ram = lambda e, image: None
        saved = {k: sys.modules.get(k) for k in ("esptool", "esptool.cmds")}
        sys.modules["esptool"], sys.modules["esptool.cmds"] = types.ModuleType("esptool"), cmds
        handlers = {s: signal.getsignal(s) for s in (signal.SIGHUP, signal.SIGTERM)}
        old = (sys.argv, sys.stderr, capture.CallerWatch, capture.open_mirror, capture.time.monotonic,
               capture.time.sleep)
        try:
            sys.argv = ["capture.py", "load-ram", P, "20", "20", "460800", "115200", "1", "0", capture.IMAGE,
                        "send", "2", "c6 write c6img"]
            sys.stderr = io.StringIO()
            capture.CallerWatch = StillThere
            capture.open_mirror = lambda: capture.LogMirror(mirror_f) if mirror_f else None
            capture.time.monotonic = clock
            capture.time.sleep = lambda s: setattr(clock, "t", clock.t + s)
            try:
                result = capture.main()
            except BaseException as e:  # noqa: BLE001
                result = e
        finally:
            (sys.argv, sys.stderr, capture.CallerWatch, capture.open_mirror, capture.time.monotonic,
             capture.time.sleep) = old
            for s, h in handlers.items():
                signal.signal(s, h)
            for k, v in saved.items():
                if v is None:
                    sys.modules.pop(k, None)
                else:
                    sys.modules[k] = v
        return esp, result

    def test_a_full_disk_under_the_log_mirror_never_resets_mid_c6_write(self):
        """#733 window 1: the mirror's file raises ENOSPC once the write is out; the run still waits it out."""
        class FullDisk(io.StringIO):
            full = False

            def write(self, s):
                if self.full:
                    raise OSError(28, "No space left on device")
                return super().write(s)

            def flush(self):
                if self.full:
                    raise OSError(28, "No space left on device")

        f = FullDisk()
        f.close = lambda: None

        def on_write(clock, ser):
            f.full = True

        esp, result = self.run_c6_write(on_write, f)
        self.assertNotIsInstance(result, BaseException, result)
        self.assertEqual(len(esp.resets), 1)
        self.assertGreaterEqual(esp.resets[0], 921, "the reset comes only after the write's own deadline")

    def test_sigterm_between_the_write_and_the_deadline_never_resets_early(self):
        """#733 window 2: SIGTERM lands right after the bytes are written, before the old code set its deadline."""
        def on_write(clock, ser):
            signal.raise_signal(signal.SIGTERM)

        esp, result = self.run_c6_write(on_write)
        self.assertEqual(len(esp.resets), 1)
        self.assertGreaterEqual(esp.resets[0], 921, "the reset comes only after the write's own deadline")

    def test_a_hang_is_3_and_bad_arguments_are_2(self):
        rc, *_ = self.run_main(["reset", P, "1", "1", "460800", "115200", "0", "0"],
                               chunks=[b"lichen-v3 abc platform p\n"])
        self.assertEqual(rc, 3)
        rc, *_ = self.run_main(["reset", "/dev/ttyUSB0", "30", "10", "460800", "115200", "0", "0"])
        self.assertEqual(rc, 2)


class FsDev:
    """The sys-dev console's storage words (#836) as the kernel answers them (kcore fscmd + ingress, prod::jobs)."""

    def __init__(self, refuse_at=None, drop_at=None, mute_at=None):
        self.written, self.pending, self.data, self.refuse_at, self.n = bytearray(), [], b"", refuse_at, 0
        # #850: the n-th line is lost before the kernel sees it (drop), or done with its reply lost (mute)
        self.drop_at, self.mute_at = drop_at, mute_at
        self.file, self.verb = b"", None  # the card's file: a put's piece, then each append's (#734)

    def write(self, b):
        self.written += b
        line = b.rstrip(b"\r\n").decode()
        assert len(line) <= 96, line
        self.n += 1
        if self.n == self.refuse_at:
            self.pending.append(b"fs err reason=length\n")
            return
        if self.n == self.drop_at:
            return
        verb = line.split(" ")[1]
        if verb == "abort":
            self.data = b""
            self.pending.append(b"fs abort ok\n")
        elif verb in ("put", "append"):
            self.want, self.verb, self.data = int(line.split(" ")[2]), verb, b""
            self.pending.append(f"fs {verb} ready len={self.want}\n".encode())
        elif verb == "data":
            part, at = base64.b64decode(line.split(" ")[2]), int(line.split(" ")[3])
            if at == len(self.data):
                self.data += part
            elif self.data[at:] != part:  # kcore ingress push_at: only the same piece again
                self.pending.append(b"fs err reason=order\n")
                return
            if self.n != self.mute_at:
                self.pending.append(f"I (1) noise\nfs data ok off={len(self.data)}\n".encode())
        elif verb == "commit":
            ok = line.split(" ")[2] == hashlib.sha256(self.data).hexdigest() and len(self.data) == self.want
            self.pending.append(f"fs commit ok len={self.want}\n".encode() if ok else b"fs err reason=digest\n")
            if ok:
                self.committed()

    def committed(self):
        self.file = self.data if self.verb == "put" else self.file + self.data
        self.pending.append(f"fs {self.verb} ok len={len(self.file)} crc=0\n".encode())


class C6Dev(FsDev):
    """The C6 install's USB words (#734, c6::mgr::cold): `c6up usb <len>`, then a window upload per `c6up want`."""

    def __init__(self, window=1000, fail=None, garble=None):
        super().__init__()
        self.window, self.fail, self.total, self.at, self.got = window, fail, 0, 0, b""
        self.garble = garble  # the window at this offset arrives damaged once: its digest fails, it is asked again

    def write(self, b):
        line = b.rstrip(b"\r\n").decode()
        if line.startswith("c6up usb "):
            self.written += b
            self.total = int(line.split(" ")[2])
            # the begin and the first want in one chunk: the helper must read past the line it waited for
            self.pending.append(b"c6up begin slot=b\nc6up p4 slot=b names fw=0000c0c0 link=1\n" + self.want_line())
            return
        if self.garble is not None and self.garble == self.at and line.startswith("fs commit "):
            self.garble = None
            self.written += b
            self.pending.append(b"fs err reason=digest\n" + self.want_line())
            return
        super().write(b)

    def want_line(self):
        # a new window upload: its offsets count from 0 (kcore ingress `begin_window_put`)
        self.want, self.data = min(self.window, self.total - self.at), b""
        return f"c6up want off={self.at} len={self.want}\n".encode()

    def committed(self):
        self.got += self.data
        self.at += len(self.data)
        if self.fail is not None and self.at >= self.fail:
            self.pending[-1] += b"c6up err reason=md5\n"
        elif self.at < self.total:
            self.pending[-1] += self.want_line()
        else:
            self.pending[-1] += b"c6up ok fw=0000c0c0 slot=b\n"


class P4Dev(C6Dev):
    """The P4 slot update's USB words (#640, p4up::cold): `p4up usb` and `p4up c6 usb <len>`, each a window upload per
    `p4up want` / `c6up want`, ending in `p4up written ...` and `p4up trial ...`."""

    def __init__(self, **kw):
        super().__init__(**kw)
        self.phase = None
        self.slots = []  # the finished uploads, in order

    def write(self, b):
        line = b.rstrip(b"\r\n").decode()
        if line == "p4up usb" or line.startswith("p4up c6 usb "):
            self.written += b
            self.phase = "p4" if line == "p4up usb" else "c6"
            self.total = self.p4_total if self.phase == "p4" else int(line.split(" ")[3])
            self.at, self.got = 0, b""
            begin = b"p4up begin slot=b len=%d\n" % self.total if self.phase == "p4" else b"c6up begin slot=b\n"
            self.pending.append(begin + self.want_line())
            return
        super().write(b)

    def want_line(self):
        self.want, self.data = min(self.window, self.total - self.at), b""
        return f"{'p4up' if self.phase == 'p4' else 'c6up'} want off={self.at} len={self.want}\n".encode()

    def committed(self):
        self.got += self.data
        self.at += len(self.data)
        if self.at < self.total:
            self.pending[-1] += self.want_line()
        else:
            self.slots.append(self.got)
            self.pending[-1] += (b"p4up written slot=b sha8=00 c6fw=0000c0c0\n" if self.phase == "p4"
                                 else b"p4up trial slot=b sha8=00 c6fw=0000c0c0 seq=1\n")


class P4UpTests(unittest.TestCase):
    def run_words(self, words, payload, dev):
        clock, out = Clock(), bytearray()
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "upload.bin")
            with open(path, "wb") as f:
                f.write(payload)
            prior, capture.UPLOAD = capture.UPLOAD, path
            try:
                s = capture.Sender(dev, words, 2, out.extend, clock)
                s.step(b"lichen-v3 x\nkernel ready\n")
                for _ in range(20000):
                    if s.done:
                        break
                    clock.t += 0.01
                    s.step(dev.pending.pop(0) if dev.pending else b"")
            finally:
                capture.UPLOAD = prior
        return out.decode()

    def test_the_slot_image_then_the_c6_bundle_come_from_one_upload_file(self):
        slot, bundle = bytes(i % 251 for i in range(2300)), bytes(i % 241 for i in range(1700))
        dev = P4Dev(window=1000)
        dev.p4_total = len(slot)
        out = self.run_words(["p4up upload 2300", "p4up c6 upload 2300"], slot + bundle, dev)
        self.assertEqual(dev.slots, [slot, bundle])
        self.assertIn("--- reply p4up upload 2300 ok", out)
        self.assertIn("--- reply p4up c6 upload 2300 ok", out)
        self.assertIn("--- got p4up trial ", out)

    def test_a_refusal_before_any_erase_ends_the_upload_with_the_reason(self):
        class Refusing(P4Dev):
            def write(self, b):
                if b.startswith(b"p4up usb"):
                    self.written += b
                    self.pending.append(b"p4up err reason=no_manifest\n")
                    return
                super().write(b)

        dev = Refusing(window=1000)
        out = self.run_words(["p4up upload 100"], b"x" * 300, dev)
        self.assertIn("--- got p4up err reason=no_manifest", out)
        self.assertIn("--- reply p4up upload 100 err", out)
        self.assertEqual(dev.written, b"p4up usb\r\n", "no data line after the refusal")

    def test_the_wifi_words_are_argument_free_and_their_replies_end_at_ok_or_err(self):
        for ok in ("wifi scan", "wifi list", "wifi status", "wifi join", "wifi leave"):
            self.assertTrue(capture.word_ok(ok), ok)
            self.assertIn("wifi", capture.NO_RETRY)
        for bad in ("wifi", "wifi scan extra", "wifi join lab secret", "wifi net", "wifi  scan", "wifi SCAN"):
            self.assertFalse(capture.word_ok(bad), bad)
        r = capture.Reply("wifi status")
        self.assertIsNone(r.feed("wifi status state=2 rssi=-50 kind=none halted=false"))
        self.assertEqual(r.feed("ok"), "ok")
        # a list: several records before the terminator, log noise between them is ignored
        r = capture.Reply("wifi list")
        for line in ("wifi list n=2", "c6 net: tx=1 rx=2", "wifi ap i=0 ssid=\"a\" bssid=00:00:00:00:00:00 ch=1 rssi=-40 auth=Wpa2",
                     "wifi ap i=1 ssid=\"b\" bssid=00:00:00:00:00:01 ch=6 rssi=-60 auth=Open"):
            self.assertIsNone(r.feed(line), line)
        self.assertEqual(r.feed("ok"), "ok")
        self.assertEqual(len(r.lines), 4)
        # a refused scan ends at once, as an err; an ok with no record before it is not a reply
        self.assertEqual(capture.Reply("wifi scan").feed("err reason=busy"), "err")
        self.assertIsNone(capture.Reply("wifi scan").feed("ok"))

    def test_the_bt_words_are_answered_like_the_wifi_words(self):
        for ok in ("bt start", "bt info", "bt stop"):
            self.assertTrue(capture.word_ok(ok), ok)
        for bad in ("bt", "bt start now", "bt adv", "bt  start"):
            self.assertFalse(capture.word_ok(bad), bad)
        self.assertIn("bt", capture.NO_RETRY)
        r = capture.Reply("bt info")
        for line in ("bt info phase=on tx=3 rx=3 bad=0", "c6 ble mem: free=1", "wifi list n=0", "bt info hci=12"):
            self.assertIsNone(r.feed(line), line)
        self.assertEqual(r.feed("ok"), "ok")
        self.assertEqual(len(r.lines), 3)
        self.assertEqual(capture.Reply("bt start").feed("err reason=no_link"), "err")
        self.assertIsNone(capture.Reply("bt start").feed("ok"))

    def test_the_pkg_words_have_their_own_grammar(self):
        key = "ab" * 32
        for ok in ("pkg list", "pkg clear", f"pkg add {key}", "pkg remove " + "0f" * 8):
            self.assertTrue(capture.word_ok(ok), ok)
            self.assertLessEqual(len(ok), 96)
        for bad in ("pkg", "pkg add", "pkg add abc", f"pkg add {key.upper()}", f"pkg add {key}00", "pkg remove 00", "pkg trust", "pkg list x"):
            self.assertFalse(capture.word_ok(bad), bad)

    def test_the_p4up_words_have_their_own_grammar(self):
        put = "p4up put " + "ab" * 40
        for ok in (put, "p4up put 00", "p4up verify", "p4up clear", "p4up abort", "p4up status", "p4up sd /up/k.slot.bin",
                   "p4up c6 sd /up/fw.c6img", "p4up upload 1869380", "p4up c6 upload 1869380"):
            self.assertTrue(capture.word_ok(ok), ok)
            self.assertLessEqual(len(ok), 96)
        for bad in ("p4up", "p4up put", "p4up put abc", "p4up put AB", "p4up put " + "ab" * 41, "p4up usb", "p4up c6 usb 9",
                    "p4up sd up/k", "p4up sd /a/../b", "p4up upload", "p4up upload 0", "p4up upload x", "p4up expect 1 " + "0" * 64,
                    "p4up verify now", "p4up c6 sd c6"):
            self.assertFalse(capture.word_ok(bad), bad)
        self.assertEqual(capture.c6_wait("p4up upload 5", 3), 1800)
        self.assertEqual(capture.Reply("p4up verify").feed("p4up verified key=1 version=2"), "ok")
        self.assertEqual(capture.Reply("p4up verify").feed("p4up err reason=sig_bad"), "err")

    def test_an_install_from_the_card_is_answered_by_its_end(self):
        for word, end in (("p4up sd /up/k.slot.bin", "p4up written slot=b sha8=00 c6fw=0000c0c0: next p4up c6 sd|usb"),
                          ("p4up c6 sd /up/fw.c6img", "p4up trial slot=b sha8=00 c6fw=0000c0c0 seq=2: reboot to try it")):
            reply = capture.Reply(word)
            for early in ("p4up begin slot=b len=2048", "c6up begin slot=b", "p4up read back slot=b: sha256 ok"):
                self.assertIsNone(reply.feed(early), early)
            self.assertEqual(reply.feed(end), "ok")
            self.assertEqual(capture.Reply(word).feed("p4up err reason=read (header not erased)"), "err")

    def test_a_word_that_starts_a_write_is_never_sent_twice(self):
        for word in ("p4up sd /up/k.slot.bin", "p4up c6 sd /up/fw.c6img", "c6up sd /c6/fw.c6img", "pkg add 00"):
            self.assertFalse(capture.retry_ok(word), word)
        self.assertTrue(capture.retry_ok("ver"))


class StorageTests(unittest.TestCase):
    def upload(self, payload, dev, word="fs upload /apps/a/app.elf", rounds=2000):
        clock, out = Clock(), bytearray()
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "upload.bin")
            if payload is not None:
                with open(path, "wb") as f:
                    f.write(payload)
            prior, capture.UPLOAD = capture.UPLOAD, path
            try:
                s = capture.Sender(dev, [word], 2, out.extend, clock)
                s.step(b"lichen-v3 x\nkernel ready\n")
                for _ in range(rounds):
                    if s.done:
                        break
                    clock.t += 0.01
                    s.step(dev.pending.pop(0) if dev.pending else b"")
                self.assertFalse(os.path.exists(path), "a file is sent once")
            finally:
                capture.UPLOAD = prior
        return out.decode()

    def test_an_upload_goes_out_line_by_line_and_ends_at_its_commit(self):
        payload = bytes(range(256)) * 5
        dev = FsDev()
        out = self.upload(payload, dev)
        self.assertEqual(dev.data, payload)
        self.assertIn("--- reply fs upload /apps/a/app.elf ok", out)
        self.assertIn("--- got fs commit ok len=1280", out)
        self.assertTrue(dev.written.startswith(b"fs abort\r\nfs put 1280 /apps/a/app.elf\r\nfs data "))

    def test_a_lost_data_line_or_its_lost_reply_is_sent_again_and_lands_once(self):
        payload = bytes(range(256)) * 3
        for dev in (FsDev(drop_at=5), FsDev(mute_at=5)):
            out = self.upload(payload, dev, rounds=6000)
            self.assertEqual(dev.data, payload)
            self.assertIn("--- reply fs upload /apps/a/app.elf ok", out)
            self.assertIn("--- upload resend line", out)
        # twice in a row is the end
        out = self.upload(payload, FsDev(drop_at=5, mute_at=6), rounds=6000)
        self.assertIn("no_reply", out)

    def test_a_file_over_the_staging_block_goes_as_a_put_and_appends(self):
        payload = bytes(i * 7 % 251 for i in range(capture.UPLOAD_PIECE * 2 + 999))
        dev = FsDev()
        out = self.upload(payload, dev, rounds=60_000)
        self.assertEqual(dev.file, payload)
        self.assertIn("--- reply fs upload /apps/a/app.elf ok", out)
        self.assertEqual(dev.written.count(b"fs append "), 2)
        self.assertEqual(dev.written.count(b"fs put "), 1)

    def test_a_c6up_upload_answers_every_window_the_badge_asks_for(self):
        payload = bytes(i % 253 for i in range(2500))
        dev = C6Dev(window=1000)
        out = self.upload(payload, dev, word="c6up upload")
        self.assertEqual(dev.got, payload)
        self.assertTrue(dev.written.startswith(b"c6up usb 2500\r\nfs data "))
        self.assertIn("--- got c6up ok fw=0000c0c0 slot=b", out)
        self.assertIn("--- reply c6up upload ok", out)
        dev = C6Dev(window=1000, garble=1000)
        out = self.upload(payload, dev, word="c6up upload")
        self.assertEqual(dev.got, payload, "a window whose digest failed is sent again")
        self.assertIn("--- reply c6up upload ok", out)
        dev = C6Dev(window=1000, fail=2000)
        out = self.upload(payload, dev, word="c6up upload")
        self.assertIn("--- reply c6up upload err", out)
        self.assertEqual(len(dev.got), 2000, "nothing after the badge's error")

    def test_the_c6up_words_have_their_own_grammar(self):
        for ok in ("c6up status", "c6up abort", "c6up upload", "c6up sd /c6/fw.c6img"):
            self.assertTrue(capture.word_ok(ok), ok)
        for bad in ("c6up", "c6up usb 9", "c6up sd c6", "c6up sd /a/../b", "c6up sd /A", "c6up upload x", "c6up status now"):
            self.assertFalse(capture.word_ok(bad), bad)
        self.assertEqual(capture.c6_wait("c6up sd /c6/fw.c6img", 3), 1800)
        reply = capture.Reply("c6up sd /c6/fw.c6img")
        self.assertIsNone(reply.feed("c6up begin slot=b"), "the begin is not the result")
        self.assertIsNone(reply.feed("c6up writing fw=0000c0c0 slot=b len=4"))
        self.assertEqual(reply.feed("c6up ok fw=0000c0c0 slot=b"), "ok")
        self.assertEqual(capture.Reply("c6up abort").feed("c6up err reason=aborted"), "err")
        self.assertEqual(capture.Reply("c6up status").feed("c6up status step=idle c6mgr state=running"), "ok")

    def test_a_refused_line_or_a_missing_file_ends_it_as_an_error(self):
        dev = FsDev(refuse_at=4)
        out = self.upload(b"x" * 500, dev)
        self.assertIn("--- reply fs upload /apps/a/app.elf err", out)
        self.assertEqual(dev.n, 4, "nothing after the refusal")
        dev = FsDev()
        out = self.upload(None, dev)
        self.assertIn("--- got fs err reason=no_upload_file", out)
        self.assertEqual(dev.written, b"")

    def test_the_storage_words_have_their_own_grammar(self):
        for ok in ("fs check", "fs check deep", "fs format foreign", "fs format ok", "fs wipe blank", "fs abort", "fs eject", "fs insert",
                   "fs sum /apps/a.b-c/app.elf", "fs rm /apps/a", "fs upload /data/x/f_1"):
            self.assertTrue(capture.word_ok(ok), ok)
        for bad in ("fs", "fs format", "fs format all", "fs wipe ok", "fs put 1 /a", "fs data AAAA", "fs sum a", "fs sum /",
                    "fs sum /a/../b", "fs sum /a//b", "fs sum /A", "fs sum /a b", "fs rm /a/..", "fs rm a", "fs sum /a;b", "fs upload /" + "a" * 80,
                    "ver;fs format ok", "fs check now"):
            self.assertFalse(capture.word_ok(bad), bad)
        self.assertFalse(capture.retry_ok("fs format ok"))
        self.assertEqual(capture.c6_wait("fs format ok", 3), 600)
        self.assertEqual(capture.c6_wait("fs check", 3), 3)
        reply = capture.Reply("fs sum /a")
        self.assertIsNone(reply.feed("fs put ok len=1 crc=0"), "another job's late line is not the reply")
        self.assertIsNone(reply.feed("fs-svc: card present=1"))
        self.assertEqual(reply.feed("fs sum err errno=-2 "), "err")



class BaudFallbackTests(unittest.TestCase):
    """#739, #745: after a reset the boot prints at the console rate and reads as garbage at the download rate."""

    GARBLE = bytes([0xF8, 0x00, 0x9E, 0xE0, 0x1C, 0x80, 0xFE, 0x06] * 8)

    def test_clean_text_never_switches(self):
        f = capture.BaudFallback(460800, 115200)
        for _ in range(20):
            self.assertIsNone(f.feed(b"[   1.000000] kernel ready\r\nfw: ok\n"))

    def test_a_garbage_burst_switches_once_to_the_console_rate(self):
        f = capture.BaudFallback(460800, 115200)
        self.assertEqual(f.feed(self.GARBLE), 115200)
        self.assertIsNone(f.feed(self.GARBLE))

    def test_a_capture_already_at_the_console_rate_is_left_alone(self):
        f = capture.BaudFallback(115200, 115200)
        self.assertIsNone(f.feed(self.GARBLE))

    def test_read_until_follows_the_boot_after_a_reset(self):
        class Ser:
            def __init__(self):
                self.baudrate, self.in_waiting = 460800, 0
                self.chunks = [b"[   1.0] END\n"[:0] + b"lichen-v3 x\n", self.__class__.G, b"boot: readable line\n"]
                self.reset = 0

            def read(self, n):
                return self.chunks.pop(0) if self.chunks else b""

            def reset_input_buffer(self):
                self.reset += 1

        Ser.G = BaudFallbackTests.GARBLE
        ser = Ser()
        f = capture.BaudFallback(460800, 115200)
        out = io.BytesIO()
        old = capture.emit
        capture.emit = out.write
        try:
            capture.read_until(ser, 1, 5, True, 0, None, capture.Times(), None, None, f)
        finally:
            capture.emit = old
        self.assertEqual(ser.baudrate, 115200)
        self.assertIn(b"boot: readable line", out.getvalue())
        self.assertNotIn(bytes([0xF8]), out.getvalue())

def screen_answer(word, lose=(), still=1, buf=0, w=90, h=40):
    """What the badge prints for a `screen` word over a w x h frame, without the data lines of the glass rows `lose`."""
    a = [int(v) for v in word.split(" ")[1:]]
    x, y, rw, rh, scale = a if len(a) == 5 else (0, 0, w, h, a[0] if a else 1)
    ow, oh = rw // scale, rh // scale
    lines = [f"screen begin {ow} {oh} {x} {y} {scale} {buf}"]
    for row in range(oh):
        if y + row * scale in lose:
            continue
        data = bytes([ow, row, 0])
        head = row.to_bytes(2, "little") + bytes([0, 0, 1])
        crc = binascii.crc_hqx(head + data, 0xFFFF)
        lines.append(f"screen d {row} 0 1 {base64.b64encode(data).decode()} {crc:04x}")
    lines.append(f"screen end {oh} {still}")
    return "".join(f"{line}\r\n" for line in lines).encode()


class ScreenTests(unittest.TestCase):
    def drive(self, answers):
        """A sender with `screen` and `ver`; `answers[n]` answers the n-th screen word written. Words, notes."""
        clock, log, sent = Clock(), bytearray(), []
        port = PortRecorder({"ver": b"ver kernel=a stage=b build=c\nok\n"})
        sender = capture.Sender(port, ["screen", "ver"], 2, log.extend, clock)
        chunk = b"lichen-v3 x platform p\nkernel ready\n"
        for _ in range(2000):
            clock.t += 0.2
            sender.step(chunk)
            written = port.written.decode().split("\r\n")[:-1]
            chunk = port.pending.pop(0) if port.pending else b""
            if len(written) > len(sent):
                sent = written
                if capture.is_screen(sent[-1]):
                    chunk = answers(len([w for w in sent if capture.is_screen(w)]) - 1, sent[-1])
            if sender.done:
                break
        notes = [line[4:] for line in log.decode().split("\n") if line.startswith("--- ")]
        return sent, notes

    def test_lost_rows_are_asked_for_again_before_the_next_word(self):
        # rows 0, 7, 8 and 39 go missing; the first answer for rows 7 and 8 loses row 8 again
        lose = {0: (0, 7, 8, 39), 2: (8,)}
        sent, notes = self.drive(lambda n, word: screen_answer(word, lose.get(n, ())))
        # the same words screenshot::repair asks for (pinned there too)
        again = ["screen 0 0 90 2 1", "screen 0 6 90 4 1", "screen 0 38 90 2 1", "screen 0 7 90 3 1"]
        self.assertEqual(sent, ["screen", *again, "ver"])
        self.assertEqual(notes[:4], ["send screen", "got screen end 40 1", "reply screen ok", f"again {again[0]}"])
        self.assertIn(f"again-done {again[3]} ok", notes)
        self.assertNotIn(f"reply {again[0]} ok", notes)

    def test_a_whole_capture_a_moved_screen_and_a_changed_one_ask_no_more(self):
        sent, _ = self.drive(lambda n, word: screen_answer(word))
        self.assertEqual(sent, ["screen", "ver"])
        sent, _ = self.drive(lambda n, word: screen_answer(word, (7,), still=0))
        self.assertEqual(sent, ["screen", "ver"])
        sent, _ = self.drive(lambda n, word: screen_answer(word, (7,) if n == 0 else (), buf=1 if n else 0))
        self.assertEqual(sent, ["screen", "screen 0 6 90 3 1", "ver"])

    def test_the_requests_are_bounded_and_a_lost_end_line_does_not_end_the_run(self):
        # one row that never arrives: asked once a round
        sent, _ = self.drive(lambda n, word: screen_answer(word, (7,)))
        self.assertEqual(sent, ["screen", *["screen 0 6 90 3 1"] * capture.SCREEN_ROUNDS, "ver"])
        sent, notes = self.drive(lambda n, word: screen_answer(word).split(b"screen end")[0])
        self.assertEqual(sent, ["screen", "ver"])
        self.assertIn("reply screen cut", notes)
        # no answer at all: the word is silent, and nothing after it is written, as for any word
        sent, notes = self.drive(lambda n, word: b"")
        self.assertEqual((sent, "reply screen no_reply" in notes), (["screen"], True))


if __name__ == "__main__":
    unittest.main()
