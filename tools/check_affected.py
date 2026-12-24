#!/usr/bin/env python3
"""Targeted check for the packages a change touches (#808): `./check.sh --affected [--base <ref>] [--dry-run]`.

Development speed-up only. It is NOT the gate: `./check.sh` (or `--full`) stays the gate at integration and push, and
this never leaves a stamp. The plan comes from `cargo metadata` of every workspace (root, boot, c6, sdk, coreapps,
bench): changed files map to the local package that owns them, the reverse dependency closure is the affected set,
and each affected workspace runs its own check.sh (the root workspace runs the targeted steps below). Files outside
every package (tools, build.sh, check.sh, hooks) are classified by prefix; infra files say "run the full gate".

    check_affected.py [--base REF] [--dry-run] [--json]   # base default: merge-base with origin/main, else HEAD~1
"""
import json
import os
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WORKSPACES = [".", "boot", "c6", "sdk", "coreapps", "bench"]
HOST = "x86_64-unknown-linux-gnu"
TARGET = "riscv32imac-unknown-none-elf"
# The crates the full gate tests on the host (check.sh, "host tests") and lints with --all-targets on the host.
# the link host with Bluetooth (#873); the line of HOST_TESTED runs it without, as it ships
LINK_BT = ["cargo", "test", "--locked", "-q", "-p", "lichen-link-host", "--features", "bt-test", "--target", "x86_64-unknown-linux-gnu"]
HOST_TESTED = ["lichen-kcore", "lichen-abi", "lichen-gfx", "lichen-audio", "lichen-ui", "lichen-link", "lichen-bt", "lichen-fs", "lichen-rng", "meshcore-proto", "lichen-net", "lichen-link-host", "lichen-platform-esp32p4"]
# The vendored littlefs, a workspace of its own (#969).
LITTLEFS = ["cargo", "test", "--locked", "-q", "--manifest-path", "third_party/littlefs/Cargo.toml", "--target", HOST, "--target-dir", "target/littlefs"]
# What the stack check of the services and core apps reads besides their code (#970). boot/stack_check.py uses the parser too.
STACK_PARSER = "tools/stack_depth.py"
STACK_TOOL = ("tools/image_stack.", STACK_PARSER, "tools/sysbundle.py")
STACK_FILES = (*STACK_TOOL, "apps/sys.ld.in", "apps/sys-prod.json", "sdk/Cargo.toml", "sdk/Cargo.lock", "coreapps/Cargo.toml", "coreapps/Cargo.lock", "coreapps/.cargo/config.toml", "tools/app_ld_flags.sh")
# The SDK's examples are a workspace of their own that sdk/check.sh builds (their .cargo/config.toml counts from their directory).
EXAMPLES = "sdk/examples/"
SDK_WORKSPACE = ("sdk/Cargo.", "sdk/check.sh")  # its manifest, lock file and check belong to no package
BUILD_EXAMPLES = ["bash", "-c", "cd sdk/examples && cargo build --locked -q --release"]
# The image crates (the library crates reach them through the reverse closure): build the two main profiles and run the image check.
IMAGE_CRATES = {"lichen-kernel", "heartbeat", "attacker", "worker", "rogue", "echo-svc", "gfx-svc", "rogue-svc", "fs-svc", "rng-svc", "net-svc", "audio-svc"}
# The images `./build.sh esp32p4` writes (prod and the check halves), with the gate's own check of each: a second an image. It
# finds what builds and boots nowhere, a pointer to cold code in resident data for one.
_OUT, _CHECK = "target/lichen/esp32p4/kernel", ["python3", "-I", "tools/check_image.py"]
IMAGE_CHECKS = [[*_CHECK, "--prod", "--flash-only", "--kcold", f"{_OUT}.elf", f"{_OUT}.slot.bin"],
                *([*_CHECK, "--ram-run", f"{_OUT}-check-{h}.elf", f"{_OUT}-check-{h}.bin"] for h in "abc"),
                *([*_CHECK, "--ram-text", f"{_OUT}{k}.elf"] for k in ("", "-check-a", "-check-b", "-check-c"))]
# The list of functions built for speed reads these sources (#976).
HOT_SOURCES = ("kernel/src/", "kcore/src/")
HOT_TEST = ["python3", "-I", "tools/test_hot_functions.py"]
INFRA = ("check.sh", "build.sh", "tools/gate/", ".claude/hooks/", ".claude/settings", ".claude/agent-wt.conf", "orchestration/tools/", "tools/gate_clippy.sh", "tools/par.py", "tools/pool.sh", "tools/service-profiles.txt", "tools/app_ld_flags.sh", "rust-toolchain.toml", "Cargo.toml", "Cargo.lock")


def service_profiles(path=os.path.join(ROOT, "tools", "service-profiles.txt")):
    """[(profile, {services})] of the build profiles that link system services their own way; check.sh builds them all."""
    with open(path) as f:
        rows = [line.split() for line in f if line.strip() and not line.startswith("#")]
    return [(r[0], set(r[1:])) for r in rows]


def run(cmd, cwd=ROOT):
    return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True).stdout


def changed_files(base):
    if base is None:
        try:
            base = run(["git", "merge-base", "HEAD", "origin/main"]).strip()
        except subprocess.CalledProcessError:
            base = "HEAD~1"
    files = set(run(["git", "diff", "--name-only", base]).split("\n"))  # committed since base plus the working tree
    files |= set(run(["git", "ls-files", "-o", "--exclude-standard"]).split("\n"))
    return sorted(f for f in files if f)


