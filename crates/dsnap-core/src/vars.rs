//! Filename placeholders, the same ones the original tool understands.
//!
//! A scheduled job wants `D:\backup\$computername-$disk-$date.dsna` to turn
//! into `D:\backup\WORKSTATION-C-261216.dsna` without a wrapper script.

use time::OffsetDateTime;

/// The placeholders, in the order they are substituted.
pub const PLACEHOLDERS: &[(&str, &str)] = &[
    ("$computername", "this computer's name"),
    ("$weekday", "two-letter weekday, e.g. Tu"),
    ("$month", "month, 1-12"),
    ("$year", "four-digit year"),
    ("$date", "six digits, YYMMDD"),
    ("$disk", "the drive being backed up, e.g. C"),
    (
        "$type",
        "\"dif\" for a differential image, otherwise \"full\"",
    ),
    ("$week", "ISO week number, 1-53"),
    ("$day", "day of the month, 1-31"),
    ("$time", "six digits, HHMMSS"),
];

fn now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

fn weekday_short(d: time::Weekday) -> &'static str {
    use time::Weekday::*;
    match d {
        Monday => "Mo",
        Tuesday => "Tu",
        Wednesday => "We",
        Thursday => "Th",
        Friday => "Fr",
        Saturday => "Sa",
        Sunday => "Su",
    }
}

