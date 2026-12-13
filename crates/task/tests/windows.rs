//! Source fingerprints in drive-letter and verbatim task directories.
//! See `common` for the harness.
#![cfg(windows)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod common;
use common::*;

/// Check repeat runs with a drive path and a verbatim `-d` path
/// (`\\?\D:\…`). The sources include a file in the parent directory.
/// `--force` must run the task even when its sources are unchanged.
#[test]
fn sources_under_a_windows_task_directory() {
    let root = stage("windows/sources");
    let dir = root.join("project");
    let verbatim = std::fs::canonicalize(&dir).unwrap();
    let verbatim = verbatim.to_string_lossy().into_owned();
    assert!(verbatim.starts_with(r"\\?\"), "{verbatim}");
    let built = |o: &Run| o.ok() && o.stdout.contains("built");
    let fresh = |o: &Run| o.ok() && o.stderr.contains("is up to date");

    let o = run(&dir, &[]);
    assert!(built(&o), "first run: {}", o.combined());
    let o = run(&dir, &[]);
    assert!(fresh(&o), "second run: {}", o.combined());
    // Another spelling of the same directory keeps the fingerprint.
    let o = run(&root, &["-d", &verbatim]);
    assert!(fresh(&o), "verbatim run: {}", o.combined());

    std::fs::write(root.join("shared.txt"), "changed").unwrap();
    let o = run(&root, &["-d", &verbatim]);
    assert!(built(&o), "verbatim run after a change: {}", o.combined());
    let o = run(&dir, &[]);
    assert!(fresh(&o), "drive run after a change: {}", o.combined());

    let o = run(&dir, &["--force"]);
    assert!(built(&o), "forced run: {}", o.combined());
}
