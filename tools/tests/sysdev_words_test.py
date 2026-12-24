#!/usr/bin/env python3
"""Guard (#906, #910): every word family the sys-dev console dispatches in `command` is accepted by `is_word`, in the same images.

A family missing from `is_word` never reaches the console's own parser, so the bench cannot use it. A family whose features
differ between the two is accepted in an image that has no code for it, or refused in one that has. This reads
kernel/src/sysdev.rs, collects the families that `command` tests with the condition each is built under, does the same for the
arms of `is_word`, and compares the conditions over every mix of the features they name.
Run: python3 -I tools/tests/sysdev_words_test.py
"""
import itertools
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
SRC = ROOT / "kernel" / "src" / "sysdev.rs"
KCORE = ROOT / "kcore" / "src"

PREDICATE = re.compile(r"\b(?:\w+::)*(is_\w+)\(")
PREFIX = re.compile(r'starts_with\("([^"]+)"\)')
CONST = re.compile(r"const (\w+): bool = ([^;]+);")
# `setting` is what `command` takes a line for that no family wanted
THE_REST = "is_setting"


def closing(text: str, open_at: int) -> int:
    """Where the bracket that opens at `open_at` closes."""
    pair = {"{": "}", "(": ")"}[text[open_at]]
    depth = 0
    for i in range(open_at, len(text)):
        if text[i] == text[open_at]:
            depth += 1
        elif text[i] == pair:
            depth -= 1
            if depth == 0:
                return i
    raise SystemExit(f"unbalanced {text[open_at]} at {text[open_at : open_at + 60]!r}")


def body(text: str, signature: str) -> str:
    """The text between the braces of the fn whose header contains `signature`."""
    open_at = text.index("{", text.index(signature))
    return text[open_at + 1 : closing(text, open_at)]


def without_comments(text: str) -> str:
    return re.sub(r"//[^\n]*", "", text)


def predicate_words(name: str) -> set[str]:
    """Literal words a kcore predicate tests (`pkg` for `is_pkg`), so a prefix test in `is_word` covers it."""
    for path in KCORE.rglob("*.rs"):
        text = path.read_text()
        m = re.search(rf"fn {name}\(", text)
        if m:
            open_at = text.index("{", m.end())
            return set(re.findall(r'"([a-z0-9_]+)"', text[open_at : open_at + 400]))
    return set()


def names(code: str) -> set[str]:
    """What a test looks for: the predicates, and the word of every literal prefix."""
    return set(PREDICATE.findall(code)) | {p.strip() for p in PREFIX.findall(code)}


class Cfg:
    """A condition in Rust's `cfg` grammar as far as the console uses it: feature, all, any, not."""

    TOKEN = re.compile(r'\s*(all|any|not|feature|[(),=]|"[^"]*")')

    def __init__(self, text: str) -> None:
        self.rest = text.strip()
        self.tree = self._one()
        if self.rest.strip():
            raise SystemExit(f"cfg not understood: {text!r}")

    def _take(self, *want: str) -> str:
        m = self.TOKEN.match(self.rest)
        if not m or (want and m[1] not in want):
            raise SystemExit(f"cfg not understood at {self.rest[:60]!r}")
        self.rest = self.rest[m.end() :]
        return m[1]

    def _one(self) -> tuple:
        op = self._take("all", "any", "not", "feature")
        if op == "feature":
            self._take("=")
            return ("feature", self._take().strip('"'))
        self._take("(")
        parts = [self._one()]
        while self._take(",", ")") == ",":
            if not self.rest.lstrip().startswith(")"):
                parts.append(self._one())
            else:
                self._take(")")
                break
        return (op, *parts)


def features(c: tuple) -> set[str]:
    return {c[1]} if c[0] == "feature" else set().union(*(features(p) for p in c[1:]))


def holds(c: tuple, on: frozenset[str]) -> bool:
    if c[0] == "feature":
        return c[1] in on
    parts = [holds(p, on) for p in c[1:]]
    return {"all": all(parts), "any": any(parts), "not": not any(parts)}[c[0]]


def constants(text: str) -> dict[str, tuple]:
    """The `const NAME: bool = cfg!(…);` of the module."""
    found = {}
    for name, value in CONST.findall(without_comments(text)):
        if m := re.fullmatch(r"cfg!\((.*)\)", value.strip(), re.S):
            found[name] = Cfg(m[1]).tree
    return found


