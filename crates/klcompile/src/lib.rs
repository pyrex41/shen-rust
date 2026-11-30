//! klcompile: compile KL `(defun ...)` forms to Rust function bodies.
//!
//! Library core behind the `klcompile` CLI. Input: KL source text.
//! Output: a Rust module with one `pub fn aot_<name>(...)` per defun,
//! plus `pub fn install(interp: &mut Interp)` that registers them all
//! (`register_native` first, then `register_aot_direct` — that order is
//! load-bearing, see `Interp::register_aot_direct`).
//!
//! The emitted code calls `shen_rust::aot::runtime::*` helpers for
//! anything that crosses a function boundary. Plain named calls go
//! through `rt::apply_direct`, which hits a raw fn pointer table for
//! every AOT-compiled function (populated at install time via
//! `register_aot_direct`). This gives the fast direct AOT-to-AOT path
//! without per-module cross references in the generated code.
//!
//! ## Byte-stability invariants (Gate 6 pins the kernel output)
//!
//! - The fresh-temp `__tN` counter is per-module and never resets
//!   between defuns.
//! - `captures_used` iterates a `HashSet` (nondeterministic order); the
//!   `captures.sort()` immediately after each call site is the ONLY
//!   thing making lambda/freeze output stable across runs. Never emit
//!   unsorted captures.
//! - Duplicate defuns dedup last-wins, but emission stays in file order.
//! - The kernel header (`//!` + the exact 12-lint `#![allow]` block +
//!   `crate::` imports) must not drift; external configs change the
//!   header but the kernel default must stay byte-identical.

use std::collections::{HashMap, HashSet};

use shen_rust::kl::ast::KlExpr;
use shen_rust::kl::parser::parse_all;
use shen_rust::symbol::Interner;

/// How the generated module is emitted.
pub struct CompileOptions {
    /// Path prefix for the runtime imports: `"crate"` for modules that
    /// live inside shen-rust (the kernel AOT), `"shen_rust"` for modules
    /// generated into external crates (benches, overlay crates).
    pub import_prefix: String,
    /// Emit the module-level `//!` doc header and `#![allow(...)]` inner
    /// attributes. True for standalone modules (kernel AOT); false for
    /// `include!`-style embedding where the host file owns the lints
    /// (inner attrs are emitted as a plain `//` header instead).
    pub emit_inner_lints: bool,
    /// When emitting inner lints for a module outside shen-rust, add
    /// `clippy::clone_on_copy` (covered crate-wide inside shen-rust by
    /// src/lib.rs, deliberately absent from the kernel header).
    pub external_lint_set: bool,
    /// Verbatim text for the "Auto-generated from ..." header line. The
    /// CLI passes its input-path argument unchanged (the kernel headers
    /// embed the repo-relative path).
    pub source_label: String,
    /// Which defuns to leave to the loaded engine (tree-walk/VM). A
    /// skipped defun is safe: `rt::apply_direct` falls back to the env
    /// closure, so partial coverage degrades to the loaded engine.
    pub skip: SkipPolicy,
    /// Emit an overlay manifest (`KLCOMPILE_FORMAT` / `SOURCE_FNV` /
    /// `KERNEL_FNV` / `COMPILED` consts + an `overlay()` constructor for
    /// `Interp::install_overlay*`). Overlay/external configs only — the
    /// kernel AOT modules are manifest-free and byte-frozen (Gate 6).
    pub emit_manifest: Option<ManifestInfo>,
    /// Same-module saturated calls compile to `aot_foo` (sealed kernel unit).
    /// Off for overlays: user `defun` / tracking must keep `apply_direct`.
    pub seal_same_module: bool,
    /// Compile non-defun top-level forms into `pub fn run_toplevel`.
    /// A form that cannot be compiled is an error. Off for the kernel AOT
    /// (those forms stay tree-walked, and the emitted module stays
    /// byte-stable). On for an eval-free Yggdrasil image, which has no
    /// tree-walker to run them.
    pub compile_toplevel: bool,
    /// Lower long literal `cons` spines and the kernel's lambda-form
    /// table to static data (`rt::lit_list`, `rt::install_lambda_forms`).
    /// Off for the kernel AOT so Gate 6 stays byte-stable. On for an
    /// eval-free Yggdrasil image, where `shen.initialise` is otherwise one
    /// straight-line function of those tables.
    pub literal_tables: bool,
    /// Emit `install` as one loop over a static `(name, arity, fn)` table
    /// instead of a straight-line `install_*` per defun. Off for the kernel
    /// AOT (Gate 6). On for eval-free images, where those calls were being
    /// inlined into `main`.
    pub table_install: bool,
    /// Smaller function bodies: shared arity/cond errors, and `?` instead of
    /// an inlined `match` on every boolean test. Off for the kernel AOT.
    pub lean_emit: bool,
    /// Consecutive `(set NAME LITERAL)` steps in a `do` become one table.
    /// Only consulted when `literal_tables` flattens the `do`. Off for the
    /// kernel AOT.
    pub set_tables: bool,
}

/// Generation-time provenance recorded into the overlay manifest. Both
/// hashes are computed by the generation driver (it knows the `.shen`
/// inputs and the booted kernel dir); klcompile only embeds them.
pub struct ManifestInfo {
    /// FNV-1a over the `.shen` source bytes, concatenated in load order
    /// (what the host can re-hash at serve time).
    pub source_fnv: u64,
    /// `shen_rust::aot::overlay::kernel_digest` of the generating boot's
    /// kernel directory.
    pub kernel_fnv: u64,
}

/// Skip policy for defuns that should not be AOT-compiled.
#[derive(Default)]
pub struct SkipPolicy {
    /// Per-defun body size budget in KL expression nodes. Defuns over
    /// budget are skipped (huge nested data constructors compile for
    /// minutes in LLVM and run once). `None` = no budget (kernel config:
    /// the legacy skip set is named, not sized — no pure threshold
    /// reproduces it).
    pub max_body_nodes: Option<usize>,
    /// Names always skipped. The kernel invocation passes its legacy
    /// known-slow list here; the compiler core hardcodes nothing.
    pub force_skip: Vec<String>,
}

impl CompileOptions {
    /// The kernel-AOT configuration: byte-identical to the historical
    /// hardcoded behavior (Gate 6 audits this).
    pub fn kernel(source_label: impl Into<String>) -> Self {
        CompileOptions {
            import_prefix: "crate".to_string(),
            emit_inner_lints: true,
            external_lint_set: false,
            source_label: source_label.into(),
            skip: SkipPolicy {
                max_body_nodes: None,
                force_skip: KERNEL_SLOW_DEFUNS.iter().map(|s| s.to_string()).collect(),
            },
            emit_manifest: None,
            seal_same_module: true,
            compile_toplevel: false,
            literal_tables: false,
            table_install: false,
            lean_emit: false,
            set_tables: false,
        }
    }

    /// Configuration for modules generated into an external crate and
    /// `include!`d (the bench/overlay shape): `shen_rust::` imports, a
    /// plain `//` header, lints owned by the host file, and a body-size
    /// budget instead of a named skip list.
    pub fn external(source_label: impl Into<String>) -> Self {
        CompileOptions {
            import_prefix: "shen_rust".to_string(),
            emit_inner_lints: false,
            external_lint_set: true,
            source_label: source_label.into(),
            skip: SkipPolicy {
                max_body_nodes: Some(3000),
                force_skip: Vec::new(),
            },
            emit_manifest: None,
            seal_same_module: false,
            compile_toplevel: false,
            literal_tables: false,
            table_install: false,
            lean_emit: false,
            set_tables: false,
        }
    }
}

/// What got compiled and what got skipped (with reasons). Skips are
/// informational — they never appear in the generated module.
pub struct CompileReport {
    /// KL names in emission (file) order.
    pub compiled: Vec<String>,
    /// Human-readable skip reasons (`"<name>: <why>"` or a description
    /// of a non-defun top-level form).
    pub skipped: Vec<String>,
}

/// Kernel defuns whose source is so large (deeply nested cons literals)
/// that LLVM optimization takes minutes per release build, so the kernel
/// AOT invocation leaves them tree-walked. This list is the KERNEL
/// invocation's policy (see `CompileOptions::kernel`), not a property of
/// the compiler.
///
/// The members are the four `stlib.initialise-*` defuns in ShenOSKernel's
/// precompiled `stlib.kl` (each one large nested cons literal, ~12-190 KB of
/// KL); they run once at boot from `stlib.initialise`, so tree-walking them
/// costs nothing measurable. (Empty during the Tarver S42 interlude, when
/// the standard library loaded from Shen sources instead of `stlib.kl`.)
pub const KERNEL_SLOW_DEFUNS: &[&str] = &[
    "stlib.initialise-sources",
    "stlib.initialise-types",
    "stlib.initialise-environment",
    "stlib.initialise-arities",
];

/// Compile KL source text to a Rust module. Pure: no filesystem access.
/// One `Codegen` per call, so `__tN` numbering matches the historical
/// per-module counter exactly.
pub fn compile_kl(src: &str, opts: &CompileOptions) -> Result<(String, CompileReport), String> {
    let mut interner = Interner::new();
    let forms = parse_all(src, &mut interner).map_err(|e| format!("parse: {e}"))?;

    // KL allows multiple `(defun NAME …)` for the same NAME — last wins.
    // Find the last index per defun name and skip earlier duplicates so
    // the emitted Rust module only contains one definition per function.
    let mut last_index = std::collections::HashMap::new();
    for (i, form) in forms.iter().enumerate() {
        if let Some(name) = defun_name(form, &interner) {
            last_index.insert(name, i);
        }
    }

    let mut g = Codegen::new(&interner);
    g.literal_tables = opts.literal_tables;
    g.table_install = opts.table_install;
    g.lean_emit = opts.lean_emit;
    g.set_tables = opts.set_tables;
    let mut toplevel: Vec<&KlExpr> = Vec::new();
    // Sealed kernel unit only (Shen/Scheme runtime library). Overlays keep
    // apply_direct so later defun/tracking can invalidate the cell.
    if opts.seal_same_module {
        for (i, form) in forms.iter().enumerate() {
            if let Some((name, arity)) = defun_name_arity(form, &interner) {
                if last_index.get(&name) != Some(&i) {
                    continue;
                }
                if opts.skip.force_skip.contains(&name) {
                    continue;
                }
                if let Some(budget) = opts.skip.max_body_nodes {
                    if body_node_count(form) > budget {
                        continue;
                    }
                }
                g.module_fns.insert(name, arity);
            }
        }
    }
    g.emit_header(opts);
    let mut compiled = Vec::new();
    let mut skipped = Vec::new();
    let mut arities: Vec<(String, usize)> = Vec::new();
    for (i, form) in forms.iter().enumerate() {
        if opts.compile_toplevel && defun_name(form, &interner).is_none() {
            toplevel.push(form);
            continue;
        }
        if let Some(name) = defun_name(form, &interner) {
            if last_index.get(&name) != Some(&i) {
                continue;
            }
            if opts.skip.force_skip.contains(&name) {
                skipped.push(format!("{name}: known-slow-to-compile (left tree-walked)"));
                continue;
            }
            if let Some(budget) = opts.skip.max_body_nodes {
                let nodes = body_node_count(form);
                if nodes > budget {
                    skipped.push(format!(
                        "{name}: body too large ({nodes} nodes > {budget} budget, left to the loaded engine)"
                    ));
                    continue;
                }
            }
        }
        match g.compile_top(form) {
            Ok((name, arity)) => {
                arities.push((name.clone(), arity));
                compiled.push(name);
            }
            Err(reason) => skipped.push(reason),
        }
    }
    g.emit_install(&arities);
    if opts.compile_toplevel {
        g.emit_toplevel(&toplevel)?;
    }
    if let Some(manifest) = &opts.emit_manifest {
        g.emit_manifest(opts, manifest, &arities);
    }

    Ok((g.finish(), CompileReport { compiled, skipped }))
}

