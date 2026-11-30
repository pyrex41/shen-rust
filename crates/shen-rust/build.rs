//! Select the kernel this crate is built for.
//!
//! `SHEN_KERNEL=<version>` picks one of the releases listed in
//! `kernel/VERSIONS` (default: the last entry). It decides which AOT kernel
//! is compiled in, which sources are embedded, and which kernel boots when
//! `SHEN_KERNEL` is unset at run time.

use std::path::PathBuf;
use std::{env, fs};

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let list = manifest.join("../../kernel/VERSIONS");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", list.display());
    println!("cargo:rerun-if-env-changed=SHEN_KERNEL");

    let text = fs::read_to_string(&list).unwrap_or_else(|e| panic!("{}: {e}", list.display()));
    let versions: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .collect();
    let default = *versions.last().expect("kernel/VERSIONS lists no kernel");
    let selected = match env::var("SHEN_KERNEL") {
        Ok(v) if !v.is_empty() => v,
        _ => default.to_string(),
    };
    assert!(
        versions.contains(&selected.as_str()),
        "unknown SHEN_KERNEL={selected:?}; supported kernels: {}",
        versions.join(", ")
    );

    println!("cargo:rustc-env=SHEN_KERNEL_COMPILED={selected}");
    println!(
        "cargo:rustc-env=SHEN_KERNEL_SUPPORTED={}",
        versions.join(",")
    );
    println!(
        "cargo:rustc-env=SHEN_KERNEL_SRC={}",
        manifest
            .join("../../kernel/klambda")
            .join(&selected)
            .display()
    );

    let aot = manifest
        .join("src/aot/kernel")
        .join(format!("v{}", selected.replace('.', "_")))
        .join("mod.rs");
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    fs::write(
        out.join("kernel_aot_select.rs"),
        format!("#[path = {:?}]\nmod selected;\n", aot.display().to_string()),
    )
    .expect("write kernel_aot_select.rs");
}
