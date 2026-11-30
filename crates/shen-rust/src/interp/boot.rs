//! Kernel boot: load the KL kernel files, set port metadata, run
//! `shen.initialise`, then publish primitive arity / lambda-form on the
//! kernel's property vector so `(fn NAME)` resolves correctly.
//!
//! The vendored kernels are community ShenOSKernel releases
//! (`Shen-Language/shen-sources`), one directory per version under
//! `kernel/klambda/`, listed in `kernel/VERSIONS`. `SHEN_KERNEL` selects one
//! at build time ([`COMPILED_KERNEL`]) and, for the on-disk boot, again at
//! run time ([`selected_kernel`]). Their `.kl` files contain only `defun`s (no
//! top-level effects), so load order is cosmetic; the fixed order below
//! follows shen-scheme 0.50's `*shen-files*` so diagnostics line up.
//! Initialisation is explicit: `init.kl` defines `shen.initialise`, which
//! boot calls once after every file is loaded; `stlib.kl` defines
//! `stlib.initialise`, and the bundled extensions have their own
//! `*.initialise` entry points (see `run_post_aot_initialisers`).

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::error::{ShenError, ShenResult};
use crate::interp::eval::Interp;
use crate::kl::parser::parse_all;
use crate::value::{Stream, Value};

/// The kernel this build was selected for (`SHEN_KERNEL` at build time,
/// default the last entry of `kernel/VERSIONS`). The AOT kernel linked into
/// the crate is this one.
pub const COMPILED_KERNEL: &str = env!("SHEN_KERNEL_COMPILED");

/// Every vendored kernel version, comma-separated, oldest first.
const SUPPORTED_KERNELS: &str = env!("SHEN_KERNEL_SUPPORTED");

/// Every vendored kernel version, oldest first.
pub fn supported_kernels() -> impl Iterator<Item = &'static str> {
    SUPPORTED_KERNELS.split(',')
}

/// The kernel the on-disk boot loads: the run-time `SHEN_KERNEL` variable,
/// or [`COMPILED_KERNEL`] when it is unset or empty. An unlisted version is
/// an error naming the supported ones.
pub fn selected_kernel() -> ShenResult<String> {
    match std::env::var("SHEN_KERNEL") {
        Ok(v) if !v.is_empty() => check_kernel_version(&v).map(|()| v),
        _ => Ok(COMPILED_KERNEL.to_string()),
    }
}

fn check_kernel_version(version: &str) -> ShenResult<()> {
    if supported_kernels().any(|v| v == version) {
        Ok(())
    } else {
        Err(ShenError::new(format!(
            "unknown SHEN_KERNEL={version:?}; supported kernels: {}",
            supported_kernels().collect::<Vec<_>>().join(", ")
        )))
    }
}

macro_rules! embedded {
    ($($file:literal),* $(,)?) => {
        &[$(include_str!(concat!(env!("SHEN_KERNEL_SRC"), "/", $file))),*]
    };
}

/// The [`COMPILED_KERNEL`] sources, embedded at compile time in boot order
/// (the same files as [`KERNEL_FILES`]). For hosts with no filesystem
/// access; unused, it is not linked.
pub const EMBEDDED_KERNEL: &[&str] = embedded![
    "toplevel.kl",
    "core.kl",
    "sys.kl",
    "dict.kl",
    "sequent.kl",
    "yacc.kl",
    "reader.kl",
    "prolog.kl",
    "track.kl",
    "load.kl",
    "writer.kl",
    "macros.kl",
    "declarations.kl",
    "types.kl",
    "t-star.kl",
    "init.kl",
    "stlib.kl",
    "extension-features.kl",
    "extension-expand-dynamic.kl",
    "extension-launcher.kl",
    "extension-programmable-pattern-matching.kl",
    "extension-namespaces.kl",
];

/// File names in boot order. Vendored under `kernel/klambda/<version>/`.
///
/// The kernel set and its order follow the community 43.1 release: the 16 kernel modules, the precompiled standard
/// library (`stlib.kl`), then the extensions shen-scheme 0.50 bundles
/// (`features`, `launcher`, `programmable-pattern-matching`, `namespaces`).
/// `extension-expand-dynamic.kl` is retained from this port's previous boot
/// list (Yggdrasil's stage-1 tooling uses it). `extension-type-annotations.kl`
/// is vendored and AOT-generated for audit completeness but not booted, as in
/// shen-scheme 0.50.
const KERNEL_FILES: &[&str] = &[
    "toplevel.kl",
    "core.kl",
    "sys.kl",
    "dict.kl",
    "sequent.kl",
    "yacc.kl",
    "reader.kl",
    "prolog.kl",
    "track.kl",
    "load.kl",
    "writer.kl",
    "macros.kl",
    "declarations.kl",
    "types.kl",
    "t-star.kl",
    "init.kl",
    "stlib.kl",
    "extension-features.kl",
    "extension-expand-dynamic.kl",
    "extension-launcher.kl",
    "extension-programmable-pattern-matching.kl",
    "extension-namespaces.kl",
];

