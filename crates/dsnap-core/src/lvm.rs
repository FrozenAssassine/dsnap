//! LVM snapshots, so that a logical volume in use is read as it was at one
//! moment.
//!
//! This is what a shadow copy is on Windows, with one difference that shapes
//! the code: nothing removes an LVM snapshot by itself. So it is removed by the
//! run that made it, however that run ends short of being killed, and only
//! after checking that it still is that snapshot. One left behind by a killed
//! run is named by the next run and left alone.

use crate::error::{Error, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The LVM tag every snapshot made here carries.
pub const TAG: &str = "dsnap";

/// A thin pool fuller than this gets no further snapshot: writes to the origin
/// need space in the pool from then on, and a full pool damages the volumes
/// kept in it.
const POOL_LIMIT_PERCENT: f64 = 90.0;

/// How often a removal is tried, half a second apart: udev and scanners may
/// still have the snapshot open for a moment.
const REMOVE_ATTEMPTS: u32 = 10;

/// Runs LVM commands.
pub trait Runner {
    /// Run a command and hand back what it printed. The error is what it
    /// complained about.
    fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String>;
}

/// The LVM tools of this system.
pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String> {
        use std::os::unix::process::CommandExt;
        let out = std::process::Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .env("LVM_SUPPRESS_FD_WARNINGS", "1")
            // Its own process group: Ctrl+C in the terminal reaches dsnap,
            // which stops and cleans up, and must not kill the command that
            // does the cleaning.
            .process_group(0)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("{program} could not be run ({e}); is lvm2 installed?"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!(
                "{program} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

/// The `/dev/mapper` path of the LVM logical volume `path` names, under
/// whatever name, or `None` if it names no logical volume. The LVM tools do
/// not take every name a device has: `/dev/dm-0` they refuse.
pub fn mapper_path(path: &Path) -> Option<PathBuf> {
    let dm = crate::platform::sysfs_of(crate::platform::block_number(path)?).join("dm");
    let uuid = std::fs::read_to_string(dm.join("uuid")).ok()?;
    if !uuid.starts_with("LVM-") {
        return None;
    }
    let name = std::fs::read_to_string(dm.join("name")).ok()?;
    Some(Path::new("/dev/mapper").join(name.trim()))
}

type Row = BTreeMap<String, String>;

/// One `--reportformat json` report of `lvs` or `pvs`.
fn report<R: Runner>(
    runner: &mut R,
    program: &str,
    section: &str,
    fields: &str,
    target: Option<&str>,
) -> Result<Vec<Row>> {
    let mut args = vec![
        "--reportformat",
        "json",
        "--units",
        "b",
        "--nosuffix",
        "-o",
        fields,
    ];
    args.extend(target);
    let text = runner.run(program, &args).map_err(Error::other)?;
    let unreadable = || Error::other(format!("the answer of {program} could not be read"));
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|_| unreadable())?;
    let rows = json["report"][0][section]
        .as_array()
        .ok_or_else(unreadable)?;
    Ok(rows
        .iter()
        .filter_map(|r| r.as_object())
        .map(|r| {
            r.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string()))
                .collect()
        })
        .collect())
}

/// The one row a report about a single volume has.
fn single<R: Runner>(runner: &mut R, fields: &str, target: &str) -> Result<Row> {
    let mut rows = report(runner, "lvs", "lv", fields, Some(target))?;
    match rows.len() {
        1 => Ok(rows.remove(0)),
        n => Err(Error::other(format!(
            "lvs names {n} volumes for {target}, not one"
        ))),
    }
}

fn text(row: &Row, field: &str) -> String {
    row.get(field).cloned().unwrap_or_default()
}

fn number(row: &Row, field: &str) -> Result<u64> {
    text(row, field)
        .parse()
        .map_err(|_| Error::other(format!("lvs gave no number for {field}")))
}

fn has_tag(row: &Row) -> bool {
    text(row, "lv_tags").split(',').any(|t| t == TAG)
}

/// A snapshot that exists for as long as this value does.
pub struct Snapshot<R: Runner = SystemRunner> {
    runner: R,
    vg: String,
    origin: String,
    name: String,
    uuid: String,
    thin: bool,
    /// Set once removal has been tried, so `Drop` does not try again.
    released: bool,
}

/// What to snapshot, and how.
pub struct Request<'a> {
    /// The logical volume, by any of its device paths.
    pub device: &'a str,
    /// Name of the snapshot.
    pub name: String,
    /// Room for changes to the origin while the snapshot lives. `None` takes a
    /// fifth of the origin. Thin volumes have no such size.
    pub size: Option<u64>,
    /// Refuse unless every physical volume of the group is a loop device.
    pub loop_devices_only: bool,
}

