#!/bin/bash
# Run all backpressure gates (0–10) in order. Mirror of `shen-ocaml`'s
# Makefile + bin/ralph.sh gate sequence, adapted for cargo.
set -euo pipefail

cd "$(dirname "$0")/.."
. scripts/kernel-versions.sh

# The gates run for one kernel: `SHEN_KERNEL=43.4 scripts/gates.sh` for
# another than the default. CI runs every version.
export SHEN_KERNEL="${SHEN_KERNEL:-$(default_kernel)}"
echo "gates: ShenOSKernel $SHEN_KERNEL"

fail=()

run() {
    local label="$1"; shift
    echo
    echo "==== $label ===="
    if "$@"; then
        echo "[$label] PASS"
    else
        echo "[$label] FAIL"
        fail+=("$label")
    fi
}

# Two test tiers, kept distinct (see README "Two test tiers"):
#   * Gate 3 `cargo test --workspace` runs the PORT-AUTHORED tests — the Rust
#     unit tests plus the integration suites under crates/shen-rust/tests/
#     (cli_launcher, primitives_coverage, io_coverage, error_robustness,
#     reader_fuzz, library, and the VM/AOT/JIT differentials). These are ours.
#   * Gate 7 `kernel-tests` runs the CANONICAL vendored ShenOSKernel
#     conformance suite (kernel/tests/<version>/) end to end through the
#     binary. That suite is NOT modified by the port; it is the conformance
#     bar, separate from the port-authored regression net.
run "Gate 0: shengen-codegen" scripts/shengen-codegen.sh
run "Gate 1: fmt + clippy"  bash -c "cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings"
# The release binary too: the CLI tests prefer it, and a stale one may have
# been built for another kernel.
run "Gate 2: build"          bash -c "cargo build --workspace && cargo build --release --bin shen-rust"
run "Gate 3: test (port-authored)" cargo test --workspace
run "Gate 4: shen-check"     scripts/shen-check.sh
run "Gate 5: tcb-audit"      scripts/tcb-audit.sh
run "Gate 6: kernel-aot-audit" scripts/kernel-aot-audit.sh
run "Gate 7: kernel-tests (canonical)" scripts/kernel-tests.sh
run "Gate 8: kernel-tests-debug" scripts/kernel-tests.sh --debug
run "Gate 9: kernel-tests-debug-gc" scripts/kernel-tests.sh --debug-gc
run "Gate 10: cedar-equiv"    scripts/shen-cedar-equiv.sh
# Lean boot (no default features). The kernel's initialiser calls bound?,
# which AOT code lowers to value/or. That primitive has to be registered
# before shen.initialise. The feature matrix and wasm32 runs live in CI
# job `lean-boot`; this gate is the fast native check.
run "Gate 11: lean-boot"     cargo test -p shen-rust --test lean_boot --no-default-features

echo
if [ ${#fail[@]} -eq 0 ]; then
    echo "ALL GATES GREEN"
    exit 0
fi
echo "FAILED: ${fail[*]}"
exit 1
