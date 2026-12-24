//! `dsnap schedule`: backups at set times, run by the system's own scheduler
//! -- the Task Scheduler on Windows, a systemd timer on Linux. dsnap only
//! writes the definition; nothing of it keeps running.

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Subcommand)]
pub enum ScheduleCommand {
    /// Set up a backup that runs at set times. Needs elevated rights.
    Create(CreateArgs),
    /// Show the scheduled backups.
    List,
    /// Remove a scheduled backup. Images stay where they are.
    Delete { name: String },
}

#[derive(Args)]
pub struct CreateArgs {
    /// What to call it: letters, digits, `-` and `_`.
    name: String,
    /// The time of day, HH:MM.
    #[arg(long, value_name = "HH:MM")]
    at: String,
    /// Only on these weekdays: Mo,Tu,We,Th,Fr,Sa,Su. Without this and --day,
    /// every day.
    #[arg(
        long,
        value_name = "DAYS",
        value_delimiter = ',',
        conflicts_with = "day"
    )]
    on: Vec<String>,
    /// Only on this day of the month, 1 to 28.
    #[arg(long, value_name = "DAY", value_parser = clap::value_parser!(u8).range(1..=28))]
    day: Option<u8>,
    /// Windows: wake the computer from sleep for it.
    #[arg(long)]
    wake: bool,
    /// Where the output of the runs goes. Default: `dsnap-NAME.log` beside the
    /// images.
    #[arg(long, value_name = "FILE")]
    log_file: Option<PathBuf>,
    /// Only show what would be set up.
    #[arg(long)]
    print: bool,
    /// Everything `dsnap backup` takes, after `--`.
    #[arg(last = true, required = true)]
    backup: Vec<String>,
}