def load_workspaces():
    """[{name, dir (repo-relative, '' for the root package), ws, deps: set(names)}] for every local package."""
    pkgs = []
    for ws in WORKSPACES:
        out = run(["cargo", "metadata", "--no-deps", "--offline", "--format-version", "1"], cwd=os.path.join(ROOT, ws))
        for p in json.loads(out)["packages"]:
            d = os.path.relpath(os.path.dirname(p["manifest_path"]), ROOT)
            pkgs.append({"name": p["name"], "dir": "" if d == "." else d, "ws": ws,
                         "deps": {x["name"] for x in p["dependencies"] if x.get("path")}})
    pkgs.append({"name": "littlefs", "dir": "third_party/littlefs", "ws": "third_party/littlefs", "deps": set()})
    return pkgs


def owner(path, pkgs):
    best = None
    for p in pkgs:
        d = p["dir"]
        if d and (path == d or path.startswith(d + "/")) and (best is None or len(d) > len(best["dir"])):
            best = p
    return best


def plan(files, pkgs):
    """The ordered commands and the notes for changed `files`. Pure: tested without a repository."""
    by_name = {p["name"]: p for p in pkgs}
    seeds, notes = set(), []
    py = sh = rs = infra = False
    stack = any(f.startswith(STACK_FILES) for f in files)
    for f in files:
        p = owner(f, pkgs)
        if p:
            seeds.add(p["name"])
            rs |= f.endswith((".rs", ".toml", ".ld", ".in", ".json"))
        elif f.startswith(INFRA):
            infra = True
        elif f.startswith("tools/tests/"):
            sh = True
        elif f.startswith("tools/") and f.endswith(".py"):
            py = True
        elif f.endswith(".rs"):
            rs = True
    # reverse closure: whoever depends on an affected package is affected
    affected = set(seeds)
    grew = True
    while grew:
        grew = False
        for p in pkgs:
            if p["name"] not in affected and p["deps"] & affected:
                affected.add(p["name"])
                grew = True
    cmds = []
    if rs:
        cmds.append(["cargo", "fmt", "--all", "--", "--check"])
    if any(f.startswith(HOT_SOURCES) for f in files) and not py:  # `py` runs every test of tools/
        cmds.append(HOT_TEST)
    host = [c for c in HOST_TESTED if c in affected]
    if host:
        pa = [a for c in host for a in ("-p", c)]
        cmds.append(["cargo", "test", "--locked", "-q", *pa, "--target", HOST])
    if "lichen-link-host" in affected:
        cmds.append(LINK_BT)
    if "littlefs" in affected:
        cmds.append(LITTLEFS)
    if affected & IMAGE_CRATES:
        cmds.append(["./build.sh", "qemu-virt"])
        cmds.append(["./build.sh", "esp32p4"])
        cmds += IMAGE_CHECKS
        cmds += [["./build.sh", "esp32p4", profile] for profile, services in service_profiles() if services & affected]
        notes.append("images: prod, check and changed services' profiles only; the other bench/probe profiles and their image checks, the stays-out guards, the kernel's stack and the QEMU harness are the full gate's")
    # after the builds: the app and service lines lint against the linker scripts the builds write
    root = [n for n in sorted(affected) if by_name[n]["ws"] == "."]
    if root:
        cmds.append(["tools/gate_clippy.sh", *root])
    for ws in WORKSPACES[1:]:
        if any(by_name[n]["ws"] == ws for n in affected) or (ws == "boot" and STACK_PARSER in files) \
                or (ws == "sdk" and any(f.startswith((EXAMPLES, *SDK_WORKSPACE)) for f in files)):
            cmds.append([f"./{ws}/check.sh"])
    if affected & IMAGE_CRATES or stack or any(by_name[n]["ws"] == "coreapps" for n in affected):
        if not affected & IMAGE_CRATES:
            cmds.append(["./build.sh", "esp32p4", "links"])
        cmds.append(["python3", "-I", "tools/image_stack.py", "bundle"])
    built = ["./sdk/check.sh"] in cmds
    if built or any(f.startswith(STACK_TOOL) for f in files):
        cmds += [] if built else [BUILD_EXAMPLES]
        cmds.append(["python3", "-I", "tools/image_stack.py", "examples"])
    if py:
        cmds.append(["python3", "-I", "-m", "unittest", "discover", "-s", "tools", "-p", "test_*.py"])
    if sh:
        notes.append("tools/tests/*.sh changed: run the named test with bash (the full gate runs them all)")
    if infra:
        notes.append("INFRA files changed (check.sh, build.sh, gate, hooks, root Cargo files): this plan is not enough, run ./check.sh --full")
    if not cmds and not notes:
        notes.append("no code package affected (docs or data only): nothing to run")
    return {"affected": sorted(affected), "commands": cmds, "notes": notes}


def main(argv):
    base, dry, as_json = None, False, False
    it = iter(argv)
    for a in it:
        if a == "--base":
            base = next(it, None)
            if not base:
                print("--base needs a ref", file=sys.stderr)
                return 2
        elif a == "--dry-run":
            dry = True
        elif a == "--json":
            as_json, dry = True, True
        else:
            print(f"unknown argument {a}", file=sys.stderr)
            return 2
    files = changed_files(base)
    pl = plan(files, load_workspaces())
    if as_json:
        print(json.dumps({"files": files, **pl}))
        return 0
    print(f"check --affected: {len(files)} changed file(s); affected packages: {', '.join(pl['affected']) or 'none'}")
    for n in pl["notes"]:
        print(f"note: {n}")
    for c in pl["commands"]:
        print("== " + " ".join(c))
        if not dry:
            r = subprocess.run(c, cwd=ROOT)
            if r.returncode:
                print(f"check --affected: FAILED ({' '.join(c)})", file=sys.stderr)
                return r.returncode
    print("\ncheck --affected: OK (targeted run, not the gate: no stamp; ./check.sh is the gate)" if not dry else "\n(dry run)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
