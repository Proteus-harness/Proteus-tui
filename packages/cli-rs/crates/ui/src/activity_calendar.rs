//! Monday-first activity weeks for the CLI and TUI stats views.

use std::collections::HashMap;

use opencode_api_types::SessionStatsActivity;
use opencode_util::time::{Date, MONTHS, Zone};

/// `Intl.DateTimeFormat().resolvedOptions().timeZone || "UTC"` as Bun resolves it: `TZ` (an empty
/// value is UTC), else the zone `/etc/localtime` links to. ICU's names for UTC become `UTC`, and a
/// zone without tz data falls back to `UTC`.
pub fn time_zone() -> String {
    let name = match std::env::var("TZ") {
        Ok(value) => value.trim_start_matches(':').to_owned(),
        Err(_) => std::fs::read_link("/etc/localtime")
            .ok()
            .and_then(|link| {
                let link = link.to_string_lossy().into_owned();
                link.split_once("zoneinfo/").map(|(_, name)| name.to_owned())
            })
            .unwrap_or_default(),
    };
    const UTC: [&str; 14] = [
        "",
        "UTC",
        "UCT",
        "GMT",
        "GMT0",
        "GMT+0",
        "GMT-0",
        "Greenwich",
        "Universal",
        "Zulu",
        "Etc/UTC",
        "Etc/UCT",
        "Etc/GMT",
        "Etc/Universal",
    ];
    if UTC.contains(&name.as_str())
        || ["Etc/GMT0", "Etc/GMT+0", "Etc/GMT-0", "Etc/Greenwich", "Etc/Zulu"].contains(&name.as_str())
        || name.starts_with('/')
        || !std::path::Path::new("/usr/share/zoneinfo").join(&name).is_file()
    {
        return "UTC".to_owned();
    }
    name
}

/// One cell of the calendar: `level` is -1 outside the range, 0 without steps, else 1 to 4.
#[derive(Debug, Clone, PartialEq)]
pub struct Day {
    pub date: String,
    pub steps: i64,
    pub level: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Month {
    pub week: usize,
    pub label: &'static str,
    pub span: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Calendar {
    pub weeks: Vec<[Day; 7]>,
    pub months: Vec<Month>,
    pub clipped: bool,
}

/// `activityCalendar`: Monday-first weeks covering `[from, to)` in `zone`'s local dates, the latest
/// `max_weeks` of them (at most 53), with month labels.
pub fn activity_calendar(
    zone: Zone,
    activity: &[SessionStatsActivity],
    from: i64,
    to: i64,
    max_weeks: f64,
) -> Calendar {
    // Local dates first, then day ordinals, so DST cannot add or drop cells.
    let ordinal = |time: i64| zone.at(time).map_or(0, |time| time.date.days());
    let first = ordinal(from);
    let last = ordinal(to - 1);
    let monday = first - i64::from(Date::from_days(first).weekday_from_monday());
    let total = if to <= from { 0 } else { (last - monday).div_euclid(7) + 1 };
    let count = total.min(53).min((max_weeks.floor() as i64).max(1));
    let start = monday + (total - count).max(0) * 7;
    // Later entries replace a date, and even clipped dates contribute to the scale.
    let mut values = HashMap::new();
    for day in activity {
        values.insert(day.date.as_str(), day.steps);
    }
    let mut levels: Vec<i64> = values.values().copied().filter(|steps| *steps > 0).collect();
    levels.sort_unstable();
    levels.dedup();
    let weeks = (0..count)
        .map(|week| {
            std::array::from_fn(|day| {
                let ordinal = start + week * 7 + day as i64;
                let key = day_key(Date::from_days(ordinal));
                let steps = values.get(key.as_str()).copied().unwrap_or(0);
                let level = if ordinal < first || ordinal > last {
                    -1
                } else if steps == 0 {
                    0
                } else {
                    let rank = levels.binary_search(&steps).map_or(0, |rank| rank + 1) as f64;
                    ((rank / levels.len() as f64 * 4.0).ceil() as i64).max(1)
                };
                Day { date: key, steps, level }
            })
        })
        .collect::<Vec<[Day; 7]>>();
    // Thursday names the month that owns most of a week; edge weeks stay inside the range.
    let mut months: Vec<Month> = Vec::new();
    for week in 0..count {
        let label = MONTHS[Date::from_days((start + week * 7 + 3).clamp(first, last.max(first))).month as usize - 1];
        if let Some(month) = months.last_mut().filter(|month| month.label == label) {
            month.span += 1;
        } else {
            months.push(Month { week: week as usize, label, span: 1 });
        }
    }
    Calendar { weeks, months, clipped: count < total }
}

// The regular calendar key is always ten ASCII bytes. Keep the time
// formatter's signed-year spelling for dates outside that fixed width.
fn day_key(date: Date) -> String {
    if !(0..=9999).contains(&date.year) {
        return date.to_string();
    }
    let pair = |number: u32| [b'0' + (number / 10) as u8, b'0' + (number % 10) as u8];
    let year = date.year as u32;
    let [a, b] = pair(year / 100);
    let [c, d] = pair(year % 100);
    let [m, n] = pair(date.month);
    let [p, q] = pair(date.day);
    String::from_utf8(vec![a, b, c, d, b'-', m, n, b'-', p, q]).expect("calendar key has only ASCII digits and dashes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn calendar_json(calendar: &Calendar) -> Value {
        json!({
            "weeks": calendar.weeks.iter().map(|week| week.iter().map(|day| json!({
                "date": day.date, "steps": day.steps, "level": day.level,
            })).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "months": calendar.months.iter().map(|month| json!({
                "week": month.week, "label": month.label, "span": month.span,
            })).collect::<Vec<_>>(),
            "clipped": calendar.clipped,
        })
    }

    #[test]
    fn calendar_keys_keep_the_date_formatter_spelling() {
        for year in [-10_001, -54, -1, 0, 1, 9, 99, 999, 1700, 1900, 2000, 2024, 9999, 10_000, 10_001] {
            for month in 1..=12 {
                for day in [1, 9, 10, 19, 20, 27, 28, 29, 30, 31] {
                    if let Some(date) = Date::new(year, month, day) {
                        assert_eq!(day_key(date), date.to_string());
                    }
                }
            }
        }
    }

    #[test]
    fn activity_calendar_matches_the_typescript_oracle() {
        let fixture: Value = serde_json::from_str(include_str!("../../../parity/fixtures/C.3/stats.json")).unwrap();
        let cases = fixture["calendar"].as_array().unwrap();
        assert!(cases.len() > 40);
        for case in cases {
            let zone = Zone::Fixed(case["offset"].as_i64().unwrap() as i32);
            let input = &case["input"];
            let activity: Vec<SessionStatsActivity> = serde_json::from_value(input["activity"].clone()).unwrap();
            let calendar = activity_calendar(
                zone,
                &activity,
                input["from"].as_i64().unwrap(),
                input["to"].as_i64().unwrap(),
                input["maxWeeks"].as_f64().unwrap(),
            );
            assert_eq!(calendar_json(&calendar), case["output"], "{} in {}", input["name"], case["tz"]);
        }
    }
}
