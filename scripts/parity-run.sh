#!/bin/bash
# Run the Rust tests mapped to each Python test file and print a table
#   python file -> pass / fail / missing (+ Python and Rust test counts).
# The map is docs/test-parity.tsv (columns: pyfile pytests class note rust).
# Needs Docker and network (crates.io, apt). The repo is mounted read-only;
# the build goes to a cache directory. No KVM needed.
#
#   scripts/parity-run.sh                 # all rows
#   PARITY_ONLY=test_api.py scripts/parity-run.sh   # one Python file
#
# Result: table on stdout and <cache>/parity-<hash>.tsv. Status:
#   pass      all mapped Rust tests passed (at least one ran)
#   FAIL      some mapped Rust test failed or the build failed
#   missing   applicable, but no Rust test maps to it (or the filter ran none)
#   n/a       internal to the Python code base (reason in the map)
#   out       out of scope by decision (GUI Qt, bridge, macOS, dictation...)
# `rust` column in the map: pkg:target:filter, joined with ';'. target is
# lib, bins, or the name of an integration test (e2e, lifecycle); empty means
# every target of the package. filter is a libtest name filter ('+' joins
# several). Counts are Rust tests, not Python cases: compare by area, the
# numbers are not one to one.
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
if [ "${1:-}" != "--inner" ]; then
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  mkdir -p "$cache"
  command -v docker >/dev/null || { echo "FAIL: docker not found" >&2; exit 2; }
  exec docker run --rm --init --memory 6g -e PARITY_ONLY="${PARITY_ONLY:-}" \
    -e PARITY_TIMEOUT="${PARITY_TIMEOUT:-2400}" \
    -v "$repo":/src:ro -v "$cache":/cache "${PARITY_IMAGE:-rust:1-trixie}" \
    bash /src/scripts/parity-run.sh --inner
fi

only=${PARITY_ONLY:-}
tmo=${PARITY_TIMEOUT:-2400}
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends qemu-utils e2fsprogs genisoimage openssh-client bsdextrautils \
  rsync iproute2 nftables procps curl ca-certificates git >/dev/null
export CARGO_HOME=/cache/cargo-parity CARGO_TARGET_DIR=/cache/target-parity
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
rm -rf /tmp/src && mkdir /tmp/src && cp -a /src/Cargo.toml /src/Cargo.lock /src/crates /tmp/src/
cp /src/docs/test-parity.tsv /tmp/map.tsv
cd /tmp/src
hash=$(git -C /src rev-parse --short HEAD 2>/dev/null || echo nohash)

# binaries the e2e tests call
timeout "$tmo" cargo build -q -p msksd -p msks -p msks-testkit

out=/cache/parity-$hash.tsv
printf 'pyfile\tclass\tpytests\trust_passed\trust_failed\tstatus\n' >"$out"
ok_n=0; fail_n=0; miss_n=0; na_n=0; out_n=0

while IFS=$'\t' read -r pyfile pytests class note rust; do
  [ "$pyfile" = pyfile ] && continue
  if [ -n "$only" ] && [ "$only" != "$pyfile" ]; then continue; fi
  passed=0; failed=0; status=
  case "$class" in
    N) status=n/a; na_n=$((na_n + 1)) ;;
    O) status=out; out_n=$((out_n + 1)) ;;
    A)
      if [ -z "$rust" ]; then
        status=missing; miss_n=$((miss_n + 1))
      else
        built_fail=0
        IFS=';' read -ra specs <<<"$rust"
        for s in "${specs[@]}"; do
          IFS=: read -r pkg target filt <<<"$s"
          args=(-p "$pkg")
          case "$target" in
            '') ;;
            lib) args+=(--lib) ;;
            bins) args+=(--bins) ;;
            *) args+=(--test "$target") ;;
          esac
          filters=()
          if [ -n "$filt" ]; then IFS=+ read -ra filters <<<"$filt"; fi
          log=$(mktemp)
          if timeout "$tmo" cargo test -q "${args[@]}" -- --test-threads=1 "${filters[@]}" >"$log" 2>&1; then
            :
          else
            built_fail=1
          fi
          while read -r p f; do passed=$((passed + p)); failed=$((failed + f)); done < <(
            sed -n 's/^test result: [a-zA-Z]*\. \([0-9]*\) passed; \([0-9]*\) failed.*/\1 \2/p' "$log")
          if [ "$built_fail" = 1 ] && [ "$failed" = 0 ]; then failed=$((failed + 1)); fi
          [ "$built_fail" = 1 ] && { echo "--- $pyfile: $s failed" >&2; tail -n 15 "$log" >&2; }
          rm -f "$log"
        done
        if [ "$failed" -gt 0 ]; then status=FAIL; fail_n=$((fail_n + 1))
        elif [ "$passed" -gt 0 ]; then status=pass; ok_n=$((ok_n + 1))
        else status=missing; miss_n=$((miss_n + 1)); fi
      fi ;;
    *) status="?"; ;;
  esac
  printf '%s\t%s\t%s\t%s\t%s\t%s\n' "$pyfile" "$class" "$pytests" "$passed" "$failed" "$status" >>"$out"
done </tmp/map.tsv

echo
column -t -s $'\t' "$out"
echo
echo "summary ($hash): pass=$ok_n FAIL=$fail_n missing=$miss_n n/a=$na_n out-of-scope=$out_n"
echo "table: $out"
[ "$fail_n" = 0 ]