/// Zero-argument initialisers run after the kernel is fully installed
/// (AOT + native overrides), in shen-scheme 0.50's `*init-code*` order.
/// Each is skipped when the function is not defined (shaken kernels).
/// `stlib.initialise` installs the standard library's arities, lambda
/// forms, macros, synonyms, datatypes and types (ShenOSKernel 41.1+).
///
/// `shen.x.features.initialise` is deliberately not called: this port
/// provides `shen.x.features.current` natively (`register_shenx`).
const POST_AOT_INITIALISERS: &[&str] = &[
    "shen.x.programmable-pattern-matching.initialise",
    "shen.x.namespaces.initialise",
    "stlib.initialise",
];

/// Names + arities of native primitives whose `arity` and `shen.lambda-form`
/// entries need to be installed on the kernel's `*property-vector*` after
/// `shen.initialise` runs, so `(fn NAME)` lookups succeed in code generated
/// by the kernel's own reader.
const PRIMITIVE_METADATA: &[(&str, usize)] = &[
    ("char-stream?", 1),
    ("read-unit-string", 1),
    ("write-string", 2),
    ("intern", 1),
    ("+", 2),
    ("*", 2),
    ("-", 2),
    ("/", 2),
    ("set", 2),
    ("value", 1),
    ("simple-error", 1),
    ("tc", 1),
    ("=", 2),
    ("cons", 2),
    ("hd", 1),
    ("tl", 1),
    ("number?", 1),
    ("cons?", 1),
    ("string?", 1),
    ("vector?", 1),
    ("absvector?", 1),
    ("str", 1),
    (">", 2),
    ("<", 2),
    ("<=", 2),
    (">=", 2),
    ("cn", 2),
    ("pos", 2),
    ("tlstr", 1),
    ("n->string", 1),
    ("string->n", 1),
    ("symbol?", 1),
    ("boolean?", 1),
    ("open", 2),
    ("close", 1),
    ("read-byte", 1),
    ("write-byte", 2),
    ("get-time", 1),
    ("type", 2),
    ("eval-kl", 1),
    ("absvector", 1),
    ("<-address", 2),
    ("address->", 3),
    ("apply", 2),
    ("error-to-string", 1),
    ("hash", 2),
    ("fn", 1),
];

