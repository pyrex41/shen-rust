//! shen-rust REPL.
//!
//! Boots the Shen 42 kernel then routes each user line through the
//! kernel's own `eval` (which in turn does `(eval-kl (shen.shen->kl …))`).
//! Input is read one balanced s-expression at a time — partial lines are
//! buffered until the parentheses balance.

use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use shen_rust::error::ShenResult;
use shen_rust::interp::boot::boot;
use shen_rust::interp::eval::Interp;
use shen_rust::kl::ast::KlExpr;
use shen_rust::kl::parser::parse_one;
use shen_rust::symbol::SymId;
use shen_rust::value::Value;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    // `--served`: the long-running / served entrypoint. Enables the bytecode
    // VM for the whole process. The VM is ~2.3× faster than the tree-walker
    // once its per-closure compile cost amortizes across a served session
    // (load a theory once, serve many type-check / eval requests) — but it is
    // *not* the bare default, because a one-shot invocation never amortizes
    // that cost. See `design/perf-next-target-handoff.md`. Must run before any
    // closure is built, so flip it here, before the worker thread spawns.
    if args.iter().skip(1).any(|a| a == "--served") {
        shen_rust::interp::eval::enable_vm();
        eprintln!("shen-rust: served mode — bytecode VM enabled.");
    }
    // `--aot-gen OUT.rs IN1.shen [IN2.shen ...]`: the canonical AOT
    // overlay generation recipe — fresh kernel boot, `(bootstrap F)` per
    // input, concatenate the .kl in load order (KL last-wins), compile
    // via klcompile's external config with an overlay manifest, write
    // OUT.rs. Run rustfmt on the output afterwards (the wrapper script
    // scripts/codegen-shen-aot.sh does). A fresh boot per generation is
    // load-bearing: gensym'd locals in the bootstrap output depend on
    // session state, so dirty sessions produce byte-different output.
    if args.iter().skip(1).any(|a| a == "--aot-gen") {
        let pos = args.iter().position(|a| a == "--aot-gen").unwrap();
        let rest: Vec<String> = args[pos + 1..].to_vec();
        if rest.len() < 2 {
            eprintln!("Usage: shen-rust --aot-gen <out.rs> <in1.shen> [in2.shen ...]");
            return ExitCode::from(2);
        }
        let handle = std::thread::Builder::new()
            .name("aot-gen".to_string())
            .stack_size(1024 * 1024 * 1024)
            .spawn(move || run_aot_gen(&rest))
            .expect("spawn aot-gen thread");
        return handle.join().unwrap_or(ExitCode::from(2));
    }
    if args.iter().skip(1).any(|a| a == "--kernel-tests") {
        // The kernel suite hits deep AOT recursion in places (the reader,
        // YACC, type checker) which we don't trampoline through the Rust
        // stack. Bump the stack to 1 GB so those calls have room.
        let handle = std::thread::Builder::new()
            .name("kernel-tests".to_string())
            .stack_size(1024 * 1024 * 1024)
            .spawn(run_kernel_tests)
            .expect("spawn kernel-tests thread");
        return handle.join().unwrap_or(ExitCode::from(2));
    }
    // Standard Shen launcher protocol (extension-launcher.kl):
    //   shen-rust eval [-q] [-l FILE] [-e EXPR] [-s KEY VALUE] [-r] ...
    //   shen-rust script FILE [ARGS...]
    //   shen-rust repl
    //   shen-rust --help | --version
    // Dispatched to the kernel's own `shen.x.launcher.launch-shen` — the
    // same wiring shen-cl and ShenScript use. Existing entry points above
    // (`--served`, `--aot-gen`, `--kernel-tests`, bare REPL) keep their
    // behavior; only these launcher entry words route here.
    if args.get(1).is_some_and(|a| {
        matches!(
            a.as_str(),
            "eval" | "script" | "repl" | "--help" | "--version"
        )
    }) {
        // Engine selection for the launcher's batch entrypoints: `script`
        // and `eval` run *loaded* user code, where the bytecode VM's
        // per-body compile cost amortizes and wins 30–40% wall on real
        // workloads (measured on urdr's SHA/bigint suites; see
        // PERFORMANCE.md "Engine selection for launcher entrypoints").
        // Default the VM on for these two entry words only — the bare
        // REPL and `--kernel-tests` keep the tree-walker so the one-shot
        // cross-port ratio is untouched. `SHEN_RUST_VM=0` opts back out;
        // any explicit `SHEN_RUST_VM` setting wins over this default.
        // Must run before the worker thread spawns / any closure is built.
        if args
            .get(1)
            .is_some_and(|a| matches!(a.as_str(), "script" | "eval"))
            && std::env::var_os("SHEN_RUST_VM").is_none()
        {
            shen_rust::interp::eval::enable_vm();
        }
        // Same deep-recursion story as --kernel-tests: loaded user code
        // (e.g. the Yggdrasil shaker walking the kernel call graph)
        // recurses through non-self-tail-call frames well past the
        // default 8 MB. Give the launcher thread 1 GB.
        let handle = std::thread::Builder::new()
            .name("launcher".to_string())
            .stack_size(1024 * 1024 * 1024)
            .spawn(move || {
                let code = run_launcher(&args);
                // Timing aid (kernel deref-hoist trials): skip the TLS heap
                // teardown at thread exit, which can dominate wall and CPU.
                if std::env::var_os("KH_FAST_EXIT").is_some() {
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                    let _ = std::io::stderr().flush();
                    std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 1 });
                }
                code
            })
            .expect("spawn launcher thread");
        return handle.join().unwrap_or(ExitCode::from(2));
    }
    // Same stack-size workaround for the REPL: `(load "...")`-ing any
    // user code that runs through the type-checker tends to recurse
    // through enough non-self-tail-call frames to blow the default
    // 8 MB stack. 64 MB is enough for most reasonable workloads.
    let handle = std::thread::Builder::new()
        .name("repl".to_string())
        .stack_size(64 * 1024 * 1024)
        .spawn(run_repl)
        .expect("spawn repl thread");
    handle.join().unwrap_or(ExitCode::from(2))
}

