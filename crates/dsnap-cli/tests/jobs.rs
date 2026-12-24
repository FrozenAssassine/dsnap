//! What a backup that runs by itself does: rotation, hooks, the log. And the
//! commands around it, each once through the program itself.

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
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{args:?}: {err}");
    format!("{}{err}", String::from_utf8_lossy(&out.stdout))
}

fn fails(args: &[&str]) -> String {
    let out = dsnap(args);
    assert!(!out.status.success(), "{args:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn text(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn names(dir: &Path, end: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(end))
        .collect();
    v.sort();
    v
}

/// The names carry the second they were made in.
fn next_second() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

#[test]
fn sets_of_images_come_and_go() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("v.img");
    // The serial number Windows gave the volume.
    let mut volume = build_ntfs_volume();
    volume[0x48..0x50].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    std::fs::write(&src, &volume).unwrap();
    let to = dir.path().join("images");
    let template = to.join("v-$date-$time-$type.dsna");
    let other = to.join("holiday.dsna");
    let job = [
        "backup",
        text(&src),
        text(&template),
        "--create-dir",
        "--full-every",
        "2",
        "--keep",
        "1",
    ];
    // full, dif, full (the first set goes), dif
    ok(&job);
    ok(&["backup", text(&src), text(&other)]);
    next_second();
    ok(&job);
    let first = names(&to, ".dsna");
    assert_eq!(first.len(), 3, "{first:?}");
    assert!(first[1].ends_with("-dif.dsna") || first[2].ends_with("-dif.dsna"));
    next_second();
    let said = ok(&job);
    assert_eq!(said.matches("Deleted the old image").count(), 2, "{said}");
    let now = names(&to, ".dsna");
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now[0] == "holiday.dsna" && now[1].ends_with("-full.dsna"));
    assert_eq!(names(&to, ".dsh").len(), 2);
    next_second();
    ok(&job);
    let dif = names(&to, "-dif.dsna");
    assert_eq!(dif.len(), 1);
    ok(&["verify", text(&to.join(&dif[0]))]);

    // The source has another size now: a full image, and no failure.
    let mut bigger = std::fs::read(&src).unwrap();
    bigger.resize(bigger.len() + (1 << 20), 0);
    std::fs::write(&src, bigger).unwrap();
    next_second();
    let said = ok(&["backup", text(&src), text(&template), "--full-every", "9"]);
    assert!(said.contains("a full image is made instead"), "{said}");
    assert_eq!(names(&to, "-full.dsna").len(), 2);

    // Another disk under the same name: neither built upon nor cleared away.
    volume[0x48] = 9;
    std::fs::write(&src, &volume).unwrap();
    next_second();
    let count = names(&to, ".dsna").len();
    let said = ok(&job);
    assert!(!said.contains("Deleted"), "{said}");
    assert_eq!(names(&to, ".dsna").len(), count + 1);
    assert_eq!(names(&to, "-full.dsna").len(), 3);

    // A failing backup deletes nothing.
    let before = names(&to, "");
    next_second();
    fails(&[
        "backup",
        "no-such-source.img",
        text(&template),
        "--keep",
        "1",
    ]);
    assert_eq!(names(&to, ""), before);
    // Every run would write the same name.
    let e = fails(&["backup", text(&src), text(&other), "--full-every", "2"]);
    assert!(e.contains("needs an image name that changes"), "{e}");
}