/// Locate the directory of the [`selected_kernel`]. Search order:
/// 1. `SHEN_KERNEL_DIR` env var: its `<version>/` subdirectory if there is
///    one, else the directory itself (whatever kernel it holds).
/// 2. Walk parents looking for `kernel/klambda/<version>/core.kl`.
/// 3. Walk parents of the executable's directory (so `shen-rust eval …`
///    works from any cwd — e.g. hosting Yggdrasil from its own repo).
/// 4. CWD-relative candidates.
pub fn find_kernel_dir() -> ShenResult<PathBuf> {
    let version = selected_kernel()?;
    if let Ok(dir) = std::env::var("SHEN_KERNEL_DIR") {
        let root = PathBuf::from(dir);
        for p in [root.join(&version), root] {
            if p.join("core.kl").exists() {
                return Ok(p);
            }
        }
    }
    let vendored = |dir: &Path| -> PathBuf { dir.join("kernel").join("klambda").join(&version) };
    let cwd = std::env::current_dir().map_err(|e| ShenError::new(format!("getcwd: {e}")))?;
    let mut dir = cwd.clone();
    for _ in 0..12 {
        let candidate = vendored(&dir);
        if candidate.join("core.kl").exists() {
            return Ok(candidate);
        }
        if !dir.pop() {
            break;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut dir = exe;
        dir.pop(); // strip the binary name
        for _ in 0..12 {
            let candidate = vendored(&dir);
            if candidate.join("core.kl").exists() {
                return Ok(candidate);
            }
            if !dir.pop() {
                break;
            }
        }
    }
    let last = vendored(&cwd);
    if last.join("core.kl").exists() {
        return Ok(last);
    }
    Err(ShenError::new(format!(
        "could not locate kernel/klambda/{version}; set SHEN_KERNEL_DIR or run from the shen-rust root"
    )))
}

/// The `*version*` the booted kernel reports.
pub fn booted_kernel_version(interp: &mut Interp) -> Option<String> {
    let sym = interp.intern("*version*");
    interp
        .env
        .get_global(sym)
        .and_then(|v| v.as_str().map(str::to_string))
}

/// Full boot sequence. After this returns `Ok(())`, the interpreter is
/// running a fully-initialised Shen kernel.
pub fn boot(interp: &mut Interp) -> ShenResult<()> {
    let dir = find_kernel_dir()?;
    boot_with_kernel(interp, &dir)
}

pub fn boot_with_kernel(interp: &mut Interp, kernel_dir: &Path) -> ShenResult<()> {
    // Witness the generated guard types so a shengen-rust signature
    // change breaks Gate 2 (`cargo build`) here. See
    // `interp::guard_types_link` for the rationale.
    crate::interp::guard_types_link::witness();

    set_port_metadata(interp);
    set_home_directory(interp)?;
    set_standard_streams(interp);

    for name in KERNEL_FILES {
        load_kl_file(interp, &kernel_dir.join(name))?;
        // `sys.kl` defuns `hash` over the native primitive. Re-assert the
        // native before `declarations.kl` populates `*property-vector*`.
        if *name == "sys.kl" {
            crate::primitives::register_early_overrides(interp);
        }
    }

    run_shen_initialise(interp)?;
    register_all_metadata(interp)?;

    // Install AOT-compiled versions of every kernel function over the
    // tree-walked ones. The kernel's property-vector setup happens
    // during `shen.initialise` (above), which uses the tree-walked
    // defuns; only the function-namespace closures get replaced here.
    // `SHEN_RUST_NO_AOT` (env var) disables this — useful when
    // debugging whether a bug is in the AOT codegen or the tree-walker.
    // The precompiled full kernel is a default feature. Shaken binaries
    // leave `kernel-aot` off and install their own slice instead.
    //
    // It is compiled from one kernel. When another one was loaded
    // (`SHEN_KERNEL` / `SHEN_KERNEL_DIR` at run time) the AOT modules, and
    // the tiers layered on them, stay out and the loaded defuns are
    // interpreted.
    let aot_matches = booted_kernel_version(interp).as_deref() == Some(COMPILED_KERNEL);
    #[cfg(feature = "kernel-aot")]
    if aot_matches && std::env::var_os("SHEN_RUST_NO_AOT").is_none() {
        crate::aot::kernel::install_all(interp);
    }

    // After AOT installs, override the small set of upstream
    // call-frequency leaders (`element?`, `shen.pvar?`,
    // `shen.lazyderef`, `fail`, bulk file I/O) with native Rust.
    // `value/or`, `<-address/or` and `<-vector/or` were already installed
    // by `register_early_overrides` (after `sys.kl`, before
    // `shen.initialise`); this pass re-installs them. See
    // `register_hot_overrides`.
    crate::primitives::register_hot_overrides(interp);

    // Stage J1: tier one hand-JIT'd kernel leaf (`shen.length-h`) into the
    // direct-call table, overriding its AOT version. Gated by the `jit` feature
    // *and* the `SHEN_RUST_JIT` env var, so it's a no-op unless both are on.
    // See `design/jit-j1-handoff.md`.
    #[cfg(feature = "jit")]
    if aot_matches {
        crate::jit::install_jit(interp);
    }

    // L1 load-time typecheck memoization, off unless `SHEN_RUST_TC_CACHE`
    // is set. Installed last so its `load` / `shen.typecheck` wrappers
    // land over the AOT registrations above. See `interp::tc_cache`.
    // Its wrappers call the AOT `load` / `shen.typecheck` directly.
    if aot_matches {
        crate::interp::tc_cache::install_from_env(interp, kernel_dir);
    }

    // Run the standard-library and extension initialisers over the fully
    // installed kernel (AOT + native overrides), so their `declare`s go
    // through the compiled type checker rather than the tree-walker.
    run_post_aot_initialisers(interp)?;

    Ok(())
}

/// Call each of `POST_AOT_INITIALISERS` that is defined, in order:
/// the standard library's `stlib.initialise` and the bundled extensions'
/// initialisers. `boot_with_kernel` calls this last; callers of
/// `boot_from_kl_source` with a full (unshaken) kernel call it themselves
/// (a shaken slice may keep these functions without the type checker
/// their `declare`s need, so `boot_from_kl_source` does not).
pub fn run_post_aot_initialisers(interp: &mut Interp) -> ShenResult<()> {
    for name in POST_AOT_INITIALISERS {
        let sym = interp.intern(name);
        let Some(f) = interp.env.get_fn(sym).cloned() else {
            continue;
        };
        interp
            .apply(f, vec![])
            .map_err(|e| ShenError::new(format!("{name}: {e}")))?;
    }
    Ok(())
}

/// Boot-from-subset (Yggdrasil stage 2): bring up an interpreter from a
/// single shaken `kernel.kl` (KL source text) instead of the 21 vendored
/// kernel files. The sequence mirrors `boot_with_kernel` exactly, minus
/// the on-disk kernel dir, the JIT tier, and the tc-cache:
///
/// 1. port metadata / home dir / standard streams,
/// 2. tree-walk every form in `kernel_src` (defuns only, per the 41.x
///    contract — registering closures is cheap),
/// 3. `register_early_overrides` (`hash`, and the klcompile primitives
///    `value/or` / `<-address/or` / `<-vector/or`) before `(shen.initialise)`,
/// 4. `(shen.initialise)`,
/// 5. primitive arity / `shen.lambda-form` metadata on `*property-vector*`,
/// 6. the caller's AOT installer (klcompile output for the same shaken
///    kernel) over the tree-walked closures — partial coverage is fine,
///    skipped defuns stay tree-walked,
/// 7. `register_hot_overrides` LAST so the native fast paths
///    (`shen.lazyderef`, `shen.pvar?`, `fail`, …) shadow the AOT defuns.
///    That pass re-installs the early primitives.
pub fn boot_from_kl_source(
    interp: &mut Interp,
    kernel_src: &str,
    install_aot: Option<fn(&mut Interp)>,
) -> ShenResult<()> {
    crate::interp::guard_types_link::witness();

    set_port_metadata(interp);
    set_home_directory(interp)?;
    set_standard_streams(interp);

    eval_kl_source(interp, kernel_src, "shaken kernel", &[])?;
    crate::primitives::register_early_overrides(interp);

    run_shen_initialise(interp)?;
    register_all_metadata(interp)?;

    if let Some(install) = install_aot {
        install(interp);
    }

    crate::primitives::register_hot_overrides(interp);
    Ok(())
}

/// Boot a Yggdrasil slice whose defuns are already AOT-compiled.
///
/// Does not parse or evaluate KL. `install_kernel` registers the shaken
/// kernel defuns (including `shen.initialise` when the slice kept it).
/// `kernel_toplevel` runs any non-defun kernel forms, in source order,
/// after the hot native overrides and before `(shen.initialise)`. The
/// caller installs user AOT modules and runs user top-level forms after
/// this returns (hot overrides are already in place, matching
/// [`boot_from_kl_source`]).
///
/// This is the `cannot-reach=eval` path: the KL tree-walker is not used,
/// so a build with `--no-default-features` (no `interpreter`) can still
/// boot.
pub fn boot_aot_slice(
    interp: &mut Interp,
    install_kernel: fn(&mut Interp),
    kernel_toplevel: fn(&mut Interp) -> ShenResult<crate::value::Value>,
) -> ShenResult<()> {
    crate::interp::guard_types_link::witness();

    set_port_metadata(interp);
    set_home_directory(interp)?;
    set_standard_streams(interp);

    install_kernel(interp);
    // AOT `shen.initialise` calls `bound?`, which klcompile lowered to
    // `value/or`. `register_hot_overrides` (and the early primitives it
    // re-installs) must run after `install_kernel`, so the natives shadow
    // the slice, and before both toplevel forms and `shen.initialise`.
    crate::primitives::register_early_overrides(interp);
    crate::primitives::register_hot_overrides(interp);
    kernel_toplevel(interp)?;

    run_shen_initialise(interp)?;
    register_all_metadata(interp)?;
    Ok(())
}

/// Parse `src` as KL and evaluate every top-level form in order, except
/// `(defun NAME …)` forms whose NAME is in `skip_defuns` (used by the
/// Yggdrasil builder to avoid re-tree-walking defuns its generated AOT
/// module already registered). `label` is used in error messages only.
pub fn eval_kl_source(
    interp: &mut Interp,
    src: &str,
    label: &str,
    skip_defuns: &[&str],
) -> ShenResult<()> {
    let forms = parse_all(src, &mut interp.symbols)
        .map_err(|e| ShenError::new(format!("parse {label}: {e}")))?;
    for (i, form) in forms.iter().enumerate() {
        if !skip_defuns.is_empty() {
            if let Some(name) = top_level_defun_name(interp, form) {
                if skip_defuns.iter().any(|s| *s == name) {
                    continue;
                }
            }
        }
        interp
            .eval(form)
            .map_err(|e| ShenError::new(format!("{label}: form {} (1-based): {e}", i + 1)))?;
    }
    Ok(())
}

/// If `form` is `(defun NAME …)`, return NAME's text.
fn top_level_defun_name(interp: &Interp, form: &crate::kl::ast::KlExpr) -> Option<String> {
    use crate::kl::ast::KlExpr;
    let KlExpr::App(items) = form else {
        return None;
    };
    if items.len() != 4 {
        return None;
    }
    let KlExpr::Sym(head) = &items[0] else {
        return None;
    };
    if interp.resolve(*head) != "defun" {
        return None;
    }
    let KlExpr::Sym(name) = &items[1] else {
        return None;
    };
    Some(interp.resolve(*name).to_string())
}

/// Publish `arity` + `shen.lambda-form` entries on `*property-vector*`
/// for already-registered functions, exactly as `register_all_metadata`
/// does for primitives. The Yggdrasil builder calls this for user defuns
/// (manifest `fn=` lines) after installing their AOT module, so
/// `(fn NAME)` / partial application resolve for user code too.
pub fn register_fn_metadata(interp: &mut Interp, fns: &[(&str, usize)]) -> ShenResult<()> {
    register_metadata_entries(interp, fns.iter().copied())
}

/// Bind `*stinput*`, `*stoutput*`, `*sterror*` to host stdio streams.
/// The kernel reads these inside `shen.initialise` to install the default
/// `stinput`/`stoutput` global accessor functions.
fn set_standard_streams(interp: &mut Interp) {
    let stdin = Value::stream(Rc::new(RefCell::new(Stream::In(
        Box::new(std::io::stdin()),
    ))));
    let stdout = Value::stream(Rc::new(RefCell::new(Stream::Out(Box::new(
        std::io::stdout(),
    )))));
    let stderr = Value::stream(Rc::new(RefCell::new(Stream::Out(Box::new(
        std::io::stderr(),
    )))));
    let stin = interp.intern("*stinput*");
    let stout = interp.intern("*stoutput*");
    let sterr = interp.intern("*sterror*");
    interp.env.set_global(stin, stdin);
    interp.env.set_global(stout, stdout);
    interp.env.set_global(sterr, stderr);
}

/// Set globals the kernel reads at startup. `*version*` reflects the
/// upstream Shen kernel; `*language*` / `*implementation*` / `*port*` /
/// `*porters*` identify this port.
fn set_port_metadata(interp: &mut Interp) {
    let pairs: &[(&str, &str)] = &[
        ("*version*", COMPILED_KERNEL),
        ("*language*", "Rust"),
        ("*implementation*", "shen-rust"),
        // Port version tracks the workspace crate version so `(release)`,
        // `(port)`, and the REPL banner stay aligned with Cargo.toml.
        ("*release*", env!("CARGO_PKG_VERSION")),
        ("*port*", env!("CARGO_PKG_VERSION")),
        ("*porters*", "Reuben Brooks"),
        ("*os*", os_name()),
    ];
    for (name, value) in pairs {
        let sym = interp.intern(name);
        interp.env.set_global(sym, Value::str(Rc::from(*value)));
    }
    let tc_sym = interp.intern("*tc*");
    interp.env.set_global(tc_sym, Value::bool(false));
}

fn os_name() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "macOS"
    }
    #[cfg(target_os = "linux")]
    {
        "Linux"
    }
    #[cfg(target_os = "windows")]
    {
        "Windows"
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        "Unknown"
    }
}

