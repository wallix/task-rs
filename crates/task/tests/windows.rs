//! Windows drive and verbatim paths, and PowerShell's `Path` spelling.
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

use std::path::Path;
use std::process::Command;

/// Supplies the child's search path under the name `Path`, and no other
/// spelling of it.
fn with_path<'a>(command: &'a mut Command, path: &str) -> &'a mut Command {
    command.env_clear();
    // Updating an inherited `PATH` preserves its spelling.
    for (name, value) in std::env::vars_os() {
        if !name.eq_ignore_ascii_case("PATH") {
            command.env(name, value);
        }
    }
    command.env("Path", path)
}

/// Runs the binary in `cwd` with `args`, `env` and `path` as `Path`.
fn run_with_path(cwd: &Path, args: &[&str], env: &[(&str, &str)], path: &str) -> Run {
    let mut command = Command::new(BIN);
    with_path(&mut command, path)
        .args(args)
        .current_dir(cwd)
        .env("TASK_NO_GO_DEPRECATION", "1");
    for (name, value) in env {
        command.env(name, value);
    }
    let out = command.output().expect("spawn task binary");
    Run {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        code: out.status.code().unwrap_or(-1),
    }
}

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

/// Both the dynamic variable and the task command must find the probe
/// through the search path with `env:` set. A task's own `PATH` replaces
/// the inherited `Path`, unless `TASK_X_ENV_PRECEDENCE=0`.
#[test]
fn commands_resolve_through_a_path_variable() {
    let dir = stage("windows/path");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::copy(BIN, bin.join("task-path-probe.exe")).unwrap();
    let inherited = std::env::var("PATH").unwrap();
    let path = format!("{};{inherited}", bin.display());

    // A native child sees the variable as `Path`, once.
    let out = with_path(&mut Command::new("cmd"), &path)
        .args(["/d", "/c", "set"])
        .output()
        .unwrap();
    let set = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = set
        .lines()
        .filter_map(|l| l.split_once('='))
        .filter(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["Path"], "{set}");
    assert!(set.contains(&format!("Path={path}")), "{set}");

    let o = run_with_path(&dir, &[], &[], &path);
    assert!(o.ok(), "run failed: {}", o.combined());
    assert!(o.stdout.contains("probed "), "{}", o.combined());

    let probe_dir = format!("PROBE_DIR={}", bin.display());
    let o = run_with_path(&dir, &["own-path", &probe_dir], &[], &inherited);
    assert!(o.ok(), "own PATH: {}", o.combined());
    assert!(o.stdout.contains("probed own"), "{}", o.combined());
    let precedence = [("TASK_X_ENV_PRECEDENCE", "0")];
    let o = run_with_path(&dir, &["own-path", &probe_dir], &precedence, &inherited);
    assert!(!o.ok(), "inherited Path kept: {}", o.combined());
}

/// Environment layers merge names regardless of case, each layer keeping
/// its precedence: dotenv over the Taskfile, the first file over the
/// second, the task over both.
#[test]
fn environment_layers_merge_windows_names() {
    let dir = stage("windows/env");
    for (task, want) in [("dotenv", "Foo=first FOO="), ("task", "Foo= FOO=task")] {
        let o = run(&dir, &[task]);
        assert!(o.ok(), "{task}: {}", o.combined());
        assert!(
            o.stdout.lines().any(|l| l.trim_end() == want),
            "{task}: {}",
            o.combined()
        );
    }
}