impl<R: Runner> Snapshot<R> {
    /// Take a snapshot. The second value says what the user should know.
    pub fn create(mut runner: R, request: Request) -> Result<(Self, Vec<String>)> {
        let lv = single(
            &mut runner,
            "vg_name,lv_name,lv_size,lv_attr,pool_lv,vg_extent_size,vg_free_count",
            request.device,
        )?;
        let (vg, origin) = (text(&lv, "vg_name"), text(&lv, "lv_name"));
        let attr = text(&lv, "lv_attr");
        if attr.starts_with('s') || attr.starts_with('S') {
            return Err(Error::other(format!(
                "{vg}/{origin} is itself a snapshot, and LVM takes no snapshot of one"
            )));
        }
        let full = format!("{vg}/{origin}");
        let mut notes = Vec::new();

        if request.loop_devices_only {
            let pvs = report(&mut runner, "pvs", "pv", "pv_name,vg_name", None)?;
            let ours: Vec<String> = pvs
                .iter()
                .filter(|r| text(r, "vg_name") == vg)
                .map(|r| text(r, "pv_name"))
                .collect();
            if ours.is_empty() || ours.iter().any(|p| !p.starts_with("/dev/loop")) {
                return Err(Error::other(format!(
                    "volume group {vg} is not on loop devices only, and {} is set: no \
                     snapshot is made in it",
                    crate::source::VIRTUAL_ONLY
                )));
            }
        }

        for other in report(
            &mut runner,
            "lvs",
            "lv",
            "lv_name,origin,lv_tags",
            Some(&vg),
        )? {
            if text(&other, "origin") == origin && has_tag(&other) {
                let left = text(&other, "lv_name");
                notes.push(format!(
                    "{vg}/{left} is a snapshot of {full} that dsnap made and that is still \
                     there: left by a run that was killed, or in use by one that is running. \
                     Once no dsnap is running, remove it with: lvremove {vg}/{left}"
                ));
            }
        }

        let thin = attr.starts_with('V');
        let name = request.name;
        let extents;
        let args: Vec<&str> = if thin {
            let pool = format!("{vg}/{}", text(&lv, "pool_lv"));
            let fill = single(&mut runner, "data_percent,metadata_percent", &pool)?;
            for field in ["data_percent", "metadata_percent"] {
                let used: f64 = text(&fill, field)
                    .parse()
                    .map_err(|_| Error::other(format!("lvs gave no {field} for {pool}")))?;
                if used >= POOL_LIMIT_PERCENT {
                    return Err(Error::other(format!(
                        "the thin pool {pool} is too full for a snapshot ({field} {used}): \
                         a full pool damages the volumes in it. Make room in it first"
                    )));
                }
            }
            if request.size.is_some() {
                notes.push(format!(
                    "{full} is a thin volume: its snapshot takes space from the pool as \
                     needed, so the snapshot size was not used"
                ));
            }
            vec!["-s", "-kn", "-n", &name, "--addtag", TAG, &full]
        } else {
            let extent = number(&lv, "vg_extent_size")?.max(1);
            let free = number(&lv, "vg_free_count")?;
            if free == 0 {
                return Err(Error::other(format!(
                    "volume group {vg} has no free space, which a snapshot of {origin} \
                     needs; add to the group or shrink a volume in it"
                )));
            }
            let size = number(&lv, "lv_size")?;
            let want = request.size.unwrap_or(size / 5);
            let taken = want.div_ceil(extent).clamp(1, free);
            // A snapshot as large as its origin, plus a little, cannot run full.
            if taken * extent < want.min(size) {
                notes.push(format!(
                    "volume group {vg} has only {} MiB free, less than asked for: the \
                     snapshot may run full if much is written during the backup",
                    free * extent / (1024 * 1024)
                ));
            }
            extents = taken.to_string();
            vec![
                "-s", "-p", "r", "-l", &extents, "-n", &name, "--addtag", TAG, &full,
            ]
        };
        runner.run("lvcreate", &args).map_err(Error::other)?;

        let made = format!("{vg}/{name}");
        let row = single(&mut runner, "lv_uuid", &made).map_err(|e| {
            Error::other(format!(
                "the snapshot {made} was made but cannot be read back ({e}). Remove it \
                 with: lvremove {made}"
            ))
        })?;
        let uuid = text(&row, "lv_uuid");
        Ok((
            Snapshot {
                runner,
                vg,
                origin,
                name,
                uuid,
                thin,
                released: false,
            },
            notes,
        ))
    }

