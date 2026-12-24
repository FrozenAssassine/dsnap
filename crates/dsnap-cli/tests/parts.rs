//! The command line around parts of a whole-disk image: the options that
//! exclude one another, and one pass through the program itself.

#[path = "../../dsnap-core/tests/common/mod.rs"]
mod common;

use common::*;
use std::path::Path;
use std::process::{Command, Output};

fn dsnap(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dsnap"))
        .args(args)
        .output()
        .unwrap()
}

fn ok(args: &[&str]) -> String {
    let out = dsnap(args);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn options_that_exclude_one_another_are_usage_errors() {
    for extra in [
        &["--partition", "1", "--table-only"][..],
        &["--partition", "1", "--fit"],
        &["--table-only", "--fit"],
        &["--grow", "1"],
    ] {
        let mut args = vec!["restore", "no-such.dsna", "no-such.img"];
        args.extend(extra);
        let out = dsnap(&args);
        // 2 is clap's own exit status: nothing was even opened.
        assert_eq!(out.status.code(), Some(2), "{extra:?}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("cannot be used with") || err.contains("required"),
            "{extra:?}: {err}"
        );
    }
}

#[test]
fn an_image_is_listed_and_taken_apart() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_gpt_disk();
    let src = dir.path().join("disk.img");
    std::fs::write(&src, &disk).unwrap();
    let image = dir.path().join("disk.dsna");
    ok(&["backup", text(&src), text(&image), "--quiet"]);

    let listed = ok(&["list-image", text(&image)]);
    assert!(listed.contains("GPT disk"), "{listed}");
    let json: serde_json::Value =
        serde_json::from_str(&ok(&["--json", "list-image", text(&image)])).unwrap();
    let parts = json["partitions"].as_array().unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[1]["number"], 2);
    assert_eq!(parts[1]["start"], PART2_LBA * SECTOR as u64);

    let part = dir.path().join("p2.img");
    ok(&[
        "restore",
        text(&image),
        text(&part),
        "--partition",
        "2",
        "--quiet",
    ]);
    let at = PART2_LBA as usize * SECTOR;
    assert!(std::fs::read(&part).unwrap() == disk[at..at + VOLUME_BYTES]);

    let table = dir.path().join("table.img");
    ok(&[
        "restore",
        text(&image),
        text(&table),
        "--table-only",
        "--quiet",
    ]);
    assert_eq!(std::fs::metadata(&table).unwrap().len(), disk.len() as u64);

    let grown = dir.path().join("grown.img");
    std::fs::File::create(&grown)
        .unwrap()
        .set_len(2 * disk.len() as u64)
        .unwrap();
    let out = ok(&[
        "restore",
        text(&image),
        text(&grown),
        "--fit",
        "--grow",
        "2",
        "--quiet",
    ]);
    assert!(out.contains("partition 2 grown"), "{out}");
}