fn run_repl() -> ExitCode {
    let mut interp = Interp::new();
    eprint!("shen-rust booting kernel… ");
    if let Err(e) = boot(&mut interp) {
        eprintln!("FAILED\n  {e}");
        return ExitCode::from(2);
    }
    eprintln!("ready.");
    print_banner(&interp);
    if let Err(e) = repl_loop(&mut interp) {
        eprintln!("repl: {e}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

/// Hand argv to the kernel's standard launcher (extension-launcher.kl):
/// `(shen.x.launcher.launch-shen ["shen-rust" ARGS...])` parses and runs
/// the command list and returns a result tagged `success` / `error` /
/// `show-help` / `unknown-arguments` / `launch-repl`. Non-REPL results
/// are rendered by the kernel's own `shen.x.launcher.default-handle-result`
/// and the tag is mapped onto the process exit code; `launch-repl` drops
/// into this binary's own REPL loop on the already-booted interpreter.
fn run_launcher(args: &[String]) -> ExitCode {
    let mut interp = Interp::new();
    // GC × engine interaction, made loud instead of silent: a `script`/`eval`
    // run hands the whole workload to ONE `apply` below, so the interpreter's
    // activation depth never returns to 0 and the GC Step-4 depth-0 safepoint
    // is unreachable for the entire run. Mid-run collection exists only in the
    // bytecode VM's dispatch loop (the hazard-gated safepoint; see
    // PERFORMANCE.md "GC for script workloads"). On the tree-walker,
    // SHEN_RUST_GC therefore cannot reclaim anything until the script ends —
    // warn so the flag is never a silent no-op.
    if args
        .get(1)
        .is_some_and(|a| matches!(a.as_str(), "script" | "eval"))
        && shen_rust::interp::eval::gc_active()
        && !shen_rust::interp::eval::vm_active()
    {
        eprintln!(
            "shen-rust: SHEN_RUST_GC is active but the tree-walk engine has no \
             mid-run safepoint: a `script`/`eval` run cannot collect before it \
             finishes (the heap only grows). Leave SHEN_RUST_VM unset (VM is \
             the default for script/eval) or set SHEN_RUST_VM=1 so mid-run \
             collection can fire in the bytecode dispatch loop."
        );
    }
    if let Err(e) = boot(&mut interp) {
        eprintln!("shen-rust: kernel boot failed: {e}");
        return ExitCode::from(2);
    }
    let argv = Value::list(
        std::iter::once("shen-rust")
            .map(Value::str)
            .chain(args[1..].iter().map(|s| Value::str(s.as_str()))),
    );
    let launch = interp.intern("shen.x.launcher.launch-shen");
    let Some(f) = interp.env.get_fn(launch).cloned() else {
        eprintln!("shen-rust: shen.x.launcher.launch-shen is not defined");
        return ExitCode::from(2);
    };
    let result = match interp.apply(f, vec![argv]) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("shen-rust: {e}");
            return ExitCode::from(1);
        }
    };
    let tag = result
        .head()
        .and_then(|h| h.as_sym())
        .map(|s| interp.resolve(s).to_string())
        .unwrap_or_default();
    if tag == "launch-repl" {
        print_banner(&interp);
        if let Err(e) = repl_loop(&mut interp) {
            eprintln!("repl: {e}");
            return ExitCode::from(1);
        }
        return ExitCode::SUCCESS;
    }
    let handler = interp.intern("shen.x.launcher.default-handle-result");
    if let Some(h) = interp.env.get_fn(handler).cloned() {
        if let Err(e) = interp.apply(h, vec![result]) {
            eprintln!("shen-rust: {e}");
            return ExitCode::from(1);
        }
    }
    match tag.as_str() {
        "error" | "unknown-arguments" => ExitCode::from(1),
        _ => ExitCode::SUCCESS,
    }
}

/// The canonical AOT-overlay generation recipe (see `aot::overlay` docs):
/// boot once, `(bootstrap F)` each `.shen` input via the kernel reader,
/// concatenate the emitted `.kl` in load order, compile with klcompile's
/// external config + manifest (source FNV over the `.shen` bytes in load
/// order, kernel digest of the booted kernel dir), write the module.
fn run_aot_gen(rest: &[String]) -> ExitCode {
    let out_path = std::path::PathBuf::from(&rest[0]);
    let inputs: Vec<std::path::PathBuf> = rest[1..].iter().map(std::path::PathBuf::from).collect();

    let kernel_dir = match shen_rust::interp::boot::find_kernel_dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("aot-gen: locate kernel: {e}");
            return ExitCode::from(1);
        }
    };
    let mut interp = Interp::new();
    eprint!("aot-gen booting kernel… ");
    if let Err(e) = shen_rust::interp::boot::boot_with_kernel(&mut interp, &kernel_dir) {
        eprintln!("FAILED\n  {e}");
        return ExitCode::from(2);
    }
    eprintln!("ready.");

    // Bootstrap each input from its own directory (the kernel's
    // read-file/open resolve against the process cwd), collect the .kl
    // text, and remove the intermediate file.
    let orig_cwd = std::env::current_dir().expect("cwd");
    let mut kl_src = String::new();
    let mut shen_src = String::new();
    for input in &inputs {
        let file_name = match input.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => {
                eprintln!("aot-gen: bad input path {input:?}");
                return ExitCode::from(1);
            }
        };
        match std::fs::read_to_string(input) {
            Ok(s) => shen_src.push_str(&s),
            Err(e) => {
                eprintln!("aot-gen: read {input:?}: {e}");
                return ExitCode::from(1);
            }
        }
        let dir = input.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(d) = dir {
            if let Err(e) = std::env::set_current_dir(d) {
                eprintln!("aot-gen: chdir {d:?}: {e}");
                return ExitCode::from(1);
            }
        }
        let src = format!("(bootstrap {file_name:?})");
        let result = parse_one(&src, &mut interp.symbols)
            .map_err(|e| shen_rust::error::ShenError::new(format!("parse: {e}")))
            .and_then(|expr| dispatch_through_kernel_eval(&mut interp, &expr));
        // `bootstrap` returns the emitted .kl path (as a string or symbol).
        let kl_name = match &result {
            Ok(v) => v
                .as_str()
                .map(str::to_string)
                .or_else(|| v.as_sym().map(|s| interp.resolve(s).to_string()))
                .unwrap_or_else(|| format!("{}.kl", file_name.trim_end_matches(".shen"))),
            Err(e) => {
                eprintln!("aot-gen: (bootstrap {file_name:?}): {e}");
                return ExitCode::from(1);
            }
        };
        match std::fs::read_to_string(&kl_name) {
            Ok(s) => {
                kl_src.push_str(&s);
                kl_src.push('\n');
                std::fs::remove_file(&kl_name).ok();
            }
            Err(e) => {
                eprintln!("aot-gen: read bootstrap output {kl_name:?}: {e}");
                return ExitCode::from(1);
            }
        }
        std::env::set_current_dir(&orig_cwd).expect("restore cwd");
    }

    let label = inputs
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(" + ");
    let mut opts =
        klcompile::CompileOptions::external(format!("{label} (canonical aot-gen recipe)"));
    opts.emit_manifest = Some(klcompile::ManifestInfo {
        source_fnv: shen_rust::aot::overlay::fnv64(shen_src.as_bytes()),
        kernel_fnv: shen_rust::aot::overlay::kernel_digest(&kernel_dir),
    });
    let (module, report) = match klcompile::compile_kl(&kl_src, &opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("aot-gen: klcompile: {e}");
            return ExitCode::from(1);
        }
    };
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    if let Err(e) = std::fs::write(&out_path, module) {
        eprintln!("aot-gen: write {out_path:?}: {e}");
        return ExitCode::from(1);
    }
    eprintln!(
        "aot-gen: {} compiled, {} skipped → {}",
        report.compiled.len(),
        report.skipped.len(),
        out_path.display()
    );
    for s in &report.skipped {
        eprintln!("  skipped: {s}");
    }
    ExitCode::SUCCESS
}

