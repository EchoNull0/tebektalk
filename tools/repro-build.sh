#!/bin/sh
# Builds the release binary so that the same source and toolchain give the
# same bytes wherever it is built: paths are mapped to fixed names.
# usage: tools/repro-build.sh OUT-FILE   (run from the source directory)
set -eu
out=$1
src=$(pwd)
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export CARGO_TARGET_DIR="$src/target-repro"
export RUSTFLAGS="--remap-path-prefix=$src=/build/tebektalk --remap-path-prefix=$cargo_home=/build/cargo -C codegen-units=1"
cargo build --release --locked
cp "$CARGO_TARGET_DIR/release/tebektalk" "$out"