    /// `group/volume`, as the LVM tools name it.
    pub fn volume(&self) -> String {
        format!("{}/{}", self.vg, self.name)
    }

    /// The device to read from.
    pub fn device_path(&self) -> String {
        format!("/dev/{}", self.volume())
    }

    /// An error if the snapshot has run full. What was read from it before is
    /// then no complete picture of the origin.
    pub fn check_valid(&mut self) -> Result<()> {
        let volume = self.volume();
        let row = single(&mut self.runner, "lv_attr,data_percent", &volume)?;
        if self.thin {
            return Ok(());
        }
        let invalid = text(&row, "lv_attr").chars().nth(4) == Some('I');
        let full = text(&row, "data_percent")
            .parse::<f64>()
            .is_ok_and(|p| p >= 100.0);
        if invalid || full {
            return Err(Error::other(format!(
                "the snapshot {volume} ran full while it was read, so the image would be \
                 incomplete. Give it more room with --snapshot-size"
            )));
        }
        Ok(())
    }

    /// Remove the snapshot, after making sure it is the one made here.
    pub fn remove(&mut self) -> Result<()> {
        if self.released {
            return Ok(());
        }
        self.released = true;
        let volume = self.volume();
        let left_alone = |why: String| {
            Error::other(format!(
                "the snapshot {volume} was not removed: {why}. Look at it with lvs, and \
                 remove it with: lvremove {volume}"
            ))
        };
        let row = single(&mut self.runner, "lv_uuid,lv_tags,origin", &volume)
            .map_err(|e| left_alone(e.to_string()))?;
        if text(&row, "lv_uuid") != self.uuid
            || !has_tag(&row)
            || text(&row, "origin") != self.origin
        {
            return Err(left_alone(
                "that name is no longer the snapshot made here".to_string(),
            ));
        }
        let mut last = String::new();
        for attempt in 0..REMOVE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            match self.runner.run("lvremove", &["-y", &volume]) {
                Ok(_) => return Ok(()),
                Err(e) => last = e,
            }
        }
        Err(left_alone(last))
    }
}