/// Boot the kernel, override `y-or-n?` to always answer yes, then run
/// `kernel/tests/runme.shen` non-interactively. Returns a non-zero exit
/// code if `(value test-harness.*failed*)` is positive at the end.
fn run_kernel_tests() -> ExitCode {
    let mut interp = Interp::new();
    eprint!("shen-rust booting kernel… ");
    if let Err(e) = boot(&mut interp) {
        eprintln!("FAILED\n  {e}");
        return ExitCode::from(2);
    }
    eprintln!("ready.");

    // The harness's `failed` definition asks `(y-or-n? "failed; continue?")`
    // and calls `(error "kill")` if the user answers no. Override with a
    // native primitive that unconditionally answers yes, so the suite
    // runs to completion instead of stopping at the first failure.
    interp.register_native("y-or-n?", 1, |_, _args| Ok(Value::bool(true)));

    // The kernel's `cd` only updates `*home-directory*` — it doesn't
    // chdir the process. `(load "runme.shen")` opens the file with a
    // bare relative path, so we need the process cwd to actually be in
    // kernel/tests/. Do the chdir at the host level.
    if let Err(e) = std::env::set_current_dir("kernel/tests") {
        eprintln!("kernel-tests: chdir kernel/tests: {e}");
        return ExitCode::from(1);
    }

    // Load harness.shen first so `reset`/`passed`/`failed` are defined.
    // `kerneltests.shen` ends with a `(reset)` call that zeroes the
    // counters before we can read them, so override `reset` to a no-op
    // between the two loads.
    let steps: &[&str] = &[
        "(cd \"\")",
        "(load \"harness.shen\")",
        // Defined by the harness inside the test-harness package.
        // After our override, the harness's terminal `(reset)` becomes
        // a no-op so the `*passed*`/`*failed*` counters survive.
        "",
        "(load \"kerneltests.shen\")",
    ];
    for src in steps {
        if src.is_empty() {
            interp.register_native("reset", 0, |_, _args| Ok(Value::nil()));
            continue;
        }
        match parse_one(src, &mut interp.symbols) {
            Ok(expr) => {
                if let Err(e) = dispatch_through_kernel_eval(&mut interp, &expr) {
                    eprintln!("kernel-tests: {src} failed: {e}");
                    return ExitCode::from(1);
                }
            }
            Err(e) => {
                eprintln!("kernel-tests: parse {src}: {e}");
                return ExitCode::from(1);
            }
        }
    }

    // The harness lives in the `test-harness` package and exports
    // `passed`/`failed`/`reset`, but `*passed*`/`*failed*` are not in
    // the export list, so Shen's package macro prefixes them.
    //
    // An unbound global means the corresponding counter was never
    // incremented (e.g. zero failures → `*failed*` never `set`'d). Treat
    // unbound as 0 rather than an error.
    let read_int = |interp: &mut Interp, name: &str| -> i64 {
        let sym = interp.intern(name);
        interp
            .env
            .get_global(sym)
            .and_then(|v| v.as_int())
            .unwrap_or_default()
    };
    let passed = read_int(&mut interp, "test-harness.*passed*");
    let failed = read_int(&mut interp, "test-harness.*failed*");

    println!("kernel-tests: passed: {passed}, failed: {failed}");
    if failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn print_banner(interp: &Interp) {
    let get = |name: &str| -> String {
        let mut symbols = interp.symbols.clone_for_lookup();
        let sym = symbols.intern(name);
        match interp
            .env
            .get_global(sym)
            .and_then(|v| v.as_str().map(str::to_string))
        {
            Some(s) => s,
            _ => String::from("?"),
        }
    };
    let version = get("*version*");
    let port = get("*port*");
    let lang = get("*language*");
    eprintln!("\nShen {version}, ©2021–2026 Mark Tarver  (shen-rust {port}, {lang})\n");
}

fn repl_loop(interp: &mut Interp) -> ShenResult<()> {
    let stdin = io::stdin();
    let mut handle = stdin.lock();
    let mut stdout = io::stdout();
    let mut buf = String::new();
    loop {
        if buf.is_empty() {
            print!("(0-) ");
        } else {
            print!("...  ");
        }
        stdout.flush().ok();
        let mut line = String::new();
        match handle.read_line(&mut line) {
            Ok(0) => {
                println!();
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("read: {e}");
                return Ok(());
            }
        }
        buf.push_str(&line);
        if !parens_balanced(&buf) {
            continue;
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            buf.clear();
            continue;
        }
        match parse_one(trimmed, &mut interp.symbols) {
            Ok(expr) => match dispatch_through_kernel_eval(interp, &expr) {
                Ok(v) => println!("{}", render(interp, &v)),
                Err(e) => println!("error: {e}"),
            },
            Err(e) => println!("parse error: {e}"),
        }
        buf.clear();
    }
}

/// Wrap the parsed expression in `(eval EXPR)` so the kernel's reader
/// pipeline (macro expansion + process-applications) runs. Fall back to
/// raw `eval` if the kernel's `eval` isn't bound yet.
fn dispatch_through_kernel_eval(interp: &mut Interp, expr: &KlExpr) -> ShenResult<Value> {
    let eval_sym = interp.intern("eval");
    if interp.env.get_fn(eval_sym).is_some() {
        let quoted = klexpr_to_value(expr);
        let f = interp.env.get_fn(eval_sym).cloned().unwrap();
        interp.apply(f, vec![quoted])
    } else {
        interp.eval(expr)
    }
}

fn klexpr_to_value(e: &KlExpr) -> Value {
    use shen_rust::value::Value as V;
    match e {
        KlExpr::Nil => V::nil(),
        KlExpr::Bool(b) => V::bool(*b),
        KlExpr::Int(n) => V::int(*n),
        KlExpr::Float(x) => V::float(*x),
        KlExpr::Str(s) => V::str(s.clone()),
        KlExpr::Sym(s) => V::sym(*s),
        KlExpr::App(items) => V::list(items.iter().map(klexpr_to_value)),
    }
}

fn parens_balanced(src: &str) -> bool {
    let mut depth: i32 = 0;
    let mut in_string = false;
    let mut in_block_comment = false;
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if in_block_comment {
            if c == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_string {
            if c == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if c == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if c == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'*' => {
                    in_block_comment = true;
                    i += 2;
                    continue;
                }
                b'\\' => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                    continue;
                }
                _ => {}
            }
        }
        if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth < 0 {
                return true; // let parser report the error
            }
        }
        i += 1;
    }
    depth == 0
}

