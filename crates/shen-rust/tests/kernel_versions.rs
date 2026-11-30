//! Every vendored kernel, booted by one build: `(version)`, and a
//! dictionary written through one path and read through another.
//!
//! ShenOSKernel 43.5 changed which bucket a key goes in (`dict.kl`). Native
//! code that copies one release's rule boots fine and then disagrees with
//! the kernel's own, so the bucket rule is detected from the loaded kernel
//! (`shen.dict-index`) and both directions are exercised. The kernel this
//! build was compiled for runs AOT; the others run interpreted.

use std::path::PathBuf;

use shen_rust::aot::runtime as rt;
use shen_rust::interp::boot::{
    boot_with_kernel, booted_kernel_version, register_fn_metadata, supported_kernels,
};
use shen_rust::interp::eval::Interp;
use shen_rust::kl::parser::parse_one;
use shen_rust::value::Value;

fn boot_version(version: &str) -> Interp {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../kernel/klambda")
        .join(version);
    let mut interp = Interp::new();
    boot_with_kernel(&mut interp, &dir).unwrap_or_else(|e| panic!("boot {version}: {e}"));
    interp
}

fn eval(interp: &mut Interp, src: &str) -> Value {
    let expr = parse_one(src, &mut interp.symbols).expect("parse");
    interp.eval(&expr).unwrap_or_else(|e| panic!("{src}: {e}"))
}

fn defined(interp: &mut Interp, name: &str) -> bool {
    let sym = interp.intern(name);
    interp.env.get_fn(sym).is_some()
}

fn check(version: &str) {
    let mut i = boot_version(version);
    assert_eq!(booted_kernel_version(&mut i).as_deref(), Some(version));

    const CAP: i64 = 7;
    const KEYS: i64 = 200;
    eval(&mut i, &format!("(set *d* (shen.dict {CAP}))"));
    let dict = eval(&mut i, "(value *d*)");

    // Kernel source path writes (`eval`), the direct-call path reads
    // (`apply_direct`, what AOT and native code use), and the reverse.
    for n in 0..KEYS {
        eval(&mut i, &format!("(shen.dict-> (value *d*) {n} {})", n * 2));
        let got = rt::apply_direct(&mut i, "shen.<-dict", &[dict, Value::int(n)]).unwrap();
        assert_eq!(got.as_int(), Some(n * 2), "{version}: key {n}");

        let key = Value::int(n + KEYS);
        rt::apply_direct(&mut i, "shen.dict->", &[dict, key, Value::int(n)]).unwrap();
        let got = eval(&mut i, &format!("(shen.<-dict (value *d*) {})", n + KEYS));
        assert_eq!(got.as_int(), Some(n), "{version}: key {}", n + KEYS);
    }

    // Each key sits in the bucket this kernel's own rule names.
    let indexed = defined(&mut i, "shen.dict-index");
    for n in 0..KEYS {
        let index = if indexed {
            format!("(shen.dict-index (value *d*) {n})")
        } else {
            format!("(hash {n} {CAP})")
        };
        let at = eval(&mut i, &index).as_int().expect("index");
        assert!((0..CAP).contains(&at), "{version}: key {n} in bucket {at}");
        let found = eval(
            &mut i,
            &format!("(cons? (assoc {n} (<-address (value *d*) (+ 3 {at}))))"),
        );
        assert_eq!(
            found.as_bool(),
            Some(true),
            "{version}: key {n} not at {at}"
        );
    }

    // The property store: written by the host (metadata registration calls
    // `put` from Rust), read by kernel code, and the reverse.
    eval(&mut i, "(defun host-fn (X Y) X)");
    register_fn_metadata(&mut i, &[("host-fn", 2)]).unwrap();
    assert_eq!(
        eval(&mut i, "(arity host-fn)").as_int(),
        Some(2),
        "{version}"
    );
    eval(&mut i, "(put thing colour 42 (value *property-vector*))");
    let pv = eval(&mut i, "(value *property-vector*)");
    let thing = Value::sym(i.intern("thing"));
    let colour = Value::sym(i.intern("colour"));
    let got = rt::apply_direct(&mut i, "get", &[thing, colour, pv]).unwrap();
    assert_eq!(got.as_int(), Some(42), "{version}");
    rt::apply_direct(&mut i, "unput", &[thing, colour, pv]).unwrap();
    let gone = eval(
        &mut i,
        "(trap-error (get thing colour (value *property-vector*)) (lambda E gone))",
    );
    assert_eq!(gone.as_sym(), Some(i.intern("gone")), "{version}");
}

#[test]
fn every_vendored_kernel_boots_and_keeps_its_dictionaries_consistent() {
    // Kernel boot tree-walks deeply; match the binary's large stack.
    std::thread::Builder::new()
        .stack_size(256 * 1024 * 1024)
        .spawn(|| {
            for version in supported_kernels() {
                check(version);
            }
        })
        .expect("spawn")
        .join()
        .expect("kernel version check");
}
