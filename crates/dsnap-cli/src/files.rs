//! `dsnap ls`, `dsnap extract` and `dsnap mount`: files out of an image.

use crate::util::{human_bytes, human_time, PasswordArgs};
use crate::{interrupted, Cli, PwArgs};
use anyhow::{Context, Result};
use clap::Args;
use dsnap_core::extract::{ExtractOptions, FileTree};
use dsnap_core::files::{Node, NodeKind};
use dsnap_core::image::{self, ImageReader};
use indicatif::ProgressBar;
use std::path::PathBuf;

/// Which volume in which image.
#[derive(Args)]
struct Where {
    /// The image to read.
    image: PathBuf,
    /// Which partition, for the image of a whole disk; `dsnap list-image`
    /// shows the numbers. Not needed if only one holds readable files.
    #[arg(long, value_name = "NUMBER")]
    partition: Option<u32>,
    /// The image this differential was taken against; without it, it is
    /// looked for in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    #[command(flatten)]
    pw: PwArgs,
}

impl Where {
    fn open(&self) -> Result<ImageReader> {
        let password = PasswordArgs::from(&self.pw).resolve(false)?;
        Ok(image::open_with_parent(
            &self.image,
            crate::parent_of(&self.image, &self.parent).as_deref(),
            password.as_deref(),
        )?)
    }
}

#[derive(Args)]
pub struct LsArgs {
    #[command(flatten)]
    at: Where,
    /// The directory to list, from the root of the volume.
    #[arg(default_value = "/")]
    path: String,
    /// List everything below it too.
    #[arg(long, short = 'r')]
    recursive: bool,
}

#[derive(Args)]
pub struct ExtractArgs {
    #[command(flatten)]
    at: Where,
    /// The file or directory wanted, from the root of the volume, e.g.
    /// `\Users\me\letter.docx`. `/` means everything.
    path: String,
    /// The directory it goes into; it is created if need be.
    dest: PathBuf,
    /// Replace files that exist there already.
    #[arg(long)]
    overwrite: bool,
}

#[derive(Args)]
#[command(
    after_help = "Windows does this by itself and asks for nothing but administrator rights. \
                  Without them, and for ext2/3/4, WinFsp is used if it is installed (WinFsp - \
                  Windows File System Proxy, Copyright (C) Bill Zissimopoulos, \
                  https://github.com/winfsp/winfsp). On Linux it is FUSE."
)]
pub struct MountArgs {
    #[command(flatten)]
    at: Where,
    /// Where to: on Windows a free drive letter (`X:`), by default the next
    /// one; on Linux an empty directory.
    point: Option<PathBuf>,
}

pub fn mount(cli: &Cli, a: &MountArgs) -> Result<()> {
    use dsnap_core::mount;
    // Said before anybody types a password for nothing.
    if let Err(e) = mount::ready() {
        anyhow::bail!(e);
    }
    let img = a.at.open()?;
    let report = Box::new(|file: &str, why: &str| eprintln!("FAILED: {}: {why}", shown(file)));
    let m = mount::show(img, a.at.partition, a.point.as_deref(), report)?;
    for w in m.warnings() {
        eprintln!("warning: {w}");
    }
    let places = m.places();
    if cli.json {
        let all: Vec<_> = places
            .iter()
            .map(|p| serde_json::json!({ "path": p.path, "file_system": p.file_system }))
            .collect();
        println!("{}", serde_json::json!({ "mounted": all }));
    } else {
        println!("{} is now at", a.at.image.display());
        for p in &places {
            println!("  {}  ({}, read-only)", p.path.display(), p.file_system);
        }
        println!("Press Ctrl+C to take it away again.");
    }
    while !interrupted() && m.is_alive() {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    drop(m);
    if !cli.quiet && !cli.json {
        println!("Unmounted.");
    }
    Ok(())
}

/// Names come from the image; keep control characters off the terminal.
fn shown(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

pub fn ls(cli: &Cli, a: &LsArgs) -> Result<()> {
    let mut img = a.at.open()?;
    let mut tree = FileTree::open(&mut img, a.at.partition)?;
    for w in tree.warnings() {
        eprintln!("warning: {w}");
    }
    let top = tree.lookup(&a.path)?;
    let mut json = Vec::new();
    let mut failed = 0u32;
    let base = a.path.trim_matches(['/', '\\']).to_string();
    let mut todo: Vec<(String, Node, usize)> = Vec::new();
    if top.kind == NodeKind::Dir {
        todo.push((base, top, 0));
    } else {
        show(cli, &tree.stat(&top)?, &base, &mut json);
    }
    while let Some((path, dir, depth)) = todo.pop() {
        if interrupted() {
            return Err(dsnap_core::Error::Cancelled.into());
        }
        let entries = match tree.list(&dir) {
            Ok(v) => v,
            Err(e) if depth == 0 => return Err(e.into()),
            Err(e) => {
                eprintln!("dsnap: {}: {e}", shown(&path));
                failed += 1;
                continue;
            }
        };
        let mut below = Vec::new();
        for n in entries.into_iter().filter(|n| !n.internal) {
            let full = if path.is_empty() {
                n.name.clone()
            } else {
                format!("{path}/{}", n.name)
            };
            // The file itself knows better than the directory; when it cannot
            // be asked, the directory's word is still worth showing.
            let n = tree.stat(&n).unwrap_or(n);
            let name = if a.recursive { &full } else { &n.name };
            show(cli, &n, name, &mut json);
            // The limit guards against a directory that contains itself.
            if a.recursive && n.kind == NodeKind::Dir && depth < 256 {
                below.push((full, n, depth + 1));
            }
        }
        todo.extend(below.into_iter().rev());
    }
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&json)?);
    }
    if failed > 0 {
        anyhow::bail!("{failed} directories could not be read");
    }
    Ok(())
}