/// Reduce a drive id to something safe in a file name: `C:` becomes `C`,
/// `/dev/sda2` becomes `sda2`.
pub fn disk_token(source_id: &str) -> String {
    let s = source_id.trim().trim_end_matches(['\\', '/']);
    let s = s.rsplit(['/', '\\']).next().unwrap_or(s);
    s.trim_end_matches(':')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Expand the placeholders in `template`.
pub fn expand(template: &str, source_id: &str, differential: bool) -> String {
    expand_at(template, source_id, differential, now())
}

/// Expand with an explicit timestamp, which is what the tests use.
pub fn expand_at(template: &str, source_id: &str, differential: bool, t: OffsetDateTime) -> String {
    let computer = hostname::get()
        .ok()
        .map(|h| h.to_string_lossy().into_owned())
        .unwrap_or_else(|| "computer".into());

    let iso_week = t.iso_week();
    let replacements: Vec<(&str, String)> = vec![
        ("$computername", computer),
        ("$weekday", weekday_short(t.weekday()).to_string()),
        (
            "$date",
            format!("{:02}{:02}{:02}", t.year() % 100, t.month() as u8, t.day()),
        ),
        (
            "$time",
            format!("{:02}{:02}{:02}", t.hour(), t.minute(), t.second()),
        ),
        ("$year", format!("{}", t.year())),
        ("$month", format!("{}", t.month() as u8)),
        ("$week", format!("{iso_week}")),
        ("$day", format!("{}", t.day())),
        ("$disk", disk_token(source_id)),
        (
            "$type",
            if differential { "dif" } else { "full" }.to_string(),
        ),
    ];

    // Longest placeholder first, so `$date` is not eaten by `$day`.
    let mut out = template.to_string();
    let mut keys: Vec<&(&str, String)> = replacements.iter().collect();
    keys.sort_by_key(|(k, _)| std::cmp::Reverse(k.len()));
    for (k, v) in keys {
        if out.contains(k) {
            out = out.replace(k, v);
        }
        // Accept the upper-case spellings too, as the original docs use both.
        let upper = k.to_uppercase();
        if out.contains(&upper) {
            out = out.replace(&upper, v);
        }
    }
    out
}

/// What a placeholder that changes from run to run may stand for: that many
/// digits, or one of these words.
const VARYING: &[(&str, std::ops::RangeInclusive<usize>, &[&str])] = &[
    (
        "$weekday",
        0..=0,
        &["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"],
    ),
    ("$month", 1..=2, &[]),
    ("$year", 4..=4, &[]),
    ("$date", 6..=6, &[]),
    ("$type", 0..=0, &["dif", "full"]),
    ("$week", 1..=2, &[]),
    ("$day", 1..=2, &[]),
    ("$time", 6..=6, &[]),
];

/// Does `template` give another name on another day?
pub fn varies(template: &str) -> bool {
    let t = template.to_lowercase();
    VARYING.iter().any(|v| t.contains(v.0))
}

/// Could `template` have given the file name `name`, at some time or other?
pub fn could_be(template: &str, source_id: &str, name: &str) -> bool {
    // What never changes is put in first; the rest is tried out.
    let mut t = template.to_string();
    for (k, v) in [
        ("$disk", disk_token(source_id)),
        (
            "$computername",
            hostname::get()
                .ok()
                .map(|h| h.to_string_lossy().into_owned())
                .unwrap_or_else(|| "computer".into()),
        ),
    ] {
        t = t.replace(k, &v).replace(&k.to_uppercase(), &v);
    }
    fits(&t.to_lowercase(), &name.to_lowercase())
}

fn fits(template: &str, name: &str) -> bool {
    let Some(t) = template.chars().next() else {
        return name.is_empty();
    };
    // `$weekday` before `$week`: the table has the longer one first.
    if let Some((k, digits, words)) = VARYING.iter().find(|v| template.starts_with(v.0)) {
        let rest = &template[k.len()..];
        let run = name.bytes().take_while(u8::is_ascii_digit).count();
        return digits
            .clone()
            .any(|n| n > 0 && n <= run && fits(rest, &name[n..]))
            || words.iter().any(|w| {
                name.strip_prefix(&w.to_lowercase())
                    .is_some_and(|n| fits(rest, n))
            });
    }
    let mut n = name.chars();
    n.next() == Some(t) && fits(&template[t.len_utf8()..], n.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn expands_dates_and_disk() {
        let t = datetime!(2026-12-16 09:05:07 UTC);
        let got = expand_at("bk/$disk-$date-$type.dsna", "C:", false, t);
        assert_eq!(got, "bk/C-261216-full.dsna");

        let got = expand_at("$disk_$year-$month-$day_$time.dsna", "D:", true, t);
        assert_eq!(got, "D_2026-12-16_090507.dsna");
    }

    #[test]
    fn day_does_not_eat_date() {
        let t = datetime!(2026-01-02 00:00:00 UTC);
        assert_eq!(expand_at("$date", "C:", false, t), "260102");
        assert_eq!(expand_at("$day", "C:", false, t), "2");
    }

    #[test]
    fn differential_marker() {
        let t = datetime!(2026-12-16 00:00:00 UTC);
        assert_eq!(expand_at("$type", "C:", true, t), "dif");
        assert_eq!(expand_at("$type", "C:", false, t), "full");
    }

    #[test]
    fn disk_tokens_are_filename_safe() {
        assert_eq!(disk_token("C:"), "C");
        assert_eq!(disk_token("c:\\"), "c");
        assert_eq!(disk_token("/dev/sda2"), "sda2");
        assert_eq!(disk_token(r"\\.\PhysicalDrive0"), "PhysicalDrive0");
    }

    #[test]
    fn a_name_is_known_again_by_its_template() {
        let t = "$disk-$date-$time-$type.dsna";
        assert!(could_be(t, "C:", "C-261216-090507-full.dsna"));
        assert!(could_be(t, "C:", "c-261216-090507-DIF.dsna"));
        assert!(!could_be(t, "D:", "C-261216-090507-full.dsna"));
        assert!(!could_be(t, "C:", "C-261216-0905-full.dsna"));
        assert!(!could_be(t, "C:", "C-261216-090507-full.dsna.dsna"));
        assert!(!could_be(t, "C:", "C-vacation-full.dsna"));
        assert!(could_be("$year$month$day.x", "C:", "2026123.x"));
        assert!(could_be("$weekday-$week.x", "C:", "We-52.x"));
        assert!(!could_be("$weekday.x", "C:", "Wx.x"));
        assert!(could_be("fixed.x", "C:", "fixed.x"));
        let now = expand(t, "HD4", true);
        assert!(could_be(t, "HD4", &now), "{now}");
        assert!(varies("a$DATE") && !varies(r"$disk\$computername"));
    }

    #[test]
    fn uppercase_spelling_works() {
        let t = datetime!(2026-12-16 00:00:00 UTC);
        assert_eq!(expand_at("$DISK", "E:", false, t), "E");
    }
}
