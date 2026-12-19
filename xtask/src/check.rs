//! Workspace verification gate: fmt, layering, clippy, tests.
#![expect(clippy::print_stdout, reason = "CLI output")]

use std::ffi::OsString;
use std::process::Command;

use anyhow::{Result, bail};

use crate::deps;

pub(crate) fn run() -> Result<()> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    run_cmd(&cargo, &["fmt", "--all", "--", "--check"])?;
    deps::run()?;
    run_cmd(
        &cargo,
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run_cmd(&cargo, &["test", "--workspace"])?;
    println!("xtask check: all checks passed");
    Ok(())
}

fn run_cmd(program: &OsString, args: &[&str]) -> Result<()> {
    println!("==> {} {}", program.to_string_lossy(), args.join(" "));
    let status = Command::new(program).args(args).status()?;
    if !status.success() {
        bail!(
            "command failed: {} {}",
            program.to_string_lossy(),
            args.join(" ")
        );
    }
    Ok(())
}
