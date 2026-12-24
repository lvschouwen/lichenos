"""The owner's guide (#984) says only what is there: every bold word is on a screen, every file, folder and command it names
exists. A changed word on a screen, or a renamed file of a release, fails here."""
import pathlib
import re
import shlex
import sys
import unittest

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import release  # noqa: E402

ROOT = HERE.parent
GUIDE = (ROOT / "docs/guide.md").read_text()
# what esptool 5 calls them; the older names with an underscore are deprecated
ESPTOOL = {"read-flash": 3, "write-flash": 2}
# the guide's own emphasis: a warning in bold, no word of a screen
WARNINGS = (
    "Installing erases everything in the badge's own memory", "left", "The screen can stay dark while it does.",
    "Everything on the card is lost", "When it fails:", "bold", "Radio rules.", "Wi-Fi.", "Time.", "The SD card.",
)
# named in the guide, made by the owner or by an app's maker
OWN = {"backup.bin", "calc.pkg", "PORT", "esptool", "pip install esptool"}
# the folder on the card that the badge installs from (#985)
APPS_FROM = "packages"


def flat(text):
    return re.sub(r"\s+", " ", text)


def bold():
    return [flat(b) for b in re.findall(r"\*\*(.+?)\*\*", GUIDE, re.S)]


def code():
    return [flat(c) for c in re.findall(r"`([^`]+)`", GUIDE)]


def screen_words():
    """The string literals of the core apps, without their tests."""
    out = []
    for path in sorted((ROOT / "coreapps").glob("*/src/**/*.rs")):
        if "tests" in path.stem:
            continue
        source = path.read_text().split("#[cfg(test)]\nmod ")[0]
        source = re.sub(r"(?m)^\s*//.*$", "", source)
        out += re.findall(r'"((?:[^"\\\n]|\\.)*)"', source)
    return out


class Guide(unittest.TestCase):
    def test_every_bold_word_is_on_a_screen(self):
        words = screen_words()
        self.assertGreater(len(words), 300, "the core apps' sources were not found")
        shown = [b for b in bold() if b not in WARNINGS]
        self.assertGreater(len(shown), 40)
        # a single word has to be a whole text, or a key of a hint line ("Back: close."): "Status" as a part of a sentence
        # proves no page of that name
        keys = {k for w in words for k in re.findall(r"(?:^|\. )(\w+): ", w)}
        lost = [b for b in shown if not (b in words or b in keys if " " not in b else any(b in w for w in words))]
        self.assertEqual(lost, [], "on no screen")

    def test_every_warning_is_still_in_the_guide(self):
        self.assertEqual([w for w in WARNINGS if w not in bold()], [])

    def test_every_file_and_folder_exists(self):
        made = {"install", "update", "manifest.sig", "p4.bin", "c6.bundle"}
        for name in made:
            self.assertRegex(release.__doc__, rf"\b{re.escape(name)}\b", "the release tool says what it makes")
        commands = [c for c in code() if c.startswith("esptool ")]
        names = set(code()) - set(commands) - OWN - {APPS_FROM}
        self.assertEqual(names, made)

    def test_apps_come_from_the_folder_that_the_badge_reads(self):
        self.assertIn(APPS_FROM, code())
        self.assertIn(f" in a folder named {APPS_FROM} on ", " ".join(screen_words()))
        self.assertIn(f'"/{APPS_FROM}/"', (ROOT / "kcore/src/appinstall.rs").read_text())

    def test_the_updater_asks_for_the_same_files(self):
        said = " ".join(screen_words())
        for name in ("/update/", "manifest.sig", "p4.bin", "c6.bundle"):
            self.assertIn(name, said)

    def test_every_command_exists(self):
        commands = [shlex.split(c) for c in code() if c.startswith("esptool ")]
        self.assertEqual(len(commands), 3)
        for words in commands:
            self.assertEqual(words[1:3], ["--port", "PORT"])
            rest = words[3:]
            if rest[:1] == ["--baud"]:
                self.assertEqual(rest[1], "460800", "faster drops bytes on the badge's serial chip")
                rest = rest[2:]
            if rest[0].startswith("@"):
                self.assertEqual(rest, ["@flash_args"])
                self.assertIn('"install/flash_args"', (HERE / "release.py").read_text())
            else:
                self.assertEqual(len(rest) - 1, ESPTOOL.get(rest[0]), f"{rest[0]} and its arguments")
                self.assertEqual((rest[1], rest[-1]), ("0", "backup.bin"))

    def test_the_backup_is_the_whole_flash_and_comes_before_the_installation(self):
        back = next(shlex.split(c) for c in code() if " read-flash " in c)
        self.assertEqual(int(back[-2], 0), 16 << 20)
        self.assertLess(GUIDE.index("read-flash"), GUIDE.index("@flash_args"))
        self.assertIn("it can hold your Wi-Fi password", flat(GUIDE))

    def test_the_documents_that_point_here_and_from_here_exist(self):
        for text in ((HERE / "release.py").read_text(), (ROOT / "README.md").read_text(),
                     (ROOT / "docs/first-installation.md").read_text()):
            for name in re.findall(r"\bdocs/[\w-]+\.md\b", text):
                self.assertTrue((ROOT / name).is_file(), name)
        self.assertIn("docs/guide.md", (ROOT / "README.md").read_text())


if __name__ == "__main__":
    unittest.main()
