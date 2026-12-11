#!/bin/bash
# The original's HTTP-level API tests against msksd (Rust), through
# msks_rs_adapter.py. Needs Docker and network; no KVM.
#
#   scripts/py-api-adapter/run.sh                       # the default files
#   ADAPTER_FILES="test_api.py" scripts/py-api-adapter/run.sh
#
# Result: a table (file, passed, failed, errors) on stdout and the full pytest
# output in <cache>/py-api-adapter-<hash>.log. Failures are expected for tests
# that look inside Python (stub microvm calls, app.state): class them N/A in
# docs/test-parity.tsv; the rest are real divergences to fix.
# Needs reference/msks-python (git clone https://github.com/mcdonc/msks reference/msks-python);
# it is git-ignored, so a `git archive` copy must have it copied in by hand.
set -euo pipefail
repo=$(cd "$(dirname "$0")/../.." && pwd)
if [ "${1:-}" != "--inner" ]; then
  cache=${REAL_VM_CACHE:-$repo/.cache/real-vm}
  mkdir -p "$cache"
  [ -d "$repo/reference/msks-python/src/msks/tests" ] || { echo "FAIL: reference/msks-python missing" >&2; exit 2; }
  exec docker run --rm --init --memory 6g \
    -e ADAPTER_FILES="${ADAPTER_FILES:-}" -e ADAPTER_TIMEOUT="${ADAPTER_TIMEOUT:-2400}" \
    -v "$repo":/src:ro -v "$cache":/cache "${ADAPTER_IMAGE:-rust:1-trixie}" \
    bash /src/scripts/py-api-adapter/run.sh --inner
fi
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq >/dev/null
apt-get install -y -qq --no-install-recommends python3 python3-venv python3-pip qemu-utils e2fsprogs \
  genisoimage openssh-client bsdextrautils rsync iproute2 nftables procps curl ca-certificates git >/dev/null
export CARGO_HOME=/cache/cargo-parity CARGO_TARGET_DIR=/cache/target-parity
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} CARGO_INCREMENTAL=0
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
# The adapter makes a qcow2 base image with qemu-img (qemu-utils, installed above).
rm -rf /tmp/src && mkdir /tmp/src && cp -a /src/Cargo.toml /src/Cargo.lock /src/crates /tmp/src/
cd /tmp/src
hash=$(git -C /src rev-parse --short HEAD 2>/dev/null || echo nohash)
timeout "${ADAPTER_TIMEOUT:-2400}" cargo build -q -p msksd -p msks-testkit
export MSKSD_BIN=$CARGO_TARGET_DIR/debug/msksd FAKE_CH_BIN=$CARGO_TARGET_DIR/debug/fake-ch

cp -a /src/reference/msks-python /tmp/py
# The original needs Python >= 3.14 (pyproject.toml): uv fetches it and
# installs the locked dependencies, so the Debian python is not used at all.
python3 -m venv /tmp/uvenv && /tmp/uvenv/bin/pip install -q uv \
  || { echo "FAIL: could not install uv" >&2; exit 3; }
export PATH=/tmp/uvenv/bin:$PATH UV_PROJECT_ENVIRONMENT=/tmp/venv UV_PYTHON_PREFERENCE=only-managed
( cd /tmp/py && uv python install 3.14 && uv sync --frozen --no-dev && \
  uv pip install --python /tmp/venv/bin/python pytest pytest-asyncio pytest-timeout ) >/tmp/uv.log 2>&1 \
  || { echo "FAIL: could not set up the original's environment with uv:" >&2; tail -n 25 /tmp/uv.log >&2; exit 3; }
. /tmp/venv/bin/activate
export PYTHONPATH=/src/scripts/py-api-adapter:/tmp/py/src/msks/tests
files=${ADAPTER_FILES:-test_api.py test_clone_api.py test_proxy_api.py test_egress_api.py test_forward_api.py test_console_api.py}
log=/cache/py-api-adapter-$hash.log
: >"$log"
printf '%-28s %7s %7s %7s\n' file passed failed errors
for f in $files; do
  p=/tmp/py/src/msks/tests/$f
  [ -f "$p" ] || { printf '%-28s missing\n' "$f"; continue; }
  timeout 900 python -m pytest -p msks_rs_adapter -o addopts="" -q --timeout=60 -p no:cacheprovider "$p" >>"$log" 2>&1 || true
  line=$(tail -1 "$log")
  # grep exits 1 on no match, which `set -e` + pipefail would turn into a silent exit.
  pass=$(echo "$line" | grep -o '[0-9]* passed' | cut -d' ' -f1 || true); fail=$(echo "$line" | grep -o '[0-9]* failed' | cut -d' ' -f1 || true); err=$(echo "$line" | grep -o '[0-9]* error' | cut -d' ' -f1 || true)
  printf '%-28s %7s %7s %7s\n' "$f" "${pass:-0}" "${fail:-0}" "${err:-0}"
done
echo "log: $log"