/// Count the KL expression nodes in a defun's body (items[3]). Used by
/// `SkipPolicy::max_body_nodes`.
fn body_node_count(form: &KlExpr) -> usize {
    fn count(e: &KlExpr) -> usize {
        match e {
            KlExpr::App(items) => 1 + items.iter().map(count).sum::<usize>(),
            _ => 1,
        }
    }
    match form {
        KlExpr::App(items) if items.len() == 4 => count(&items[3]),
        _ => 0,
    }
}

struct Codegen<'a> {
    out: String,
    interner: &'a Interner,
    counter: usize,
    /// Set while compiling a `(defun NAME ...)`. Used by the tail-call
    /// detector to turn self-calls in tail position into `continue`s.
    current_fn: Option<String>,
    current_params: Vec<String>,
    /// Last-wins defuns in this module and their arities, for same-file sealing.
    module_fns: HashMap<String, usize>,
    /// `let Go (freeze Else)` continuations: thaw of `Go` compiles to this Rust expr.
    inline_thaws: HashMap<String, String>,
    /// See [`CompileOptions::literal_tables`].
    literal_tables: bool,
    table_install: bool,
    lean_emit: bool,
    set_tables: bool,
}

impl<'a> Codegen<'a> {
    fn new(interner: &'a Interner) -> Self {
        Self {
            out: String::new(),
            interner,
            counter: 0,
            current_fn: None,
            current_params: Vec::new(),
            module_fns: HashMap::new(),
            inline_thaws: HashMap::new(),
            literal_tables: false,
            table_install: false,
            lean_emit: false,
            set_tables: false,
        }
    }

    fn emit_header(&mut self, opts: &CompileOptions) {
        if opts.emit_inner_lints {
            self.out.push_str("//! Auto-generated by `klcompile` from ");
            self.out.push_str(&opts.source_label);
            self.out.push_str(".\n");
            self.out.push_str("//!\n");
            self.out
                .push_str("//! DO NOT EDIT. Re-run klcompile to regenerate.\n\n");
            self.out
                .push_str("#![allow(unused_variables, unused_braces, unused_imports,\n");
            self.out
                .push_str("    clippy::let_and_return, clippy::needless_question_mark,\n");
            self.out
                .push_str("    clippy::redundant_clone, clippy::needless_late_init,\n");
            self.out
                .push_str("    clippy::len_zero, clippy::needless_borrow,\n");
            self.out
                .push_str("    clippy::approx_constant, clippy::redundant_closure_call,\n");
            if opts.external_lint_set {
                // shen-rust carries clone_on_copy crate-wide; external
                // crates need it on the generated module itself.
                self.out.push_str("    clippy::clone_on_copy,\n");
            }
            self.out.push_str("    non_snake_case)]\n\n");
        } else {
            // include!-style embedding: the host file owns lints; inner
            // attrs/doc comments would be illegal or misplaced, so emit a
            // plain comment header.
            self.out.push_str("// Auto-generated by `klcompile` from ");
            self.out.push_str(&opts.source_label);
            self.out.push_str(".\n");
            self.out
                .push_str("// DO NOT EDIT. Re-run klcompile to regenerate.\n\n");
        }
        let p = &opts.import_prefix;
        self.out
            .push_str(&format!("use {p}::aot::runtime as rt;\n"));
        self.out
            .push_str(&format!("use {p}::error::{{ShenError, ShenResult}};\n"));
        self.out
            .push_str(&format!("use {p}::interp::eval::Interp;\n"));
        self.out.push_str(&format!("use {p}::value::Value;\n"));
        self.out.push_str("use std::rc::Rc;\n\n");
    }

    fn emit_install(&mut self, compiled: &[(String, usize)]) {
        self.out
            .push_str("/// Register every AOT-compiled function on `interp`. Call after kernel\n");
        self.out
            .push_str("/// boot so these names override the tree-walked defuns.\n");
        if self.table_install {
            // One loop, data in rodata. The per-defun `install_*` helpers
            // were being inlined into the binary's `main`.
            if !compiled.is_empty() {
                self.out.push_str(
                    "const INSTALLED: &[(&str, usize, fn(&mut Interp, &[Value]) -> ShenResult<Value>)] = &[\n",
                );
                for (name, arity) in compiled {
                    self.out.push_str(&format!(
                        "    ({name:?}, {arity}, aot_{}),\n",
                        sanitize_ident(name)
                    ));
                }
                self.out.push_str("];\n\n");
                self.out.push_str("pub fn install(interp: &mut Interp) {\n");
                self.out
                    .push_str("    rt::install_fns(interp, INSTALLED);\n");
                self.out.push_str("}\n\n");
            } else {
                self.out.push_str("pub fn install(interp: &mut Interp) {\n");
                self.out.push_str("    let _ = interp;\n");
                self.out.push_str("}\n\n");
            }
            return;
        }
        self.out.push_str("pub fn install(interp: &mut Interp) {\n");
        for (name, _) in compiled {
            self.out
                .push_str(&format!("    install_{}(interp);\n", sanitize_ident(name)));
        }
        self.out.push_str("}\n\n");
    }

    /// Non-defun top-level forms, compiled as a straight-line function.
    /// Each form is its own `loop` so `compile_tail`'s `break Ok(v)` has
    /// something to break from. `current_fn` stays unset: there is no
    /// self-tail-call to rewrite.
    fn emit_toplevel(&mut self, forms: &[&KlExpr]) -> Result<(), String> {
        self.out
            .push_str("/// Non-defun top-level forms, in source order. Defuns in the\n");
        self.out
            .push_str("/// same module are installed separately, before this runs.\n");
        self.out
            .push_str("pub fn run_toplevel(interp: &mut Interp) -> ShenResult<Value> {\n");
        if forms.is_empty() {
            self.out.push_str("    let _ = interp;\n");
            self.out.push_str("    return Ok(Value::nil());\n");
            self.out.push_str("}\n\n");
            return Ok(());
        }
        self.out.push_str("    let mut __result = Value::nil();\n");
        self.current_fn = None;
        self.current_params.clear();
        for (i, form) in forms.iter().enumerate() {
            let mut scope = Scope::new();
            let body = self
                .compile_tail(form, &mut scope)
                .map_err(|e| format!("top-level form {}: {e}", i + 1))?;
            self.out.push_str("    __result = {\n");
            self.out.push_str("        #[allow(clippy::never_loop)]\n");
            self.out.push_str("        loop {\n");
            self.out.push_str(&format!("            {body}\n"));
            self.out.push_str("        }\n");
            self.out.push_str("    }?;\n");
        }
        self.out.push_str("    Ok(__result)\n");
        self.out.push_str("}\n\n");
        Ok(())
    }

    fn finish(self) -> String {
        self.out
    }

    fn fresh(&mut self) -> String {
        let n = self.counter;
        self.counter += 1;
        format!("__t{n}")
    }

    /// Emit the overlay manifest: provenance consts plus an `overlay()`
    /// constructor for `Interp::install_overlay*`. Only valid for
    /// external configs (the constructor names `{prefix}::aot::overlay`).
    fn emit_manifest(
        &mut self,
        opts: &CompileOptions,
        manifest: &ManifestInfo,
        arities: &[(String, usize)],
    ) {
        let p = &opts.import_prefix;
        self.out
            .push_str("/// Overlay manifest (see `aot::overlay`): provenance recorded at\n");
        self.out
            .push_str("/// generation time, checked by `Interp::install_overlay_if_match`.\n");
        self.out.push_str(&format!(
            "pub const KLCOMPILE_FORMAT: &str = {:?};\n",
            shen_rust::aot::overlay::OVERLAY_FORMAT
        ));
        self.out.push_str(&format!(
            "pub const SOURCE_FNV: u64 = {:#018x};\n",
            manifest.source_fnv
        ));
        self.out.push_str(&format!(
            "pub const KERNEL_FNV: u64 = {:#018x};\n",
            manifest.kernel_fnv
        ));
        self.out
            .push_str("pub const COMPILED: &[(&str, usize)] = &[\n");
        for (name, arity) in arities {
            self.out.push_str(&format!("    ({name:?}, {arity}),\n"));
        }
        self.out.push_str("];\n\n");
        self.out
            .push_str("/// Bundle this module as an overlay for the verified install API.\n");
        self.out.push_str(&format!(
            "pub fn overlay() -> {p}::aot::overlay::OverlayModule {{\n"
        ));
        self.out
            .push_str(&format!("    {p}::aot::overlay::OverlayModule {{\n"));
        self.out
            .push_str(&format!("        label: {:?},\n", opts.source_label));
        self.out.push_str("        format: KLCOMPILE_FORMAT,\n");
        self.out.push_str("        source_fnv: SOURCE_FNV,\n");
        self.out.push_str("        kernel_fnv: KERNEL_FNV,\n");
        self.out.push_str("        compiled: COMPILED,\n");
        self.out.push_str("        install,\n");
        self.out.push_str("    }\n}\n");
    }

    /// Compile a top-level form. Returns the function name and arity on
    /// success or a `Skipped` reason describing why klcompile bailed.
    fn compile_top(&mut self, form: &KlExpr) -> Result<(String, usize), String> {
        let items = match form {
            KlExpr::App(items) => items,
            _ => return Err("top-level non-application".into()),
        };
        if items.len() != 4 {
            return Err(format!("non-defun (length {})", items.len()));
        }
        let head = match &items[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s),
            _ => return Err("head is not a symbol".into()),
        };
        if head != "defun" {
            return Err(format!("non-defun head `{head}`"));
        }
        let name = match &items[1] {
            KlExpr::Sym(s) => self.interner.resolve(*s).to_string(),
            _ => return Err("defun name not a symbol".into()),
        };
        let params: Vec<String> = match &items[2] {
            KlExpr::Nil => Vec::new(),
            KlExpr::App(ps) => {
                let mut out = Vec::with_capacity(ps.len());
                for p in ps.iter() {
                    match p {
                        KlExpr::Sym(s) => out.push(self.interner.resolve(*s).to_string()),
                        _ => return Err("defun param not a symbol".into()),
                    }
                }
                out
            }
            _ => return Err("defun params not a list".into()),
        };
        let body = &items[3];

        let mut scope = Scope::new();
        for p in &params {
            scope.bind(p);
        }

        self.current_fn = Some(name.clone());
        self.current_params = params.clone();
        let body_src = match self.compile_tail(body, &mut scope) {
            Ok(s) => s,
            Err(e) => return Err(format!("`{name}`: {e}")),
        };
        self.current_fn = None;
        self.current_params.clear();

        let rs_name = sanitize_ident(&name);
        self.out
            .push_str(&format!("/// AOT-compiled from KL `(defun {name} ...)`\n"));
        self.out.push_str(&format!(
            "pub fn aot_{rs_name}(interp: &mut Interp, args: &[Value]) -> ShenResult<Value> {{\n"
        ));
        if self.lean_emit {
            self.out.push_str(&format!(
                "    if args.len() != {n} {{\n        return Err(rt::arity_mismatch({name:?}, {n}, args.len()));\n    }}\n",
                n = params.len(),
            ));
        } else {
            self.out
                .push_str(&format!("    if args.len() != {} {{\n", params.len()));
            self.out
                .push_str("        return Err(ShenError::new(format!(\n");
            self.out.push_str(&format!(
                "            \"{name}: expected {} args, got {{}}\", args.len())));\n",
                params.len()
            ));
            self.out.push_str("    }\n");
        }
        // Params are `mut` because tail-self-calls reassign them in
        // place. Suppress the `unused_mut` warning for cases where the
        // generator doesn't actually emit a tail-self-call.
        for (i, p) in params.iter().enumerate() {
            self.out.push_str(&format!(
                "    #[allow(unused_mut)] let mut {} = args[{i}].clone();\n",
                rust_var(p)
            ));
        }
        // The body is a `loop { ... }`. compile_tail emits either
        // `break Ok(value);` for terminal expressions or
        // `{ assign params; continue; }` for self-tail-calls.
        self.out
            .push_str("    #[allow(clippy::never_loop)] loop {\n");
        self.out.push_str(&format!("        {body_src}\n"));
        self.out.push_str("    }\n");
        self.out.push_str("}\n\n");