/// English short names, Monday first: ours, the Task Scheduler's, systemd's.
const DAYS: [(&str, &str, &str); 7] = [
    ("mo", "Monday", "Mon"),
    ("tu", "Tuesday", "Tue"),
    ("we", "Wednesday", "Wed"),
    ("th", "Thursday", "Thu"),
    ("fr", "Friday", "Fri"),
    ("sa", "Saturday", "Sat"),
    ("su", "Sunday", "Sun"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum When {
    Daily,
    /// Indices into [`DAYS`], in order.
    Weekly(Vec<usize>),
    Monthly(u8),
}

#[derive(Debug, Clone)]
struct Job {
    name: String,
    hour: u8,
    minute: u8,
    when: When,
    wake: bool,
    program: String,
    args: Vec<String>,
}

fn time_of_day(s: &str) -> Result<(u8, u8)> {
    let parsed = s.split_once(':').and_then(|(h, m)| {
        let (h, m) = (h.parse().ok()?, m.parse().ok()?);
        (h < 24u8 && m < 60u8).then_some((h, m))
    });
    parsed.with_context(|| format!("{s:?} is not a time of day; write it as 02:30"))
}

fn weekdays(names: &[String]) -> Result<Vec<usize>> {
    let mut out = names
        .iter()
        .map(|n| {
            let n = n.trim().to_lowercase();
            DAYS.iter()
                .position(|d| n.len() >= 2 && d.1.to_lowercase().starts_with(&n))
                .with_context(|| format!("{n:?} is not a weekday; use Mo,Tu,We,Th,Fr,Sa,Su"))
        })
        .collect::<Result<Vec<_>>>()?;
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn plan(a: &CreateArgs, program: &Path) -> Result<Job> {
    valid_name(&a.name)?;
    let (hour, minute) = time_of_day(&a.at)?;
    let when = match (a.day, a.on.is_empty()) {
        (Some(d), _) => When::Monthly(d),
        (None, true) => When::Daily,
        (None, false) => When::Weekly(weekdays(&a.on)?),
    };
    // Better to hear of a wrong switch now than from a log next week.
    let b = crate::parse_backup(&a.backup)?;
    let image = Path::new(&b.image);
    b.check_unattended()?;
    if let Some(l) = &a.log_file {
        crate::reachable(l)?;
    }
    let log = match &a.log_file {
        Some(l) if l.is_absolute() => l.clone(),
        Some(_) => bail!("give the log file with its full path"),
        None => {
            let folder = image.parent().unwrap_or(image);
            if dsnap_core::vars::varies(&folder.to_string_lossy()) {
                bail!("the folder of the images changes with the date; name a --log-file");
            }
            let folder = dsnap_core::vars::expand(&folder.to_string_lossy(), &b.source, false);
            Path::new(&folder).join(format!("dsnap-{}.log", a.name))
        }
    };
    let mut args = vec![
        "--quiet".to_string(),
        "--log".to_string(),
        log.to_string_lossy().into_owned(),
        "backup".to_string(),
    ];
    args.extend(a.backup.iter().cloned());
    Ok(Job {
        name: a.name.clone(),
        hour,
        minute,
        when,
        wake: a.wake,
        program: program.to_string_lossy().into_owned(),
        args,
    })
}

fn valid_name(name: &str) -> Result<()> {
    let ok = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if name.is_empty() || name.len() > 60 || !name.chars().all(ok) {
        bail!("{name:?} cannot be the name; use letters, digits, - and _");
    }
    Ok(())
}

/// Put an argument the way Windows programs take their command line apart.
fn quoted(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(std::iter::repeat('\\').take(backslashes * 2 + 1));
                backslashes = 0;
                out.push('"');
                continue;
            }
            _ => {
                out.extend(std::iter::repeat('\\').take(backslashes));
                backslashes = 0;
                out.push(c);
                continue;
            }
        }
    }
    out.extend(std::iter::repeat('\\').take(backslashes * 2));
    out.push('"');
    out
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The definition of a task, as the Task Scheduler takes it. It runs as
/// SYSTEM: raw volumes need elevated rights, and no password has to be stored.
fn task_xml(j: &Job) -> String {
    let every = match &j.when {
        When::Daily => "<ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay>".into(),
        When::Weekly(days) => format!(
            "<ScheduleByWeek><WeeksInterval>1</WeeksInterval><DaysOfWeek>{}</DaysOfWeek>\
             </ScheduleByWeek>",
            days.iter()
                .map(|&d| format!("<{} />", DAYS[d].1))
                .collect::<String>()
        ),
        When::Monthly(d) => format!(
            "<ScheduleByMonth><DaysOfMonth><Day>{d}</Day></DaysOfMonth><Months>{}</Months>\
             </ScheduleByMonth>",
            [
                "January",
                "February",
                "March",
                "April",
                "May",
                "June",
                "July",
                "August",
                "September",
                "October",
                "November",
                "December"
            ]
            .map(|m| format!("<{m} />"))
            .concat()
        ),
    };
    let args: Vec<String> = j.args.iter().map(|a| quoted(a)).collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>dsnap backup "{name}"</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>2020-01-01T{h:02}:{m:02}:00</StartBoundary>
      <Enabled>true</Enabled>
      {every}
    </CalendarTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <WakeToRun>{wake}</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{program}</Command>
      <Arguments>{args}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        name = j.name,
        h = j.hour,
        m = j.minute,
        wake = j.wake,
        program = xml(&j.program),
        args = xml(&args.join(" ")),
    )
}

/// The service and the timer, as systemd takes them.
fn units(j: &Job) -> (String, String) {
    // `%` and `$` mean something to systemd, a backslash and a quote inside
    // quotes, too.
    let word = |s: &str| {
        let s = s
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$");
        format!("\"{s}\"")
    };
    let command: Vec<String> = std::iter::once(&j.program)
        .chain(&j.args)
        .map(|a| word(a))
        .collect();
    let day = match &j.when {
        When::Daily => "*-*-*".to_string(),
        When::Weekly(d) => format!(
            "{} *-*-*",
            d.iter().map(|&d| DAYS[d].2).collect::<Vec<_>>().join(",")
        ),
        When::Monthly(d) => format!("*-*-{d:02}"),
    };
    let service = format!(
        "[Unit]\nDescription=dsnap backup \"{}\"\n\n[Service]\nType=oneshot\nExecStart={}\n",
        j.name,
        command.join(" ")
    );
    let timer = format!(
        "[Unit]\nDescription=dsnap backup \"{}\"\n\n[Timer]\nOnCalendar={day} \
         {:02}:{:02}:00\nPersistent=true\n\n[Install]\nWantedBy=timers.target\n",
        j.name, j.hour, j.minute
    );
    (service, timer)
}