fn set_home_directory(interp: &mut Interp) -> ShenResult<()> {
    let home = home_directory_string()?;
    let sym = interp.intern("*home-directory*");
    interp.env.set_global(sym, Value::str(Rc::from(home)));
    Ok(())
}

/// `*home-directory*`, always slash-terminated.
///
/// `std::env::current_dir` fails on wasm32 when the host has no preopen
/// (WASI) or no process cwd at all (`wasm32-unknown-unknown`). Falling
/// back to `"/"` lets a shaken image boot without a port-specific patch.
fn home_directory_string() -> ShenResult<String> {
    match std::env::current_dir() {
        Ok(cwd) => {
            let mut home = cwd.to_string_lossy().into_owned();
            if !home.ends_with('/') {
                home.push('/');
            }
            Ok(home)
        }
        Err(e) => {
            if cfg!(target_arch = "wasm32") {
                Ok("/".to_string())
            } else {
                Err(ShenError::new(format!("getcwd: {e}")))
            }
        }
    }
}

fn load_kl_file(interp: &mut Interp, path: &Path) -> ShenResult<()> {
    let src =
        fs::read_to_string(path).map_err(|e| ShenError::new(format!("read {path:?}: {e}")))?;
    let forms = parse_all(&src, &mut interp.symbols)
        .map_err(|e| ShenError::new(format!("parse {path:?}: {e}")))?;
    for (i, form) in forms.iter().enumerate() {
        interp
            .eval(form)
            .map_err(|e| ShenError::new(format!("{path:?}: form {} (1-based): {e}", i + 1)))?;
    }
    Ok(())
}

