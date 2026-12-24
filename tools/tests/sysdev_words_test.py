#!/usr/bin/env python3
"""Guard (#906, #910): the sys-dev console takes a line in `is_word` exactly when `command` has an answer for it in that image.

A word that `is_word` leaves out never reaches the console's own parser, so the bench cannot use it. One that it lets in
without code for it is a line without an answer. Both sides are conditions over the line and the image's features, so this
reads them from kernel/src/sysdev.rs, evaluates them for every word and every mix of the features they name, and compares.
What it cannot read it refuses: a condition that was misread would be a guard that sees nothing.
It also checks that the `pkg app` words are still the module `prod::pkgapp` behind `dev-pkgapp` (#892): check.sh keeps that name
out of every image, and no image shows that it is the right one.
Run: python3 -I tools/tests/sysdev_words_test.py
"""
import itertools
import pathlib
import re
import sys
from collections.abc import Callable, Iterator

ROOT = pathlib.Path(__file__).resolve().parents[2]
SRC = ROOT / "kernel" / "src" / "sysdev.rs"
KCORE = ROOT / "kcore" / "src"
PROD = ROOT / "kernel" / "src" / "prod" / "mod.rs"
# the one attribute before `mod pkgapp;`, without another item in between
PKGAPP = re.compile(r'#\[cfg\(all\(\s*feature = "dev-pkgapp",[^;{}]*\)\)\]\s*mod pkgapp;')

Features = frozenset[str]
# whether a condition holds for a line in an image with these features
Test = Callable[[str, Features], bool]


class Unread(Exception):
    """Source that this guard does not understand."""


def closing(text: str, open_at: int) -> int:
    """Where the bracket that opens at `open_at` closes."""
    pair = {"{": "}", "(": ")", "[": "]"}[text[open_at]]
    depth = 0
    for i in range(open_at, len(text)):
        if text[i] == text[open_at]:
            depth += 1
        elif text[i] == pair:
            depth -= 1
            if depth == 0:
                return i
    raise Unread(f"unbalanced {text[open_at]} at {text[open_at : open_at + 60]!r}")


def body(text: str, signature: str) -> str:
    """The text between the braces of the fn whose header contains `signature`, without comments."""
    if signature not in text:
        raise Unread(f"no {signature!r} any more")
    text = re.sub(r"//[^\n]*", "", text[text.index(signature) :])
    open_at = text.index("{")
    return text[open_at + 1 : closing(text, open_at)]


class Reader:
    """Conditions as the console writes them, and the features and words that they name."""

    CFG = re.compile(r'\s*(all|any|not|feature|[(),=]|"[^"]*")')
    TOKEN = re.compile(
        r"""\s*(?:
        matches!\(\s*\w+\.split\('\ '\)\.next\(\),\s*Some\((?P<first>"[^"]+"(?:\s*\|\s*"[^"]+")*)\)\s*\)
        | \w+\.starts_with\("(?P<start>[^"]+)"\)
        | \w+\s*==\s*"(?P<whole>[^"]+)"
        | (?:\w+::)*(?P<predicate>is_\w+)\(\w+\)
        | (?P<cfg>cfg!)(?=\()
        | (?P<const>[A-Z][A-Z0-9_]+)\b
        | (?P<bool>true|false)\b
        | (?P<op>&&|\|\||!|\(|\)))""",
        re.X,
    )

    def __init__(self, source: str) -> None:
        self.source = source
        self.features: set[str] = set()
        self.words: set[str] = set()

    def cfg(self, text: str) -> Test:
        """What stands in `cfg(…)`: feature, all, any, not."""
        tokens, at = [], 0
        while text[at:].strip():
            m = self.CFG.match(text, at)
            if not m:
                raise Unread(f"cfg {text!r}")
            tokens.append(m[1])
            at = m.end()

        def one(i: int) -> tuple[Test, int]:
            if tokens[i : i + 2] == ["feature", "="]:
                name = tokens[i + 2].strip('"')
                self.features.add(name)
                return (lambda _, on: name in on), i + 3
            how = {"all": all, "any": any, "not": lambda parts: not any(parts)}[tokens[i]]
            i, parts = i + 1, []
            while tokens[i] != ")":
                part, i = one(i + 1)
                parts.append(part)
                if tokens[i : i + 2] == [",", ")"]:
                    i += 1
            return (lambda line, on: how(p(line, on) for p in parts)), i + 1

        try:
            test, end = one(0)
        except (IndexError, KeyError):
            raise Unread(f"cfg {text!r}") from None
        if end != len(tokens):
            raise Unread(f"cfg {text!r}")
        return test

    def test(self, text: str) -> Test:
        """A bool expression: `||` over `&&` over `!`, brackets, cfg!, the module's constants, and tests of the line."""
        parts: list[Test] = []
        ops: list[str] = []
        at = 0
        while text[at:].strip():
            m = self.TOKEN.match(text, at)
            if not m:
                raise Unread(f"condition at {text[at : at + 60].strip()!r}")
            at = m.end()
            if m["cfg"]:
                end = closing(text, at)
                parts.append(self.cfg(text[at + 1 : end]))
                at = end + 1
            elif m["op"] == "(":
                end = closing(text, m.end() - 1)
                parts.append(self.test(text[at:end]))
                at = end + 1
            elif m["op"]:
                ops.append(m["op"])
                parts.append(None)
            else:
                parts.append(self._atom(m))
        return self._joined(parts, ops, text)

    def _atom(self, m: re.Match) -> Test:
        if m["first"]:
            firsts = set(re.findall(r'"([^"]+)"', m["first"]))
            self.words |= firsts
            return lambda line, _: line.split(" ")[0] in firsts
        if m["start"]:
            start = m["start"]
            self.words.add(start.split(" ")[0])
            return lambda line, _: line.startswith(start)
        if m["whole"]:
            whole = m["whole"]
            self.words.add(whole.split(" ")[0])
            return lambda line, _: line == whole
        if m["bool"]:
            value = m["bool"] == "true"
            return lambda *_: value
        if m["const"]:
            found = re.findall(rf"const {m['const']}: bool = ([^;]+);", self.source)
            if len(found) != 1:
                raise Unread(f"{len(found)} constants named {m['const']}")
            return self.test(found[0])
        found = [t for p in sorted(KCORE.rglob("*.rs")) if f"pub fn {m['predicate']}(" in (t := p.read_text())]
        if len(found) != 1:
            raise Unread(f"{len(found)} functions named {m['predicate']} in kcore")
        return self.test(body(found[0], f"pub fn {m['predicate']}("))

    @staticmethod
    def _joined(parts: list, ops: list[str], text: str) -> Test:
        """`parts` with None where an operator stands, in the order of the text."""
        ops = iter(ops)
        any_of: list[list[Test]] = [[]]
        wants_operand, negate = True, False
        for part in parts:
            op = next(ops) if part is None else None
            if op == "!" and wants_operand:
                negate = not negate
            elif op in ("&&", "||") and not wants_operand:
                if op == "||":
                    any_of.append([])
                wants_operand = True
            elif op is None and wants_operand:
                any_of[-1].append((lambda line, on, t=part: not t(line, on)) if negate else part)
                wants_operand, negate = False, False
            else:
                raise Unread(f"condition {text.strip()!r}")
        if wants_operand:
            raise Unread(f"condition {text.strip()!r}")
        return lambda line, on: any(all(t(line, on) for t in all_of) for all_of in any_of)


