#!/bin/sh
# Minimal NoCloud consumer: `#!` scripts only (plain or in a MIME multipart).
# A cloud-config part is reported and skipped. Run-once keys off instance-id.
# On every exit it writes /run/msks/seed-done: msks-guestd --seed-gate holds
# commands until then, so they find the shares, accounts and keys in place.
mkdir -p /run/msks
trap 'touch /run/msks/seed-done' EXIT
dev=$(findfs LABEL=cidata 2>/dev/null) || exit 0
mkdir -p /run/seed /var/lib/msks
mount -t iso9660 -o ro "$dev" /run/seed 2>/dev/null || { echo "msks-seed: cannot mount $dev (iso9660 missing?)" >&2; exit 0; }

iid=$(sed -n 's/^instance-id: *//p' /run/seed/meta-data 2>/dev/null)
host=$(sed -n 's/^local-hostname: *//p' /run/seed/meta-data 2>/dev/null)
if [ -n "$host" ]; then hostname "$host"; echo "$host" > /etc/hostname; fi

run_userdata() {
  d=/run/ud; rm -rf "$d"; mkdir -p "$d"
  if head -n1 "$1" | grep -q '^#!'; then
    cp "$1" "$d/00"
  elif head -n5 "$1" | grep -qi '^Content-Type: *multipart'; then
    awk -v dir="$d" '
      NR <= 10 && /boundary=/ && b == "" { s=$0; sub(/.*boundary="?/,"",s); sub(/["; \r].*/,"",s); b="--" s; next }
      b != "" && ($0 == b || $0 == b "--" || $0 == b "\r" || $0 == b "--\r") {
        if (out != "") close(out); out=""; script=0; body=0; n++; next }
      b == "" { next }
      !body && /^[Cc]ontent-[Tt]ype:/ { script = ($0 ~ /x-shellscript/); next }
      !body && /^\r?$/ { body=1; if (script) out=sprintf("%s/%02d", dir, n); next }
      body && out != "" { print > out }
    ' "$1"
  else
    echo "msks-seed: user-data is neither a script nor a multipart; skipped" >&2
  fi
  for f in "$d"/*; do
    [ -f "$f" ] || continue
    chmod 755 "$f"; "$f" || echo "msks-seed: $f exited $?" >&2
  done
}

if [ "$(cat /var/lib/msks/instance-id 2>/dev/null)" != "$iid" ]; then
  [ -f /run/seed/user-data ] && run_userdata /run/seed/user-data
  echo "$iid" > /var/lib/msks/instance-id
fi
# The identity plants a per-boot script here (cloud-init's layout).
for f in /var/lib/cloud/scripts/per-boot/*; do
  [ -x "$f" ] && "$f"
done
umount /run/seed 2>/dev/null
exit 0