#[test]
fn commands_around_the_backup_and_the_log() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("v.img");
    std::fs::write(&src, build_ntfs_volume()).unwrap();
    let image = dir.path().join("i.dsna");
    let log = dir.path().join("my log.txt");
    let said = dir.path().join("said.txt");
    let after = if cfg!(windows) {
        format!("echo %DSNAP_RESULT% %DSNAP_IMAGE%>> \"{}\"", text(&said))
    } else {
        format!("echo $DSNAP_RESULT $DSNAP_IMAGE >> \"{}\"", text(&said))
    };
    ok(&[
        "--log",
        text(&log),
        "backup",
        text(&src),
        text(&image),
        "--password",
        "geheim",
        "--after",
        &after,
    ]);
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.contains("done") && l.contains("--password ..."), "{l}");
    assert!(!l.contains("geheim"), "{l}");
    let s = std::fs::read_to_string(&said).unwrap();
    assert!(s.starts_with(&format!("ok {}", text(&image))), "{s}");

    ok(&[
        "--log",
        text(&log),
        "original",
        text(&src),
        text(&dir.path().join("k.sna")),
        "-PW=geheim",
    ]);
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.contains("-PW=...") && !l.contains("geheim"), "{l}");

    let gone = dir.path().join("j.dsna");
    let e = fails(&[
        "backup",
        text(&src),
        text(&gone),
        "--before",
        "exit 3",
        "--after",
        &after,
    ]);
    assert!(e.contains("so none was made"), "{e}");
    assert!(!gone.exists());
    fails(&[
        "--log",
        text(&log),
        "backup",
        "no-such.img",
        text(&gone),
        "--after",
        &after,
    ]);
    let s = std::fs::read_to_string(&said).unwrap();
    assert!(s.lines().last().unwrap().starts_with("failed"), "{s}");
    let l = std::fs::read_to_string(&log).unwrap();
    assert!(l.trim_end().ends_with("FAILED (exit code 1)"), "{l}");
}

#[test]
fn a_key_file_opens_what_it_closed() {
    let dir = tempfile::tempdir().unwrap();
    let volume = build_ntfs_volume();
    let src = dir.path().join("v.img");
    std::fs::write(&src, &volume).unwrap();
    let (key, image, out) = (
        dir.path().join("k.key"),
        dir.path().join("i.dsna"),
        dir.path().join("o.img"),
    );
    ok(&["keygen", text(&key)]);
    ok(&[
        "backup",
        text(&src),
        text(&image),
        "-c",
        if cfg!(feature = "zstd") {
            "zstd"
        } else {
            "lz4"
        },
        "--all-blocks",
        "--key-file",
        text(&key),
        "--password",
        "x",
    ]);
    fails(&["verify", text(&image), "--password", "x"]);
    fails(&["verify", text(&image), "--key-file", text(&key)]);
    ok(&[
        "restore",
        text(&image),
        text(&out),
        "--key-file",
        text(&key),
        "--password",
        "x",
    ]);
    assert!(std::fs::read(&out).unwrap() == volume);
}

#[test]
fn a_clone_and_the_old_switches() {
    let dir = tempfile::tempdir().unwrap();
    let disk = build_gpt_disk();
    let src = dir.path().join("d.img");
    std::fs::write(&src, &disk).unwrap();
    let to = dir.path().join("c.img");
    ok(&["clone", text(&src), text(&to)]);
    assert!(std::fs::read(&to).unwrap() == disk);
    fails(&["clone", text(&src), text(&src)]);

    let sna = dir.path().join("new").join("d.sna");
    ok(&[
        "original",
        text(&src),
        text(&sna),
        "-T",
        "-W",
        "--CreateDir",
    ]);
    ok(&["verify", text(&sna.with_extension("dsna"))]);
    let said = ok(&["original", "--print", "C:", "X:\\c.sna", "-L0", "--NoVSS"]);
    assert!(
        said.contains("dsnap --quiet backup C: X:\\c.dsna -L0 --no-vss"),
        "{said}"
    );
}

#[test]
fn a_schedule_is_checked_before_it_is_made() {
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("$date-$type.dsna");
    let make = |extra: &[&str]| {
        let mut a = vec![
            "schedule",
            "create",
            "night",
            "--at",
            "02:30",
            "--on",
            "Mo,Fr",
            "--print",
            "--",
            "C:",
            text(&image),
        ];
        a.extend(extra);
        dsnap(&a)
    };
    let shown = make(&["--keep", "3", "--full-every", "7"]);
    let shown = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(
        shown.contains("--keep") && shown.contains("02:30:00"),
        "{shown}"
    );
    assert!(shown.contains("dsnap-night.log"), "{shown}");
    for bad in [
        &["--password", "x"][..],
        &["--ask-password"],
        &["--kepe", "3"],
    ] {
        assert!(!make(bad).status.success(), "{bad:?}");
    }
}