def command(reader: Reader, code: str) -> tuple[Test, int]:
    """Whether `command` has an answer: its tests stand one after the other, each returns, and `setting` is what remains."""
    steps: list[tuple[list[Test], Test, bool]] = []
    code = code.strip()
    while code.startswith(("#[", "if ")):
        gates = []
        while code.startswith("#["):
            end = closing(code, 1)
            if not (m := re.fullmatch(r"cfg\((.*)\)", code[2:end], re.S)):
                raise Unread(f"attribute {code[: end + 1]!r} in command()")
            gates.append(reader.cfg(m[1]))
            code = code[end + 1 :].lstrip()
        if not code.startswith("if "):
            raise Unread(f"an attribute on {code[:40]!r} in command()")
        open_at = code.index("{")
        end = closing(code, open_at)
        test, does = code[3:open_at], code[open_at + 1 : end].strip()
        code = code[end + 1 :].lstrip()
        looks = bool(re.search(r"\b(line|is_\w+)\b", test))
        if not re.fullmatch(r"return\s[^;]+;" if looks else r"return;", does) or code.startswith("else"):
            raise Unread(f"command() does more than return after `if {test.strip()}`")
        steps.append((gates, reader.test(test), looks))
    if "setcmd::parse(line)" not in code or re.search(r"\bis_\w+\(|starts_with|cfg", code):
        raise Unread("the end of command() is no longer the setting words alone")
    rest = reader.test("setcmd::is_setting(line)")

    def answers(line: str, on: Features) -> bool:
        for gates, test, looks in steps:
            if all(g(line, on) for g in gates) and test(line, on):
                return looks
        return rest(line, on)

    return answers, sum(looks for _, _, looks in steps) + 1


def mixes(features: set[str]) -> Iterator[Features]:
    for bits in itertools.product((False, True), repeat=len(features)):
        yield frozenset(f for f, bit in zip(sorted(features), bits) if bit)


def check(text: str) -> tuple[list[str], int]:
    """What is wrong in the console's source, and how many families it has."""
    reader = Reader(text)
    accepts = reader.test(body(text, "fn is_word(l: &str) -> bool"))
    answers, families = command(reader, body(text, "fn command(line: &str)"))
    if text.count("Feed::Line(l) if is_word(l) =>") != 1:
        raise Unread("the console no longer asks is_word() alone whether a line is its own")
    wrong = {}
    for on, word in itertools.product(mixes(reader.features), sorted(reader.words)):
        image = f"in an image with {', '.join(sorted(on)) or 'no feature'}"
        # the word alone, with an argument, and a longer word that begins like it
        for line in (word, f"{word} x", f"{word}x", f"{word}x x"):
            if accepts(line, on) and not answers(line, on):
                wrong.setdefault(word, f"{word}: is_word() takes {line!r} and command() has no answer, {image}")
        # a word alone may stay out: `is_word` asks some for an argument, their parsers are cold code
        if answers(f"{word} x", on) and not accepts(f"{word} x", on):
            wrong.setdefault(word, f"{word}: command() answers it and is_word() leaves it out, {image}")
    return list(wrong.values()), families


