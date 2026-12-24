#!/usr/bin/env python3
"""No build script hands the linker a path of this checkout (#737).

Cargo keeps what a build script printed and does not run it again when the checkout moves, so an absolute path in a link argument
goes stale in a build directory that a worktree slot takes over: "cannot find linker script <old slot>/link.ld". A path relative
to the workspace root is right everywhere (rustc links there), and OUT_DIR is rewritten by cargo itself.
"""
import pathlib
import re
import subprocess
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[1]
FROM_MANIFEST = re.compile(r'let (?:mut )?(\w+)\s*=\s*[^;]*"CARGO_MANIFEST_DIR"')
MADE_OF = re.compile(r"let (?:mut )?(\w+)\s*=\s*(.*?);\n", re.S)
READ = re.compile(r"\bread(?:_to_string)?\(\s*format!\([^()]*\)\s*\)")
LINK_LINE = re.compile(r'println!\(\s*"cargo::?rustc-link-[^"]*"[^;]*;')


def interpolates(code: str, names: set[str]) -> bool:
    return any(re.search(rf"\{{{n}\b|,\s*&?{n}\b", code) for n in names)


def offending(source: str) -> list[str]:
    """The lines that put the crate's own directory into a link argument, directly or through another name."""
    source = re.sub(r"//[^\n]*", "", source)
    tainted = set(FROM_MANIFEST.findall(source))
    for name, value in MADE_OF.findall(source):
        # a path below the crate's directory; the text of a file that is read from there is not one
        if interpolates(READ.sub("", value), tainted):
            tainted.add(name)
    return [m[0] for m in LINK_LINE.finditer(source) if interpolates(m[0], tainted)]


class BuildScripts(unittest.TestCase):
    def test_no_link_argument_names_the_checkout(self) -> None:
        files = subprocess.run(
            ["git", "-C", str(ROOT), "ls-files", "*build.rs"], capture_output=True, text=True, check=True
        ).stdout.split()
        self.assertGreater(len(files), 15)
        for f in files:
            with self.subTest(f):
                self.assertEqual(offending((ROOT / f).read_text()), [])

    def test_the_old_ways_are_seen(self) -> None:
        dir_line = 'let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();\n'
        for bad in (
            'println!("cargo:rustc-link-arg=-T{dir}/link.ld");',
            'println!("cargo::rustc-link-arg-bins=-T{}/link.ld", dir);',
            'let ld = format!("{dir}/link.ld");\nprintln!("cargo:rustc-link-arg=-T{ld}");',
            'let ld = if plain { format!("{dir}/link.ld") } else { std::fs::read_to_string(format!("{dir}/x")).unwrap() };\n'
            'println!("cargo:rustc-link-arg=-T{ld}");',
            'println!("cargo:rustc-link-search={dir}");',
        ):
            with self.subTest(bad):
                self.assertEqual(len(offending(dir_line + bad)), 1)

    def test_the_right_ways_pass(self) -> None:
        for good in (
            'println!("cargo:rustc-link-arg=-Tprobe-psram/link.ld");',
            'let out = std::env::var("OUT_DIR").unwrap();\nprintln!("cargo:rustc-link-arg=-T{out}/link.ld");',
            'let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();\n'
            'let keys = std::fs::read_to_string(format!("{dir}/keys.txt")).unwrap();\n'
            'println!("cargo:rustc-link-arg=--defsym=keys={}", keys.len());',
        ):
            with self.subTest(good):
                self.assertEqual(offending(good), [])


if __name__ == "__main__":
    unittest.main()
