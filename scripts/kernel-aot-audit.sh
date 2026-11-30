#!/bin/bash
# Gate 6: kernel-AOT audit.
# Regenerate the per-kernel-file AOT modules of every kernel in
# kernel/VERSIONS into a scratch directory and diff the trees against the
# committed ones. Fails if any module has drifted from what klcompile would
# produce now (someone hand-edited a generated file, or klcompile changed
# without regenerating), or if the committed tree has extra files. The only
# hand-written file is crates/shen-rust/src/aot/kernel/mod.rs.
set -euo pipefail

cd "$(dirname "$0")/.."

KERNEL_AOT_DIR="crates/shen-rust/src/aot/kernel"
SCRATCH=$(mktemp -d -t kernel-aot-XXXXXX)
trap "rm -rf $SCRATCH" EXIT

echo "kernel-aot-audit: regenerating to $SCRATCH"
scripts/codegen-kernel-aot.sh "$SCRATCH"

if ! diff -ru -x mod.rs "$KERNEL_AOT_DIR" "$SCRATCH" >"$SCRATCH.diff" \
    || ! (cd "$SCRATCH" && for f in */mod.rs; do diff -u "$OLDPWD/$KERNEL_AOT_DIR/$f" "$f" || exit 1; done); then
    head -60 "$SCRATCH.diff"
    rm -f "$SCRATCH.diff"
    echo "kernel-aot-audit: FAIL — run scripts/codegen-kernel-aot.sh and re-commit."
    exit 1
fi
rm -f "$SCRATCH.diff"

echo "kernel-aot-audit: OK"
