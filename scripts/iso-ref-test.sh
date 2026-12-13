#!/usr/bin/env bash
# Checks the built-in ISO writer (msks-vmm/src/iso.rs) against cdrkit's own
# reader (isoinfo) and against an image mkisofs makes from the same files.
# Needs Docker and network for apk. Run from the repo root.
set -euo pipefail
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-1} CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0
MSKS_ISO_OUT="$d/ours.iso" cargo test -q -p msks-vmm iso::tests::write_sample -- --ignored --test-threads=1
printf '#cloud-config\nusers: []\n' > "$d/user-data"; printf 'instance-id: abc\n' > "$d/meta-data"
docker run --rm -v "$d:/w" alpine:3.22 sh -c '
set -e
apk add -q cdrkit >/dev/null
cd /w
mkisofs -quiet -output ref.iso -volid cidata -joliet -rock user-data meta-data
for i in ours ref; do
  echo "== $i"
  isoinfo -d -i $i.iso | grep -E "Volume id|Joliet|Rock Ridge|Logical block size"
  isoinfo -l -R -i $i.iso | grep -E "user-data|meta-data" | awk "{print \$1, \$5, \$NF}"
  isoinfo -l -J -i $i.iso | grep -E "user-data|meta-data" | awk "{print \$5, \$NF}"
  isoinfo -R -x /user-data -i $i.iso | md5sum
  isoinfo -J -x /meta-data -i $i.iso | md5sum
  isoinfo -x "/USER_DATA.;1" -i $i.iso | md5sum
done' | tee "$d/out.txt"
