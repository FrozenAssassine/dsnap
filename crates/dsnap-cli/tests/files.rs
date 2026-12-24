//! `ls`, `extract` and `--exclude` through the program itself.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn dsnap(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_dsnap"))
        .args(args)
        .output()
        .unwrap()
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../dsnap-core/tests/fixtures")
        .join(name)
}

#[test]
fn ls_and_extract() {
    let image = fixture("files-ntfs.dsna");
    let image = image.to_str().unwrap();
    let o = dsnap(&["ls", image]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("9.0 MiB") && out(&o).contains("sparse.bin"));
    assert!(out(&o).contains(r"symlink -> docs\one-page.bin"));
    assert!(!out(&o).contains("$MFT"));
    let o = dsnap(&["--json", "ls", "-r", image, r"\docs"]);
    let v: serde_json::Value = serde_json::from_str(&out(&o)).unwrap();
    let big = v
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["path"] == "docs/deep/er/and/deeper/big.bin")
        .unwrap();
    assert_eq!(big["size"], 3_000_001);

    let dir = tempfile::tempdir().unwrap();
    let to = dir.path().join("new/place");
    let to = to.to_str().unwrap();
    let args = ["extract", image, r"\docs\deep", to, "--quiet"];
    let o = dsnap(&args);
    assert!(o.status.success(), "{}", err(&o));
    let file = Path::new(to).join("deep/er/and/deeper/big.bin");
    assert_eq!(file.metadata().unwrap().len(), 3_000_001);
    // Again: nothing is overwritten, and that is not a success.
    let o = dsnap(&args);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("--overwrite"), "{}", err(&o));
    let o = dsnap(&[&args[..], &["--overwrite"]].concat());
    assert!(o.status.success(), "{}", err(&o));

    let o = dsnap(&["extract", image, "/no/such", to]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn exclude_reaches_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("fat.img");
    let gz = std::fs::File::open(fixture("files-fat12.img.gz")).unwrap();
    let mut f = std::fs::File::create(&src).unwrap();
    std::io::copy(&mut flate2::read::GzDecoder::new(gz), &mut f).unwrap();
    drop(f);
    let image = dir.path().join("fat.dsna");
    let (src, image) = (src.to_str().unwrap(), image.to_str().unwrap());
    let o = dsnap(&[
        "backup",
        src,
        image,
        "--quiet",
        "--exclude",
        "frag*",
        "--exclude",
        "*.none",
        "-b",
        "4K",
    ]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(out(&o).contains("in 1 files"), "{}", out(&o));
    assert!(err(&o).contains("*.none matched no file"), "{}", err(&o));
    assert!(out(&dsnap(&["info", image])).contains("frag*  *.none"));
    let to = dir.path().join("x");
    let o = dsnap(&["extract", image, "/", to.to_str().unwrap(), "--quiet"]);
    assert_eq!(o.status.code(), Some(2));
    assert!(err(&o).contains("fragmented file.bin: it was left out"));
    // A pattern that makes no sense stops the backup before it starts.
    let o = dsnap(&["backup", src, image, "--exclude", "*"]);
    assert_eq!(o.status.code(), Some(1));
}

/// Nothing is mounted by the tests on Windows, which would need those rights.
#[cfg(windows)]
#[test]
fn mounting_without_the_rights_says_so() {
    if dsnap_core::mount::ready().is_ok() {
        return;
    }
    let image = fixture("files-ntfs.dsna");
    let o = dsnap(&["mount", image.to_str().unwrap()]);
    assert_eq!(o.status.code(), Some(1));
    assert!(err(&o).contains("administrator"), "{}", err(&o));
}

/// The way a user has it: mount, look, press Ctrl+C.
#[cfg(target_os = "linux")]
#[test]
fn mount_until_interrupted() {
    if !Path::new("/dev/fuse").exists() || !Path::new("/usr/bin/fusermount3").exists() {
        eprintln!("NOT TESTED: no FUSE here");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_dsnap"))
        .arg("mount")
        .arg(fixture("files-ntfs.dsna"))
        .arg(dir.path())
        .spawn()
        .unwrap();
    let docs = dir.path().join("docs");
    let wait = |there: bool| {
        for _ in 0..200 {
            if docs.is_dir() == there {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        panic!("docs is there: {}, wanted {there}", !there);
    };
    wait(true);
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    assert!(child.wait().unwrap().success());
    wait(false);
    // What is there already would be hidden.
    std::fs::write(dir.path().join("mine"), b"x").unwrap();
    let image = fixture("files-ntfs.dsna");
    let o = dsnap(&[
        "mount",
        image.to_str().unwrap(),
        dir.path().to_str().unwrap(),
    ]);
    assert!(err(&o).contains("is not empty"), "{}", err(&o));
}