/// Run the kernel's post-load initialisation.
///
/// The community Shen kernel exposed a single `shen.initialise`
/// (from `init.kl`) that boot called once after loading. The Tarver
/// S42 refresh dropped that function: `declarations.kl` now performs
/// all of it via top-level forms evaluated *during* file load — it sets
/// `*property-vector*`, runs `shen.initialise-arity-table`, and builds
/// the lambda table (`shen.build-lambda-table`). So when `shen.initialise`
/// is absent the kernel is already initialised and this is a no-op; we
/// still call it when present so shaken/legacy kernels keep working.
fn run_shen_initialise(interp: &mut Interp) -> ShenResult<()> {
    let sym = interp.intern("shen.initialise");
    let Some(f) = interp.env.get_fn(sym).cloned() else {
        return Ok(());
    };
    interp
        .apply(f, vec![])
        .map_err(|e| ShenError::new(format!("shen.initialise: {e}")))?;
    Ok(())
}

/// After `shen.initialise` runs, `*property-vector*` and the kernel's
/// `put` function are defined. Call `(put NAME 'arity ARITY *pv*)` and,
/// when the primitive has positive arity, `(put NAME 'shen.lambda-form
/// CLOSURE *pv*)` so `(fn NAME)` lookups succeed.
fn register_all_metadata(interp: &mut Interp) -> ShenResult<()> {
    register_metadata_entries(interp, PRIMITIVE_METADATA.iter().copied())?;
    #[cfg(feature = "cedar")]
    register_metadata_entries(
        interp,
        crate::cedar::primitives::CEDAR_PRIMITIVES.iter().copied(),
    )?;
    Ok(())
}

