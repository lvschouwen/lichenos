#!/usr/bin/env bash
# tools/fuzz.sh <target|all> <seconds> (#810): the cargo-fuzz targets of kcore/fuzz, host only, nightly. Not in check.sh;
# tools/ci/run.sh --fuzz starts it on an idle machine. Each target runs for at most <seconds> (libFuzzer's
# -max_total_time); a crash input lands under kcore/fuzz/artifacts and the run fails: turn it into a regression test
# in the crate before fixing. The corpus (kcore/fuzz/corpus, gitignored) is seeded from the crate's own fixtures.
set -uo pipefail
top=$(cd "$(dirname "$0")/.." && pwd)
fz="$top/kcore/fuzz"
targets=(elf_install apppkg updsig)
want=${1:-}
secs=${2:-}
if ! [[ $secs =~ ^[0-9]{1,5}$ ]] || [ "${secs:-0}" -lt 1 ]; then
  echo "usage: tools/fuzz.sh <${targets[*]}|all> <seconds>" >&2
  exit 2
fi
if [ "$want" = all ]; then
  run=("${targets[@]}")
else
  case " ${targets[*]} " in
    *" $want "*) run=("$want") ;;
    *) echo "fuzz: unknown target '$want' (${targets[*]})" >&2; exit 2 ;;
  esac
fi
cargo +nightly fuzz --version >/dev/null 2>&1 || { echo "fuzz: needs cargo-fuzz and the nightly toolchain" >&2; exit 2; }
# seeds: the ELF fixtures for the loader; the other targets start from nothing and the signed shapes come from mutation
mkdir -p "$fz/corpus/elf_install"
for f in "$top"/kcore/src/elf/*.elf; do cp -n "$f" "$fz/corpus/elf_install/" 2>/dev/null || :; done
rc=0
for t in "${run[@]}"; do
  echo "== fuzz $t for ${secs}s"
  (cd "$fz" && cargo +nightly fuzz run "$t" -- -max_total_time="$secs" -rss_limit_mb=2048) || { echo "fuzz: $t FAILED" >&2; rc=1; }
done
exit $rc