        if !self.table_install {
            // Installer helper. The table path registers from `emit_install`.
            self.out
                .push_str(&format!("fn install_{rs_name}(interp: &mut Interp) {{\n"));
            self.out.push_str(&format!(
                "    interp.register_native(\"{name}\", {}, aot_{rs_name});\n",
                params.len()
            ));
            // Also populate the direct-call table for the ultra-fast path.
            self.out.push_str(&format!(
                "    interp.register_aot_direct(\"{name}\", aot_{rs_name});\n"
            ));
            self.out.push_str("}\n\n");
        }

        Ok((name, params.len()))
    }

    /// Compile a KL expression at tail position. Output is a Rust
    /// *statement block* that either `break`s the enclosing `loop` with
    /// `Ok(value)` or `continue`s after re-binding params (for
    /// self-tail-calls). The trailing-semicolon contract is the caller's
    /// responsibility (we generate one ourselves where needed).
    fn compile_tail(&mut self, expr: &KlExpr, scope: &mut Scope) -> Result<String, String> {
        if let KlExpr::App(items) = expr {
            if !items.is_empty() {
                let head_name = if let KlExpr::Sym(s) = &items[0] {
                    Some(self.interner.resolve(*s).to_string())
                } else {
                    None
                };
                if let Some(head) = head_name.as_deref() {
                    match head {
                        "if" => return self.compile_tail_if(&items[1..], scope),
                        "let" => return self.compile_tail_let(&items[1..], scope),
                        "cond" => return self.compile_tail_cond(&items[1..], scope),
                        "do" => return self.compile_tail_do(&items[1..], scope),
                        "and" => return self.compile_tail_and(&items[1..], scope),
                        "or" => return self.compile_tail_or(&items[1..], scope),
                        "type" => {
                            if items.len() < 2 {
                                return Err("type: needs at least 1 arg".into());
                            }
                            return self.compile_tail(&items[1], scope);
                        }
                        _ => {}
                    }
                    // Self-tail-call?
                    if self.current_fn.as_deref() == Some(head)
                        && !scope.has(head)
                        && items.len() - 1 == self.current_params.len()
                    {
                        return self.compile_self_tail_call(&items[1..], scope);
                    }
                }
            }
        }
        // Default: compute as a value expression and `break Ok(value)`.
        let src = self.compile_expr(expr, scope)?;
        Ok(format!("break Ok({src});"))
    }

    fn compile_self_tail_call(
        &mut self,
        args: &[KlExpr],
        scope: &mut Scope,
    ) -> Result<String, String> {
        let (binds, names) = self.bind_args(args, scope)?;
        let params = self.current_params.clone();
        let mut assigns = String::new();
        for (p, n) in params.iter().zip(names.iter()) {
            assigns.push_str(&format!("{} = {n}; ", rust_var(p)));
        }
        Ok(format!("{{ {binds}{assigns}continue; }}"))
    }

    fn compile_tail_if(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 3 {
            return Err("if: expected 3 args".into());
        }
        let c = self.compile_expr(&args[0], scope)?;
        let tv = self.fresh();
        let t = self.compile_tail(&args[1], scope)?;
        let e = self.compile_tail(&args[2], scope)?;
        let test = self.truthy_as_bool(&tv);
        Ok(format!(
            "{{ let {tv} = {c}; if {test} {{ {t} }} else {{ {e} }} }}"
        ))
    }

    /// Boolean test in a tail-position `loop`. Lean mode uses `?`, which
    /// returns the error from the function; that is the same as `break Err`
    /// because the loop is the whole body. The kernel AOT keeps the match
    /// so its bytes stay frozen.
    fn truthy_as_bool(&self, tv: &str) -> String {
        if self.lean_emit {
            format!("rt::is_truthy(interp, &{tv})?")
        } else {
            format!("match rt::is_truthy(interp, &{tv}) {{ Ok(b) => b, Err(e) => break Err(e), }}")
        }
    }

    fn cond_miss(&self, tail: bool) -> String {
        if self.lean_emit {
            if tail {
                "break Err(rt::cond_failed());".into()
            } else {
                "return Err(rt::cond_failed())".into()
            }
        } else if tail {
            "break Err(ShenError::new(\"cond: no clause matched\"));".into()
        } else {
            "return Err(ShenError::new(\"cond: no clause matched\"))".into()
        }
    }

    fn compile_tail_let(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 3 {
            return Err("let: expected 3 args".into());
        }
        let var = match &args[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s).to_string(),
            _ => return Err("let: var must be symbol".into()),
        };
        if let Some(src) = self.try_compile_freeze_cont(&var, &args[1], &args[2], scope, true)? {
            return Ok(src);
        }
        let value_src = self.compile_expr(&args[1], scope)?;
        scope.bind(&var);
        let body_src = self.compile_tail(&args[2], scope)?;
        scope.unbind(&var);
        Ok(format!(
            "{{ let {} = {value_src}; {body_src} }}",
            rust_var(&var)
        ))
    }

    fn compile_tail_cond(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        let mut acc = self.cond_miss(true);
        for clause in args.iter().rev() {
            let items = match clause {
                KlExpr::App(items) if items.len() == 2 => items,
                _ => return Err("cond: clause must be (test action)".into()),
            };
            let t = self.compile_expr(&items[0], scope)?;
            let v = self.compile_tail(&items[1], scope)?;
            let tv = self.fresh();
            let test = self.truthy_as_bool(&tv);
            acc = format!("{{ let {tv} = {t}; if {test} {{ {v} }} else {{ {acc} }} }}");
        }
        Ok(acc)
    }

    fn compile_tail_do(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.is_empty() {
            return Ok("break Ok(Value::nil());".into());
        }
        if self.literal_tables {
            return self.compile_do_flat(args, scope, true);
        }
        let mut block = String::from("{ ");
        for (i, a) in args.iter().enumerate() {
            if i + 1 == args.len() {
                let tail = self.compile_tail(a, scope)?;
                block.push_str(&tail);
            } else {
                let src = self.compile_expr(a, scope)?;
                block.push_str(&format!("let _ = {src}; "));
            }
        }
        block.push_str(" }");
        Ok(block)
    }

    fn compile_tail_and(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("and: expected 2 args".into());
        }
        let a = self.compile_expr(&args[0], scope)?;
        let av = self.fresh();
        let tail_b = self.compile_tail(&args[1], scope)?;
        let test = self.truthy_as_bool(&av);
        Ok(format!(
            "{{ let {av} = {a}; if !{test} {{ break Ok(Value::bool(false)); }} else {{ {tail_b} }} }}"
        ))
    }

    fn compile_tail_or(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("or: expected 2 args".into());
        }
        let a = self.compile_expr(&args[0], scope)?;
        let av = self.fresh();
        let tail_b = self.compile_tail(&args[1], scope)?;
        let test = self.truthy_as_bool(&av);
        Ok(format!(
            "{{ let {av} = {a}; if {test} {{ break Ok(Value::bool(true)); }} else {{ {tail_b} }} }}"
        ))
    }

    /// Flatten a `do` and turn each run of lambda-form entries into one table.
    /// Other steps stay ordinary expressions. Same value as the nested `do`.
    fn compile_do_flat(
        &mut self,
        args: &[KlExpr],
        scope: &mut Scope,
        tail: bool,
    ) -> Result<String, String> {
        if args.is_empty() {
            return Ok(if tail {
                "break Ok(Value::nil());".into()
            } else {
                "Value::nil()".into()
            });
        }
        let flat: Vec<KlExpr> = self.flatten_do(args).into_iter().cloned().collect();
        let mut block = String::from("{ ");
        let mut i = 0;
        while i < flat.len() {
            let run = self.lambda_run(&flat[i..]);
            if run >= 4 {
                let entries: Vec<(String, usize)> = flat[i..i + run]
                    .iter()
                    .map(|e| self.parse_set_lambda(e).expect("lambda run"))
                    .collect();
                let expr = self.emit_lambda_table("rt::install_lambda_forms", &entries, true);
                let last = i + run == flat.len();
                block.push_str(&self.finish_do_chunk(&expr, last, tail));
                i += run;
                continue;
            }
            if self.set_tables {
                let run = self.set_run(&flat[i..]);
                if run >= 4 {
                    let rows: Vec<(String, StaticLit)> = flat[i..i + run]
                        .iter()
                        .map(|e| self.parse_simple_set(e).expect("set run"))
                        .collect();
                    let expr = self.emit_set_table(&rows);
                    let last = i + run == flat.len();
                    block.push_str(&self.finish_do_chunk(&expr, last, tail));
                    i += run;
                    continue;
                }
            }
            let last = i + 1 == flat.len();
            if last && tail {
                block.push_str(&self.compile_tail(&flat[i], scope)?);
            } else {
                let expr = self.compile_expr(&flat[i], scope)?;
                block.push_str(&self.finish_do_chunk(&expr, last, tail));
            }
            i += 1;
        }
        block.push_str(" }");
        Ok(block)
    }

    fn finish_do_chunk(&self, expr: &str, last: bool, tail: bool) -> String {
        if !last {
            format!("let _ = {expr}; ")
        } else if tail {
            format!("break Ok({expr}); ")
        } else {
            expr.to_string()
        }
    }

    /// How many leading forms are `(shen.set-lambda-form-entry (cons F <curried F>))`.
    fn lambda_run(&self, items: &[KlExpr]) -> usize {
        items
            .iter()
            .take_while(|e| self.parse_set_lambda(e).is_some())
            .count()
    }

    /// How many leading forms are `(set NAME LITERAL)`.
    fn set_run(&self, items: &[KlExpr]) -> usize {
        items
            .iter()
            .take_while(|e| self.parse_simple_set(e).is_some())
            .count()
    }

    fn parse_simple_set(&self, e: &KlExpr) -> Option<(String, StaticLit)> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() != 3 || self.sym_str(items.first()?)? != "set" {
            return None;
        }
        let name = self.sym_str(&items[1])?.to_string();
        let lit = self.try_static_lit(&items[2])?;
        Some((name, lit))
    }

    fn emit_set_table(&self, rows: &[(String, StaticLit)]) -> String {
        let mut table = String::from("&[");
        for (name, lit) in rows {
            table.push_str(&format!("({name:?}, {}),", lit.emit()));
        }
        table.push(']');
        format!(
            "{{ const TABLE: &'static [(&'static str, rt::Lit)] = {table}; rt::set_lits(interp, TABLE)? }}"
        )
    }

    fn flatten_do<'b>(&self, args: &'b [KlExpr]) -> Vec<&'b KlExpr> {
        let mut out = Vec::new();
        self.flatten_do_into(args, &mut out);
        out
    }

    fn flatten_do_into<'b>(&self, args: &'b [KlExpr], out: &mut Vec<&'b KlExpr>) {
        if args.len() == 2 {
            if let Some(inner) = self.do_args(&args[1]) {
                out.push(&args[0]);
                self.flatten_do_into(inner, out);
                return;
            }
        }
        out.extend(args.iter());
    }

    fn do_args<'b>(&self, e: &'b KlExpr) -> Option<&'b [KlExpr]> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if self.sym_str(items.first()?)? != "do" {
            return None;
        }
        Some(&items[1..])
    }

    /// `(cons …)` that is either a lambda-form alist or a long literal spine.
    fn try_lit_cons(&self, items: &[KlExpr]) -> Option<String> {
        if let Some(entries) = self.parse_lambda_alist(items) {
            if entries.len() >= 4 {
                return Some(self.emit_lambda_table("rt::lambda_alist", &entries, false));
            }
        }
        if let Some(lits) = self.parse_static_spine(items) {
            if lits.len() >= 8 {
                return Some(self.emit_lit_list(&lits));
            }
        }
        None
    }

    fn emit_lambda_table(&self, func: &str, entries: &[(String, usize)], fallible: bool) -> String {
        let mut table = String::from("&[");
        for (name, arity) in entries {
            table.push_str(&format!("({name:?}, {arity}),"));
        }
        table.push(']');
        let q = if fallible { "?" } else { "" };
        format!(
            "{{ const TABLE: &'static [(&'static str, usize)] = {table}; {func}(interp, TABLE){q} }}"
        )
    }

    fn emit_lit_list(&self, lits: &[StaticLit]) -> String {
        let mut table = String::from("&[");
        for lit in lits {
            table.push_str(&lit.emit());
            table.push(',');
        }
        table.push(']');
        format!("rt::lit_list(interp, {table})?")
    }

    /// Walk `(cons H T)` starting at `items` (the full application).
    fn parse_lambda_alist(&self, items: &[KlExpr]) -> Option<Vec<(String, usize)>> {
        let mut entries = Vec::new();
        let mut cur: &[KlExpr] = items;
        loop {
            if cur.len() != 3 || self.sym_str(cur.first()?)? != "cons" {
                return None;
            }
            entries.push(self.parse_lambda_cons(&cur[1])?);
            if self.is_nil(&cur[2]) {
                return Some(entries);
            }
            let KlExpr::App(next) = &cur[2] else {
                return None;
            };
            cur = next;
        }
    }

    fn parse_static_spine(&self, items: &[KlExpr]) -> Option<Vec<StaticLit>> {
        let mut lits = Vec::new();
        let mut cur: &[KlExpr] = items;
        loop {
            if cur.len() != 3 || self.sym_str(cur.first()?)? != "cons" {
                return None;
            }
            lits.push(self.try_static_lit(&cur[1])?);
            if self.is_nil(&cur[2]) {
                return Some(lits);
            }
            let KlExpr::App(next) = &cur[2] else {
                return None;
            };
            cur = next;
        }
    }

    /// `(shen.set-lambda-form-entry (cons F <curried F>))`.
    fn parse_set_lambda(&self, e: &KlExpr) -> Option<(String, usize)> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() != 2 || self.sym_str(items.first()?)? != "shen.set-lambda-form-entry" {
            return None;
        }
        self.parse_lambda_cons(&items[1])
    }

    /// `(cons F <nested lambdas calling F>)`.
    fn parse_lambda_cons(&self, e: &KlExpr) -> Option<(String, usize)> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() != 3 || self.sym_str(items.first()?)? != "cons" {
            return None;
        }
        let fname = self.sym_str(&items[1])?.to_string();
        let arity = self.parse_curried(&items[2], &fname)?;
        Some((fname, arity))
    }

    /// `(lambda V1 (lambda V2 … (F V1 V2 …)))` with the params used in order.
    fn parse_curried(&self, e: &KlExpr, fname: &str) -> Option<usize> {
        let mut params = Vec::new();
        let mut cur = e;
        while let KlExpr::App(items) = cur {
            if items.len() != 3 || self.sym_str(items.first()?)? != "lambda" {
                break;
            }
            params.push(self.sym_str(&items[1])?.to_string());
            cur = &items[2];
        }
        if params.is_empty() {
            return None;
        }
        let KlExpr::App(items) = cur else {
            return None;
        };
        // `and`/`or`/`if` are special forms. A curried call through
        // `apply_direct` would not short-circuit, so those stay compiled.
        const NOT_CURRIED: &[&str] = &[
            "if",
            "and",
            "or",
            "cond",
            "do",
            "let",
            "lambda",
            "freeze",
            "thaw",
            "trap-error",
            "type",
            "quote",
            "defun",
        ];
        if NOT_CURRIED.contains(&fname) {
            return None;
        }
        if self.sym_str(items.first()?)? != fname || items.len() - 1 != params.len() {
            return None;
        }
        for (arg, p) in items[1..].iter().zip(params.iter()) {
            if self.sym_str(arg)? != p {
                return None;
            }
        }
        Some(params.len())
    }

    fn try_static_lit(&self, e: &KlExpr) -> Option<StaticLit> {
        match e {
            KlExpr::Nil => Some(StaticLit::Nil),
            KlExpr::Bool(b) => Some(StaticLit::Bool(*b)),
            KlExpr::Int(n) => Some(StaticLit::Int(*n)),
            KlExpr::Str(s) => Some(StaticLit::Str(s.to_string())),
            KlExpr::Sym(id) => Some(StaticLit::Sym(self.interner.resolve(*id).to_string())),
            KlExpr::App(items) if items.len() == 2 && self.sym_str(items.first()?)? == "intern" => {
                if let KlExpr::Str(s) = &items[1] {
                    Some(StaticLit::Intern(s.to_string()))
                } else {
                    None
                }
            }
            KlExpr::App(items) if items.len() == 2 && self.sym_str(items.first()?)? == "vector" => {
                if let KlExpr::Int(n) = items[1] {
                    Some(StaticLit::Vector(n))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn sym_str<'b>(&'b self, e: &'b KlExpr) -> Option<&'b str> {
        match e {
            KlExpr::Sym(id) => Some(self.interner.resolve(*id)),
            _ => None,
        }
    }

    fn is_nil(&self, e: &KlExpr) -> bool {
        matches!(e, KlExpr::Nil)
    }

    /// Collapse a `tl` chain under `hd` or `tl` into `rt::list_ref` / `list_tail`.
    fn try_list_access(
        &mut self,
        head: &str,
        arg: &KlExpr,
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        let mut n: usize = if head == "tl" { 1 } else { 0 };
        let mut cur = arg;
        while let Some(inner) = self.unary_arg(cur, "tl") {
            n += 1;
            cur = inner;
        }
        let deep = if head == "hd" { n >= 1 } else { n >= 2 };
        if !deep {
            return Ok(None);
        }
        let base = self.compile_expr(cur, scope)?;
        let tv = self.fresh();
        let call = if head == "hd" {
            format!("rt::list_ref(&{tv}, {n})?")
        } else {
            format!("rt::list_tail(&{tv}, {n})?")
        };
        Ok(Some(format!("{{ let {tv} = {base}; {call} }}")))
    }

    fn unary_arg<'b>(&self, e: &'b KlExpr, name: &str) -> Option<&'b KlExpr> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() == 2 && self.sym_str(items.first()?)? == name {
            Some(&items[1])
        } else {
            None
        }
    }

    /// Compile a KL expression. Returns a Rust expression string that
    /// evaluates to `Value`. May use `?` against `ShenResult<Value>`
    /// values — the caller is responsible for being inside a function
    /// returning `ShenResult<Value>`.
    fn compile_expr(&mut self, expr: &KlExpr, scope: &mut Scope) -> Result<String, String> {
        Ok(match expr {
            KlExpr::Nil => "Value::nil()".into(),
            KlExpr::Bool(b) => format!("Value::bool({b})"),
            KlExpr::Int(n) => format!("Value::int({n}i64)"),
            KlExpr::Float(x) => format!("Value::float({x}f64)"),
            KlExpr::Str(s) => format!("Value::str({:?})", s.as_ref()),
            KlExpr::Sym(id) => {
                let name = self.interner.resolve(*id);
                if scope.has(name) {
                    format!("{}.clone()", rust_var(name))
                } else {
                    // Free symbol — innocent symbol semantics: evaluate
                    // to the symbol value itself.
                    format!("Value::sym(interp.intern_static({:?}))", name)
                }
            }
            KlExpr::App(items) => self.compile_app(items, scope)?,
        })
    }

    fn compile_app(&mut self, items: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if items.is_empty() {
            return Ok("Value::nil()".into());
        }
        let head_name = match &items[0] {
            KlExpr::Sym(s) => Some(self.interner.resolve(*s).to_string()),
            _ => None,
        };
        let args = &items[1..];

        if let Some(head) = head_name.as_deref() {
            if self.literal_tables && head == "cons" {
                if let Some(src) = self.try_lit_cons(items) {
                    return Ok(src);
                }
            }
            // `(hd (tl (tl X)))` re-walks the spine at every field. Lean
            // images share one walker. A lone `hd`/`tl` stays inlined.
            if self.lean_emit && (head == "hd" || head == "tl") && args.len() == 1 {
                if let Some(src) = self.try_list_access(head, &args[0], scope)? {
                    return Ok(src);
                }
            }
            match head {
                "if" => return self.compile_if(args, scope),
                "let" => return self.compile_let(args, scope),
                "cond" => return self.compile_cond(args, scope),
                "do" => return self.compile_do(args, scope),
                "and" => return self.compile_and(args, scope),
                "or" => return self.compile_or(args, scope),
                "lambda" => return self.compile_lambda(args, scope),
                "freeze" => return self.compile_freeze(args, scope),
                "thaw" => return self.compile_thaw(args, scope),
                "trap-error" => return self.compile_trap_error(args, scope),
                "type" => {
                    if args.is_empty() {
                        return Err("type: needs at least 1 arg".into());
                    }
                    return self.compile_expr(&args[0], scope);
                }
                "quote" => {
                    if args.len() != 1 {
                        return Err("quote: needs 1 arg".into());
                    }
                    return self.compile_quote(&args[0]);
                }
                _ => {}
            }

            // Locals shadow the function namespace: if `head` is a local
            // var, it's a value (closure) and we apply it.
            if scope.has(head) {
                let (binds, names) = self.bind_args(args, scope)?;
                return Ok(format!(
                    "{{ {binds}rt::apply_value(interp, {}.clone(), &[{}])? }}",
                    rust_var(head),
                    names.join(", ")
                ));
            }

            // Shen/Scheme-style mappings that exploit KL properties:
            // intern of a string literal, (value free-sym), (set free-sym).
            if let Some(src) = self.compile_kl_special(head, args, scope)? {
                return Ok(src);
            }

            // Prolog CPS: `(when T … (freeze B))` / cut / bind! thaw the last
            // arg immediately. Lowering skips the heap freeze (t-star's 23).
            if let Some(src) = self.compile_cps_freeze(head, args, scope)? {
                return Ok(src);
            }

            // Inlinable primitive? Emit a direct call to the rt:: helper,
            // bypassing the env-routed apply_named path. release-mode LLVM
            // inlines the helper body so e.g. `(+ X 1)` becomes a direct
            // Value::Int match.
            if let Some((rust_helper, fallible, needs_interp)) = inlinable(head, args.len()) {
                let (binds, names) = self.bind_args(args, scope)?;
                let refs: Vec<String> = names.iter().map(|n| format!("&{n}")).collect();
                let q = if fallible { "?" } else { "" };
                let args_src = if needs_interp {
                    if refs.is_empty() {
                        "interp".to_string()
                    } else {
                        format!("interp, {}", refs.join(", "))
                    }
                } else {
                    refs.join(", ")
                };
                return Ok(format!("{{ {binds}rt::{rust_helper}({args_src}){q} }}"));
            }

            // Same-module seal: saturated call to a defun in this file.
            // Native overrides stay on apply_direct so hot_* wins after install.
            if let Some(&arity) = self.module_fns.get(head) {
                if args.len() == arity && !SEAL_EXCLUDE.contains(&head) {
                    let (binds, names) = self.bind_args(args, scope)?;
                    return Ok(format!(
                        "{{ {binds}aot_{}(interp, &[{}])? }}",
                        sanitize_ident(head),
                        names.join(", ")
                    ));
                }
            }

            // Plain named call. Uses the direct table (populated for every
            // AOT function at install time) for the fast path when the
            // callee is an AOT-compiled kernel function.
            let (binds, names) = self.bind_args(args, scope)?;
            return Ok(format!(
                "{{ {binds}rt::apply_direct(interp, {:?}, &[{}])? }}",
                head,
                names.join(", ")
            ));
        }

        // Head is itself an expression — must evaluate to a closure.
        let head_src = self.compile_expr(&items[0], scope)?;
        let head_tv = self.fresh();
        let (binds, names) = self.bind_args(args, scope)?;
        Ok(format!(
            "{{ let {head_tv} = {head_src}; {binds}rt::apply_value(interp, {head_tv}, &[{}])? }}",
            names.join(", ")
        ))
    }

    /// Compile each argument and bind it to a fresh local so nested calls
    /// don't overlap mutable borrows of `interp`. Returns the binding
    /// statements and the list of bound names to use as call args.
    fn bind_args(
        &mut self,
        args: &[KlExpr],
        scope: &mut Scope,
    ) -> Result<(String, Vec<String>), String> {
        let mut binds = String::new();
        let mut names = Vec::with_capacity(args.len());
        for a in args {
            let src = self.compile_expr(a, scope)?;
            let tv = self.fresh();
            binds.push_str(&format!("let {tv} = {src}; "));
            names.push(tv);
        }
        Ok((binds, names))
    }

    fn compile_if(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 3 {
            return Err("if: expected 3 args".into());
        }
        let c = self.compile_expr(&args[0], scope)?;
        let t = self.compile_expr(&args[1], scope)?;
        let e = self.compile_expr(&args[2], scope)?;
        let tv = self.fresh();
        Ok(format!(
            "{{ let {tv} = {c}; if rt::is_truthy(interp, &{tv})? {{ {t} }} else {{ {e} }} }}"
        ))
    }

    fn compile_let(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 3 {
            return Err("let: expected 3 args".into());
        }
        let var = match &args[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s).to_string(),
            _ => return Err("let: var must be symbol".into()),
        };
        if let Some(src) = self.try_compile_freeze_cont(&var, &args[1], &args[2], scope, false)? {
            return Ok(src);
        }
        let value_src = self.compile_expr(&args[1], scope)?;
        scope.bind(&var);
        let body_src = self.compile_expr(&args[2], scope)?;
        scope.unbind(&var);
        Ok(format!(
            "{{ let {} = {value_src}; {body_src} }}",
            rust_var(&var)
        ))
    }

    fn compile_cond(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        // Compile (cond (T1 V1) (T2 V2) ... (true VN)) as nested if/else.
        // We don't have a "no-clause-matched" trap in this fast path —
        // the kernel always ends with a `(true ...)` clause.
        let mut acc = self.cond_miss(false);
        for clause in args.iter().rev() {
            let items = match clause {
                KlExpr::App(items) if items.len() == 2 => items,
                _ => return Err("cond: clause must be (test action)".into()),
            };
            let t = self.compile_expr(&items[0], scope)?;
            let v = self.compile_expr(&items[1], scope)?;
            let tv = self.fresh();
            acc = format!(
                "{{ let {tv} = {t}; if rt::is_truthy(interp, &{tv})? {{ {v} }} else {{ {acc} }} }}"
            );
        }
        Ok(acc)
    }

    fn compile_do(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.is_empty() {
            return Ok("Value::nil()".into());
        }
        if self.literal_tables {
            return self.compile_do_flat(args, scope, false);
        }
        let mut block = String::from("{ ");
        for (i, a) in args.iter().enumerate() {
            let src = self.compile_expr(a, scope)?;
            if i + 1 == args.len() {
                block.push_str(&src);
            } else {
                block.push_str(&format!("let _ = {src}; "));
            }
        }
        block.push_str(" }");
        Ok(block)
    }

    fn compile_and(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("and: expected 2 args".into());
        }
        if self.lean_emit {
            return self.compile_and_lean(args, scope);
        }
        let a = self.compile_expr(&args[0], scope)?;
        let b = self.compile_expr(&args[1], scope)?;
        let av = self.fresh();
        let bv = self.fresh();
        Ok(format!(
            "{{ let {av} = {a}; if !rt::is_truthy(interp, &{av})? {{ Value::bool(false) }} else {{ let {bv} = {b}; Value::bool(rt::is_truthy(interp, &{bv})?) }} }}"
        ))
    }

    /// Flatten a nest of binary `and`s and collapse a Shen list-pattern
    /// (`cons?` / head tag / proper tail) into `rt::headed_list`.
    fn compile_and_lean(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        let mut parts = Vec::new();
        for a in args {
            self.flatten_and(a, &mut parts);
        }
        let mut exprs = Vec::new();
        let mut i = 0;
        while i < parts.len() {
            if let Some((end, src)) = self.try_headed_run(&parts, i, scope) {
                exprs.push(src);
                i = end;
            } else {
                exprs.push(self.compile_expr(parts[i], scope)?);
                i += 1;
            }
        }
        Ok(self.emit_and_exprs(&exprs))
    }

    fn flatten_and<'b>(&self, e: &'b KlExpr, out: &mut Vec<&'b KlExpr>) {
        if let Some(args) = self.and_args(e) {
            for a in args {
                self.flatten_and(a, out);
            }
        } else {
            out.push(e);
        }
    }

    fn and_args<'b>(&self, e: &'b KlExpr) -> Option<&'b [KlExpr]> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() == 3 && self.sym_str(items.first()?)? == "and" {
            Some(&items[1..])
        } else {
            None
        }
    }

    /// A consecutive run: `(cons? V)`, `(= TAG (hd V))`, `(cons? (tl^k V))`…,
    /// `(= () (tl^len V))`. `len` is the element count, including the tag.
    fn try_headed_run(
        &self,
        parts: &[&KlExpr],
        i: usize,
        scope: &Scope,
    ) -> Option<(usize, String)> {
        let (var, depth0) = self.cons_check(parts.get(i)?, scope)?;
        if depth0 != 0 {
            return None;
        }
        let tag = self.tag_check(parts.get(i + 1)?, &var, scope)?;
        if tag.contains(['"', '\\']) || tag.chars().any(|c| c.is_control()) {
            return None;
        }
        let mut k = 1usize;
        let mut j = i + 2;
        while j < parts.len() {
            match self.cons_check(parts[j], scope) {
                Some((v, d)) if v == var && d == k => {
                    k += 1;
                    j += 1;
                }
                _ => break,
            }
        }
        let (v, d) = self.nil_tail(parts.get(j)?, scope)?;
        if v != var || d != k {
            return None;
        }
        let src = format!("rt::headed_list(interp, &{var}, \"{tag}\", {k})?");
        Some((j + 1, src))
    }

    fn cons_check(&self, e: &KlExpr, scope: &Scope) -> Option<(String, usize)> {
        let arg = self.unary_arg(e, "cons?")?;
        self.tl_spine(arg, scope)
    }

    fn tl_spine(&self, e: &KlExpr, scope: &Scope) -> Option<(String, usize)> {
        let mut n = 0usize;
        let mut cur = e;
        while let Some(inner) = self.unary_arg(cur, "tl") {
            n += 1;
            cur = inner;
        }
        let name = self.sym_str(cur)?;
        if !scope.has(name) {
            return None;
        }
        Some((rust_var(name), n))
    }

    fn tag_check(&self, e: &KlExpr, var: &str, scope: &Scope) -> Option<String> {
        let (left, right) = self.eq_pair(e)?;
        if let Some(tag) = self.free_sym(left, scope) {
            if self.is_hd_var(right, var) {
                return Some(tag);
            }
        }
        if let Some(tag) = self.free_sym(right, scope) {
            if self.is_hd_var(left, var) {
                return Some(tag);
            }
        }
        None
    }

    fn is_hd_var(&self, e: &KlExpr, var: &str) -> bool {
        let Some(arg) = self.unary_arg(e, "hd") else {
            return false;
        };
        let Some(name) = self.sym_str(arg) else {
            return false;
        };
        rust_var(name) == var
    }

    fn free_sym(&self, e: &KlExpr, scope: &Scope) -> Option<String> {
        let name = self.sym_str(e)?;
        if scope.has(name) {
            None
        } else {
            Some(name.to_string())
        }
    }

    fn nil_tail(&self, e: &KlExpr, scope: &Scope) -> Option<(String, usize)> {
        let (left, right) = self.eq_pair(e)?;
        if self.is_nil(left) {
            self.tl_spine(right, scope)
        } else if self.is_nil(right) {
            self.tl_spine(left, scope)
        } else {
            None
        }
    }

    fn eq_pair<'b>(&self, e: &'b KlExpr) -> Option<(&'b KlExpr, &'b KlExpr)> {
        let KlExpr::App(items) = e else {
            return None;
        };
        if items.len() == 3 && self.sym_str(items.first()?)? == "=" {
            Some((&items[1], &items[2]))
        } else {
            None
        }
    }

    fn emit_and_exprs(&mut self, exprs: &[String]) -> String {
        if exprs.is_empty() {
            return "Value::bool(true)".into();
        }
        let last = exprs.last().expect("nonempty");
        let mut acc =
            format!("{{ let __and = {last}; Value::bool(rt::is_truthy(interp, &__and)?) }}");
        for e in exprs[..exprs.len() - 1].iter().rev() {
            let tv = self.fresh();
            acc = format!(
                "{{ let {tv} = {e}; if !rt::is_truthy(interp, &{tv})? {{ Value::bool(false) }} else {{ {acc} }} }}"
            );
        }
        acc
    }

    fn compile_or(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("or: expected 2 args".into());
        }
        let a = self.compile_expr(&args[0], scope)?;
        let b = self.compile_expr(&args[1], scope)?;
        let av = self.fresh();
        let bv = self.fresh();
        Ok(format!(
            "{{ let {av} = {a}; if rt::is_truthy(interp, &{av})? {{ Value::bool(true) }} else {{ let {bv} = {b}; Value::bool(rt::is_truthy(interp, &{bv})?) }} }}"
        ))
    }

    fn compile_lambda(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("lambda: expected (lambda VAR BODY)".into());
        }
        let var = match &args[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s).to_string(),
            _ => return Err("lambda: param not a symbol".into()),
        };
        // Capture only outer vars the body actually references. Sort for
        // stable codegen output across runs.
        let mut captures = self.captures_used(&args[1], scope);
        captures.sort();

        let mut inner_scope = Scope::new();
        for c in &captures {
            inner_scope.bind(c);
        }
        inner_scope.bind(&var);

        let body_src = self.compile_expr(&args[1], &mut inner_scope)?;

        // Emit a Rust closure. `move` captures all clones by value. Alongside,
        // emit a traceable shadow capture vec of the same handles so the GC can
        // reach `Value`s sealed inside the opaque `dyn Fn` (GC Step 3 §5). Since
        // `Value` is `Copy`, the move-closure and the vec hold copies of the
        // same tagged words.
        let mut clone_list = String::new();
        for c in &captures {
            clone_list.push_str(&format!("let {0} = {0}.clone(); ", rust_var(c)));
        }
        let capture_vec = capture_vec_src(&captures);
        Ok(format!(
            "{{ {clone_list}rt::make_aot_closure(\"<lambda>\", 1, move |interp, args| {{ let {} = args[0].clone(); Ok({body_src}) }}, {capture_vec}, interp) }}",
            rust_var(&var)
        ))
    }

    fn compile_freeze(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 1 {
            return Err("freeze: expected 1 arg".into());
        }
        // 0-arity closure. Capture only outer vars the body references.
        let mut captures = self.captures_used(&args[0], scope);
        captures.sort();
        let mut inner_scope = Scope::new();
        for c in &captures {
            inner_scope.bind(c);
        }
        let body_src = self.compile_expr(&args[0], &mut inner_scope)?;
        let mut clone_list = String::new();
        for c in &captures {
            clone_list.push_str(&format!("let {0} = {0}.clone(); ", rust_var(c)));
        }
        let capture_vec = capture_vec_src(&captures);
        Ok(format!(
            "{{ {clone_list}rt::make_aot_closure(\"<freeze>\", 0, move |interp, _args| Ok({body_src}), {capture_vec}, interp) }}"
        ))
    }

    /// Pick out the subset of `scope.in_scope` that the closure body
    /// might actually look up. Walks the body collecting every
    /// `KlExpr::Sym(s)` reference and keeps only outer-scope names that
    /// appear in that set. Conservative: ignores inner `let`/`lambda`
    /// shadowing, since shadowing is resolved at runtime by
    /// innermost-wins lookup — over-capturing a slot is never wrong,
    /// just slightly larger. The big win is shrinking type-checker
    /// freezes whose body uses 3–5 vars out of a 20–50 entry scope.
    ///
    /// NOTE: iterates a `HashSet` — the returned order is
    /// NONDETERMINISTIC. Callers must sort before emitting (see the
    /// byte-stability invariants in the module docs).
    fn captures_used(&self, body: &KlExpr, scope: &Scope) -> Vec<String> {
        if scope.in_scope.is_empty() {
            return Vec::new();
        }
        let mut used: HashSet<String> = HashSet::new();
        self.collect_used_names(body, &mut used);
        if used.is_empty() {
            return Vec::new();
        }
        scope
            .in_scope
            .iter()
            .filter(|name| used.contains(name.as_str()))
            .cloned()
            .collect()
    }

    fn collect_used_names(&self, expr: &KlExpr, out: &mut HashSet<String>) {
        match expr {
            KlExpr::Sym(s) => {
                let name = self.interner.resolve(*s);
                if !out.contains(name) {
                    out.insert(name.to_string());
                }
            }
            KlExpr::App(items) => {
                for child in items.iter() {
                    self.collect_used_names(child, out);
                }
            }
            _ => {}
        }
    }

    fn compile_thaw(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 1 {
            return Err("thaw: expected 1 arg".into());
        }
        if let KlExpr::Sym(s) = &args[0] {
            let name = self.interner.resolve(*s);
            if let Some(src) = self.inline_thaws.get(name) {
                return Ok(src.clone());
            }
        }
        let f = self.compile_expr(&args[0], scope)?;
        Ok(format!("rt::apply_value(interp, {f}, &[])?"))
    }

    /// KL properties that map onto cheap Rust: intern of a string literal
    /// (Shen/Scheme: `(intern "foo")` → quote), `(value unbound-sym)` as a
    /// direct global load, `(set unbound-sym V)` as a direct store.
    fn compile_kl_special(
        &mut self,
        head: &str,
        args: &[KlExpr],
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        match head {
            "intern" if args.len() == 1 => {
                if let KlExpr::Str(s) = &args[0] {
                    return Ok(Some(match s.as_ref() {
                        "true" => "Value::bool(true)".to_string(),
                        "false" => "Value::bool(false)".to_string(),
                        other => format!("Value::sym(interp.intern_static({other:?}))"),
                    }));
                }
            }
            "=" if args.len() == 2 => {
                if let Some(src) = self.compile_eq_special(&args[0], &args[1], scope)? {
                    return Ok(Some(src));
                }
            }
            "value" if args.len() == 1 => {
                if let KlExpr::Sym(id) = &args[0] {
                    let name = self.interner.resolve(*id);
                    if !scope.has(name) {
                        return Ok(Some(format!("rt::global_value(interp, {name:?})?")));
                    }
                }
            }
            "set" if args.len() == 2 => {
                if let KlExpr::Sym(id) = &args[0] {
                    let name = self.interner.resolve(*id).to_string();
                    if !scope.has(&name) {
                        let val = self.compile_expr(&args[1], scope)?;
                        return Ok(Some(format!(
                            "{{ let __v = {val}; rt::set_global(interp, {name:?}, __v) }}"
                        )));
                    }
                }
            }
            _ => {}
        }
        Ok(None)
    }

    fn compile_trap_error(&mut self, args: &[KlExpr], scope: &mut Scope) -> Result<String, String> {
        if args.len() != 2 {
            return Err("trap-error: expected 2 args".into());
        }
        if let Some(opt) = self.try_trap_error_optimize(args, scope)? {
            return Ok(opt);
        }
        let body = self.compile_expr(&args[0], scope)?;
        let handler = self.compile_expr(&args[1], scope)?;
        // Wrap the body in an IIFE so `?` inside it propagates to the
        // closure, not the enclosing AOT function. Catch the error here
        // and dispatch to the handler.
        Ok(format!(
            "match (|| -> ShenResult<Value> {{ Ok({body}) }})() {{ Ok(v) => v, Err(e) => {{ let __h = {handler}; let __err = Value::err(e.message.clone()); rt::apply_value(interp, __h, &[__err])? }} }}"
        ))
    }

    /// Shen/Scheme `emit-trap-error-optimize`: `(trap-error (value X) (lambda E H))`
    /// → `value/or`, same for `<-address`. Enabled for all klcompile output
    /// (kernel + overlays) because the rewrite assumes operands don't raise
    /// their own errors and the handler ignores `E` — true of the kernel
    /// forms this fires on, and of overlay code that copies them.
    fn try_trap_error_optimize(
        &mut self,
        args: &[KlExpr],
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        let body_items = match &args[0] {
            KlExpr::App(items) if !items.is_empty() => items,
            _ => return Ok(None),
        };
        let op = match &body_items[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s),
            _ => return Ok(None),
        };
        if !matches!(op, "value" | "<-address" | "<-vector") {
            return Ok(None);
        }
        let handler_items = match &args[1] {
            KlExpr::App(items) if items.len() == 3 => items,
            _ => return Ok(None),
        };
        let hhead = match &handler_items[0] {
            KlExpr::Sym(s) => self.interner.resolve(*s),
            _ => return Ok(None),
        };
        if hhead != "lambda" {
            return Ok(None);
        }
        let param = match &handler_items[1] {
            KlExpr::Sym(s) => self.interner.resolve(*s),
            _ => return Ok(None),
        };
        // Handler must ignore the exception (Shen/Scheme's documented premise).
        if expr_uses_name(self.interner, param, &handler_items[2]) {
            return Ok(None);
        }
        // Operands must not themselves raise: compiling them with `?` outside
        // the trap would leak errors the original form catches.
        let operands = &body_items[1..];
        if !operands.iter().all(is_safe_operand) {
            return Ok(None);
        }
        let thunk = self.compile_freeze(std::slice::from_ref(&handler_items[2]), scope)?;
        match op {
            "value" if body_items.len() == 2 => {
                let x = self.compile_expr(&body_items[1], scope)?;
                Ok(Some(format!(
                    "{{ let __x = {x}; let __h = {thunk}; rt::apply_direct(interp, \"value/or\", &[__x, __h])? }}"
                )))
            }
            "<-address" if body_items.len() == 3 => {
                let x = self.compile_expr(&body_items[1], scope)?;
                let n = self.compile_expr(&body_items[2], scope)?;
                Ok(Some(format!(
                    "{{ let __x = {x}; let __n = {n}; let __h = {thunk}; rt::apply_direct(interp, \"<-address/or\", &[__x, __n, __h])? }}"
                )))
            }
            "<-vector" if body_items.len() == 3 => {
                let x = self.compile_expr(&body_items[1], scope)?;
                let n = self.compile_expr(&body_items[2], scope)?;
                Ok(Some(format!(
                    "{{ let __x = {x}; let __n = {n}; let __h = {thunk}; rt::apply_direct(interp, \"<-vector/or\", &[__x, __n, __h])? }}"
                )))
            }
            _ => Ok(None),
        }
    }

    /// `(when T _ _ _ (freeze B))`, `(shen.cut V C N (freeze B))`,
    /// `(shen.bind! P X V (freeze B))`, `(bind P X V _ _ (freeze B))`.
    /// These callees thaw the last argument immediately (prolog.kl).
    fn compile_cps_freeze(
        &mut self,
        head: &str,
        args: &[KlExpr],
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        let Some(body) = freeze_arg_body(self.interner, args.last()) else {
            return Ok(None);
        };
        match (head, args.len()) {
            ("when", 5) => {
                let t = self.compile_expr(&args[0], scope)?;
                let b = self.compile_expr(&args[1], scope)?;
                let c = self.compile_expr(&args[2], scope)?;
                let n = self.compile_expr(&args[3], scope)?;
                let body_src = self.compile_expr(body, scope)?;
                let tv = self.fresh();
                Ok(Some(format!(
                    "{{ let {tv} = {t}; let _ = {b}; let _ = {c}; let _ = {n}; if rt::is_truthy(interp, &{tv})? {{ {body_src} }} else {{ Value::bool(false) }} }}"
                )))
            }
            ("shen.cut", 4) => {
                let v = self.compile_expr(&args[0], scope)?;
                let c = self.compile_expr(&args[1], scope)?;
                let n = self.compile_expr(&args[2], scope)?;
                let body_src = self.compile_expr(body, scope)?;
                let rv = self.fresh();
                let cv = self.fresh();
                Ok(Some(format!(
                    "{{ let _ = {v}; let {cv} = {c}; let __n = {n}; let {rv} = {body_src}; if rt::is_truthy(interp, &rt::eq(&{rv}, &Value::bool(false)))? {{ let __u = rt::apply_direct(interp, \"shen.unlocked?\", &[{cv}])?; if rt::is_truthy(interp, &__u)? {{ let _ = rt::apply_direct(interp, \"shen.lock\", &[__n, {cv}])?; }} }} {rv} }}"
                )))
            }
            ("shen.bind!", 4) => {
                let p = self.compile_expr(&args[0], scope)?;
                let x = self.compile_expr(&args[1], scope)?;
                let vec = self.compile_expr(&args[2], scope)?;
                let body_src = self.compile_expr(body, scope)?;
                let pv = self.fresh();
                let xv = self.fresh();
                let vv = self.fresh();
                let rv = self.fresh();
                Ok(Some(format!(
                    "{{ let {pv} = {p}; let {xv} = {x}; let {vv} = {vec}; let _ = rt::apply_direct(interp, \"shen.bindv\", &[{pv}, {xv}, {vv}])?; let {rv} = {body_src}; if rt::is_truthy(interp, &rt::eq(&{rv}, &Value::bool(false)))? {{ rt::apply_direct(interp, \"shen.unwind\", &[{pv}, {vv}, {rv}])? }} else {{ {rv} }} }}"
                )))
            }
            ("bind", 6) => {
                // (bind P X Vec C N Cont) → bind! P X Vec Cont
                let p = self.compile_expr(&args[0], scope)?;
                let x = self.compile_expr(&args[1], scope)?;
                let vec = self.compile_expr(&args[2], scope)?;
                let c = self.compile_expr(&args[3], scope)?;
                let n = self.compile_expr(&args[4], scope)?;
                let body_src = self.compile_expr(body, scope)?;
                let pv = self.fresh();
                let xv = self.fresh();
                let vv = self.fresh();
                let rv = self.fresh();
                Ok(Some(format!(
                    "{{ let {pv} = {p}; let {xv} = {x}; let {vv} = {vec}; let _ = {c}; let _ = {n}; let _ = rt::apply_direct(interp, \"shen.bindv\", &[{pv}, {xv}, {vv}])?; let {rv} = {body_src}; if rt::is_truthy(interp, &rt::eq(&{rv}, &Value::bool(false)))? {{ rt::apply_direct(interp, \"shen.unwind\", &[{pv}, {vv}, {rv}])? }} else {{ {rv} }} }}"
                )))
            }
            _ => Ok(None),
        }
    }

    /// S37+ factoriser: `(let Go (freeze Else) Body)` where `Go` is only
    /// `(thaw Go)`'d. Emit a Rust closure (no Shen heap allocation) so Chez's
    /// local-procedure / jump lowering has a Rust analogue.
    fn try_compile_freeze_cont(
        &mut self,
        var: &str,
        value: &KlExpr,
        body: &KlExpr,
        scope: &mut Scope,
        tail: bool,
    ) -> Result<Option<String>, String> {
        let freeze_body = match value {
            KlExpr::App(items) if items.len() == 2 => {
                let head = match &items[0] {
                    KlExpr::Sym(s) => self.interner.resolve(*s),
                    _ => return Ok(None),
                };
                if head != "freeze" {
                    return Ok(None);
                }
                &items[1]
            }
            _ => return Ok(None),
        };
        if !only_thawed(self.interner, var, body) {
            return Ok(None);
        }
        let else_src = self.compile_expr(freeze_body, scope)?;
        let go = self.fresh();
        self.inline_thaws
            .insert(var.to_string(), format!("{go}(interp)?"));
        scope.bind(var);
        let body_src = if tail {
            self.compile_tail(body, scope)?
        } else {
            self.compile_expr(body, scope)?
        };
        scope.unbind(var);
        self.inline_thaws.remove(var);
        Ok(Some(format!(
            "{{ let {go} = |interp: &mut Interp| -> ShenResult<Value> {{ Ok({else_src}) }}; {body_src} }}"
        )))
    }

    /// Shen/Scheme `emit-equality-check`: nil / fail / symbol / string literals
    /// skip general `shen_eq`.
    fn compile_eq_special(
        &mut self,
        a: &KlExpr,
        b: &KlExpr,
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        if let Some(src) = self.compile_eq_hint(a, b, scope)? {
            return Ok(Some(src));
        }
        self.compile_eq_hint(b, a, scope)
    }

    fn compile_eq_hint(
        &mut self,
        lit: &KlExpr,
        other: &KlExpr,
        scope: &mut Scope,
    ) -> Result<Option<String>, String> {
        match lit {
            KlExpr::Nil => {
                let x = self.compile_expr(other, scope)?;
                Ok(Some(format!("Value::bool(({x}).is_nil())")))
            }
            KlExpr::Str(s) => {
                let x = self.compile_expr(other, scope)?;
                Ok(Some(format!(
                    "Value::bool(({x}).as_str() == Some({:?}))",
                    s.as_ref()
                )))
            }
            KlExpr::Sym(id) => {
                let name = self.interner.resolve(*id);
                if scope.has(name) {
                    return Ok(None);
                }
                if name == "shen.fail!" {
                    let x = self.compile_expr(other, scope)?;
                    return Ok(Some(format!(
                        "Value::bool(({x}).as_sym() == Some(interp.well_known.k_shen_fail))"
                    )));
                }
                let x = self.compile_expr(other, scope)?;
                Ok(Some(format!(
                    "Value::bool(({x}).as_sym() == Some(interp.intern_static({name:?})))"
                )))
            }
            KlExpr::App(items) if items.len() == 1 => {
                if let KlExpr::Sym(s) = &items[0] {
                    if self.interner.resolve(*s) == "fail" && !scope.has("fail") {
                        let x = self.compile_expr(other, scope)?;
                        return Ok(Some(format!(
                            "Value::bool(({x}).as_sym() == Some(interp.well_known.k_shen_fail))"
                        )));
                    }
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn compile_quote(&mut self, expr: &KlExpr) -> Result<String, String> {
        // Quote produces a literal Value. No lookups, no calls.
        Ok(match expr {
            KlExpr::Nil => "Value::nil()".into(),
            KlExpr::Bool(b) => format!("Value::bool({b})"),
            KlExpr::Int(n) => format!("Value::int({n}i64)"),
            KlExpr::Float(x) => format!("Value::float({x}f64)"),
            KlExpr::Str(s) => format!("Value::str({:?})", s.as_ref()),
            KlExpr::Sym(id) => format!(
                "Value::sym(interp.intern({:?}))",
                self.interner.resolve(*id)
            ),
            KlExpr::App(items) => {
                let elems: Vec<String> = items
                    .iter()
                    .map(|e| self.compile_quote(e))
                    .collect::<Result<Vec<_>, _>>()?;
                format!("Value::list([{}])", elems.join(", "))
            }
        })
    }
}

/// Scope tracker: which KL variable names are currently bound to a
/// Rust local. We use a flat `HashSet` because shadowing is rare in
/// kernel code and we only need to answer "is this name in scope".
enum StaticLit {
    Sym(String),
    Int(i64),
    Str(String),
    Bool(bool),
    Nil,
    Intern(String),
    Vector(i64),
}

impl StaticLit {
    fn emit(&self) -> String {
        match self {
            StaticLit::Sym(s) => format!("rt::Lit::Sym({s:?})"),
            StaticLit::Int(n) => format!("rt::Lit::Int({n})"),
            StaticLit::Str(s) => format!("rt::Lit::Str({s:?})"),
            StaticLit::Bool(b) => format!("rt::Lit::Bool({b})"),
            StaticLit::Nil => "rt::Lit::Nil".to_string(),
            StaticLit::Intern(s) => format!("rt::Lit::Intern({s:?})"),
            StaticLit::Vector(n) => format!("rt::Lit::Vector({n})"),
        }
    }
}

struct Scope {
    in_scope: HashSet<String>,
}

impl Scope {
    fn new() -> Self {
        Self {
            in_scope: HashSet::new(),
        }
    }
    fn bind(&mut self, name: &str) {
        self.in_scope.insert(name.to_string());
    }
    fn unbind(&mut self, name: &str) {
        self.in_scope.remove(name);
    }
    fn has(&self, name: &str) -> bool {
        self.in_scope.contains(name)
    }
}

/// Map a KL identifier to a Rust variable name (`v_<sanitized>`).
fn rust_var(name: &str) -> String {
    format!("v_{}", sanitize_ident(name))
}

/// Source for a closure's traceable shadow capture vec (GC Step 3 §5): a
/// `vec![v_A, v_B, …]` of the same handles the body `move`-captures, so the GC
/// can reach `Value`s sealed inside the opaque `dyn Fn`. Empty captures emit
/// `Vec::new()` (typed from the `make_aot_closure` parameter).
fn capture_vec_src(captures: &[String]) -> String {
    if captures.is_empty() {
        return "Vec::new()".to_string();
    }
    let items: Vec<String> = captures.iter().map(|c| rust_var(c)).collect();
    format!("vec![{}]", items.join(", "))
}

/// Extract the defun name from a top-level form, or None if it isn't a
/// well-formed `(defun NAME ARGS BODY)`.
fn defun_name(form: &KlExpr, interner: &Interner) -> Option<String> {
    let items = match form {
        KlExpr::App(items) => items,
        _ => return None,
    };
    if items.len() != 4 {
        return None;
    }
    let head = match &items[0] {
        KlExpr::Sym(s) => interner.resolve(*s),
        _ => return None,
    };
    if head != "defun" {
        return None;
    }
    match &items[1] {
        KlExpr::Sym(s) => Some(interner.resolve(*s).to_string()),
        _ => None,
    }
}

fn defun_name_arity(form: &KlExpr, interner: &Interner) -> Option<(String, usize)> {
    let items = match form {
        KlExpr::App(items) if items.len() == 4 => items,
        _ => return None,
    };
    let head = match &items[0] {
        KlExpr::Sym(s) => interner.resolve(*s),
        _ => return None,
    };
    if head != "defun" {
        return None;
    }
    let name = match &items[1] {
        KlExpr::Sym(s) => interner.resolve(*s).to_string(),
        _ => return None,
    };
    let arity = match &items[2] {
        KlExpr::Nil => 0,
        KlExpr::App(ps) => ps.len(),
        _ => return None,
    };
    Some((name, arity))
}

/// `Go` occurs only as `(thaw Go)` in the current frame — not inside a
/// `lambda`/`freeze` (those escape and would capture an unbound Rust local).
fn only_thawed(interner: &Interner, var: &str, expr: &KlExpr) -> bool {
    fn walk(interner: &Interner, var: &str, expr: &KlExpr, escape: bool) -> bool {
        match expr {
            KlExpr::Sym(s) => interner.resolve(*s) != var,
            KlExpr::App(items) => {
                if items.len() == 2 {
                    if let (KlExpr::Sym(h), KlExpr::Sym(v)) = (&items[0], &items[1]) {
                        if interner.resolve(*h) == "thaw" && interner.resolve(*v) == var {
                            return !escape;
                        }
                    }
                }
                let head = match items.first() {
                    Some(KlExpr::Sym(s)) => interner.resolve(*s),
                    _ => "",
                };
                let nest = escape || head == "lambda" || head == "freeze";
                items.iter().all(|c| walk(interner, var, c, nest))
            }
            _ => true,
        }
    }
    walk(interner, var, expr, false)
}

fn expr_uses_name(interner: &Interner, name: &str, expr: &KlExpr) -> bool {
    match expr {
        KlExpr::Sym(s) => interner.resolve(*s) == name,
        KlExpr::App(items) => items.iter().any(|c| expr_uses_name(interner, name, c)),
        _ => false,
    }
}

fn is_safe_operand(expr: &KlExpr) -> bool {
    !matches!(expr, KlExpr::App(_))
}

fn freeze_arg_body<'a>(interner: &Interner, last: Option<&'a KlExpr>) -> Option<&'a KlExpr> {
    let KlExpr::App(items) = last? else {
        return None;
    };
    if items.len() != 2 {
        return None;
    }
    match &items[0] {
        KlExpr::Sym(s) if interner.resolve(*s) == "freeze" => Some(&items[1]),
        _ => None,
    }
}

/// Kernel names with native overrides. Sealing to `aot_*` would skip them.
const SEAL_EXCLUDE: &[&str] = &[
    "hash",
    "put",
    "get",
    "unput",
    "element?",
    "shen.pvar?",
    "shen.lazyderef",
    "fail",
    "value/or",
    "<-address/or",
    "<-vector/or",
    "not",
    "boolean?",
    "integer?",
    "empty?",
    "symbol?",
    "variable?",
    "shen.analyse-symbol?",
    "@p",
    "tuple?",
    "fst",
    "snd",
    "vector",
    "<-vector",
    "vector->",
    "limit",
    "hdstr",
    "shen.byte->digit",
    "shen.digit?",
    "shen.lowercase?",
    "shen.uppercase?",
    "read-file-as-bytelist",
    "read-file-as-string",
    "pr",
];

/// Inlinable primitive table. Returns `(rt helper, fallible, needs_interp)`.
/// Arity must match exactly — partial application stays on the
/// apply_named path so its closure semantics are preserved.
///
/// `symbol?` is **not** inlined: the KL primitive is `is_sym()`, but the
/// kernel `symbol?` (overridden natively after boot) rejects booleans and
/// checks `analyse-symbol?`. AOT bodies must call the override.
fn inlinable(name: &str, arity: usize) -> Option<(&'static str, bool, bool)> {
    // (helper, expected_arity, fallible, needs_interp)
    let (helper, expected_arity, fallible, needs_interp) = match name {
        "+" => ("add", 2, true, false),
        "-" => ("sub", 2, true, false),
        "*" => ("mul", 2, true, false),
        "/" => ("div", 2, true, false),
        "<" => ("lt", 2, true, false),
        ">" => ("gt", 2, true, false),
        "<=" => ("lte", 2, true, false),
        ">=" => ("gte", 2, true, false),
        "=" => ("eq", 2, false, false),
        "cons" => ("cons", 2, false, false),
        "hd" => ("hd", 1, true, false),
        "tl" => ("tl", 1, true, false),
        "cons?" => ("is_cons", 1, false, false),
        "number?" => ("is_number", 1, false, false),
        "string?" => ("is_string", 1, false, false),
        "absvector?" => ("is_absvector", 1, false, false),
        "empty?" => ("is_empty", 1, false, false),
        "cn" => ("cn", 2, true, false),
        "hdstr" => ("hdstr", 1, true, false),
        "tlstr" => ("tlstr", 1, true, false),
        "string->n" => ("string_to_n", 1, true, false),
        "n->string" => ("n_to_string", 1, true, false),
        "<-address" => ("address_ref", 2, true, false),
        "address->" => ("address_set", 3, true, false),
        "not" => ("not", 1, true, true),
        "boolean?" => ("is_boolean", 1, false, true),
        "fail" => ("fail", 0, false, true),
        "intern" => ("intern", 1, true, true),
        _ => return None,
    };
    if arity == expected_arity {
        Some((helper, fallible, needs_interp))
    } else {
        None
    }
}

/// Map a KL identifier to a Rust-safe form. Non-alphanumeric characters
/// are hex-escaped as `_xHH_` so distinct KL names (`string?`, `string->`,
/// `string->n`) never collapse onto the same Rust ident.
fn sanitize_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' {
            out.push(c);
        } else {
            out.push_str(&format!("_x{:02x}_", c as u32));
        }
    }
    if out.is_empty() {
        out.push('x');
    }
    if out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn workspace_root() -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.pop();
        p.pop();
        p
    }

    fn kernel_versions() -> Vec<String> {
        std::fs::read_to_string(workspace_root().join("kernel/VERSIONS"))
            .expect("kernel/VERSIONS")
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .filter_map(|l| l.split_whitespace().next().map(str::to_string))
            .collect()
    }

    /// Pin the kernel skip set: with the kernel options, exactly the four
    /// `stlib.initialise-*` defuns of the vendored `stlib.kl` are
    /// force-skipped across each kernel's .kl files. A budget heuristic must
    /// never silently change this — the kernel AOT bytes are frozen behind
    /// Gate 6.
    #[test]
    fn kernel_skip_set_is_exactly_the_legacy_four() {
        for version in kernel_versions() {
            let dir = workspace_root()
                .join("kernel")
                .join("klambda")
                .join(&version);
            let mut slow_skipped = Vec::new();
            for entry in std::fs::read_dir(&dir).expect("kernel/klambda/<version>") {
                let path = entry.expect("dir entry").path();
                if path.extension().and_then(|e| e.to_str()) != Some("kl") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).expect("read .kl");
                let opts = CompileOptions::kernel(path.display().to_string());
                let (_, report) = compile_kl(&src, &opts).expect("compile");
                for s in report.skipped {
                    if s.contains("known-slow-to-compile") {
                        slow_skipped.push(s.split(':').next().unwrap().to_string());
                    }
                }
            }
            slow_skipped.sort();
            let mut expected: Vec<String> =
                KERNEL_SLOW_DEFUNS.iter().map(|s| s.to_string()).collect();
            expected.sort();
            assert_eq!(slow_skipped, expected, "kernel {version}");
        }
    }

    /// Captures are emitted in sorted order (the HashSet iteration is
    /// nondeterministic; the sort is the byte-stability rescue).
    #[test]
    fn lambda_captures_emit_sorted() {
        let src = "(defun f (Z A) (lambda X (cons Z (cons A X))))";
        let opts = CompileOptions::external("test.kl");
        let (out, report) = compile_kl(src, &opts).expect("compile");
        assert_eq!(report.compiled, vec!["f".to_string()]);
        let a = out.find("let v_A = v_A.clone();").expect("capture A");
        let z = out.find("let v_Z = v_Z.clone();").expect("capture Z");
        assert!(a < z, "captures must be sorted: A before Z");
    }

    /// The body-node budget skips oversized defuns; they stay on the
    /// loaded engine (apply_direct falls back per-name).
    #[test]
    fn body_node_budget_skips_oversized_defuns() {
        let src = "(defun big (X) (cons 1 (cons 2 (cons 3 (cons 4 X))))) (defun small (X) X)";
        let mut opts = CompileOptions::external("test.kl");
        opts.skip.max_body_nodes = Some(5);
        let (_, report) = compile_kl(src, &opts).expect("compile");
        assert_eq!(report.compiled, vec!["small".to_string()]);
        assert_eq!(report.skipped.len(), 1);
        assert!(report.skipped[0].starts_with("big: body too large"));
    }

    /// `install_all` must call `core::install` when `core.rs` has
    /// `pub fn install` / `core.kl` has defuns. 9f81b64 skipped the call
    /// after an empty first S42 codegen; 839cca1 left the skip after
    /// regenerating a real module.
    #[test]
    fn core_kl_defuns_require_install_all_to_call_core() {
        let root = workspace_root();
        let aot = root.join("crates/shen-rust/src/aot/kernel");
        let mod_rs = std::fs::read_to_string(aot.join("mod.rs")).expect("mod.rs");
        for version in kernel_versions() {
            let core_kl =
                std::fs::read_to_string(root.join(format!("kernel/klambda/{version}/core.kl")))
                    .expect("core.kl");
            let core_rs = std::fs::read_to_string(
                aot.join(format!("v{}/core.rs", version.replace('.', "_"))),
            )
            .expect("core.rs");
            let defun_count = core_kl.lines().filter(|l| l.starts_with("(defun ")).count();
            assert!(
                defun_count >= 50,
                "{version} core.kl should have ~60 defuns, found {defun_count}"
            );
            assert!(
                core_rs.contains("pub fn install("),
                "{version} core.rs must expose pub fn install when core.kl has defuns"
            );
        }
        assert!(
            mod_rs
                .lines()
                .any(|l| l.trim_start().starts_with("core::install(")),
            "install_all omits core::install while core.rs has pub fn install"
        );
    }

    /// External config emits shen_rust:: imports and a plain `//` header
    /// (no inner attrs — host file owns lints in include!-style use).
    #[test]
    fn external_config_header_shape() {
        let src = "(defun id (X) X)";
        let opts = CompileOptions::external("spec/foo.shen (bootstrapped)");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.starts_with("// Auto-generated by `klcompile` from spec/foo.shen"));
        assert!(out.contains("use shen_rust::aot::runtime as rt;"));
        assert!(!out.contains("#![allow"));
        assert!(!out.contains("use crate::"));
        assert!(!out.contains("fn run_toplevel"));
    }

    /// Eval-free images compile leftover top-level forms into `run_toplevel`
    /// instead of leaving them for the tree-walker.
    #[test]
    fn toplevel_runner_compiles_non_defuns() {
        let src = "(defun inc (X) (+ X 1))\n(inc 41)\n";
        let mut opts = CompileOptions::external("top.kl");
        opts.compile_toplevel = true;
        let (out, report) = compile_kl(src, &opts).expect("compile");
        assert_eq!(report.compiled, vec!["inc".to_string()]);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert!(out.contains("pub fn run_toplevel"));
        assert!(out.contains("rt::apply_direct(interp, \"inc\""));
    }

    /// Long literal spines and the lambda-form `do` become static tables.
    /// The kernel AOT config leaves the flag off, so Gate 6 is unchanged.
    #[test]
    fn literal_tables_lower_arity_spine_and_lambda_do() {
        let src = "\
(defun shen.initialise ()
  (do (shen.initialise-arity-table (cons abort (cons 0 (cons absvector (cons 1 (cons cons (cons 2 (cons hd (cons 1 ())))))))))
      (do (shen.set-lambda-form-entry (cons hd (lambda X (hd X))))
          (do (shen.set-lambda-form-entry (cons cons (lambda X (lambda Y (cons X Y)))))
              (do (shen.set-lambda-form-entry (cons tl (lambda X (tl X))))
                  (shen.set-lambda-form-entry (cons cn (lambda A (lambda B (cn A B))))))))))