fn run(program: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(program)
        .args(args)
        .output()
        .with_context(|| format!("{program} could not be started"))?;
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    if !out.status.success() {
        bail!(
            "{program} failed: {} {}",
            text(&out.stderr),
            text(&out.stdout)
        );
    }
    Ok(text(&out.stdout))
}

pub fn main(c: &ScheduleCommand) -> Result<()> {
    match c {
        ScheduleCommand::Create(a) => create(a),
        ScheduleCommand::List => list(),
        ScheduleCommand::Delete { name } => {
            valid_name(name)?;
            delete(name)?;
            println!("Removed {name}");
            Ok(())
        }
    }
}

fn create(a: &CreateArgs) -> Result<()> {
    let job = plan(a, &std::env::current_exe()?)?;
    if a.print {
        if cfg!(windows) {
            println!("{}", task_xml(&job));
        } else {
            let (service, timer) = units(&job);
            println!(
                "# dsnap-{0}.service\n{service}\n# dsnap-{0}.timer\n{timer}",
                job.name
            );
        }
        return Ok(());
    }
    if let Some(risk) = replaceable(&job.program) {
        eprintln!("warning: {risk}");
    }
    install(&job)?;
    println!("Scheduled as {}", job.name);
    println!("  output goes to   {}", job.args[2]);
    if cfg!(windows) {
        println!("  runs as SYSTEM: a network share has to let this computer in, not your account");
    }
    Ok(())
}

/// What runs with all rights must not lie where anybody can put another file
/// in its place.
#[cfg(windows)]
fn replaceable(program: &str) -> Option<String> {
    let safe = ["ProgramFiles", "ProgramFiles(x86)", "SystemRoot"]
        .iter()
        .filter_map(|v| std::env::var(v).ok())
        .any(|d| program.to_lowercase().starts_with(&d.to_lowercase()));
    (!safe).then(|| {
        format!(
            "the scheduled backup runs {program} with all rights, from a folder other programs \
             may write to. Put dsnap.exe under Program Files and set it up from there"
        )
    })
}

#[cfg(not(windows))]
fn replaceable(program: &str) -> Option<String> {
    program.starts_with("/home/").then(|| {
        format!("the scheduled backup runs {program} as root; better install it in /usr/local/bin")
    })
}

#[cfg(windows)]
fn install(j: &Job) -> Result<()> {
    let dir = std::env::temp_dir().join(format!("dsnap-schedule-{}", std::process::id()));
    std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let file = dir.join("task.xml");
    // schtasks wants UTF-16 with a byte order mark.
    let bytes: Vec<u8> = std::iter::once(0xFEFFu16)
        .chain(task_xml(j).encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    let r = std::fs::write(&file, bytes)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            let task = format!(r"\dsnap\{}", j.name);
            run(
                "schtasks",
                &["/create", "/tn", &task, "/xml", &file.to_string_lossy()],
            )
        });
    let _ = std::fs::remove_dir_all(&dir);
    r.map(|_| ())
}

