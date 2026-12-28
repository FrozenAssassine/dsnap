//! `dsnap` — block-level disk imaging on Windows and Linux.

mod compat;
mod files;
mod schedule;
mod upload;
mod util;

use anyhow::{bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use dsnap_core::backup::{backup, clone_onto, BackupOptions, ParentSource, Progress, SnapshotMode};
use dsnap_core::codec::Codec;
use dsnap_core::format::DEFAULT_BLOCK_SIZE;
use dsnap_core::hashfile::HashFile;
use dsnap_core::image;
use dsnap_core::livedisk::Writers;
use dsnap_core::merge::{merge, MergeOptions};
use dsnap_core::partitions::PartitionId;
use dsnap_core::restore::{export_to_writer, restore, RestoreOptions, RestoreScope};
use dsnap_core::rotate::{self, Series};
use dsnap_core::unmount;
use dsnap_core::{partitions, platform, vars, verify, Error};
use indicatif::{ProgressBar, ProgressStyle};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use util::{human_bytes, human_time, parse_size, parse_split_size, PasswordArgs};

#[derive(Parser)]
#[command(
    name = "dsnap",
    version,
    about = "Block-level disk imaging: back up a volume, verify it, restore it.",
    long_about = "dsnap images a volume block by block, skipping the clusters the file \
system reports as free. Images are self-describing, checksummed per block, \
optionally compressed and encrypted, and can be split into parts.\n\n\
Restoring to a real device is refused unless --yes-overwrite-device is given."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,

    /// Print machine-readable JSON instead of prose.
    #[arg(long, global = true)]
    json: bool,

    /// Suppress the progress bar.
    #[arg(long, short, global = true)]
    quiet: bool,

    /// Append everything that is said, with the time, to this file.
    #[arg(long, global = true, value_name = "FILE")]
    log: Option<PathBuf>,
}

#[derive(Subcommand)]
enum Command {
    /// Create an image of a volume, disk or image file.
    Backup(Box<BackupArgs>),
    /// Write an image back onto a volume or into a file.
    Restore(RestoreArgs),
    /// Check that an image is intact.
    Verify(VerifyArgs),
    /// Show what an image contains.
    Info(InfoArgs),
    /// Compare an image against a live volume, block by block.
    Compare(CompareArgs),
    /// Copy a disk or volume straight onto another one, without an image.
    Clone(CloneArgs),
    /// Run a backup at set times.
    #[command(subcommand)]
    Schedule(schedule::ScheduleCommand),
    /// Bring an image to an FTP or SFTP server.
    Upload(upload::UploadArgs),
    /// Take a command line of Drive Snapshot: `dsnap original C: X:\\c.sna -T`.
    Original {
        /// Only show what it means here.
        #[arg(long)]
        print: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Write a new key file for --key-file. Without it, or with it lost, the
    /// images made with it cannot be opened.
    Keygen { file: PathBuf },
    /// Make one full image of a differential and what it builds on.
    Merge(MergeArgs),
    /// List the volumes and disks on this machine.
    List,
    /// List the partitions inside an image of a whole disk.
    ListImage(ListImageArgs),
    /// List the files on a volume inside an image.
    #[command(alias = "dir")]
    Ls(files::LsArgs),
    /// Take files or directories out of an image, without mounting it.
    Extract(files::ExtractArgs),
    /// Show the files of an image as a drive, read-only, until Ctrl+C.
    Mount(files::MountArgs),
    /// Write an image out as a plain raw disk image.
    Export(ExportArgs),
    /// Show the file name placeholders and what they expand to.
    Placeholders,
}

#[derive(Args)]
struct BackupArgs {
    /// What to back up: `C:` on Windows, `/dev/sda2` on Linux, or a file.
    source: String,
    /// Where the image goes. Placeholders such as $disk and $date are expanded.
    image: String,

    /// Compression: lz4 (fast, default), zstd (smaller), deflate, store (none).
    #[arg(long, short = 'c', default_value = "lz4")]
    codec: String,

    /// Block size, the unit of compression and of differential comparison.
    #[arg(long, short = 'b', default_value_t = DEFAULT_BLOCK_SIZE, value_parser = parse_block_size)]
    block_size: u32,

    /// Split the image into parts of at most this size. A bare number
    /// means MiB (-L1450), 0 means no limit, suffixes work (2G).
    #[arg(long = "split", short = 'L', value_name = "SIZE")]
    split: Option<String>,

    /// Read every block, including free space.
    #[arg(long)]
    all_blocks: bool,

    /// Back up only what changed since this image. If that is differential
    /// too, a restore needs all of them.
    #[arg(long = "diff", value_name = "IMAGE")]
    diff: Option<PathBuf>,

    /// Like --diff, but read the hashes from a .dsh sidecar instead.
    #[arg(long = "diff-hashes", value_name = "DSH_FILE", conflicts_with = "diff")]
    diff_hashes: Option<PathBuf>,

    /// Do not write the .dsh hash sidecar.
    #[arg(long)]
    no_hash_file: bool,

    /// Description stored in the image; defaults to the source.
    #[arg(long)]
    label: Option<String>,

    /// Re-read and check the image after writing it.
    #[arg(long, short = 'T')]
    verify_after: bool,

    /// Read the volume directly instead of taking a snapshot (a shadow copy
    /// on Windows, an LVM snapshot on Linux). Only safe when nothing writes to
    /// it during the backup.
    #[arg(long, conflicts_with = "require_vss")]
    no_vss: bool,

    /// Always take a snapshot, even of a volume that is not mounted; fail if
    /// the source cannot have one.
    #[arg(long)]
    require_vss: bool,

    /// Linux: room for changes to an LVM volume while its snapshot is read
    /// (e.g. 2G). Without it a fifth of the volume, as far as the group has
    /// space.
    #[arg(long, value_name = "SIZE", conflicts_with = "no_vss")]
    snapshot_size: Option<String>,

    /// Leave applications (VSS writers) out of the shadow copy: it is then
    /// crash-consistent, as after a power cut. By default writers are asked
    /// to flush first, and left out only if one stands in the way.
    #[arg(long)]
    vss_no_writers: bool,

    /// Leave files out: a name (`pagefile.sys`, `*.tmp`, `node_modules`)
    /// anywhere, or a path from the root (`\\Users\\*\\AppData\\Local\\Temp`);
    /// `**` stands for any directories. Repeat it for more. After a restore
    /// these files are there with their size, but hold only zeros.
    #[arg(long, value_name = "PATTERN")]
    exclude: Vec<String>,