fn render(interp: &Interp, v: &Value) -> String {
    if v.is_nil() {
        return "()".to_string();
    }
    if let Some(b) = v.as_bool() {
        return b.to_string();
    }
    if let Some(n) = v.as_int() {
        return n.to_string();
    }
    if let Some(x) = v.as_float() {
        return format_float(x);
    }
    if let Some(s) = v.as_str() {
        return s.to_string();
    }
    if let Some(s) = v.as_sym() {
        return interp.resolve(s).to_string();
    }
    if let Some(s) = v.error_message() {
        return format!("<error: {s}>");
    }
    if v.is_cons() {
        return render_list(interp, v);
    }
    if v.is_vec() {
        return render_vec(interp, v);
    }
    if v.is_closure() {
        return "<closure>".to_string();
    }
    if v.as_stream().is_some() {
        return "<stream>".to_string();
    }
    "<foreign>".to_string()
}

/// Print whole-number floats with `.0` so `4000.0` doesn't display as
/// `4000` (which is what Rust's default `{x}` format produces). The
/// kernel test suite compares results with `=`, and several tests
/// expect float results like `4000.0` for `(* 5000 .8)`.
///
/// NaN renders as lowercase `nan`. Rust's `Display` spells the infinities
/// lowercase (`inf` / `-inf`) but NaN as `NaN`; the cross-port convention
/// is all-lowercase, and shen-go / shen-lua both print `nan`. Keep this in
/// sync with the `str` primitive's copy in `crates/shen-rust/src/primitives.rs`.
fn format_float(x: f64) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_finite() && x == x.trunc() && x.abs() < 1e16 {
        format!("{x:.1}")
    } else {
        format!("{x}")
    }
}