impl<R: Runner> Drop for Snapshot<R> {
    fn drop(&mut self) {
        if let Err(e) = self.remove() {
            eprintln!("warning: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    const MIB: u64 = 1024 * 1024;

    /// A volume group as far as the commands used here can see it.
    #[derive(Default)]
    struct State {
        attr: String,
        free: u64,
        pool_percent: f64,
        pv: String,
        /// `lv_name,origin,lv_tags` of what else is in the group.
        others: Vec<(String, String, String)>,
        uuid_now: String,
        snapshot_attr: String,
        busy: u32,
        calls: Vec<String>,
    }

    #[derive(Clone)]
    struct Fake(Rc<RefCell<State>>);

    fn rows(section: &str, rows: Vec<String>) -> String {
        format!(r#"{{"report":[{{"{section}":[{}]}}]}}"#, rows.join(","))
    }

    impl Runner for Fake {
        fn run(&mut self, program: &str, args: &[&str]) -> std::result::Result<String, String> {
            let mut s = self.0.borrow_mut();
            s.calls.push(format!("{program} {}", args.join(" ")));
            let fields = args
                .iter()
                .position(|a| *a == "-o")
                .map(|i| args[i + 1])
                .unwrap_or_default();
            Ok(match (program, fields) {
                ("lvs", "vg_name,lv_name,lv_size,lv_attr,pool_lv,vg_extent_size,vg_free_count") => {
                    rows(
                        "lv",
                        vec![format!(
                            r#"{{"vg_name":"my-vg","lv_name":"data","lv_size":"{}",
                            "lv_attr":"{}","pool_lv":"pool","vg_extent_size":"{}",
                            "vg_free_count":"{}"}}"#,
                            1024 * MIB,
                            s.attr,
                            4 * MIB,
                            s.free
                        )],
                    )
                }
                ("pvs", _) => rows(
                    "pv",
                    vec![format!(r#"{{"pv_name":"{}","vg_name":"my-vg"}}"#, s.pv)],
                ),
                ("lvs", "lv_name,origin,lv_tags") => rows(
                    "lv",
                    s.others
                        .iter()
                        .map(|(n, o, t)| {
                            format!(r#"{{"lv_name":"{n}","origin":"{o}","lv_tags":"{t}"}}"#)
                        })
                        .collect(),
                ),
                ("lvs", "data_percent,metadata_percent") => rows(
                    "lv",
                    vec![format!(
                        r#"{{"data_percent":"{}","metadata_percent":"3.00"}}"#,
                        s.pool_percent
                    )],
                ),
                ("lvs", "lv_uuid") => rows("lv", vec![r#"{"lv_uuid":"made-here"}"#.to_string()]),
                ("lvs", "lv_attr,data_percent") => rows(
                    "lv",
                    vec![format!(
                        r#"{{"lv_attr":"{}","data_percent":"1.00"}}"#,
                        s.snapshot_attr
                    )],
                ),
                ("lvs", "lv_uuid,lv_tags,origin") => rows(
                    "lv",
                    vec![format!(
                        r#"{{"lv_uuid":"{}","lv_tags":"dsnap","origin":"data"}}"#,
                        s.uuid_now
                    )],
                ),
                ("lvremove", _) if s.busy > 0 => {
                    s.busy -= 1;
                    return Err("in use".into());
                }
                ("lvcreate" | "lvremove", _) => String::new(),
                _ => return Err(format!("unexpected {program} {args:?}")),
            })
        }
    }

    fn group(change: impl FnOnce(&mut State)) -> Fake {
        let mut s = State {
            attr: "-wi-ao----".into(),
            free: 1000,
            pool_percent: 10.0,
            pv: "/dev/loop7".into(),
            uuid_now: "made-here".into(),
            snapshot_attr: "sri-a-s---".into(),
            ..Default::default()
        };
        change(&mut s);
        Fake(Rc::new(RefCell::new(s)))
    }

    fn request(size: Option<u64>) -> Request<'static> {
        Request {
            device: "/dev/my-vg/data",
            name: "dsnap_1".into(),
            size,
            loop_devices_only: false,
        }
    }

    fn calls(fake: &Fake, program: &str) -> Vec<String> {
        fake.0
            .borrow()
            .calls
            .iter()
            .filter(|c| c.starts_with(program))
            .cloned()
            .collect()
    }

    fn create_error(fake: &Fake, request: Request) -> String {
        match Snapshot::create(fake.clone(), request) {
            Ok(_) => panic!("a snapshot was made"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_fifth_of_the_volume_is_asked_for_and_it_is_removed_again() {
        let fake = group(|_| {});
        {
            let (snapshot, notes) = Snapshot::create(fake.clone(), request(None)).unwrap();
            assert_eq!(snapshot.device_path(), "/dev/my-vg/dsnap_1");
            assert!(notes.is_empty(), "{notes:?}");
        }
        // A fifth of 1 GiB in 4 MiB extents, rounded up.
        assert_eq!(
            calls(&fake, "lvcreate"),
            ["lvcreate -s -p r -l 52 -n dsnap_1 --addtag dsnap my-vg/data"]
        );
        assert_eq!(calls(&fake, "lvremove"), ["lvremove -y my-vg/dsnap_1"]);
    }

    #[test]
    fn the_free_space_of_the_group_is_the_limit() {
        let fake = group(|s| s.free = 10);
        let (_snapshot, notes) = Snapshot::create(fake.clone(), request(None)).unwrap();
        assert!(calls(&fake, "lvcreate")[0].contains("-l 10 "));
        assert!(notes[0].contains("only 40 MiB free"), "{notes:?}");

        let none = group(|s| s.free = 0);
        assert!(create_error(&none, request(None)).contains("no free space"));
        assert!(calls(&none, "lvcreate").is_empty());
    }

    #[test]
    fn a_thin_volume_is_given_no_size_and_not_crowded() {
        let fake = group(|s| s.attr = "Vwi-aotz--".into());
        let (_snapshot, notes) = Snapshot::create(fake.clone(), request(Some(MIB))).unwrap();
        assert_eq!(
            calls(&fake, "lvcreate"),
            ["lvcreate -s -kn -n dsnap_1 --addtag dsnap my-vg/data"]
        );
        assert!(notes[0].contains("was not used"));

        let full = group(|s| {
            s.attr = "Vwi-aotz--".into();
            s.pool_percent = 95.0;
        });
        assert!(create_error(&full, request(None)).contains("too full"));
        assert!(calls(&full, "lvcreate").is_empty());
    }

    #[test]
    fn a_snapshot_is_not_taken_of_a_snapshot_or_outside_loop_devices() {
        let fake = group(|s| s.attr = "swi-a-s---".into());
        assert!(create_error(&fake, request(None)).contains("itself a snapshot"));

        let real = group(|s| s.pv = "/dev/sda2".into());
        let mut guarded = request(None);
        guarded.loop_devices_only = true;
        assert!(create_error(&real, guarded).contains("not on loop devices"));
        assert!(calls(&real, "lvcreate").is_empty());
    }

    #[test]
    fn a_left_over_snapshot_is_named_and_left_alone() {
        let fake = group(|s| {
            s.others = vec![
                ("dsnap_old".into(), "data".into(), "dsnap".into()),
                ("mine".into(), "data".into(), "".into()),
                ("dsnap_other".into(), "home".into(), "dsnap".into()),
            ]
        });
        let (snapshot, notes) = Snapshot::create(fake.clone(), request(None)).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("lvremove my-vg/dsnap_old"), "{notes:?}");
        drop(snapshot);
        assert_eq!(calls(&fake, "lvremove"), ["lvremove -y my-vg/dsnap_1"]);
    }

    #[test]
    fn only_the_snapshot_made_here_is_removed() {
        let fake = group(|_| {});
        let (mut snapshot, _) = Snapshot::create(fake.clone(), request(None)).unwrap();
        fake.0.borrow_mut().uuid_now = "somebody else's".into();
        let message = snapshot.remove().unwrap_err().to_string();
        assert!(message.contains("no longer the snapshot"), "{message}");
        drop(snapshot);
        assert!(calls(&fake, "lvremove").is_empty());
    }

    #[test]
    fn a_busy_snapshot_is_tried_again() {
        let fake = group(|s| s.busy = 2);
        let (mut snapshot, _) = Snapshot::create(fake.clone(), request(None)).unwrap();
        snapshot.remove().unwrap();
        assert_eq!(calls(&fake, "lvremove").len(), 3);
    }

    #[test]
    fn a_snapshot_that_ran_full_is_noticed() {
        let fake = group(|_| {});
        let (mut snapshot, _) = Snapshot::create(fake.clone(), request(None)).unwrap();
        snapshot.check_valid().unwrap();
        fake.0.borrow_mut().snapshot_attr = "sri-I-s---".into();
        let message = snapshot.check_valid().unwrap_err().to_string();
        assert!(message.contains("ran full"), "{message}");
    }
}