    /// Linux: unmount the file systems that are in the way, and mount them
    /// again when the image is written.
    #[arg(long)]
    unmount: bool,

    /// Of a whole disk, take only these partitions, separated by commas: drive
    /// letters (`C:`), devices, or numbers. The partition table is always in
    /// the image, so a restore brings the layout of the disk back.
    #[arg(long, value_name = "LIST", value_delimiter = ',')]
    partitions: Option<Vec<String>>,

    /// Go on where the disk cannot be read: those sectors become zeros, are
    /// listed beside the image and recorded in it.
    #[arg(long)]
    skip_bad_sectors: bool,

    /// How often a read that fails is tried again.
    #[arg(long, value_name = "NUMBER", default_value_t = 2)]
    retries: u32,

    /// Make the folder of the image if it is not there.
    #[arg(long)]
    create_dir: bool,

    /// Make every so many images a full one and the others differentials
    /// against it: 7 gives a full image and then six differentials. Needs a
    /// name that changes, as with $date.
    #[arg(long, value_name = "NUMBER", conflicts_with_all = ["diff", "diff_hashes"],
          value_parser = clap::value_parser!(u32).range(1..))]
    full_every: Option<u32>,

    /// Afterwards delete older images of this same backup, except the newest
    /// NUMBER full ones and what builds on them. The new image is checked
    /// first. Images with other names or of other sources are never touched.
    #[arg(long, value_name = "NUMBER", value_parser = clap::value_parser!(u32).range(1..))]
    keep: Option<u32>,

    /// Run this command first; if it fails, no backup is made.
    #[arg(long, value_name = "COMMAND")]
    before: Option<String>,

    /// Run this command afterwards, also after a failure. DSNAP_RESULT is
    /// `ok` or `failed`, DSNAP_IMAGE the image, DSNAP_ERROR what went wrong.
    #[arg(long, value_name = "COMMAND")]
    after: Option<String>,

    /// Then bring the image to a server, as `dsnap upload` does.
    #[arg(long, value_name = "URL")]
    upload: Option<String>,
    #[command(flatten)]
    upload_how: upload::How,

    #[command(flatten)]
    pw: PwArgs,
}

impl BackupArgs {
    /// Refuse what a run that nobody watches cannot do.
    fn check_unattended(&self) -> Result<()> {
        if self.pw.ask_password || self.pw.password_stdin {
            bail!("nobody is there to type the password; use --password-file or --key-file");
        }
        if self.pw.password.is_some() {
            bail!(
                "the password would stand readable in the schedule; use --password-file or \
                 --key-file"
            );
        }
        let source = Path::new(&self.source);
        let files = [
            &self.diff,
            &self.diff_hashes,
            &self.pw.password_file,
            &self.pw.key_file,
        ];
        files
            .into_iter()
            .flatten()
            .chain(self.upload_how.files())
            .map(PathBuf::as_path)
            .chain([Path::new(&self.image)])
            .chain(Some(source).filter(|s| s.is_file()))
            .try_for_each(reachable)
    }
}

/// Will a run that starts elsewhere, for another user, find this file?
fn reachable(p: &Path) -> Result<()> {
    if !p.is_absolute() {
        bail!(
            "{}: give the full path; a scheduled run does not start in this folder",
            p.display()
        );
    }
    #[cfg(windows)]
    if platform::is_mapped_drive(&p.to_string_lossy()) {
        bail!(
            "{} is on a mapped network drive, which only exists for your own session; \
             write the share itself: \\\\server\\share\\...",
            p.display()
        );
    }
    Ok(())
}

/// A command line fit to be written down.
fn without_passwords(args: &[String]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for a in args {
        let after = out.last() == Some(&"--password");
        out.push(if after {
            "..."
        } else if a.starts_with("--password=") {
            "--password=..."
        } else if a.to_lowercase().starts_with("-pw=") {
            "-PW=..."
        } else {
            a
        });
    }
    out.join(" ")
}

/// The arguments of `backup`, checked as the command line checks them.
fn parse_backup(args: &[String]) -> Result<BackupArgs> {
    let line = ["dsnap", "backup"]
        .into_iter()
        .map(String::from)
        .chain(args.iter().cloned());
    match Cli::try_parse_from(line)?.command {
        Command::Backup(a) => Ok(*a),
        _ => bail!("only a backup can be scheduled"),
    }
}

#[derive(Args)]
struct CloneArgs {
    /// The disk or volume to copy, or a raw image file.
    source: String,
    /// Where it goes: a disk for a disk, a volume for a volume, or a file. It
    /// has to be at least as large.
    target: String,
    /// Required to write to a real device. Everything on it is destroyed.
    #[arg(long)]
    yes_overwrite_device: bool,
    /// Copy every block, including free space.
    #[arg(long)]
    all_blocks: bool,
    /// Read the source directly instead of taking a snapshot.
    #[arg(long)]
    no_vss: bool,
    /// Go on where the source cannot be read, with zeros in those places.
    #[arg(long)]
    skip_bad_sectors: bool,
}

#[derive(Args)]
struct RestoreArgs {
    /// The image to restore.
    image: PathBuf,
    /// Where it goes: a drive letter, a device node, or a file path.
    target: String,

    /// The image this differential was taken against; without it, it is
    /// looked for in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,

    /// Required to write to a real device. Everything on it is destroyed.
    #[arg(long)]
    yes_overwrite_device: bool,

    /// Also write zeros over the space that was free on the source. Takes
    /// as long as the whole source is large.
    #[arg(long)]
    write_free: bool,

    /// Do not check each block against its hash while restoring.
    #[arg(long)]
    no_verify: bool,

    /// Restore only this partition of a whole-disk image, onto a volume or
    /// into a file. `dsnap list-image` shows the numbers.
    #[arg(long, value_name = "NUMBER", conflicts_with_all = ["table_only", "fit"])]
    partition: Option<u32>,

    /// Write only the partition table of a whole-disk image, onto a disk or
    /// into a file. The contents of the partitions are not touched.
    #[arg(long, conflicts_with = "fit")]
    table_only: bool,

    /// Adapt the partitions of a whole-disk image to a smaller or larger
    /// target disk. File systems are not resized. A file target that exists
    /// keeps its size.
    #[arg(long)]
    fit: bool,

    /// With --fit: give this partition all the free space behind it.
    #[arg(long, value_name = "NUMBER", requires = "fit")]
    grow: Option<u32>,