/// Shen "print vectors" are absvectors whose slot 0 holds a printer
/// symbol (e.g. `shen.printF`) and slot 1 holds the string to display.
/// They're the standard representation for `(fn NAME)` results from
/// `defun` and similar.
fn render_vec(interp: &Interp, v: &Value) -> String {
    let cells = v.vec_cells();
    if cells.len() == 2 && cells[0].is_sym() {
        if let Some(s) = cells[1].as_str() {
            return s.to_string();
        }
    }
    let inner: Vec<String> = cells.iter().map(|c| render(interp, c)).collect();
    format!("<vector {}>", inner.join(" "))
}

fn render_list(interp: &Interp, v: &Value) -> String {
    let mut out = String::from("(");
    let mut cur = *v;
    let mut first = true;
    loop {
        if cur.is_nil() {
            break;
        }
        match (cur.head(), cur.tail()) {
            (Some(h), Some(t)) => {
                if !first {
                    out.push(' ');
                }
                out.push_str(&render(interp, h));
                first = false;
                cur = *t;
            }
            _ => {
                out.push_str(" . ");
                out.push_str(&render(interp, &cur));
                break;
            }
        }
    }
    out.push(')');
    out
}

// We don't actually expose a clone on Interner; cheat by interning into a
// fresh helper for the banner read-only path.
trait InternerHelper {
    fn clone_for_lookup(&self) -> SymIdLookup;
}
struct SymIdLookup {
    map: std::collections::HashMap<String, SymId>,
}
impl SymIdLookup {
    fn intern(&mut self, name: &str) -> SymId {
        *self.map.get(name).unwrap_or(&SymId(u32::MAX))
    }
}
impl InternerHelper for shen_rust::symbol::Interner {
    fn clone_for_lookup(&self) -> SymIdLookup {
        // Re-build a name->id map by iterating self.len(). Since
        // `Interner` doesn't expose iteration, fall back to the slow
        // path: not used in hot code (only for banner).
        SymIdLookup {
            map: (0..self.len())
                .map(|i| (self.resolve(SymId(i as u32)).to_string(), SymId(i as u32)))
                .collect(),
        }
    }
}
