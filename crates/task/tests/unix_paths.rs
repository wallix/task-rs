//! Unix path spellings Windows reads differently: `\` and `:` in names,
//! repeated separators and `..`.
#![cfg(unix)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod common;
use common::*;

/// The selected files, checksums and task identity are those 4.16.0
/// computed, so the Windows path rules leave Unix fingerprints alone.
#[test]
fn unix_spellings_keep_their_fingerprints() {
    let dir = stage("unix_paths");
    for (path, body) in [
        (r"lit\name.txt", "lit"),
        ("D:/rel/a.txt", "a"),
        ("D:/rel/b.txt", "b"),
        (r"x\y/z.txt", "z"),
        ("src/a.rs", "sa"),
        ("src/nested/b.rs", "sb"),
        ("src/skip/c.rs", "sc"),
        ("src/skip/deep/d.rs", "sd"),
        (r"out\dir/stamp", "stamp"),
        (r"out\dir/x.bin", "x"),
        ("gen/a.o", "o"),
    ] {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    std::fs::create_dir(dir.join("sub")).unwrap();
    let root = format!("{}/", dir.canonicalize().unwrap().display());
    let raw = format!("{}/", dir.display());
    for task in ["golden", "parent"] {
        let o = run(&dir, &[task]);
        assert!(o.ok(), "{}", o.combined());
        let r = run(&dir, &["--status", "--json", task]);
        let status = r.stdout.replace(&root, "$DIR/").replace(&raw, "$DIR/");
        assert_eq!(status.trim(), golden(task), "{task}");
    }
}

/// `--status --json` as 4.16.0 printed it, with `$DIR` for the task directory.
fn golden(task: &str) -> &'static str {
    match task {
        "golden" => GOLDEN,
        _ => PARENT,
    }
}

const GOLDEN: &str = r#"[
  {
    "task": "golden",
    "up_to_date": true,
    "sources_up_to_date": true,
    "generates_up_to_date": true,
    "checksum_file": "$DIR/.task/checksum/golden-5cc5a8abae8de117",
    "sources_hash": "5292b405f4282dfea8d0a47bb7e155eb",
    "source_files": [
      "$DIR/D:/rel/a.txt",
      "$DIR/lit\\name.txt",
      "$DIR/src/a.rs",
      "$DIR/src/nested/b.rs",
      "$DIR/x\\y/z.txt"
    ],
    "source_data": [
      "cmd[0]:true",
      "genrule:gen//*.o",
      "genrule:out\\dir/**",
      "srcrule:!D:/rel/b.txt",
      "srcrule:!src/skip/**",
      "srcrule:D:/rel/*.txt",
      "srcrule:lit\\name.txt",
      "srcrule:src/**/*.rs",
      "srcrule:src//nested///*.rs",
      "srcrule:src/nested/../*.rs",
      "srcrule:x\\y/*.txt"
    ],
    "generates_hash": "b82d31bfbb7dff9bb2ef795ef985f17f",
    "generate_files": [
      "$DIR/gen/a.o",
      "$DIR/out\\dir/stamp"
    ],
    "cache_files": [
      "$DIR/gen/a.o",
      "$DIR/out\\dir/stamp",
      "$DIR/out\\dir/x.bin"
    ]
  }
]"#;

const PARENT: &str = r#"[
  {
    "task": "parent",
    "up_to_date": true,
    "sources_up_to_date": true,
    "generates_up_to_date": true,
    "checksum_file": "$DIR/.task/checksum/parent-2d41c76e28204077",
    "sources_hash": "a5be10bc82fa79bd8e66f60c60ca3179",
    "source_files": [
      "$DIR/D:/rel/a.txt",
      "$DIR/src/./nested/b.rs",
      "$DIR/x\\y/z.txt"
    ],
    "source_data": [
      "cmd[0]:true",
      "srcrule:!../D:/rel/b.txt",
      "srcrule:../D:/rel/*.txt",
      "srcrule:../src/nested/*.rs",
      "srcrule:../x\\y/../x\\y/z.txt"
    ],
    "generates_hash": "f2f36b292df325ee8abf7808417ca552"
  }
]"#;