    /// Read and check the whole image before anything is written. A damaged
    /// image then leaves the target as it is.
    #[arg(long)]
    check_image: bool,

    /// Read everything back from the target afterwards and compare it.
    #[arg(long)]
    check_target: bool,

    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct ListImageArgs {
    /// An image of a whole disk.
    image: PathBuf,
    /// The image this differential was taken against; without it, it is
    /// looked for in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct VerifyArgs {
    image: PathBuf,
    /// For a differential image: the one it was taken against, if that is
    /// not in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct InfoArgs {
    /// An image, or a .dsh hash sidecar.
    image: PathBuf,
    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct CompareArgs {
    image: PathBuf,
    /// The volume to compare against.
    source: String,
    /// For a differential image: the one it was taken against, if that is
    /// not in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct MergeArgs {
    /// The differential image.
    image: PathBuf,
    /// The full image to write. The images it is made of are not touched.
    out: PathBuf,
    /// The image the differential was taken against; without it, it is looked
    /// for in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    /// Compression of the new image; without it, that of the differential.
    #[arg(long, short = 'c')]
    codec: Option<String>,
    /// Split the new image into parts, as for `backup`.
    #[arg(long = "split", short = 'L', value_name = "SIZE")]
    split: Option<String>,
    /// Do not write the .dsh hash sidecar.
    #[arg(long)]
    no_hash_file: bool,
    #[command(flatten)]
    pw: PwArgs,
}

#[derive(Args)]
struct ExportArgs {
    image: PathBuf,
    /// Destination file, or `-` for standard output.
    out: String,
    /// For a differential image: the one it was taken against, if that is
    /// not in the same folder.
    #[arg(long)]
    parent: Option<PathBuf>,
    #[command(flatten)]
    pw: PwArgs,
}

/// Password sources, shared by every subcommand.
#[derive(Args, Clone)]
struct PwArgs {
    /// The password itself. Visible to anything that can list processes;
    /// prefer --ask-password or --password-file.
    #[arg(long, value_name = "PASSWORD")]
    password: Option<String>,
    /// Read the password from the first line of this file.
    #[arg(long, value_name = "FILE", conflicts_with = "password")]
    password_file: Option<PathBuf>,
    /// Read the password from standard input.
    #[arg(long, conflicts_with_all = ["password", "password_file"])]
    password_stdin: bool,
    /// Prompt for the password on the terminal.
    #[arg(
        long,
        short = 'p',
        conflicts_with_all = ["password", "password_file", "password_stdin"]
    )]
    ask_password: bool,
    /// Use this file as a key, alone or together with a password. Both are
    /// needed again to open the image. `dsnap keygen` makes one.
    #[arg(long, value_name = "FILE")]
    key_file: Option<PathBuf>,
}

impl From<&PwArgs> for PasswordArgs {
    fn from(a: &PwArgs) -> Self {
        PasswordArgs {
            password: a.password.clone(),
            password_file: a.password_file.clone(),
            password_stdin: a.password_stdin,
            ask_password: a.ask_password,
            key_file: a.key_file.clone(),
        }
    }
}

fn parse_block_size(s: &str) -> Result<u32, String> {
    let n = parse_size(s).map_err(|e| e.to_string())?;
    if !(4096..=64 * 1024 * 1024).contains(&n) {
        return Err("block size must be between 4K and 64M".into());
    }
    if !n.is_power_of_two() {
        return Err("block size must be a power of two".into());
    }
    Ok(n as u32)
}

fn bar(total_hint: u64, quiet: bool, verb: &str) -> Option<ProgressBar> {
    if quiet {
        return None;
    }
    let pb = ProgressBar::new(total_hint.max(1));
    pb.set_style(
        ProgressStyle::with_template(
            // The position is a block count, not a byte count: formatting it
            // as bytes turned "100.24 GiB" into "100.24 KiB".
            "{msg} [{bar:38}] {percent:>3}%  {pos}/{len} blocks  {eta}",
        )
        .unwrap()
        .progress_chars("=> "),
    );
    pb.set_message(verb.to_string());
    Some(pb)
}

/// The parent named on the command line, or the one lying beside the image.
fn parent_of(image: &Path, given: &Option<PathBuf>) -> Option<PathBuf> {
    given.clone().or_else(|| {
        let found = image::find_parent(image)?;
        eprintln!("Builds on {}", found.display());
        Some(found)
    })
}

/// Set by the Ctrl+C handler. The progress callbacks read it and return
/// false, which unwinds the engine through its normal cancellation path --
/// so partial images are removed and, on Windows, a shadow copy is
/// released. Exiting the process outright would leak both.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

fn install_interrupt_handler() {
    let _ = ctrlc::set_handler(|| {
        if INTERRUPTED.swap(true, Ordering::Relaxed) {
            // Pressed twice: the user wants out now.
            std::process::exit(130);
        }
        eprintln!("\nStopping; finishing the current block and cleaning up...");
    });
}

fn main() {
    install_interrupt_handler();
    if let Err(e) = run() {
        if interrupted() {
            eprintln!("dsnap: stopped at your request.");
            std::process::exit(130);
        }
        eprintln!("dsnap: {e:#}");
        // Reading or writing a raw volume needs elevated rights, and the
        // bare OS error does not say so.
        let msg = format!("{e:#}");
        if msg.contains("Access is denied")
            || msg.contains("Zugriff verweigert")
            || msg.contains("permission denied")
            || msg.contains("Permission denied")
        {
            eprintln!(
                "hint: raw volumes can only be read or written with elevated rights -- {}.",
                platform::ELEVATION_HINT
            );
        }
        std::process::exit(1);
    }
}

