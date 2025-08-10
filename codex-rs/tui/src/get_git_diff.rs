//! Utility to compute the current Git diff for the working directory.
//!
//! The implementation mirrors the behaviour of the TypeScript version in
//! `codex-cli`: it returns the diff for tracked changes as well as any
//! untracked files. When the current directory is not inside a Git
//! repository, the function returns `Ok((false, String::new()))`.

use std::io;
use std::path::Path;
use std::process::Command;
use std::process::Stdio;

const MAX_DIFF_BYTES: usize = 1_000_000; // ~1MB
const MAX_DIFF_LINES: usize = 2000;

/// Return value of [`get_git_diff`].
///
/// * `bool` – Whether the current working directory is inside a Git repo.
/// * `String` – The concatenated diff (may be empty).
pub(crate) fn get_git_diff() -> io::Result<(bool, String)> {
    // First check if we are inside a Git repository.
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }

    // 1. Diff for tracked files (enable rename detection).
    let tracked_diff = run_git_capture_diff(&["diff", "--color", "-M"])?;

    // 2. Determine untracked files.
    let untracked_output = run_git_capture_stdout(&["ls-files", "--others", "--exclude-standard"])?;

    let mut untracked_diff = String::new();
    let null_device: &Path = if cfg!(windows) {
        Path::new("NUL")
    } else {
        Path::new("/dev/null")
    };

    for file in untracked_output
        .split('\n')
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        // Use `git diff --no-index` to generate a diff against the null device.
        let args = [
            "diff",
            "--color",
            "--no-index",
            "--",
            null_device.to_str().unwrap_or("/dev/null"),
            file,
        ];

        match run_git_capture_diff(&args) {
            Ok(diff) => untracked_diff.push_str(&diff),
            // If the file disappeared between ls-files and diff we ignore the error.
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }

    let combined = format!("{tracked_diff}{untracked_diff}");
    Ok((true, truncate_diff(combined)))
}

/// Return the diff of unstaged changes only (working tree vs index).
pub(crate) fn get_git_diff_unstaged() -> io::Result<(bool, String)> {
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }
    // Unstaged changes are shown with: git diff (without --staged). Enable rename detection.
    let diff = run_git_capture_diff(&["diff", "--color", "-M"])?;
    Ok((true, truncate_diff(diff)))
}

/// Return the diff of staged changes (index vs HEAD).
pub(crate) fn get_git_diff_staged() -> io::Result<(bool, String)> {
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }
    let diff = run_git_capture_diff(&["diff", "--color", "--staged", "-M"])?;
    Ok((true, truncate_diff(diff)))
}

/// Return the diff of the current branch against the repository's default
/// branch (prefers origin/main, then origin/master). Uses the merge-base via
/// the triple-dot syntax to show changes since branching.
pub(crate) fn get_git_diff_against_main() -> io::Result<(bool, String)> {
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }

    if let Some(base_ref) = detect_default_main_branch_ref()? {
        return get_git_diff_against_ref(&base_ref, true);
    }

    // Fallbacks using the same generic helper to avoid duplication.
    for cand in ["origin/main", "origin/master", "main", "master"] {
        if rev_exists(cand)? {
            return get_git_diff_against_ref(cand, true);
        }
    }
    Ok((true, String::new()))
}

/// Return the diff of the current branch against an arbitrary ref/branch.
/// When `use_merge_base` is true, uses triple-dot (`{ref}...HEAD`).
pub(crate) fn get_git_diff_against_ref(
    reference: &str,
    use_merge_base: bool,
) -> io::Result<(bool, String)> {
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }
    if !rev_exists(reference)? {
        return Ok((true, format!("reference '{reference}' not found")));
    }
    let spec = if use_merge_base {
        format!("{reference}...HEAD")
    } else {
        format!("{reference}..HEAD")
    };
    let diff = run_git_capture_diff(&["diff", "--color", "-M", &spec])?;
    Ok((true, truncate_diff(diff)))
}

/// Return the diff for an explicit git range spec (e.g. "A..B" or "A...B").
pub(crate) fn get_git_diff_for_range(revspec: &str) -> io::Result<(bool, String)> {
    if !inside_git_repo()? {
        return Ok((false, String::new()));
    }
    // Best-effort: let git validate the revspec semantics.
    let diff = run_git_capture_diff(&["diff", "--color", "-M", revspec])?;
    Ok((true, truncate_diff(diff)))
}

fn truncate_diff(s: String) -> String {
    // Fast path: within byte and line limits
    if s.len() <= MAX_DIFF_BYTES {
        let line_count = s.as_bytes().iter().filter(|&&b| b == b'\n').count();
        if line_count <= MAX_DIFF_LINES {
            return s;
        }
    }
    // Enforce limits by lines first, then bytes.
    let mut truncated = String::new();
    let mut lines = 0usize;
    let mut bytes = 0usize;
    for line in s.lines() {
        let line_with_nl = format!("{line}\n");
        let next_bytes = bytes + line_with_nl.len();
        if lines + 1 > MAX_DIFF_LINES || next_bytes > MAX_DIFF_BYTES {
            break;
        }
        truncated.push_str(&line_with_nl);
        lines += 1;
        bytes = next_bytes;
    }
    let total_lines = s.as_bytes().iter().filter(|&&b| b == b'\n').count();
    let remaining_lines = total_lines.saturating_sub(lines);
    if remaining_lines > 0 {
        truncated.push_str(&format!("... +{remaining_lines} lines truncated\n"));
    }
    truncated
}

/// Try to detect the repository's default main branch ref.
/// Returns values like "origin/main" when possible.
pub(crate) fn detect_default_main_branch_ref() -> io::Result<Option<String>> {
    // First, try to read origin/HEAD symbolic ref, which usually points to origin/main.
    if let Ok(output) = Command::new("git")
        .args([
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    {
        if output.status.success() {
            let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !raw.is_empty() {
                // Typically "origin/main"; return as-is.
                return Ok(Some(raw));
            }
        }
    }

    // Otherwise, prefer remote tracking branches, then local.
    for cand in ["origin/main", "origin/master", "main", "master"] {
        if rev_exists(cand)? {
            return Ok(Some(cand.to_string()));
        }
    }
    Ok(None)
}

/// Check whether a revspec or ref exists (resolves).
fn rev_exists(rev: &str) -> io::Result<bool> {
    let status = Command::new("git")
        .args(["rev-parse", "--verify", rev])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

/// Helper that executes `git` with the given `args` and returns `stdout` as a
/// UTF-8 string. Any non-zero exit status is considered an *error*.
fn run_git_capture_stdout(args: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(io::Error::other(format!(
            "git {:?} failed with status {}",
            args, output.status
        )))
    }
}

/// Like [`run_git_capture_stdout`] but treats exit status 1 as success and
/// returns stdout. Git returns 1 for diffs when differences are present.
fn run_git_capture_diff(args: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;

    if output.status.success() || output.status.code() == Some(1) {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(io::Error::other(format!(
            "git {:?} failed with status {}",
            args, output.status
        )))
    }
}

/// Determine if the current directory is inside a Git repository.
fn inside_git_repo() -> io::Result<bool> {
    let status = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    match status {
        Ok(s) if s.success() => Ok(true),
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false), // git not installed
        Err(e) => Err(e),
    }
}