fn show(cli: &Cli, n: &Node, name: &str, json: &mut Vec<serde_json::Value>) {
    let (kind, target) = match &n.kind {
        NodeKind::Dir => ("dir", None),
        NodeKind::File => ("file", None),
        NodeKind::Link(t) => ("link", Some(t)),
        NodeKind::Special => ("special", None),
    };
    if cli.json {
        json.push(serde_json::json!({
            "path": name, "type": kind, "size": n.size, "modified": n.modified,
            "target": target,
        }));
        return;
    }
    let size = match n.kind {
        NodeKind::File => human_bytes(n.size),
        _ => format!("<{kind}>"),
    };
    let time = match n.modified {
        Some(t) if t >= 0 => human_time(t as u64),
        _ => String::new(),
    };
    let arrow = target.map(|t| format!(" -> {}", shown(t)));
    println!(
        "{size:>12}  {time:<19}  {}{}",
        shown(name),
        arrow.unwrap_or_default()
    );
}

pub fn extract(cli: &Cli, a: &ExtractArgs) -> Result<()> {
    let mut img = a.at.open()?;
    let mut tree = FileTree::open(&mut img, a.at.partition)?;
    let pb = (!cli.quiet && !cli.json).then(ProgressBar::new_spinner);
    let report = {
        let mut cb = |path: &str, bytes: u64| -> bool {
            if let Some(pb) = &pb {
                pb.set_message(format!("{}  {}", human_bytes(bytes), shown(path)));
                pb.tick();
            }
            !interrupted()
        };
        tree.extract(
            &a.path,
            &a.dest,
            &ExtractOptions {
                overwrite: a.overwrite,
            },
            &mut cb,
        )
        .with_context(|| format!("extracting {}", a.path))?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "complete": report.is_complete(),
                "files": report.files,
                "dirs": report.dirs,
                "bytes": report.bytes,
                "links": report.links,
                "failed": report.failed,
                "damaged": report.damaged,
                "renamed": report.renamed,
                "warnings": report.warnings,
            }))?
        );
    } else {
        println!(
            "Extracted {} files, {} directories, {} to {}",
            report.files,
            report.dirs,
            human_bytes(report.bytes),
            a.dest.display()
        );
        for w in &report.warnings {
            eprintln!("warning: {w}");
        }
        for (from, to) in &report.renamed {
            eprintln!("renamed: {} is now {}", shown(from), shown(to));
        }
        for (path, target) in &report.links {
            eprintln!("link not created: {} -> {}", shown(path), shown(target));
        }
        for path in &report.damaged {
            eprintln!(
                "DAMAGED: {}: parts of it were unreadable at backup time and are zeros",
                shown(path)
            );
        }
        for (path, why) in &report.failed {
            eprintln!("FAILED: {}: {why}", shown(path));
        }
    }
    if !report.is_complete() {
        // As for `verify` and `compare`: it ran, but not everything is well.
        std::process::exit(2);
    }
    Ok(())
}