/// Run this same command again with its output going to the log as well.
fn run_logged(log: &Path) -> Result<()> {
    use std::io::{BufRead, BufReader};
    // One old log is enough of a past.
    if std::fs::metadata(log).is_ok_and(|m| m.len() > 5 << 20) {
        let mut old = log.as_os_str().to_os_string();
        old.push(".old");
        let _ = std::fs::rename(log, old);
    }
    if let Some(d) = log.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .with_context(|| format!("opening the log {}", log.display()))?;
    let file = std::sync::Mutex::new(file);
    let note = |text: &str| {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(mut f) = file.lock() {
            let _ = writeln!(f, "{}  {text}", human_time(now));
        }
    };
    let mut args = Vec::new();
    let mut shown = Vec::new();
    let mut it = std::env::args_os().skip(1);
    let mut literal = false;
    while let Some(a) = it.next() {
        let s = a.to_string_lossy().into_owned();
        literal |= s == "--";
        if !literal && s == "--log" {
            it.next();
            continue;
        }
        if !literal && s.starts_with("--log=") {
            continue;
        }
        shown.push(s);
        args.push(a);
    }
    note(&format!("dsnap {}", without_passwords(&shown)));
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let (out, err) = (child.stdout.take(), child.stderr.take());
    std::thread::scope(|s| {
        s.spawn(|| {
            for l in out
                .into_iter()
                .flat_map(|o| BufReader::new(o).lines())
                .flatten()
            {
                note(&l);
                println!("{l}");
            }
        });
        for l in err
            .into_iter()
            .flat_map(|o| BufReader::new(o).lines())
            .flatten()
        {
            note(&l);
            eprintln!("{l}");
        }
    });
    let status = child.wait()?;
    let code = status.code().unwrap_or(1);
    note(&match code {
        0 => "done".to_string(),
        n => format!("FAILED (exit code {n})"),
    });
    std::process::exit(code);
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    if let Some(log) = &cli.log {
        return run_logged(log);
    }
    match &cli.command {
        Command::Clone(a) => cmd_clone(&cli, a),
        Command::Schedule(c) => schedule::main(c),
        Command::Upload(a) => upload::main(cli.quiet || cli.json, a),
        Command::Keygen { file } => {
            util::write_key(file)?;
            println!(
                "Written: {}. Keep a copy apart from the images; without it they cannot be \
                 opened.",
                file.display()
            );
            Ok(())
        }
        Command::Original { print, args } => {
            let (ours, notes) = compat::translate(args)?;
            for n in notes {
                eprintln!("note: {n}");
            }
            if *print {
                println!("dsnap {}", ours.join(" "));
                return Ok(());
            }
            let status = std::process::Command::new(std::env::current_exe()?)
                .args(ours)
                .status()?;
            std::process::exit(status.code().unwrap_or(1));
        }
        Command::Backup(a) => cmd_backup(&cli, a),
        Command::Restore(a) => cmd_restore(&cli, a),
        Command::Verify(a) => cmd_verify(&cli, a),
        Command::Info(a) => cmd_info(&cli, a),
        Command::Compare(a) => cmd_compare(&cli, a),
        Command::Merge(a) => cmd_merge(&cli, a),
        Command::List => cmd_list(&cli),
        Command::ListImage(a) => cmd_list_image(&cli, a),
        Command::Ls(a) => files::ls(&cli, a),
        Command::Extract(a) => files::extract(&cli, a),
        Command::Mount(a) => files::mount(&cli, a),
        Command::Export(a) => cmd_export(&cli, a),
        Command::Placeholders => {
            for (name, what) in vars::PLACEHOLDERS {
                println!("  {name:<16} {what}");
            }
            Ok(())
        }
    }
}

/// Run a command of the user's through the shell, as they would type it.
fn hook(command: &str, vars: &[(&str, &str)]) -> Result<()> {
    #[cfg(windows)]
    let mut c = {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new("cmd");
        c.raw_arg(format!("/S /C \"{command}\""));
        c
    };
    #[cfg(not(windows))]
    let mut c = {
        let mut c = std::process::Command::new("sh");
        c.arg("-c").arg(command);
        c
    };
    let status = c
        .envs(vars.iter().copied())
        .status()
        .with_context(|| format!("starting {command}"))?;
    if !status.success() {
        bail!("{command} ended with {status}");
    }
    Ok(())
}

fn cmd_backup(cli: &Cli, a: &BackupArgs) -> Result<()> {
    if let Some(c) = &a.before {
        hook(c, &[]).context("the command before the backup failed, so none was made")?;
    }
    let mut image = PathBuf::new();
    let result = backup_steps(cli, a, &mut image);
    if let Some(c) = &a.after {
        let error = result
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_default();
        let done = hook(
            c,
            &[
                ("DSNAP_RESULT", if result.is_ok() { "ok" } else { "failed" }),
                ("DSNAP_IMAGE", &image.to_string_lossy()),
                ("DSNAP_ERROR", &error),
            ],
        );
        if let Err(e) = done {
            if result.is_ok() {
                return Err(e.context("the backup is complete, but the command after it failed"));
            }
            eprintln!("warning: {e:#}");
        }
    }
    result
}