def condition(code: str, consts: dict[str, tuple]) -> tuple:
    """Everything that `code` (operands joined with `&&`) asks of the build."""
    parts = [consts[w] for w in re.findall(r"\b[A-Z][A-Z_]+\b", code) if w in consts]
    for m in re.finditer(r"cfg!\(", code):
        parts.append(Cfg(code[m.end() : closing(code, m.end() - 1)]).tree)
    return ("all", *parts)


def dispatched(code: str, consts: dict[str, tuple]) -> dict[str, tuple]:
    """Each family that `command` answers, with the condition it is built under."""
    found: dict[str, tuple] = {}
    for m in re.finditer(r"(?:#\[cfg\((?P<cfg>.*)\)\]\s*)?\bif (?P<test>[^{]+)\{", without_comments(code)):
        asked = Cfg(m["cfg"]).tree if m["cfg"] else ("all",)
        for name in names(m["test"]):
            found[name] = ("all", asked, condition(m["test"], consts))
    return found


def accepted(code: str, consts: dict[str, tuple]) -> dict[str, tuple]:
    """Each family that `is_word` lets in, with the condition of its arm."""
    code = without_comments(code)
    depth, start, arms = 0, 0, []
    for i, ch in enumerate(code):
        depth += (ch == "(") - (ch == ")")
        if depth == 0 and code.startswith("||", i):
            arms.append(code[start:i])
            start = i + 2
    arms.append(code[start:])
    return {name: condition(arm, consts) for arm in arms for name in names(arm)}


def difference(a: tuple, b: tuple) -> str | None:
    """A mix of features in which the two conditions do not agree."""
    known = sorted(features(a) | features(b))
    for bits in itertools.product((False, True), repeat=len(known)):
        on = frozenset(f for f, bit in zip(known, bits) if bit)
        if holds(a, on) != holds(b, on):
            return f"with {', '.join(sorted(on)) or 'nothing'} of {', '.join(known)}"
    return None


def check(text: str) -> tuple[list[str], int]:
    """What is wrong in the console's source, and how many families it has."""
    consts = constants(text)
    dispatch = dispatched(body(text, "fn command(line: &str)"), consts)
    accept = accepted(body(text, "fn is_word(l: &str) -> bool"), consts)
    wrong, seen = [], {THE_REST}
    for name, built in sorted(dispatch.items()):
        arm = next((n for n in sorted({name} | predicate_words(name)) if n in accept), None)
        if arm is None:
            wrong.append(f"{name}: dispatched in command() but not accepted by is_word()")
            continue
        seen.add(arm)
        if where := difference(built, accept[arm]):
            wrong.append(f"{name}: command() and is_word() are built under different features, {where}")
    wrong += [f"{name}: accepted by is_word() but not dispatched in command()" for name in sorted(accept.keys() - seen)]
    return wrong, len(dispatch)


def self_test(text: str) -> list[str]:
    """The guard has to see each of these changes to the real source, or it guards nothing."""
    changes = {
        "another feature on an arm": ('cfg!(feature = "dev-wifi")', 'cfg!(feature = "dev-p4up")'),
        "another feature on a dispatch": ('#[cfg(feature = "dev-clock")]\n    if', '#[cfg(feature = "dev-bt")]\n    if'),
        "a dispatch without its feature": ('#[cfg(feature = "dev-c6up")]\n    if', "if"),
        "an arm that is gone": ('|| (cfg!(feature = "dev-bt") && l.starts_with("bt "))', ""),
        "a dispatch that is gone": ("if keycmd::is_key(line) {", "if false {"),
    }
    missed = []
    for what, (old, new) in changes.items():
        if old not in text:
            missed.append(f"self-test: the source has no {old!r} any more")
        elif not check(text.replace(old, new))[0]:
            missed.append(f"self-test: {what} was not seen")
    return missed


def main() -> int:
    text = SRC.read_text()
    wrong, families = check(text)
    if families < 8:
        wrong.append(f"found only {families} families in command(); the parser moved?")
    wrong += self_test(text)
    if wrong:
        print("sysdev_words_test:", *wrong, sep="\n  ", file=sys.stderr)
        return 1
    print(f"sysdev_words_test: ok ({families} families, each under the same features on both sides)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