CLOCK = '#[cfg(feature = "dev-clock")]\n    if setcmd::is_time(line) {'
FS_IF = 'if STORE_WORDS && line.starts_with("fs ") {'
FS_ARM = '(STORE_WORDS && l.starts_with("fs "))'
WIFI_ARM = '(cfg!(feature = "dev-wifi") &&'
SETTING_ARM = "(STORE_WORDS && setcmd::is_setting(l))"
STORE = 'const STORE_WORDS: bool = cfg!(not(feature = "dev-bt"));'
# The guard has to see or refuse each of these changes to the real source, or it guards nothing.
CHANGES = {
    "another feature on an arm": (WIFI_ARM, '(cfg!(feature = "dev-p4up") &&'),
    "another feature on a test": (CLOCK, CLOCK.replace("dev-clock", "dev-bt")),
    "a test without its feature": ('#[cfg(feature = "dev-c6up")]\n    if', "if"),
    "an arm that is gone": ('|| (cfg!(feature = "dev-bt") && l.starts_with("bt "))', ""),
    "a test that is gone": ("if keycmd::is_key(line) {", "if false {"),
    "the setting arm in every image": (SETTING_ARM, "setcmd::is_setting(l)"),
    "the setting arm under another feature": (SETTING_ARM, '(cfg!(feature = "dev-bt") && setcmd::is_setting(l))'),
    "a second cfg above a test": (CLOCK, '#[cfg(feature = "dev-bt")]\n    ' + CLOCK),
    "a test that negates the constant": (FS_IF, FS_IF.replace("STORE", "!STORE")),
    "an arm that negates the constant": (FS_ARM, FS_ARM.replace("STORE", "!STORE")),
    "an arm that negates its feature": (WIFI_ARM, '(!cfg!(feature = "dev-wifi") &&'),
    "an `or` inside an arm": (WIFI_ARM, '((cfg!(feature = "dev-wifi") || true) &&'),
    "the constant the other way round": (STORE, STORE.replace("cfg!(not(feature", "!cfg!(not(feature")),
    "a constant on one side only": (FS_IF, 'if cfg!(feature = "blk") && STORE_WORDS && line.starts_with("fs ") {'),
    "a test inside another": (CLOCK, 'if cfg!(feature = "dev-bt") {\n    ' + CLOCK),
    "an equality that nobody answers": (FS_ARM, FS_ARM + ' || l == "bogus"'),
    "a prefix without its space": ('l.starts_with("c6up ")', 'l.starts_with("c6up")'),
    "a condition at the caller": ("if is_word(l)", "if STORE_WORDS && is_word(l)"),
    "a return before a test": (CLOCK, "if !STORE_WORDS {\n        return;\n    }\n    " + CLOCK),
    "a test that goes on": ("return key(line);", "key(line);"),
}
# and these say the same thing in other words
SAME = {
    "the constant written otherwise": (STORE, STORE.replace('cfg!(not(feature = "dev-bt"))', '!cfg!(feature = "dev-bt")')),
    "an arm twice, once narrower": (FS_ARM, f'(cfg!(feature = "blk") && STORE_WORDS && l.starts_with("fs ")) || {FS_ARM}'),
}


def self_test(text: str) -> list[str]:
    missed = []
    for what, (old, new) in (CHANGES | SAME).items():
        if text.count(old) != 1:
            missed.append(f"self-test: {old!r} stands {text.count(old)} times in the source, not once")
            continue
        try:
            wrong = check(text.replace(old, new))[0]
        except Unread as e:
            wrong = [str(e)]
        if bool(wrong) != (what in CHANGES):
            missed.append(f"self-test: {what} was {f'refused: {wrong[0]}' if wrong else 'not seen'}")
    return missed


def app_words_guarded() -> bool:
    """Whether check.sh still looks for the symbols of the module that holds the `pkg app` words."""
    words = (PROD.parent / "pkgapp.rs").is_file() and "fn word(" in (PROD.parent / "pkgapp.rs").read_text()
    return bool(PKGAPP.search(PROD.read_text())) and words and "prod::pkgapp::" in (ROOT / "check.sh").read_text()


def main() -> int:
    if not app_words_guarded():
        print("sysdev_words_test: check.sh keeps prod::pkgapp:: out of the images, but the `pkg app` words are not that "
              "module behind dev-pkgapp any more", file=sys.stderr)
        return 1
    text = SRC.read_text()
    try:
        wrong, families = check(text)
        if families < 8:
            wrong.append(f"found only {families} families in command(); the parser moved?")
        wrong += self_test(text)
    except Unread as e:
        wrong = [f"not understood: {e}"]
    if wrong:
        print("sysdev_words_test:", *wrong, sep="\n  ", file=sys.stderr)
        return 1
    print(f"sysdev_words_test: ok ({families} families, taken and answered in the same images)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