/// Make the image; then check it, send it off and tidy up behind it.
fn backup_steps(cli: &Cli, a: &BackupArgs, image: &mut PathBuf) -> Result<()> {
    let label = a.label.as_deref().unwrap_or(a.source.trim());
    // Asked for now, so that a name these cannot work with is no surprise at
    // the end.
    let identity = if a.keep.is_some() || a.full_every.is_some() {
        let id = dsnap_core::identity::of(&a.source)
            .with_context(|| format!("looking at {}", a.source))?;
        if id.is_none() {
            eprintln!(
                "warning: {} carries no number to know it by, so its earlier images are not \
                 used and not deleted",
                a.source
            );
        }
        id
    } else {
        None
    };
    let find = |id: &String| Series::find(&a.image, &a.source, label, id);
    let series = identity.as_ref().map(find).transpose()?;
    let base = series
        .as_ref()
        .zip(a.full_every)
        .and_then(|(s, n)| s.base(n))
        .map(Path::to_path_buf);
    if a.full_every.is_some() && !vars::varies(&a.image) {
        bail!("--full-every needs an image name that changes, for example with $date-$time");
    }
    if a.create_dir {
        let first = PathBuf::from(vars::expand(&a.image, &a.source, base.is_some()));
        if let Some(d) = first.parent() {
            std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
    }
    let r = match make_image(cli, a, base.as_deref(), image) {
        // The disk is another one or has been changed: start a new full image.
        Err(e)
            if base.is_some()
                && matches!(
                    e.downcast_ref(),
                    Some(Error::SizeChanged { .. } | Error::BlockSizeMismatch { .. })
                ) =>
        {
            eprintln!("note: {e:#}; a full image is made instead");
            make_image(cli, a, None, image)
        }
        r => r,
    };
    r?;
    if let Some(url) = &a.upload {
        upload::upload(cli.quiet || cli.json, image, url, &a.upload_how)?;
    }
    if let (Some(keep), Some(id)) = (a.keep, &identity) {
        let old = match find(id)?.outdated_after(image, keep) {
            Ok(old) => old,
            Err(why) => {
                eprintln!("warning: no older image was deleted: {why}");
                return Ok(());
            }
        };
        for p in old {
            rotate::delete(&p).with_context(|| format!("deleting {}", p.display()))?;
            if !cli.json {
                println!("Deleted the old image {}", p.display());
            }
        }
    }
    Ok(())
}

fn cmd_clone(cli: &Cli, a: &CloneArgs) -> Result<()> {
    let opts = BackupOptions {
        used_blocks_only: !a.all_blocks,
        skip_bad_sectors: a.skip_bad_sectors,
        snapshot: if a.no_vss {
            SnapshotMode::Never
        } else {
            SnapshotMode::Auto
        },
        ..Default::default()
    };
    if !cli.quiet && !cli.json {
        eprintln!("Copying {} onto {}", a.source, a.target);
    }
    let pb = bar(0, cli.quiet || cli.json, "copy");
    let mut cb = |p: &Progress| -> bool {
        if let Some(pb) = &pb {
            pb.set_length(p.blocks_total.max(1));
            pb.set_position(p.blocks_done);
        }
        !interrupted()
    };
    let r = clone_onto(&a.source, &a.target, a.yes_overwrite_device, &opts, &mut cb)
        .with_context(|| format!("copying {} onto {}", a.source, a.target))?;
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }
    if cli.json {
        let v = serde_json::json!({
            "target": r.parts,
            "bytes_written": r.stored_bytes,
            "source_size": r.source_size,
            "unreadable": r.unreadable,
            "warnings": r.warnings,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    println!("Copied {} onto {}", a.source, a.target);
    println!("  written          {}", human_bytes(r.stored_bytes));
    if !r.unreadable.is_empty() {
        let lost: u64 = r.unreadable.iter().map(|b| b.1).sum();
        println!("  unreadable       {lost} bytes, zeros on the target");
    }
    for w in &r.warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}

fn make_image(cli: &Cli, a: &BackupArgs, base: Option<&Path>, made: &mut PathBuf) -> Result<()> {
    let codec: Codec = a.codec.parse().map_err(|e| anyhow::anyhow!("{e}"))?;

    if a.snapshot_size.is_some() && cfg!(windows) {
        bail!(
            "--snapshot-size is for LVM snapshots on Linux; Windows sizes its shadow copies itself"
        );
    }
    let diff = a.diff.as_deref().or(base);
    let differential = diff.is_some() || a.diff_hashes.is_some();
    let image_path = PathBuf::from(vars::expand(&a.image, &a.source, differential));

    made.clone_from(&image_path);
    let parent = match (diff, &a.diff_hashes) {
        (Some(p), _) => Some(ParentSource::Image(p.to_path_buf())),
        (_, Some(p)) => Some(ParentSource::Hashes(p.clone())),
        _ => None,
    };

    let password = PasswordArgs::from(&a.pw).resolve(true)?;

    let opts = BackupOptions {
        block_size: a.block_size,
        codec,
        password: password.clone(),
        split_size: a
            .split
            .as_deref()
            .map(parse_split_size)
            .transpose()?
            .flatten(),
        used_blocks_only: !a.all_blocks,
        parent,
        label: a.label.clone(),
        write_hash_file: !a.no_hash_file,
        snapshot: if a.no_vss {
            SnapshotMode::Never
        } else if a.require_vss {
            SnapshotMode::Require
        } else {
            SnapshotMode::Auto
        },
        vss_writers: if a.vss_no_writers {
            Writers::Off
        } else {
            Writers::Auto
        },
        snapshot_size: a.snapshot_size.as_deref().map(parse_size).transpose()?,
        exclude: a.exclude.clone(),
        partitions: a
            .partitions
            .as_deref()
            .map(|p| chosen_partitions(&a.source, p))
            .transpose()?,
        retries: a.retries,
        skip_bad_sectors: a.skip_bad_sectors,
    };

    if !cli.quiet && !cli.json {
        eprintln!("Backing up {} to {}", a.source, image_path.display());
    }

    let pb = bar(0, cli.quiet || cli.json, "backup");
    let report = {
        let mut first = true;
        let mut cb = |p: &Progress| -> bool {
            if let Some(pb) = &pb {
                if first {
                    pb.set_length(p.blocks_total.max(1));
                    first = false;
                }
                pb.set_position(p.blocks_done);
            }
            !interrupted()
        };
        let mut away = None;
        if a.unmount {
            let parent = match &opts.parent {
                Some(ParentSource::Image(p) | ParentSource::Hashes(p)) => Some(p.as_path()),
                None => None,
            };
            let needed: Vec<&Path> = std::iter::once(image_path.as_path())
                .chain(parent)
                .collect();
            let taken = unmount::take_away(&a.source, opts.partitions.as_deref(), None, &needed)?;
            if !cli.quiet && !cli.json {
                for m in taken.mounts() {
                    eprintln!("Unmounted {} until the image is written", m.describe());
                }
            }
            away = Some(taken);
        }
        let made = backup(&a.source, &image_path, &opts, &mut cb)
            .with_context(|| format!("backing up {}", a.source));
        // Mounted again whatever came of it, and before the image is checked.
        for problem in away.iter_mut().flat_map(|a| a.restore()) {
            eprintln!("warning: {problem}");
        }
        made?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    let mut verify_note: Option<String> = None;
    // Nothing old is deleted on the strength of an image nobody has checked.
    let verify_after = a.verify_after || a.keep.is_some();
    if verify_after {
        if !cli.quiet && !cli.json {
            eprintln!("Verifying the image...");
        }
        // --diff-hashes gives no parent image, so the blocks that live in
        // the parent cannot be re-read here; say so rather than fail.
        let v = verify::verify(&image_path, diff, password.as_deref(), &mut |_| {
            !interrupted()
        })?;
        if !v.is_ok() {
            bail!(
                "the image did not verify: {} damaged block(s), {} unreadable",
                v.bad_blocks.len(),
                v.unreadable_blocks.len()
            );
        }
        if v.blocks_needing_parent > 0 {
            verify_note = Some(format!(
                "{} block(s) live in the parent image and were not re-read; \
                 pass --diff <full image> to check those too",
                v.blocks_needing_parent
            ));
        }
    }

    if cli.json {
        let v = serde_json::json!({
            "image_id": report.image_id,
            "parts": report.parts,
            "hash_file": report.hash_file,
            "source_size": report.source_size,
            "stored_bytes": report.stored_bytes,
            "ratio": report.ratio(),
            "filesystem": report.filesystem,
            "used_blocks_only": report.used_blocks_only,
            "blocks_total": report.progress.blocks_total,
            "blocks_read": report.progress.blocks_read,
            "blocks_zero": report.progress.blocks_zero,
            "blocks_unallocated": report.progress.blocks_unallocated,
            "blocks_unchanged": report.progress.blocks_unchanged,
            "verified": verify_after,
            "used_snapshot": report.used_snapshot,
            "snapshot_volumes": report.snapshot_volumes,
            "locked_volumes": report.locked_volumes,
            "sealed_volumes": report.sealed_volumes,
            "live_disk": report.live_disk,
            "excluded_files": report.excluded_files,
            "excluded_bytes": report.excluded_bytes,
            "unreadable": report.unreadable,
            "bad_sector_log": report.bad_sector_log,
            "warnings": report.warnings,
            "verify_note": verify_note,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        let p = &report.progress;
        println!("Image written: {}", report.parts[0].display());
        if report.parts.len() > 1 {
            println!("  parts            {}", report.parts.len());
        }
        println!(
            "  source           {} ({})",
            human_bytes(report.source_size),
            report.filesystem.as_deref().unwrap_or("unknown")
        );
        println!(
            "  stored           {}  ({:.1}% of the source)",
            human_bytes(report.stored_bytes),
            report.ratio() * 100.0
        );
        println!(
            "  blocks           {} total, {} read, {} free, {} zero, {} unchanged",
            p.blocks_total, p.blocks_read, p.blocks_unallocated, p.blocks_zero, p.blocks_unchanged
        );
        if !a.exclude.is_empty() {
            println!(
                "  left out         {} in {} files",
                human_bytes(report.excluded_bytes),
                report.excluded_files
            );
        }
        if !report.used_blocks_only && !a.all_blocks {
            println!(
                "  note             the file system was not recognised or could not be \
                 mapped, so every block was read; all-zero blocks were still skipped"
            );
        }
        println!(
            "  consistency      {}",
            if report.live_disk {
                let mut parts = Vec::new();
                if !report.snapshot_volumes.is_empty() {
                    parts.push(format!(
                        "{} read from shadow copies",
                        report.snapshot_volumes.join(", ")
                    ));
                }
                if !report.locked_volumes.is_empty() {
                    parts.push(format!(
                        "{} read while locked (no shadow copy)",
                        report.locked_volumes.join(", ")
                    ));
                }
                if !report.sealed_volumes.is_empty() {
                    parts.push(format!(
                        "{} locked by BitLocker (stored encrypted)",
                        report.sealed_volumes.join(", ")
                    ));
                }
                parts.push(if parts.is_empty() {
                    "read directly".to_string()
                } else {
                    "the rest of the disk directly".to_string()
                });
                parts.join(", ")
            } else if !report.locked_volumes.is_empty() {
                format!(
                    "{} read while locked (no shadow copy)",
                    report.locked_volumes.join(", ")
                )
            } else if report.used_snapshot {
                if cfg!(windows) {
                    "read from a shadow copy (point-in-time)".to_string()
                } else {
                    "read from an LVM snapshot (point-in-time)".to_string()
                }
            } else {
                "read directly".to_string()
            }
        );
        if let Some(h) = &report.hash_file {
            println!("  hash sidecar     {}", h.display());
        }
        if let Some(n) = &verify_note {
            println!("  note             {n}");
        }
        for w in &report.warnings {
            eprintln!("warning: {w}");
        }
    }
    Ok(())
}

/// Numbers are the engine's business; names are looked up on this machine.
fn chosen_partitions(source: &str, names: &[String]) -> Result<Vec<PartitionId>> {
    let mut disk = None;
    names
        .iter()
        .map(|name| {
            if let Ok(n) = name.trim().parse() {
                return Ok(PartitionId::Number(n));
            }
            if disk.is_none() {
                let path = dsnap_core::source::resolve_source_path(source);
                disk = Some(
                    platform::list_disks()?
                        .into_iter()
                        .find(|d| dsnap_core::source::resolve_source_path(&d.id) == path)
                        .with_context(|| format!("{source} is not a disk of this machine"))?,
                );
            }
            let bare = |s: &str| s.trim().trim_end_matches(['\\', '/']).to_lowercase();
            disk.iter()
                .flat_map(|d| &d.partitions)
                .find(|p| {
                    p.volume.as_ref().is_some_and(|v| {
                        bare(&v.id) == bare(name)
                            || v.mounted_at.iter().any(|m| bare(m) == bare(name))
                    })
                })
                .map(|p| PartitionId::Start(p.start))
                .with_context(|| format!("{name} is not a partition of {source}"))
        })
        .collect()
}

fn cmd_restore(cli: &Cli, a: &RestoreArgs) -> Result<()> {
    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let opts = RestoreOptions {
        password,
        parent: parent_of(&a.image, &a.parent),
        allow_device: a.yes_overwrite_device,
        verify_blocks: !a.no_verify,
        write_free: a.write_free,
        scope: match a.partition {
            Some(n) => RestoreScope::Partition(n),
            None if a.table_only => RestoreScope::Table,
            None => RestoreScope::Image,
        },
        fit: a.fit,
        grow: a.grow,
        check_image: a.check_image,
        check_target: a.check_target,
        expected_disk: None,
    };

    if !cli.quiet && !cli.json {
        eprintln!("Restoring {} to {}", a.image.display(), a.target);
    }
    let pb = bar(0, cli.quiet || cli.json, "restore");
    let report = {
        let mut cb = |p: &Progress| -> bool {
            if let Some(pb) = &pb {
                // Checking the image counts on its own.
                pb.set_length(p.blocks_total.max(1));
                pb.set_position(p.blocks_done);
            }
            !interrupted()
        };
        restore(&a.image, &a.target, &opts, &mut cb)
            .with_context(|| format!("restoring to {}", a.target))?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "target": report.target,
                "bytes_written": report.bytes_written,
                "blocks_written": report.blocks_written,
                "blocks_skipped": report.blocks_skipped,
                "source_size": report.source_size,
                "changes": report.changes,
                "warnings": report.warnings,
            }))?
        );
    } else {
        println!("Restored to {}", report.target.display());
        println!(
            "  written          {} in {} blocks",
            human_bytes(report.bytes_written),
            report.blocks_written
        );
        if report.blocks_skipped > 0 {
            println!("  skipped          {} free blocks", report.blocks_skipped);
        }
        for c in &report.changes {
            println!("  layout           {c}");
        }
    }
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    Ok(())
}

fn cmd_verify(cli: &Cli, a: &VerifyArgs) -> Result<()> {
    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let pb = bar(0, cli.quiet || cli.json, "verify");
    let report = {
        let mut first = true;
        let mut cb = |p: &Progress| -> bool {
            if let Some(pb) = &pb {
                if first {
                    pb.set_length(p.blocks_total.max(1));
                    first = false;
                }
                pb.set_position(p.blocks_done);
            }
            !interrupted()
        };
        verify::verify(
            &a.image,
            parent_of(&a.image, &a.parent).as_deref(),
            password.as_deref(),
            &mut cb,
        )?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": report.is_ok(),
                "blocks_checked": report.blocks_checked,
                "bytes_checked": report.bytes_checked,
                "bad_blocks": report.bad_blocks,
                "unreadable_blocks": report.unreadable_blocks,
                "blocks_needing_parent": report.blocks_needing_parent,
                "unreadable_at_backup": report.lost_at_backup,
            }))?
        );
    } else if report.is_ok() {
        println!(
            "OK: {} blocks, {} verified against their checksums.",
            report.blocks_checked - report.blocks_needing_parent,
            human_bytes(report.bytes_checked)
        );
        if report.blocks_needing_parent > 0 {
            println!(
                "     {} block(s) live in the parent image and were not checked; \
                 pass --parent <full image> to check those too.",
                report.blocks_needing_parent
            );
        }
    } else {
        println!(
            "DAMAGED: {} of {} blocks are bad, {} could not be read.",
            report.bad_blocks.len(),
            report.blocks_checked,
            report.unreadable_blocks.len()
        );
        let show: Vec<String> = report
            .bad_blocks
            .iter()
            .chain(report.unreadable_blocks.iter())
            .take(20)
            .map(|b| b.to_string())
            .collect();
        println!("  affected blocks  {}", show.join(", "));
    }
    if report.lost_at_backup > 0 && !cli.json {
        println!(
            "     {} could not be read from the source when the backup was made and are \
             zeros here; `dsnap info` lists where.",
            human_bytes(report.lost_at_backup)
        );
    }
    if !report.is_ok() {
        std::process::exit(2);
    }
    Ok(())
}