#[cfg(windows)]
fn list() -> Result<()> {
    let all = run("schtasks", &["/query", "/fo", "csv", "/nh"])?;
    let mut any = false;
    for line in all.lines().filter(|l| l.starts_with(r#""\dsnap\"#)) {
        let f: Vec<&str> = line.trim_matches('"').split(r#"",""#).collect();
        println!(
            "{:<24} next run {}",
            f[0].trim_start_matches(r"\dsnap\"),
            f.get(1).unwrap_or(&"")
        );
        any = true;
    }
    if !any {
        println!("No scheduled backups.");
    }
    Ok(())
}

#[cfg(windows)]
fn delete(name: &str) -> Result<()> {
    run(
        "schtasks",
        &["/delete", "/f", "/tn", &format!(r"\dsnap\{name}")],
    )?;
    Ok(())
}

#[cfg(not(windows))]
const UNIT_DIR: &str = "/etc/systemd/system";

#[cfg(not(windows))]
fn install(j: &Job) -> Result<()> {
    let (service, timer) = units(j);
    let at = |kind: &str| format!("{UNIT_DIR}/dsnap-{}.{kind}", j.name);
    if Path::new(&at("timer")).exists() {
        bail!("there is a scheduled backup {} already", j.name);
    }
    for (kind, text) in [("service", service), ("timer", timer)] {
        std::fs::write(at(kind), text).with_context(|| format!("writing {}", at(kind)))?;
    }
    run("systemctl", &["daemon-reload"])?;
    run(
        "systemctl",
        &["enable", "--now", &format!("dsnap-{}.timer", j.name)],
    )?;
    Ok(())
}

#[cfg(not(windows))]
fn list() -> Result<()> {
    println!(
        "{}",
        run(
            "systemctl",
            &["list-timers", "--all", "--no-pager", "dsnap-*"]
        )?
    );
    Ok(())
}

#[cfg(not(windows))]
fn delete(name: &str) -> Result<()> {
    let at = |kind: &str| format!("{UNIT_DIR}/dsnap-{name}.{kind}");
    if !Path::new(&at("timer")).exists() {
        bail!("there is no scheduled backup {name}");
    }
    run(
        "systemctl",
        &["disable", "--now", &format!("dsnap-{name}.timer")],
    )?;
    for kind in ["service", "timer"] {
        std::fs::remove_file(at(kind)).with_context(|| format!("removing {}", at(kind)))?;
    }
    run("systemctl", &["daemon-reload"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(when: When) -> Job {
        Job {
            name: "night".into(),
            hour: 2,
            minute: 5,
            when,
            wake: false,
            program: r"C:\Program Files\dsnap\dsnap.exe".into(),
            args: [
                "backup",
                "C:",
                r"X:\my <images>\$disk-$date.dsna",
                r"--exclude",
                r"\a b\",
            ]
            .map(String::from)
            .to_vec(),
        }
    }

    #[test]
    fn a_task_definition() {
        let x = task_xml(&job(When::Weekly(vec![0, 4])));
        assert!(x.contains("T02:05:00<"));
        assert!(x.contains("<DaysOfWeek><Monday /><Friday /></DaysOfWeek>"));
        assert!(x.contains(r"<Command>C:\Program Files\dsnap\dsnap.exe</Command>"));
        assert!(
            x.contains(r#"backup C: "X:\my &lt;images&gt;\$disk-$date.dsna" --exclude "\a b\\"<"#),
            "{x}"
        );
        assert!(task_xml(&job(When::Monthly(3))).contains("<Day>3</Day>"));
    }

    /// The Task Scheduler itself looks at the definition, without taking it.
    #[cfg(windows)]
    #[test]
    fn windows_accepts_the_definition() {
        let dir = tempfile::tempdir().unwrap();
        for (i, when) in [When::Daily, When::Weekly(vec![6]), When::Monthly(28)]
            .into_iter()
            .enumerate()
        {
            let file = dir.path().join(format!("{i}.xml"));
            std::fs::write(&file, task_xml(&job(when))).unwrap();
            // 1 = TASK_VALIDATE_ONLY
            let script = format!(
                "$s = New-Object -ComObject Schedule.Service; $s.Connect(); \
                 $x = [IO.File]::ReadAllText('{}'); \
                 $null = $s.GetFolder('\\').RegisterTask('dsnap-check', $x, 1, $null, $null, 0)",
                file.display()
            );
            let o = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output()
                .unwrap();
            assert!(
                o.status.success() && o.stderr.is_empty(),
                "{}",
                String::from_utf8_lossy(&o.stderr)
            );
        }
    }

    #[test]
    fn systemd_units() {
        let (s, t) = units(&job(When::Weekly(vec![1, 5])));
        assert!(t.contains("OnCalendar=Tue,Sat *-*-* 02:05:00\n"));
        assert!(
            s.contains(r#""X:\\my <images>\\$$disk-$$date.dsna""#),
            "{s}"
        );
        let (_, t) = units(&job(When::Monthly(7)));
        assert!(t.contains("OnCalendar=*-*-07 02:05:00\n"));
    }

    #[test]
    fn times_days_and_names() {
        assert_eq!(time_of_day("23:59").unwrap(), (23, 59));
        for bad in ["24:00", "7", "7:60", "x:1", ""] {
            assert!(time_of_day(bad).is_err(), "{bad}");
        }
        let d = |s: &[&str]| weekdays(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(d(&["Su", "mo", "Monday"]).unwrap(), [0, 6]);
        assert!(d(&["Mi"]).is_err() && d(&["t"]).is_err());
        assert!(valid_name("c-night_2").is_ok());
        for bad in ["", "a b", r"..\x", "a/b", "ä"] {
            assert!(valid_name(bad).is_err(), "{bad}");
        }
    }
}
