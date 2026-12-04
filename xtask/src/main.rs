//! The one gate: `cargo xtask verify`.
//!
//! Runs formatting, clippy, tests and the repository's own architecture checks.
//! There is no second gate.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run(program: &str, args: &[&str]) -> anyhow::Result<()> {
    eprintln!("$ {program} {}", args.join(" "));
    let status = Command::new(program).args(args).status()?;
    if !status.success() {
        anyhow::bail!("{program} {} failed", args.join(" "));
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    match std::env::args().nth(1).as_deref() {
        Some("verify") | None => verify(),
        Some("arch") => arch(),
        Some(other) => anyhow::bail!("unknown xtask {other:?}; try `cargo xtask verify`"),
    }
}

fn verify() -> anyhow::Result<()> {
    run("cargo", &["fmt", "--all", "--check"])?;
    run(
        "cargo",
        &[
            "clippy",
            "--workspace",
            "--all-targets",
            "--all-features",
            "--",
            "-D",
            "warnings",
        ],
    )?;
    run("cargo", &["test", "--workspace"])?;
    arch()?;
    Ok(())
}

fn arch() -> anyhow::Result<()> {
    let mut failures: Vec<String> = Vec::new();

    // No unfinished work may ship.
    for (path, line, text) in rust_sources()? {
        let trimmed = text.trim();
        if trimmed.starts_with("todo!") || trimmed.starts_with("unimplemented!") {
            failures.push(format!(
                "{}:{line}: unfinished code: {trimmed}",
                path.display()
            ));
        }
    }

    // `unsafe` is forbidden (also enforced by [workspace.lints.rust]).
    // The gate itself spells the word, so it is not scanned.
    for (path, line, text) in rust_sources()? {
        if path.starts_with("xtask") {
            continue;
        }
        let code = text.split("//").next().unwrap_or("");
        if code.contains("unsafe ") {
            failures.push(format!("{}:{line}: unsafe code", path.display()));
        }
    }

    // The domain crate is pure: no I/O crates, no ambient clock or network.
    let domain = Path::new("crates/domain");
    let manifest = fs::read_to_string(domain.join("Cargo.toml"))?;
    for forbidden in ["tokio", "axum", "sqlx", "reqwest", "leptos"] {
        if manifest.contains(forbidden) {
            failures.push(format!("crates/domain/Cargo.toml depends on {forbidden}"));
        }
    }
    for entry in fs::read_dir(domain.join("src"))? {
        let path = entry?.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        for needle in [
            "std::fs",
            "std::net",
            "SystemTime::now",
            "Utc::now",
            "Local::now",
        ] {
            if text.contains(needle) {
                failures.push(format!("{}: domain uses {needle}", path.display()));
            }
        }
    }

    if failures.is_empty() {
        eprintln!("arch: clean");
        Ok(())
    } else {
        for failure in &failures {
            eprintln!("arch: {failure}");
        }
        anyhow::bail!("{} architecture failure(s)", failures.len())
    }
}

fn rust_sources() -> anyhow::Result<Vec<(PathBuf, usize, String)>> {
    let mut out = Vec::new();
    let roots = ["crates", "apps", "xtask"];
    for root in roots {
        collect(Path::new(root), &mut out)?;
    }
    Ok(out)
}

fn collect(dir: &Path, out: &mut Vec<(PathBuf, usize, String)>) -> anyhow::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            if path.file_name().and_then(|name| name.to_str()) == Some("target") {
                continue;
            }
            collect(&path, out)?;
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            let text = fs::read_to_string(&path)?;
            for (index, line) in text.lines().enumerate() {
                out.push((path.clone(), index + 1, line.to_string()));
            }
        }
    }
    Ok(())
}