fn cmd_info(cli: &Cli, a: &InfoArgs) -> Result<()> {
    // A .dsh sidecar is also worth describing.
    if a.image.extension().map(|e| e == "dsh").unwrap_or(false) {
        let hf = HashFile::read(&a.image)?;
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "kind": "hash-file",
                    "image_id": hf.image_id,
                    "created": hf.created_unix,
                    "source_label": hf.source_label,
                    "block_size": hf.block_size,
                    "source_size": hf.source_size,
                    "block_count": hf.hashes.len(),
                }))?
            );
        } else {
            println!("Hash sidecar for image {}", hf.image_id);
            println!("  created          {}", human_time(hf.created_unix));
            println!("  source           {}", hf.source_label);
            println!("  blocks           {}", hf.hashes.len());
        }
        return Ok(());
    }

    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let img = match image::open_to_browse(&a.image, None, password.as_deref()) {
        Err(dsnap_core::Error::PasswordRequired) => {
            // Still show what can be read without the key.
            bail!("this image is encrypted; pass --ask-password to read its details");
        }
        other => other?,
    };
    // What the reader makes up for a `.sna` to look like an image of dsnap
    // is not a fact about it.
    if let Some(s) = img.sna_info() {
        if cli.json {
            println!("{}", serde_json::to_string_pretty(s)?);
        } else {
            print_sna(&a.image, s);
        }
        return Ok(());
    }
    let m = img.metadata();

    if cli.json {
        println!("{}", serde_json::to_string_pretty(m)?);
        return Ok(());
    }

    println!("Image            {}", a.image.display());
    println!("  id             {}", m.image_id);
    println!("  created        {}", human_time(m.created_unix));
    println!("  written by     dsnap {}", m.tool_version);
    println!("  source         {}", m.source_label);
    if let Some(c) = &m.computer_name {
        println!("  computer       {c}");
    }
    println!(
        "  size           {} ({} bytes)",
        human_bytes(m.source_size),
        m.source_size
    );
    println!(
        "  file system    {}",
        m.filesystem.as_deref().unwrap_or("unknown")
    );
    println!("  block size     {}", human_bytes(m.block_size as u64));
    println!("  blocks         {}", m.block_count);
    println!("  compression    {}", m.codec.name());
    println!(
        "  encryption     {}",
        if m.encryption.is_some() {
            "AES-256-GCM, Argon2id"
        } else {
            "none"
        }
    );
    println!(
        "  free-space     {}",
        if m.used_blocks_only {
            "skipped (used clusters only)"
        } else {
            "included"
        }
    );
    println!("  parts          {}", m.part_count);
    println!(
        "  stored         {} in {} blocks",
        human_bytes(m.stored_bytes),
        m.stored_blocks
    );
    match &m.parent {
        Some(p) => println!(
            "  type           differential against {} of {}",
            p.image_id,
            human_time(p.created_unix)
        ),
        None => println!("  type           full backup"),
    }
    if !m.exclude_patterns.is_empty() {
        println!(
            "  left out       {} by {}",
            human_bytes(m.excluded.iter().map(|r| r.1).sum()),
            m.exclude_patterns.join("  ")
        );
    }
    if !m.unreadable.is_empty() {
        println!(
            "  UNREADABLE     {} in {} place(s) of the source; zeros in the image:",
            human_bytes(m.unreadable.iter().map(|r| r.1).sum()),
            m.unreadable.len()
        );
        for (at, len) in m.unreadable.iter().take(20) {
            println!("                 {len} bytes at offset {at}");
        }
        if m.unreadable.len() > 20 {
            println!("                 ... (all of them with --json)");
        }
    }
    Ok(())
}