";
        let mut opts = CompileOptions::external("tables.kl");
        opts.literal_tables = true;
        opts.skip.max_body_nodes = None;
        let (out, report) = compile_kl(src, &opts).expect("compile");
        assert_eq!(report.compiled, vec!["shen.initialise".to_string()]);
        assert!(out.contains("rt::lit_list"), "{out}");
        assert!(out.contains("rt::install_lambda_forms"), "{out}");
        assert!(
            !out.contains("make_aot_closure"),
            "curried lambda forms should be data, not per-entry closures"
        );
    }

    /// Lean eval-free emission: one install table, shared errors, `?` tests.
    /// The kernel config stays on the frozen straight-line shape.
    #[test]
    fn lean_flags_do_not_touch_the_kernel_config() {
        let src = "(defun f (X) (if X X X))";
        let kernel = CompileOptions::kernel("k.kl");
        let (frozen, _) = compile_kl(src, &kernel).expect("kernel");
        assert!(frozen.contains("install_f"));
        assert!(frozen.contains("match rt::is_truthy"));
        assert!(!frozen.contains("INSTALLED"));

        let mut lean = CompileOptions::external("k.kl");
        lean.table_install = true;
        lean.lean_emit = true;
        lean.set_tables = true;
        let (out, _) = compile_kl(src, &lean).expect("lean");
        assert!(out.contains("rt::install_fns"));
        assert!(out.contains("rt::arity_mismatch"));
        assert!(out.contains("rt::is_truthy(interp, &"));
        assert!(!out.contains("match rt::is_truthy"));
        assert!(!out.contains("fn install_f"));
    }

    #[test]
    fn lean_emit_collapses_headed_list_pattern() {
        let src = "(defun f (X Y) (cond ((and (cons? X) (and (= group-members (hd X)) (and (cons? (tl X)) (and (= () (tl (tl X))) (= X Y))))) true) (true false)))";
        let kernel = CompileOptions::kernel("k.kl");
        let (frozen, _) = compile_kl(src, &kernel).expect("kernel");
        assert!(!frozen.contains("headed_list"), "{frozen}");

        let mut lean = CompileOptions::external("k.kl");
        lean.lean_emit = true;
        let (out, _) = compile_kl(src, &lean).expect("lean");
        assert!(
            out.contains("rt::headed_list(interp, &v_X, \"group-members\", 2)?"),
            "{out}"
        );
        assert!(out.contains("rt::eq("), "{out}");
    }

    #[test]
    fn lean_emit_collapses_deep_list_access() {
        let src = "(defun f (X) (hd (tl (tl X))))";
        let kernel = CompileOptions::kernel("k.kl");
        let (frozen, _) = compile_kl(src, &kernel).expect("kernel");
        assert!(frozen.contains("rt::tl("), "{frozen}");
        assert!(!frozen.contains("list_ref"));

        let mut lean = CompileOptions::external("k.kl");
        lean.lean_emit = true;
        let (out, _) = compile_kl(src, &lean).expect("lean");
        assert!(out.contains("rt::list_ref("), "{out}");
    }

    /// `(intern "foo")` compiles to intern_static of the literal (Shen/Scheme
    /// quotes the interned symbol).
    #[test]
    fn intern_string_literal_uses_intern_static() {
        let src = "(defun f () (intern \"foo\"))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("intern_static(\"foo\")"), "{out}");
        assert!(!out.contains("rt::intern("));
    }

    /// `(value *stoutput*)` of a free symbol is a direct global load.
    #[test]
    fn value_of_free_symbol_uses_global_value() {
        let src = "(defun f () (value *stoutput*))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(
            out.contains("rt::global_value(interp, \"*stoutput*\")"),
            "{out}"
        );
    }

    /// `(trap-error (value X) (lambda E H))` → value/or, matching Shen/Scheme.
    #[test]
    fn trap_error_value_lowers_to_value_or() {
        let src = "(defun f (X) (trap-error (value X) (lambda E 0)))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("value/or"), "{out}");
        assert!(!out.contains("Value::err"), "{out}");
    }

    /// `empty?` inlines to `rt::is_empty`.
    #[test]
    fn empty_p_is_inlined() {
        let src = "(defun f (X) (empty? X))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("rt::is_empty"), "{out}");
    }

    #[test]
    fn eq_nil_uses_is_nil() {
        let src = "(defun f (X) (= X ()))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("is_nil()"), "{out}");
        assert!(!out.contains("rt::eq"), "{out}");
    }

    #[test]
    fn intern_true_false_are_bools() {
        let src = "(defun f () (intern \"true\"))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("Value::bool(true)"), "{out}");
    }

    #[test]
    fn freeze_continuation_is_local_closure() {
        let src = "(defun f (X Y) (let G (freeze Y) (if X X (thaw G))))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("|interp: &mut Interp|"), "{out}");
        assert!(!out.contains("make_aot_closure(\"<freeze>\""), "{out}");
    }

    #[test]
    fn same_module_saturated_call_is_sealed() {
        let src = "(defun g (X) X) (defun f (X) (g X))";
        let mut opts = CompileOptions::external("test.kl");
        opts.seal_same_module = true;
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("aot_g(interp,"), "{out}");
        assert!(!out.contains("apply_direct(interp, \"g\""), "{out}");
    }

    #[test]
    fn overlay_calls_are_not_sealed() {
        let src = "(defun g (X) X) (defun f (X) (g X))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("apply_direct(interp, \"g\""), "{out}");
        assert!(!out.contains("aot_g(interp,"), "{out}");
    }

    #[test]
    fn trap_error_skips_optimize_if_handler_uses_exn() {
        let src = "(defun f (X) (trap-error (value X) (lambda E (error-to-string E))))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(!out.contains("value/or"), "{out}");
        assert!(out.contains("Value::err"), "{out}");
    }

    #[test]
    fn trap_error_skips_optimize_if_operand_can_raise() {
        let src = "(defun f () (trap-error (<-vector (simple-error \"boom\") 1) (lambda E 42)))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(!out.contains("vector/or"), "{out}");
        assert!(out.contains("Value::err"), "{out}");
    }

    #[test]
    fn when_freeze_is_inlined() {
        let src = "(defun f (X) (when X A B C (freeze 1)))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(!out.contains("make_aot_closure(\"<freeze>\""), "{out}");
        assert!(out.contains("is_truthy"), "{out}");
    }

    #[test]
    fn freeze_inside_lambda_is_not_inlined() {
        let src = "(defun f (X) (let G (freeze X) (lambda Y (thaw G))))";
        let opts = CompileOptions::external("test.kl");
        let (out, _) = compile_kl(src, &opts).expect("compile");
        assert!(out.contains("make_aot_closure(\"<freeze>\""), "{out}");
    }
}
