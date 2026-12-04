//! HTML-to-PNG via a headless Chromium (host-side, no new dependency).
//!
//! The renderer runs on the host, never in the container: the image has no
//! browser. A missing or failing browser is an error the caller treats as an
//! enhancement, never as a reason to fail the pipeline.
//!
//! Resolution order: `SOCIAL_BOT_CHROMIUM`, the Playwright cache
//! (`~/.cache/ms-playwright`), then `chromium` / `chromium-browser` /
//! `google-chrome` on `PATH`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Chromium is missing or the screenshot failed.
#[derive(Debug, thiserror::Error)]
pub enum ShotError {
    /// No Chromium binary was found.
    #[error("no Chromium found (SOCIAL_BOT_CHROMIUM, ~/.cache/ms-playwright, or chromium on PATH)")]
    NoBrowser,
    /// Chromium could not run or produced no file.
    #[error("{0}")]
    Failed(String),
}

/// The Chromium binary path, or `""` when none is available.
#[must_use]
pub fn find_chromium() -> String {
    let explicit = std::env::var("SOCIAL_BOT_CHROMIUM").unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = std::env::var_os("PATH");
    find_chromium_from(Some(explicit.trim()), home.as_deref(), path.as_deref())
}

fn find_chromium_from(explicit: Option<&str>, home: Option<&Path>, path: Option<&OsStr>) -> String {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        if Path::new(explicit).is_file() {
            return explicit.to_string();
        }
    }
    if let Some(home) = home {
        if let Some(found) = playwright_chromium(home) {
            return found;
        }
    }
    for name in ["chromium", "chromium-browser", "google-chrome"] {
        if let Some(found) = which(name, path) {
            return found;
        }
    }
    String::new()
}

fn playwright_chromium(home: &Path) -> Option<String> {
    let cache = home.join(".cache/ms-playwright");
    let mut candidates: Vec<PathBuf> = std::fs::read_dir(&cache)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("chromium-"))
        })
        .flat_map(|dir| {
            std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("chrome-linux"))
                })
                .flat_map(|dir| [dir.join("chrome"), dir.join("headless_shell")])
                .collect::<Vec<_>>()
        })
        .filter(|path| path.is_file())
        .collect();
    candidates.sort();
    candidates
        .pop()
        .and_then(|path| path.to_str().map(str::to_string))
}

fn which(name: &str, path: Option<&OsStr>) -> Option<String> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
        .and_then(|candidate| candidate.to_str().map(str::to_string))
}

/// Screenshot one HTML document to `dest`; return the path.
///
/// # Errors
/// Returns [`ShotError::NoBrowser`] when no Chromium is available, or
/// [`ShotError::Failed`] when it exits non-zero or writes no file.
pub fn html_to_png(page: &str, dest: &Path, width: u32, height: u32) -> Result<PathBuf, ShotError> {
    let binary = find_chromium();
    if binary.is_empty() {
        return Err(ShotError::NoBrowser);
    }
    html_to_png_with(&binary, page, dest, width, height)
}

fn html_to_png_with(
    binary: &str,
    page: &str,
    dest: &Path,
    width: u32,
    height: u32,
) -> Result<PathBuf, ShotError> {
    let temporary = std::env::temp_dir().join(format!(
        "social-bot-plate-{}-{}.html",
        std::process::id(),
        monotonic_stamp()
    ));
    std::fs::write(&temporary, page)
        .map_err(|error| ShotError::Failed(format!("cannot write the page: {error}")))?;
    let output = Command::new(binary)
        .args([
            "--headless=new",
            "--no-sandbox",
            "--disable-gpu",
            "--hide-scrollbars",
            &format!("--window-size={width},{height}"),
            &format!("--screenshot={}", dest.display()),
            &format!("file://{}", temporary.display()),
        ])
        .output();
    let _ = std::fs::remove_file(&temporary);
    let output = output.map_err(|error| ShotError::Failed(format!("chromium failed: {error}")))?;
    if !output.status.success() || !dest.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ShotError::Failed(format!(
            "chromium exited {}: {}",
            output.status.code().unwrap_or(-1),
            stderr.trim().chars().take(200).collect::<String>()
        )));
    }
    Ok(dest.to_path_buf())
}

fn monotonic_stamp() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_browser_is_not_found() {
        assert_eq!(find_chromium_from(None, None, None), "");
        assert_eq!(
            find_chromium_from(Some("/nonexistent/chromium"), None, None),
            ""
        );
    }

    #[test]
    fn an_explicit_browser_wins() {
        let found = find_chromium_from(Some("/bin/sh"), None, None);
        assert_eq!(found, "/bin/sh");
    }

    #[test]
    fn a_browser_that_writes_nothing_is_a_failure() {
        let dest = std::env::temp_dir().join("social-bot-shot-test.png");
        let _ = std::fs::remove_file(&dest);
        match html_to_png_with("/bin/false", "<html></html>", &dest, 10, 10) {
            Err(ShotError::Failed(_)) => {}
            other => panic!("want a failed shot, got {other:?}"),
        }
    }
}