/// `info` for an image of Drive Snapshot. The strings in it have no control
/// characters.
fn print_sna(path: &Path, s: &dsnap_core::sna::Info) {
    println!("Image            {}", path.display());
    println!("  written by     Drive Snapshot; dsnap can only mount and read it");
    println!("  created        {}", s.created);
    println!("  source         {} {}", s.source, s.label);
    println!("  computer       {}", s.computer);
    println!(
        "  size           {} ({} bytes)",
        human_bytes(s.size),
        s.size
    );
    println!(
        "  encryption     {}",
        if s.encrypted { "AES-256" } else { "none" }
    );
    println!("  parts          {}", s.parts.len());
    println!(
        "  stored         {} in {} blocks",
        human_bytes(s.stored_bytes),
        s.stored_blocks
    );
    match &s.full {
        Some(full) => println!(
            "  type           differential, read with {}",
            full.display()
        ),
        None => println!("  type           full backup"),
    }
}

fn cmd_compare(cli: &Cli, a: &CompareArgs) -> Result<()> {
    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let pb = bar(0, cli.quiet || cli.json, "compare");
    let report = {
        let mut first = true;
        let mut cb = |p: &Progress| -> bool {
            if let Some(pb) = &pb {
                if first {
                    pb.set_length(p.blocks_total.max(1));
                    first = false;
                }
                pb.set_position(p.blocks_done);
            }
            !interrupted()
        };
        verify::compare_with_source(
            &a.image,
            &a.source,
            parent_of(&a.image, &a.parent).as_deref(),
            password.as_deref(),
            &mut cb,
        )?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "identical": report.is_identical(),
                "blocks_compared": report.blocks_compared,
                "blocks_free": report.blocks_free,
                "differing_blocks": report.differing_blocks,
            }))?
        );
    } else if report.is_identical() {
        println!(
            "Identical: all {} captured blocks match {}.",
            report.blocks_compared, a.source
        );
        if report.blocks_free > 0 {
            println!(
                "     {} free block(s) were not compared: the backup stores them as \
                 zeros, while the volume still holds what deleted files left there.",
                report.blocks_free
            );
        }
    } else {
        println!(
            "Different: {} of {} blocks differ.",
            report.differing_blocks.len(),
            report.blocks_compared
        );
    }
    if !report.is_identical() {
        std::process::exit(2);
    }
    Ok(())
}