fn register_metadata_entries<'a>(
    interp: &mut Interp,
    entries: impl Iterator<Item = (&'a str, usize)>,
) -> ShenResult<()> {
    let pv_sym = interp.intern("*property-vector*");
    let pv = match interp.env.get_global(pv_sym).cloned() {
        Some(v) => v,
        None => return Ok(()), // kernel didn't set it — nothing to do
    };
    let put_sym = interp.intern("put");
    let put = match interp.env.get_fn(put_sym).cloned() {
        Some(v) => v,
        None => return Ok(()),
    };
    let arity_sym = interp.intern("arity");
    let lambda_form_sym = interp.intern("shen.lambda-form");

    for (name, arity) in entries {
        let name_sym = interp.intern(name);
        let closure = match interp.env.get_fn(name_sym).cloned() {
            Some(v) => v,
            None => continue,
        };
        // (put NAME 'arity ARITY *pv*)
        let args = vec![
            Value::sym(name_sym),
            Value::sym(arity_sym),
            Value::int(arity as i64),
            pv.clone(),
        ];
        interp
            .apply(put.clone(), args)
            .map_err(|e| ShenError::new(format!("register arity for {name}: {e}")))?;
        if arity > 0 {
            // (put NAME 'shen.lambda-form CLOSURE *pv*)
            let args = vec![
                Value::sym(name_sym),
                Value::sym(lambda_form_sym),
                closure,
                pv.clone(),
            ];
            interp.apply(put.clone(), args).map_err(|e| {
                ShenError::new(format!("register shen.lambda-form for {name}: {e}"))
            })?;
        }
    }
    Ok(())
}
