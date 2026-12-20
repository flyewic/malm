//! Build script that discovers `docs/*.md` at compile time so `malm explain` stays in sync with `docs/`.

#![forbid(unsafe_code)]
#![expect(clippy::print_stderr, reason = "Cargo build script diagnostics")]

use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process;

fn main() {
    if let Err(err) = run() {
        eprintln!("malm build.rs error: {err}");
        process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let out_dir = PathBuf::from(env::var("OUT_DIR")?);
    let docs_dir = manifest_dir.join("../../docs");

    println!("cargo:rerun-if-changed=../../docs");

    if !docs_dir.is_dir() {
        return Err(format!("missing docs directory at `{}`", docs_dir.display()).into());
    }

    let mut entries: Vec<(String, String)> = Vec::new();
    for entry in fs::read_dir(&docs_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(stem) = path.file_stem().and_then(|n| n.to_str()) else {
            continue;
        };
        println!("cargo:rerun-if-changed=../../docs/{file_name}");
        entries.push((stem.to_owned(), file_name.to_owned()));
    }

    if entries.is_empty() {
        return Err(format!("no markdown docs found in `{}`", docs_dir.display()).into());
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut generated = String::from("pub(crate) const DOC_FILES: &[(&str, &str, &str)] = &[\n");
    for (stem, file_name) in &entries {
        let rel_display = format!("docs/{file_name}");
        let rel_include = format!("/../../docs/{file_name}");
        writeln!(
            generated,
            "    ({stem:?}, {rel_display:?}, include_str!(concat!(env!(\"CARGO_MANIFEST_DIR\"), {rel_include:?}))),"
        )?;
    }
    generated.push_str("];\n");

    fs::write(out_dir.join("docs_index.rs"), generated)?;
    Ok(())
}