fn cmd_merge(cli: &Cli, a: &MergeArgs) -> Result<()> {
    let opts = MergeOptions {
        parent: parent_of(&a.image, &a.parent),
        password: PasswordArgs::from(&a.pw).resolve(false)?,
        codec: a.codec.as_deref().map(str::parse).transpose()?,
        split_size: a
            .split
            .as_deref()
            .map(parse_split_size)
            .transpose()?
            .flatten(),
        write_hash_file: !a.no_hash_file,
    };
    let pb = bar(0, cli.quiet || cli.json, "merge");
    let report = {
        let mut cb = |p: &Progress| -> bool {
            if let Some(pb) = &pb {
                pb.set_length(p.blocks_total.max(1));
                pb.set_position(p.blocks_done);
            }
            !interrupted()
        };
        merge(&a.image, &a.out, &opts, &mut cb)
            .with_context(|| format!("merging {}", a.image.display()))?
    };
    if let Some(pb) = &pb {
        pb.finish_and_clear();
    }
    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "parts": report.parts,
                "inputs": report.inputs,
                "stored_bytes": report.stored_bytes,
                "source_size": report.source_size,
            }))?
        );
        return Ok(());
    }
    println!(
        "Full image written and verified: {} ({})",
        a.out.display(),
        human_bytes(report.stored_bytes)
    );
    println!("  It stands on its own. The images it was made of are untouched:");
    for p in &report.inputs {
        println!("    {}", p.display());
    }
    Ok(())
}

fn cmd_list(cli: &Cli) -> Result<()> {
    let drives = platform::list_drives()?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&drives)?);
        return Ok(());
    }
    if drives.is_empty() {
        println!("No volumes found. On Linux you may need to run as root.");
        return Ok(());
    }
    println!(
        "{:<16} {:<10} {:>10} {:>10}  LABEL",
        "DRIVE", "FS", "SIZE", "USED"
    );
    for d in &drives {
        println!(
            "{:<16} {:<10} {:>10} {:>10}  {}{}",
            d.id,
            d.filesystem.as_deref().unwrap_or("-"),
            human_bytes(d.size),
            d.used.map(human_bytes).unwrap_or_else(|| "-".into()),
            d.label.as_deref().unwrap_or(""),
            if d.is_system { "  (system)" } else { "" }
        );
    }
    Ok(())
}

fn cmd_list_image(cli: &Cli, a: &ListImageArgs) -> Result<()> {
    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let mut img = image::open_with_parent(
        &a.image,
        parent_of(&a.image, &a.parent).as_deref(),
        password.as_deref(),
    )?;
    let disk = partitions::list(&mut img)?;
    if cli.json {
        println!("{}", serde_json::to_string_pretty(&disk)?);
        return Ok(());
    }
    println!(
        "{}, {}, sectors of {} bytes",
        disk.style,
        human_bytes(disk.size),
        disk.sector_size
    );
    println!(
        "{:>3}  {:>12} {:>10} {:>10}  {:<20} {:<22} NAME",
        "NR", "START", "SIZE", "IN IMAGE", "TYPE", "FILE SYSTEM"
    );
    for p in &disk.partitions {
        println!(
            "{:>3}  {:>12} {:>10} {:>10}  {:<20} {:<22} {}",
            p.number,
            p.start,
            human_bytes(p.len),
            if p.included {
                human_bytes(p.captured)
            } else {
                "no".to_string()
            },
            p.type_name,
            p.filesystem,
            p.name
        );
    }
    Ok(())
}

fn cmd_export(cli: &Cli, a: &ExportArgs) -> Result<()> {
    let password = PasswordArgs::from(&a.pw).resolve(false)?;
    let mut img = image::open_with_parent(
        &a.image,
        parent_of(&a.image, &a.parent).as_deref(),
        password.as_deref(),
    )?;

    let written = if a.out == "-" {
        let stdout = std::io::stdout();
        let mut lock = stdout.lock();
        export_to_writer(&mut img, &mut lock, true)?
    } else {
        let path = Path::new(&a.out);
        let f = std::fs::File::create(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        let mut w = std::io::BufWriter::new(f);
        let n = export_to_writer(&mut img, &mut w, true)?;
        w.flush()?;
        n
    };

    if cli.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "out": a.out, "bytes": written
            }))?
        );
    } else if a.out != "-" {
        println!("Wrote {} to {}", human_bytes(written), a.out);
        println!(
            "  This is a plain raw image: on Linux mount it with \
             `mount -o loop,ro`, on Windows attach it with any image tool."
        );
    }
    Ok(())
}
