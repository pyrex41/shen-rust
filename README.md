# shen-rust

[![CI](https://github.com/pyrex41/shen-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/pyrex41/shen-rust/actions/workflows/ci.yml)

A port of the [Shen](https://shenlanguage.org/) programming language to Rust,
with native [AWS Cedar](https://www.cedarpolicy.com/) authorization integration.

Shen is a functional language with an integrated logic engine and an optional,
very expressive type system (a sequent-calculus theorem prover). `shen-rust`
boots the community **ShenOSKernel 43.7** by default and **43.4** on request
(see [Selecting the kernel](#selecting-the-kernel) and
`kernel/klambda/PROVENANCE.md`), and passes each release's kernel tests.

The name follows the Shen-port convention (`shen-cl`, `shen-go`, `shen-ocaml`):
the engine is `shen-rust`. The name `shen-cedar` is reused for the Shen **+**
Cedar integration that ships in `examples/`.

## Quick start

```sh
# Build the workspace
cargo build --release

# REPL
cargo run --release --bin shen-rust

# Long-running / served mode (enables the bytecode VM — ~2.3× warm)
cargo run --release --bin shen-rust -- --served

# Run the upstream Shen kernel conformance suite (expect 0 failures)
cargo run --release --bin shen-rust -- --kernel-tests

# Standard Shen launcher protocol (extension-launcher.kl), as in shen-cl:
#   shen-rust eval [-q] [-l FILE] [-e EXPR] [-s KEY VALUE] [-r]
#   shen-rust script FILE [ARGS...]
#   shen-rust repl | --help | --version
# e.g. host stage 1 of the Yggdrasil tree-shaker from its repo root:
#   shen-rust eval -l yggdrasil.shen -e '(yggdrasil.shake ["tests/fib.shen"] "out")'
# (note: omit -q for workloads that write files through `pr` — upstream
#  *hush* semantics silence `pr` on every stream, unlike shen-cl whose
#  native pr override ignores *hush* entirely)
target/release/shen-rust eval -e "(+ 1 2)"
```

## Selecting the kernel

`kernel/VERSIONS` lists the vendored ShenOSKernel releases (43.4 and 43.7);
the last one is the default. `SHEN_KERNEL=<version>` picks another, and an
unlisted version is an error that names the supported ones.

```sh
# At build time: this kernel is AOT-compiled and embedded in the binary,
# and is what boots when SHEN_KERNEL is unset.
SHEN_KERNEL=43.4 cargo build --release --bin shen-rust

# At run time: boot another vendored kernel's sources. It works, but without
# the AOT kernel (nor the JIT or tc-cache tiers) it runs interpreted and is
# much slower; the binary says so on stderr.
SHEN_KERNEL=43.4 target/release/shen-rust eval -e "(version)"

# All gates for one kernel (CI runs each).
SHEN_KERNEL=43.4 ./scripts/gates.sh
```

`SHEN_KERNEL_DIR` still overrides where the kernel is loaded from: either a
directory of `.kl` files or one holding `<version>/` subdirectories.

To add the next kernel: append its line (version, release commit, archive
SHA-256) to `kernel/VERSIONS`, run `scripts/sync-kernel.sh <version>` and
`scripts/codegen-kernel-aot.sh`, add it to the two CI matrices, then diff its
`klambda/` against the previous one and check every native override
(`primitives.rs`), the `klcompile` special cases and `install_all` against
what changed.

Rustup users get the pinned toolchain from `rust-toolchain.toml`
automatically; a Nix flake (`nix develop`) provides a dev shell.

## Documentation

| Doc | Contents |
|---|---|
| [DEMO.md](DEMO.md) | **executable tour** — every code block ran for real; re-check it with [showboat](https://github.com/simonw/showboat) (`showboat verify DEMO.md`) |
| [STATUS.md](STATUS.md) | current state, milestones, known limitations |
| [ARCHITECTURE.md](ARCHITECTURE.md) | layering, value representation, execution tiers, Cedar bridge |
| [PERFORMANCE.md](PERFORMANCE.md) | how the gap to `shen-cl` was closed (17× → ~3×), and what remains |
| [BENCHMARKS.md](BENCHMARKS.md) | the numbers, with methodology — all reproducible from `scripts/` and `benches/` |
| `design/` | internal working notes: decision records, handoffs, falsified experiments |

## Execution engine

The same Shen semantics run on tiers chosen for the workload:

| Tier | When | Notes |
|---|---|---|
| **Tree-walker** | default | Allocation-light interpreter over the KL AST. Best for one-shot runs. |
| **AOT kernel** | build time | The kernel KL files are compiled to Rust ahead of time by `crates/klcompile` — control flow lowered (self-tail-calls → loops; `if`/`let`/`cond` and ~18 primitives inlined). |
| **Bytecode VM** | `--served` / `SHEN_RUST_VM=1` | Runtime closures (`defun`/`lambda`/`freeze`) compile to bytecode. **~2.3× faster than the tree-walker on warm / served workloads** (load a theory once, serve many requests), where the compile cost amortizes. Not the bare default because a one-shot run can't amortize it. See `scripts/warm-bench.sh`. |
| **AOT overlay** | opt-in, per `.shen` file | Known `.shen` files are compiled to Rust offline (`scripts/codegen-shen-aot.sh`, same klcompile) and committed; after a normal load (all side effects live) the host swaps the loaded defuns for the native versions via a verified manifest (`Interp::install_overlay_if_match` — source hash + kernel digest, silent fallback on mismatch). **~3.1× over the VM, ~11.7× over the tree-walker on served authz workloads** (`benches/authz_served.rs`). |
| **Cranelift JIT** | `--features jit`, `SHEN_RUST_JIT=1` | Experimental; native codegen for runtime closures. Wins on compute loops but was falsified for the type-checker's CPS continuations — kept gated/off. See `design/jit-productionization-plan.md`. |

Every tier is differentially tested against the tree-walker and held at zero
kernel-test failures.

**Memory**: `Value` is a word-sized `Copy` tagged `u64` over a non-moving
mark-sweep GC heap. Collection is opt-in (`SHEN_RUST_GC=1`): the heap stays
grow-only by default (protects one-shot latency), and in GC mode a long-running
embedding gets a **bounded heap** — collection runs at interpreter safepoints
with hybrid roots (precise interpreter tables + a conservative native-stack
scan, aarch64 macOS/Linux). On a 20k-request served loop:
grow-only ≈ 482 MB and climbing; GC ≈ 26 MB flat, wall-time neutral
(`cargo bench --bench gc_boundedness`, machine-checked).

## Shen + Cedar

Cedar is AWS's authorization-policy language. `shen-rust` combines with it on
two levels:

**1. Cedar as first-class Shen values.** The engine embeds the `cedar-policy`
crate and exposes ~15 `cedar.*` primitives (`crates/shen-rust/src/cedar/`), so
Shen *programs* can parse, author, evaluate, and validate Cedar policies
directly — Cedar handles travel as ordinary Shen values:

```shen
(set p (cedar.parse-policy "permit(principal, action, resource);"))
(set ps (cedar.policy-set-add (cedar.empty-policy-set) (value p)))
(cedar.is-authorized (value ps) (cedar.empty-entities)
   (cedar.make-request (cedar.make-entity-uid "User" "alice")
                       (cedar.make-entity-uid "Action" "read")
                       (cedar.make-entity-uid "Doc" "d1") ()))
;; => Allow
```

**2. Worked integration patterns.** `examples/shen-cedar-authz` shows three ways
the engine (in served / VM mode) and Cedar combine on the Rust side, natively in
one process:

```sh
cargo run -p shen-cedar-authz --example gate      # Cedar gates Shen evaluation
cargo run -p shen-cedar-authz --example verify    # Shen reasons ABOUT Cedar policies
cargo run -p shen-cedar-authz --example generate  # Cedar generated FROM a Shen spec
```

- **gate** — each request `(principal, action, resource, shen-source)` is
  authorized by Cedar (schema-validated); only on `Allow` does the served VM
  evaluate the source.
- **verify** — Shen-authored, hierarchy-aware analysis of a Cedar `PolicySet`:
  flags dead (shadowed) permits and partial conflicts that Cedar's per-request
  evaluator won't surface, cross-checked against the live authorizer.
- **generate** — a committed Shen spec (`spec/authz.shen`) is the source of
  truth; the Shen engine computes the transitive role-grant closure; the host
  renders, strict-validates, and enforces the resulting Cedar policy.

See the crate's [README](examples/shen-cedar-authz/README.md) for details.

## shengen — formal backpressure

`crates/shengen-rust` compiles Shen sequent-calculus specs (`specs/`) into Rust
**guard types**, so a spec change becomes a compile error rather than silent
drift — Shen as a formal-spec language for other code. The specs are also
re-type-checked by the engine itself on every CI run (`scripts/shen-check.sh`).

## Layout

```
crates/shen-rust/           the engine: KL runtime, kernel boot, tree-walker, VM, AOT, JIT
crates/klcompile/           build-time KL → Rust AOT compiler for the kernel
crates/shengen-rust/        Shen sequent-calc specs → Rust guard types (backpressure)
bin/shen-rust/              the REPL / CLI (`--served`, `--kernel-tests`)
examples/shen-cedar-authz/  Shen + Cedar integration (gate / verify / generate)
kernel/                     vendored ShenOSKernels (klambda/<v>/, tests/<v>/, VERSIONS)
specs/                      backpressure specs in Shen sequent-calculus syntax
design/                     architecture + performance design notes
scripts/                    gates.sh (CI), benches, cross-port + warm benchmarks
```

## Performance

The reference target is the upstream `shen-cl` (SBCL) port. Two metrics, two
answers. The one-shot table below is **S41.2** (paired interleaved, 2026-06-10,
Apple M-series) — do not read it as S42. PR #21's S42 vendor (~8s
`--kernel-tests`, 134/0) ran with core AOT skipped. A 2026-09-01 release retime
with core AOT restored is **≈ 7.9 s wall** (min-of-3: 7.89 / 8.39 / 9.43 s,
134/0) — the same ~8s band as PR #21, **not** the 3s S41.2 path. See
`PERFORMANCE.md`.

**One-shot** (`--kernel-tests`, boot + load + run + exit):

| Config | Wall | vs shen-cl |
|---|---:|---:|
| shen-cl (SBCL) | ≈ 1.0 s | 1× |
| shen-rust, bare | ≈ 3.0 s | **~3.0× off** |
| shen-rust + tc-cache (`SHEN_RUST_TC_CACHE=<dir>`, warm) | ≈ 1.0 s | **at parity / ahead** |

The bare gap is structural — the boxed-`Value` + interpreted-dispatch model,
not a single hot spot. A 2026-06-10 profiling round stripped the runtime's
own overheads (split-TLS heap access, direct-mapped call-target interning,
thin-LTO build) for ~18 % cumulative; what remains is the model, where each
local lever measures ≤ ~8 %. The tc-cache win is typecheck-verdict
memoization, not raw speed; it's off by default.

**Served** (long-lived process: load once, serve many evaluations) — the
funded direction, where the tiers stack:

| Tier | vs tree-walk loaded | vs VM loaded |
|---|---:|---:|
| bytecode VM (`--served`) | ~2.3× | 1× |
| **AOT overlay** (committed `.shen` → native) | ~5.3–11.7× | **~1.9–3.2×** |

On served spec code the overlay leaves the interpreter entirely (the
SBCL-shaped answer for that niche): `benches/authz_served.rs` measures
~3.1× over the VM-loaded arm. For long-running served processes,
`SHEN_RUST_GC=1` bounds the heap (see "Execution engine" above). Full history
and the GC / value-representation / JIT ladder live in `PERFORMANCE.md`,
`BENCHMARKS.md`, and `design/perf-*.md`.

## Lean wasm32

`shen-rust` defaults keep the native port whole: Cedar (`cedar` feature),
the precompiled ShenOSKernel (`kernel-aot`), and the KL tree-walker plus
bytecode VM (`interpreter`). A Yggdrasil shake whose manifest says
`cannot-reach=eval` (or `needs-eval=false`) does not need any of those.

`yggdrasil-build` reads that manifest and emits a crate with
`default-features = false`. Boot calls `boot_aot_slice`: it installs the
AOT defuns, runs `(shen.initialise)` if the slice kept it, and runs
compiled top-level forms. KL source is not parsed or evaluated.
`*home-directory*` falls back to `"/"` when `wasm32` has no process cwd.
Host SHA-256 is the `sha256` feature (on by default) and stays out of an
image whose manifest does not mention it.

The AOT-only scaffold compiles at `opt-level = "z"` (thin LTO, one codegen
unit). A `--full` scaffold stays at opt 3, and so does this repo's own
release profile. Kernel AOT emission is unchanged: the lean lowerings are
off in `CompileOptions::kernel()`, which is what Gate 6 freezes.

Those lowerings, all on for an eval-unreachable shake:

- Arity lists, external-symbol lists, lambda-form entries, and runs of
  literal `set`s are static tables (`rt::lit_list`, `rt::lambda_alist`,
  `rt::install_lambda_forms`, `rt::set_lits`).
- Function registration is one `rt::install_fns` table. `register_native`
  is a non-generic outlined body, so each closure is not monomorphized
  into `main`.
- Arity errors, `cond` fallthrough, deep `hd`/`tl` chains, and Shen's
  headed-list patterns (`cons?` / tag / proper tail) call shared helpers
  (`rt::arity_mismatch`, `rt::cond_failed`, `rt::list_ref`,
  `rt::headed_list`). Tail tests use `?` instead of an inlined
  `match` on every `if`.

`YGGDRASIL_NO_LITERAL_TABLES`, `YGGDRASIL_NO_TABLE_INSTALL`,
`YGGDRASIL_NO_LEAN_EMIT`, and `YGGDRASIL_NO_SET_TABLES` turn the
corresponding lowering off for a size comparison.

```sh
cargo run -p yggdrasil-build -- examples/wasm-profile/fib /tmp/fib-lean
cd /tmp/fib-lean
cargo build --release --target wasm32-wasip1
wasm-opt -Oz -o fib.wasm target/wasm32-wasip1/release/fib-lean.wasm
```

`yggdrasil-build --full` is the old link (default features, tree-walked KL)
for size comparisons. `scripts/wasm-profile.sh` rebuilds both, prints
raw/gzip/brotli sizes after `wasm-opt -Oz`, times a Node WASI boot, and
checks stdout against the native run. Numbers and the twiggy breakdown
are in [examples/wasm-profile/README.md](examples/wasm-profile/README.md).

## Development

```sh
./scripts/gates.sh    # full CI: fmt+clippy, build, test, shen-check, audits, kernel-tests
```

### Two test tiers (port vs. canonical)

The suite is split into two distinct tiers, kept separate on purpose:

- **Port-authored tests** — `cargo test --workspace`. Rust unit tests plus the
  integration suites under `crates/shen-rust/tests/`. These are OURS: they
  exercise the evaluator, primitives, I/O, error catchability, the
  reader/eval robustness corpus, the stdlib, the bytecode-VM differential, and
  the CLI launcher. The port-authored suites that mirror the shen-go test
  layout, category for category, are:

  | file | covers |
  | --- | --- |
  | `cli_launcher.rs` | spawns the release binary: `eval -e`/`-l`, `script`, `--version`/`--help`, piped-EOF clean exit (timeout-guarded), the `-q`/`*hush*` file-write divergence, adversarial input without a backtrace |
  | `primitives_coverage.rs` | 50+ assertions over the native KL primitives via `Interp::eval` (arithmetic/float, cons/hd/tl, predicates, string ops, intern/value/set, absvector, hash, get-time) |
  | `io_coverage.rs` | open/close, write→read round trip, read-byte EOF = −1, read-file, get-time |
  | `error_robustness.rs` | the error-catchability contract on BOTH the tree-walker and the bytecode-VM path |
  | `reader_fuzz.rs` | a deterministic seeded corpus of malformed input through reader+eval; asserts no panic, only catchable errors (no `rand`, no cargo-fuzz) |
  | `library.rs` | booted-kernel stdlib functions (reverse/append/map/remove/element?/length/…) |

- **Canonical kernel suite** — the `kernel-tests` gate (`scripts/kernel-tests.sh`).
  This runs the selected kernel's VENDORED conformance suite
  (`kernel/tests/<version>/`: `kerneltests.shen` and the regressions) end to
  end through the binary and is NOT modified by the port.
  It is the conformance bar; the port-authored tier is the regression net
  around the parts the kernel suite doesn't reach (CLI, adversarial inputs,
  the VM path, I/O edges).

Coverage of the port-authored tier: `scripts/coverage.sh` (a `cargo-llvm-cov`
wrapper that skips gracefully if the tool isn't installed).

## License

[BSD-3-Clause](LICENSE) for the port code (© 2026 Reuben Brooks). The vendored
Shen kernel under `kernel/` is © 2010–2022 Mark Tarver and retains its own
BSD-3-Clause license (`kernel/LICENSE.txt`).
## Optional Nix environment

Nix is optional; the normal shen-rust build and launcher commands continue to work
with tools installed by any method. For a pinned development toolchain:

```sh
nix develop
```

The flake also exports `packages.toolchain` for composition by
[Bifrost](https://github.com/pyrex41/bifrost):

```sh
nix shell .#toolchain
```

If direnv is installed, `direnv allow` opts this checkout into the same dev
shell automatically. Nothing activates until that explicit authorization, and
Nix is never required at runtime.

## Reviewing a kernel with Bifrost

Run these optional maintainer commands from the repository root with the
standard Bifrost CLI, shen-compose 0.4.0, and two verified upstream source
trees. Set PREVIOUS to the baseline (for example 43.7) and CANDIDATE
to the new release. No kernel version is encoded in the profile.

```sh
bifrost kernel review --previous "$PREVIOUS" --kernel "$CANDIDATE" .
out=$(mktemp -d)
bifrost kernel compose --kernel "$CANDIDATE" --out "$out" .
bifrost kernel check --kernel "$CANDIDATE" --out "$out" .
```

The [upgrade layer](port/bifrost/upgrade.shen)
anchors checks to **symbol?**, **hash**, **not**.
Compare both the AOT and interpreted paths with the hot overrides in `primitives.rs`. Review flagged definitions before accepting an upgrade.
The generated `$out/shen-rust/sys.shen` contains only the added checks.
Load it in a fresh session of the rebuilt port and require a successful exit and
`BIFROST-PASS shen-rust` followed by the expected runtime version.
To enforce both checks automatically, add `--runner ./shen --runner-arg script`
before the final dot in the check command for a launcher using `shen script FILE`.
Adjust the executable and arguments to match your launcher.
Composition alone does not switch the bundled kernel or certify the port.

## Bifrost upgrade adapter

Use a clean committed checkout and a Bifrost CLI with `kernel upgrade`.
The [adapter](bifrost-upgrade.json) runs in a separate clone.
Requires Rust, Cargo and rustfmt. Supply SHEN_RELEASE_COMMIT. The new kernel is inserted before the default in kernel/VERSIONS. The build regenerates AOT modules and runs the upstream suite in debug mode.

Set VERSION and SHA256 from the trusted upstream release. Commit values are
full upstream Git IDs. Suite counts are reviewed totals for the selected
release. SHEN_SUITE_COUNTS is a quoted pair of kernel and extension counts.

```sh
bifrost kernel upgrade "$VERSION" --sha256 "$SHA256" --execute \
  --out "$(mktemp -d)/candidate" .
```

Inspect the staged diff under the reported clone path. Only add `--pr`
when the local Git and gh accounts should publish the passing change.
