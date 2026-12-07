#!/bin/sh
# Downloads the avatar face-tracking kit into DIR, for `serve --avatar-kit DIR`:
# MediaPipe's tasks-vision runtime (npm, Apache-2.0) and its face landmarker
# model (Google, Apache-2.0). Both are checked against fixed SHA-256 sums, so
# a changed file is refused rather than served to every browser.
#
# usage: tools/fetch-avatar-kit.sh DIR
set -eu

DIR=${1:?usage: fetch-avatar-kit.sh DIR}
VERSION=1.3.0
NPM_URL=https://registry.npmjs.org/@mediapipe/tasks-vision/-/tasks-vision-$VERSION.tgz
NPM_SHA=3cd0ef3e0e24d772580eb79c021c971d6efa0f8406bd72ae0c5b46acc9209e7a
MODEL_URL=https://storage.googleapis.com/mediapipe-models/face_landmarker/face_landmarker/float16/1/face_landmarker.task
MODEL_SHA=64184e229b263107bc2b804c6625db1341ff2bb731874b0bcc2fe6544e0bc9ff

sha() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1
}

check() {
  got=$(sha "$1")
  if [ "$got" != "$2" ]; then
    echo "$1: SHA-256 $got, expected $2; not using it" >&2
    exit 1
  fi
}

work=$(mktemp -d "${TMPDIR:-/tmp}/avatar-kit.XXXXXX")
trap 'rm -rf "$work"' EXIT

curl -fsSL -o "$work/tasks-vision.tgz" "$NPM_URL"
check "$work/tasks-vision.tgz" "$NPM_SHA"
curl -fsSL -o "$work/face_landmarker.task" "$MODEL_URL"
check "$work/face_landmarker.task" "$MODEL_SHA"

tar -xzf "$work/tasks-vision.tgz" -C "$work" \
  package/vision_bundle.mjs package/wasm/vision_wasm_internal.js \
  package/wasm/vision_wasm_internal.wasm package/LICENSE package/NOTICE

mkdir -p "$DIR"
cp "$work/package/vision_bundle.mjs" "$work/package/wasm/vision_wasm_internal.js" \
  "$work/package/wasm/vision_wasm_internal.wasm" "$work/face_landmarker.task" "$DIR/"
cp "$work/package/LICENSE" "$DIR/LICENSE-mediapipe"
cp "$work/package/NOTICE" "$DIR/NOTICE-mediapipe"
echo "avatar kit (MediaPipe tasks-vision $VERSION, face landmarker) in $DIR"
