#!/usr/bin/env python3
"""Guard (#906): every word family the sys-dev console dispatches in `command` is accepted by `is_word`.

A family missing from `is_word` never reaches the console's own parser, so the bench cannot use it. This reads
kernel/src/sysdev.rs, collects the predicates and literal prefixes that `command` tests, and checks each one is also
tested in `is_word`. Run: python3 -I tools/tests/sysdev_words_test.py
"""
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[2]
SRC = ROOT / "kernel" / "src" / "sysdev.rs"
KCORE = ROOT / "kcore" / "src"

PREDICATE = re.compile(r"\b(?:\w+::)*(is_\w+)\(")
PREFIX = re.compile(r'starts_with\("([^"]+)"\)')


def body(text: str, signature: str) -> str:
    """The text of the fn whose header contains `signature`, from its opening brace to the matching close."""
    start = text.index(signature)
    open_at = text.index("{", start)
    depth = 0
    for i in range(open_at, len(text)):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return text[open_at : i + 1]
    raise SystemExit(f"unbalanced braces after {signature}")


def predicate_words(name: str) -> set[str]:
    """Literal words a kcore predicate tests (`pkg` for `is_pkg`), so a prefix test in `is_word` covers it."""
    for path in KCORE.rglob("*.rs"):
        text = path.read_text()
        m = re.search(rf"fn {name}\(", text)
        if m:
            open_at = text.index("{", m.end())
            return set(re.findall(r'"([a-z0-9_]+)"', text[open_at : open_at + 400]))
    return set()


def families(code: str) -> tuple[set[str], set[str]]:
    return set(PREDICATE.findall(code)), set(PREFIX.findall(code))


def main() -> int:
    text = SRC.read_text()
    dispatch = body(text, "fn command(line: &str)")
    accept = body(text, "fn is_word(l: &str) -> bool")
    preds, prefixes = families(dispatch)
    accept_preds, accept_prefixes = families(accept)

    missing = []
    for pred in sorted(preds - {"is_word"}):
        if pred in accept_preds:
            continue
        words = predicate_words(pred)
        if words and words & {w.strip() for w in accept_prefixes}:
            continue
        missing.append(pred)
    missing += sorted(f"starts_with({p!r})" for p in prefixes if p not in accept_prefixes)
    if not preds and not prefixes:
        print("sysdev_words_test: found no families in command(); the parser moved?", file=sys.stderr)
        return 1
    if missing:
        print("sysdev_words_test: dispatched in command() but not accepted by is_word():", file=sys.stderr)
        for m in missing:
            print(f"  {m}", file=sys.stderr)
        return 1
    print(f"sysdev_words_test: ok ({len(preds)} predicates, {len(prefixes)} prefixes covered)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
