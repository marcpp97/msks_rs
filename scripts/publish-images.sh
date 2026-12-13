#!/bin/bash
# Build the Alpine images and write the catalog `msks image pull` reads.
#
#   scripts/publish-images.sh [recipe ...]     # default: base dev
#   -> .cache/images/images.json plus the .tar.zst archives
#
# Then upload them as the assets of a release (run by the repository owner):
#   gh release create images-3.22 .cache/images/images.json .cache/images/*.tar.zst \
#      --title "images 3.22" --notes "Alpine 3.22 workspace images"
# `msks image pull` fetches <repo>/releases/latest/download/images.json, so
# mark that release "latest" (the repo must be public for anonymous downloads).
# A relative `url` in the catalog resolves next to images.json.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
out=${IMAGE_OUT:-$repo/.cache/images}
recipes=("$@"); [ ${#recipes[@]} -gt 0 ] || recipes=(base dev)
"$repo/scripts/build-guestd.sh"
for r in "${recipes[@]}"; do "$repo/scripts/build-image.sh" "$r"; done
entries=()
for r in "${recipes[@]}"; do
  . "$repo/images/$r/meta"            # NAME, VERSION, DESCRIPTION
  f=$(ls "$out"/*"-$r-"*.tar.zst 2>/dev/null | head -1)
  [ -f "$f" ] || { echo "FAIL: no archive for $r in $out" >&2; exit 1; }
  sum=$(sha256sum "$f" | cut -d' ' -f1); size=$(stat -c %s "$f")
  entries+=("{\"name\":\"$NAME\",\"version\":\"$VERSION\",\"description\":\"$DESCRIPTION\",\"url\":\"$(basename "$f")\",\"sha256\":\"$sum\",\"size\":$size}")
done
{ printf '{"schema":1,"images":['; (IFS=,; printf '%s' "${entries[*]}"); printf ']}\n'; } > "$out/images.json"
cat "$out/images.json"
echo "wrote $out/images.json; upload with gh release create (see the header of this script)"
