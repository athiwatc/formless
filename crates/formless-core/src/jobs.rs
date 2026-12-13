//! Scheduled jobs (SPEC §9.7): a prompt that runs later (`at`) or
//! periodically (`cron`, local time).

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike};

/// A parsed 5-field cron expression: minute hour day-of-month month
/// day-of-week (0 or 7 = Sunday). Supports `*`, numbers, `a-b`, lists
/// and `/step`, three-letter month/weekday names, plus `@hourly`,
/// `@daily`, `@weekly`, `@monthly`, `@yearly` and `@annually`.
#[derive(Debug, Clone, PartialEq)]
pub struct Cron {
    minute: Vec<bool>,
    hour: Vec<bool>,
    dom: Vec<bool>,
    month: Vec<bool>,
    dow: Vec<bool>,
    dom_any: bool,
    dow_any: bool,
}

fn field(spec: &str, min: u32, max: u32, what: &str) -> Result<Vec<bool>> {
    let names: &[&str] = match what {
        "month" => &[
            "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
        ],
        "weekday" => &["sun", "mon", "tue", "wed", "thu", "fri", "sat"],
        _ => &[],
    };
    let mut set = vec![false; max as usize + 1];
    for part in spec.split(',') {
        let value = |token: &str| -> Result<u32> {
            names
                .iter()
                .position(|name| token.eq_ignore_ascii_case(name))
                .map(|i| min + i as u32)
                .or_else(|| token.parse::<u32>().ok())
                .with_context(|| format!("bad {what}: {part}"))
        };
        let (range, step) = match part.split_once('/') {
            Some((r, s)) => (
                r,
                s.parse::<u32>()
                    .ok()
                    .filter(|s| *s > 0)
                    .with_context(|| format!("bad step in {what}: {part}"))?,
            ),
            None => (part, 1),
        };
        let (lo, hi) = if range == "*" {
            (min, max)
        } else if let Some((a, b)) = range.split_once('-') {
            (value(a)?, value(b)?)
        } else {
            let v = value(range)?;
            (v, if part.contains('/') { max } else { v })
        };
        if lo < min || hi > max || lo > hi {
            bail!("{what} out of range ({min}-{max}): {part}");
        }
        for v in (lo..=hi).step_by(step as usize) {
            set[v as usize] = true;
        }
    }
    Ok(set)
}

impl Cron {
    pub fn parse(expr: &str) -> Result<Self> {
        let expr = match expr.trim() {
            "@hourly" => "0 * * * *",
            "@daily" | "@midnight" => "0 0 * * *",
            "@weekly" => "0 0 * * 0",
            "@monthly" => "0 0 1 * *",
            "@yearly" | "@annually" => "0 0 1 1 *",
            e => e,
        };
        let f: Vec<&str> = expr.split_whitespace().collect();
        let [mi, h, dom, mo, dow] = f.as_slice() else {
            bail!("cron needs 5 fields (minute hour day month weekday): {expr}");
        };
        let mut dow_set = field(dow, 0, 7, "weekday")?;
        if dow_set[7] {
            dow_set[0] = true;
        }
        dow_set.truncate(7);
        Ok(Self {
            minute: field(mi, 0, 59, "minute")?,
            hour: field(h, 0, 23, "hour")?,
            dom: field(dom, 1, 31, "day")?,
            month: field(mo, 1, 12, "month")?,
            dow: dow_set,
            // Cronie flags depend on leading syntax, not the generated value set.
            dom_any: dom.starts_with('*'),
            dow_any: dow.starts_with('*'),
        })
    }

    fn matches_date(&self, date: &impl Datelike) -> bool {
        let day = self.dom[date.day() as usize];
        let wd = self.dow[date.weekday().num_days_from_sunday() as usize];
        // Cron rule: with both day fields restricted, either may match.
        let day_ok = match (self.dom_any, self.dow_any) {
            (false, false) => day || wd,
            _ => day && wd,
        };
        self.month[date.month() as usize] && day_ok
    }

    fn matches(&self, t: &DateTime<Local>) -> bool {
        self.minute[t.minute() as usize] && self.hour[t.hour() as usize] && self.matches_date(t)
    }

    /// The first matching local minute strictly after `after`.
    pub fn next_after(&self, after: DateTime<Local>) -> Option<DateTime<Local>> {
        let mut t = next_local_minute(&after)?;
        // Month, day, and weekday patterns repeat over a Gregorian cycle.
        // An extra UTC date covers the partial day at the start.
        const SEARCH_DAYS: usize = 146_097 + 1;
        for _ in 0..SEARCH_DAYS {
            let utc_date = t.naive_utc().date();
            let tomorrow = utc_date.succ_opt();
            // All supported UTC offsets are shorter than a day. If none of
            // these local dates can match, even a clock change cannot make
            // this UTC date contain a matching local minute.
            let possible = [utc_date.pred_opt(), Some(utc_date), tomorrow]
                .into_iter()
                .flatten()
                .any(|date| self.matches_date(&date));
            if !possible {
                let midnight = tomorrow?.and_hms_opt(0, 0, 0)?.and_utc();
                let before = (midnight - Duration::seconds(1)).with_timezone(&Local);
                t = next_local_minute(&before)?;
                continue;
            }
            while t.naive_utc().date() == utc_date {
                if self.matches(&t) {
                    return Some(t);
                }
                t = next_local_minute(&t)?;
            }
        }
        None
    }
}

// Work from absolute seconds. Rebuilding a wall-clock value would discard
// both occurrences of a repeated local minute as ambiguous.
fn next_local_minute(after: &DateTime<Local>) -> Option<DateTime<Local>> {
    let seconds = i64::from(60 - after.second());
    let candidate = Local
        .timestamp_opt(after.timestamp().checked_add(seconds)?, 0)
        .single()?;
    if candidate.second() == 0 {
        return Some(candidate);
    }
    // A historical offset change can include seconds. Look for the next
    // local minute boundary without skipping over it on the new offset.
    let mut current = Local
        .timestamp_opt(after.timestamp().checked_add(1)?, 0)
        .single()?;
    while current.second() != 0 {
        current = current.checked_add_signed(Duration::seconds(1))?;
    }
    Some(current)
}

/// When a one-shot job runs: strictly future RFC 3339/local time, or a
/// checked relative offset of at most 366 days.
pub fn parse_at(at: &str, now: DateTime<Local>) -> Result<DateTime<Local>> {
    let s = at.trim();
    let target = if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        t.with_timezone(&Local)
    } else if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M") {
        Local
            .from_local_datetime(&t)
            .single()
            .context("ambiguous or nonexistent local time")?
    } else {
        let rel = s.strip_prefix("in ").unwrap_or(s).trim();
        let (num, unit) =
            rel.split_at(rel.find(|c: char| !c.is_ascii_digit()).unwrap_or(rel.len()));
        let n: i64 = num.parse().map_err(|_| {
            anyhow!("at must be RFC 3339, \"YYYY-MM-DD HH:MM\" or like \"in 30m\": {at}")
        })?;
        let seconds_per_unit = match unit.trim() {
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hour" | "hours" => 60 * 60,
            "d" | "day" | "days" => 24 * 60 * 60,
            u => bail!("unknown time unit '{u}' in at: {at}"),
        };
        let seconds = n
            .checked_mul(seconds_per_unit)
            .filter(|seconds| *seconds <= 366 * 24 * 60 * 60)
            .context("relative job time must be at most 366 days")?;
        let delta = Duration::try_seconds(seconds).context("relative job time is out of range")?;
        now.checked_add_signed(delta)
            .context("job time is out of range")?
    };
    if target <= now {
        bail!("job time must be strictly in the future; use jobs run ID for an immediate firing");
    }
    Ok(target)
}

/// A job's first run: the next cron match, or the `at` time.
pub fn first_run(
    cron: Option<&str>,
    at: Option<&str>,
    now: DateTime<Local>,
) -> Result<DateTime<Local>> {
    match (cron, at) {
        (Some(_), Some(_)) => bail!("cron and at are mutually exclusive"),
        (Some(c), None) => next_runs(c, now, 1)?
            .into_iter()
            .next()
            .context("cron never matches"),
        (None, Some(a)) => parse_at(a, now),
        (None, None) => bail!("give cron (recurring) or at (one-shot)"),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSchedule {
    pub cron: String,
    pub assumptions: Vec<String>,
}

/// A schedule as the user wrote it: a cron expression (or `@daily`, …),
/// or plain English such as "every weekday at 9am", "every 2 hours",
/// "daily at 18:30", "every monday and friday at noon" (SPEC §9.7).
pub fn parse_schedule(schedule: &str) -> Result<ParsedSchedule> {
    let s = schedule.trim();
    let cron_error = match Cron::parse(s) {
        Ok(_) => {
            return Ok(ParsedSchedule {
                cron: s.to_string(),
                assumptions: Vec::new(),
            });
        }
        Err(error) => error,
    };
    // Natural phrases can also contain five whitespace-separated words,
    // e.g. "every weekday at 9 a.m.". Try them before reporting cron errors.
    if let Some(cron) = natural_to_cron(s) {
        return cron;
    }
    if s.starts_with('@') || s.split_whitespace().count() == 5 {
        bail!("invalid cron expression: {cron_error}");
    }
    bail!(
        "not a cron expression or a schedule like \"every weekday at 9am\", \"every 2 hours\", \"daily at 18:30\": {schedule}"
    )
}

/// Returns the cron expression to store.
pub fn to_cron(schedule: &str) -> Result<String> {
    Ok(parse_schedule(schedule)?.cron)
}

/// The next `n` run times of a cron expression after `now`.
pub fn next_runs(cron: &str, now: DateTime<Local>, n: usize) -> Result<Vec<DateTime<Local>>> {
    let c = Cron::parse(cron)?;
    let mut out = Vec::new();
    let mut t = now;
    while out.len() < n {
        match c.next_after(t) {
            Some(next) => {
                out.push(next);
                t = next;
            }
            None if out.is_empty() => bail!("cron never matches"),
            None => break,
        }
    }
    Ok(out)
}

const DAYS: [(&str, u32); 7] = [
    ("sunday", 0),
    ("monday", 1),
    ("tuesday", 2),
    ("wednesday", 3),
    ("thursday", 4),
    ("friday", 5),
    ("saturday", 6),
];
const MORNING: (u32, u32) = (9, 0);

/// "9am", "9:30 p.m.", "18:30", "morning", "evening", "noon", "midnight" → (hour, minute).
fn parse_time(t: &str) -> Option<(u32, u32)> {
    let t = t.trim().replace(' ', "").to_ascii_lowercase();
    match t.as_str() {
        "morning" => return Some(MORNING),
        "evening" => return Some((18, 0)),
        "night" | "midnight" => return Some((0, 0)),
        "noon" | "midday" => return Some((12, 0)),
        _ => {}
    }
    let (body, pm) = if let Some(b) = ["p.m.", "p.m", "pm.", "pm"]
        .into_iter()
        .find_map(|suffix| t.strip_suffix(suffix))
    {
        (b, Some(true))
    } else if let Some(b) = ["a.m.", "a.m", "am.", "am"]
        .into_iter()
        .find_map(|suffix| t.strip_suffix(suffix))
    {
        (b, Some(false))
    } else {
        (t.as_str(), None)
    };
    let (h, m) = match body.split_once(':') {
        Some((h, m)) => (h.parse::<u32>().ok()?, m.parse::<u32>().ok()?),
        None => (body.parse::<u32>().ok()?, 0),
    };
    let h = match pm {
        Some(true) if h < 12 => h + 12,
        Some(false) if h == 12 => 0,
        Some(_) if h > 12 => return None,
        _ => h,
    };
    (h < 24 && m < 60).then_some((h, m))
}

fn resolve_schedule_time(
    daypart: Option<&str>,
    time_text: Option<&str>,
) -> Result<(u32, u32, Option<String>)> {
    let time = time_text
        .map(|text| parse_time(text).ok_or_else(|| anyhow!("time: invalid clock time '{text}'")))
        .transpose()?;
    match (daypart, time_text, time) {
        (Some(head), Some(suffix), Some(_))
            if matches!(suffix, "morning" | "evening" | "night") && head != suffix =>
        {
            bail!("time: conflicting dayparts '{head}' and '{suffix}'")
        }
        (_, Some(suffix), Some((hour, minute)))
            if matches!(suffix, "morning" | "evening" | "night") =>
        {
            Ok((
                hour,
                minute,
                Some(format!("{suffix} means {hour:02}:{minute:02}")),
            ))
        }
        (_, Some(_), Some((hour, minute))) => Ok((hour, minute, None)),
        (Some(part), None, None) => {
            let (hour, minute) =
                parse_time(part).ok_or_else(|| anyhow!("time: invalid daypart '{part}'"))?;
            Ok((
                hour,
                minute,
                Some(format!("{part} means {hour:02}:{minute:02}")),
            ))
        }
        (None, None, None) => Ok((0, 0, Some("no time specified; using 00:00".to_string()))),
        _ => unreachable!("parsed schedule time must match its source text"),
    }
}

fn natural_to_cron(s: &str) -> Option<Result<ParsedSchedule>> {
    let lower = s.to_lowercase();
    let lower = lower.trim().trim_end_matches('.');
    if !looks_like_natural_schedule(lower) {
        return None;
    }
    let (head, time_text) = match lower.rsplit_once(" at ") {
        Some((h, t)) => (h.trim(), Some(t.trim())),
        None => (lower, None),
    };
    let mut head = head.strip_prefix("every ").unwrap_or(head).trim();
    let daypart = ["morning", "evening", "night"].into_iter().find(|part| {
        head == *part
            || head
                .strip_suffix(&format!(" {part}"))
                .is_some_and(|prefix| !prefix.is_empty())
    });
    if let Some(part) = daypart {
        head = head.strip_suffix(part).unwrap_or(head).trim_end();
    }
    let (h, m, time_assumption) = match resolve_schedule_time(daypart, time_text) {
        Ok(time) => time,
        Err(error) => return Some(Err(error)),
    };
    if head == "week on" {
        return Some(Err(anyhow!("day: specify a weekday after 'week on'")));
    }
    if head.is_empty() && daypart.is_some() {
        return Some(Ok(ParsedSchedule {
            cron: format!("{m} {h} * * *"),
            assumptions: time_assumption.into_iter().collect(),
        }));
    }
    // Interval schedules: "every 15 minutes", "every 2 hours", "hourly".
    let words: Vec<&str> = head.split_whitespace().collect();
    let interval = |n: u32, unit: &str| -> Result<ParsedSchedule> {
        let mut assumptions = Vec::new();
        let interval = unit.trim_end_matches('s');
        match interval {
            "minute" | "min" => {
                if n == 0 || n > 60 {
                    bail!("interval: minute intervals must be between 1 and 60; got {n}");
                }
                if time_text.is_some() || daypart.is_some() {
                    bail!("interval: minute intervals cannot be combined with a clock time");
                }
                if 60 % n != 0 {
                    bail!("interval: every {n} minutes produces uneven cron gaps. Choose an interval that divides 60 minutes evenly or enter an explicit cron expression.");
                }
                let cron = if n == 60 {
                    assumptions.push("60 minutes means hourly at minute 0".to_string());
                    "0 * * * *".to_string()
                } else if n == 1 {
                    "* * * * *".to_string()
                } else {
                    assumptions.push(format!(
                        "every {n} minutes restarts at minute 0 of each hour"
                    ));
                    format!("*/{n} * * * *")
                };
                Ok(ParsedSchedule { cron, assumptions })
            }
            "hour" => {
                if n == 0 || n > 24 {
                    bail!("interval: hour intervals must be between 1 and 24; got {n}");
                }
                if n == 24 {
                    let cron = if time_text.is_some() || daypart.is_some() {
                        assumptions.push("24 hours means daily".to_string());
                        assumptions.extend(time_assumption.clone());
                        format!("{m} {h} * * *")
                    } else {
                        assumptions.push("24 hours means daily at 00:00".to_string());
                        "0 0 * * *".to_string()
                    };
                    return Ok(ParsedSchedule { cron, assumptions });
                }
                if time_text.is_some() || daypart.is_some() {
                    bail!("interval: hour intervals shorter than 24 hours cannot be combined with a clock time");
                }
                if 24 % n != 0 {
                    bail!("interval: every {n} hours produces uneven cron gaps. Choose an interval that divides 24 hours evenly or enter an explicit cron expression.");
                }
                let cron = if n == 1 {
                    assumptions.push("hourly means minute 0 of every hour".to_string());
                    "0 * * * *".to_string()
                } else {
                    assumptions.push(format!("every {n} hours is anchored at 00:00"));
                    format!("0 */{n} * * *")
                };
                Ok(ParsedSchedule { cron, assumptions })
            }
            "day" => {
                if n != 1 {
                    bail!("interval: every {n} days is not a fixed local cron interval because month lengths vary; choose every day or enter an explicit cron expression");
                }
                let mut assumptions = time_assumption.clone().into_iter().collect::<Vec<_>>();
                Ok(ParsedSchedule {
                    cron: format!("{m} {h} * * *"),
                    assumptions: std::mem::take(&mut assumptions),
                })
            }
            "week" => {
                if n != 1 {
                    bail!("interval: every {n} weeks needs an anchor date and cannot be represented by a local cron expression");
                }
                let mut assumptions = vec!["one week defaults to Monday".to_string()];
                assumptions.extend(time_assumption.clone());
                Ok(ParsedSchedule {
                    cron: format!("{m} {h} * * 1"),
                    assumptions,
                })
            }
            "month" => {
                if n != 1 {
                    bail!("interval: every {n} months is not supported; choose monthly or enter an explicit cron expression");
                }
                let mut assumptions = vec!["one month defaults to day 1".to_string()];
                assumptions.extend(time_assumption.clone());
                Ok(ParsedSchedule {
                    cron: format!("{m} {h} 1 * *"),
                    assumptions,
                })
            }
            _ => bail!("interval: unsupported interval unit '{unit}'"),
        }
    };

    match words.as_slice() {
        ["hourly"] | ["hour"] => return Some(interval(1, "hour")),
        ["minute"] => return Some(interval(1, "minute")),
        [n, unit] if n.parse::<u32>().is_ok() => {
            return Some(interval(n.parse().unwrap_or_default(), unit));
        }
        ["daily"] | ["day"] => {
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} * * *"),
                assumptions: time_assumption.into_iter().collect(),
            }));
        }
        ["week"] | ["weekly"] => {
            let mut assumptions = vec!["weekly defaults to Monday".to_string()];
            assumptions.extend(time_assumption);
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} * * 1"),
                assumptions,
            }));
        }
        ["month"] | ["monthly"] => {
            let mut assumptions = vec!["monthly defaults to day 1".to_string()];
            assumptions.extend(time_assumption);
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} 1 * *"),
                assumptions,
            }));
        }
        ["year"] | ["yearly"] | ["annually"] => {
            let mut assumptions = vec!["yearly defaults to January 1".to_string()];
            assumptions.extend(time_assumption);
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} 1 1 *"),
                assumptions,
            }));
        }
        _ => {}
    }

    match head {
        "weekday" | "weekdays" => {
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} * * 1-5"),
                assumptions: time_assumption.into_iter().collect(),
            }));
        }
        "weekend" | "weekends" => {
            return Some(Ok(ParsedSchedule {
                cron: format!("{m} {h} * * 0,6"),
                assumptions: time_assumption.into_iter().collect(),
            }));
        }
        _ => {}
    }

    let day_expression = match parse_days(head) {
        Ok(days) if !days.is_empty() => cron_days(&days),
        Ok(_) => return Some(Err(anyhow!("day: specify at least one weekday"))),
        Err(error) => return Some(Err(error)),
    };
    let assumptions = time_assumption.into_iter().collect::<Vec<_>>();
    Some(Ok(ParsedSchedule {
        cron: format!("{m} {h} * * {day_expression}"),
        assumptions,
    }))
}

fn looks_like_natural_schedule(schedule: &str) -> bool {
    let first = schedule
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .trim_end_matches(',');
    let words: Vec<_> = schedule.split_whitespace().collect();
    // The original grammar accepts both "on Monday" and compact day lists
    // such as "Mon,Fri" even without an explicit clock time.
    let day_start = if first == "on" {
        words.get(1).copied().unwrap_or_default()
    } else {
        first
    };
    let interval = matches!(
        words.as_slice(),
        [n, unit]
            if n.parse::<u32>().is_ok()
                && matches!(
                    unit.trim_end_matches('s'),
                    "minute" | "min" | "hour" | "day" | "week" | "month"
                )
    );
    schedule.starts_with("every ")
        || interval
        || schedule.contains(" at ")
        || matches!(
            first,
            "daily"
                | "day"
                | "weekly"
                | "week"
                | "monthly"
                | "month"
                | "yearly"
                | "year"
                | "annually"
                | "hourly"
                | "hour"
                | "minute"
                | "morning"
                | "evening"
                | "night"
                | "weekday"
                | "weekdays"
                | "weekend"
                | "weekends"
        )
        || day_start
            .split([',', '-'])
            .next()
            .and_then(parse_day)
            .is_some()
}

fn parse_day(token: &str) -> Option<u32> {
    let token = token.trim().to_ascii_lowercase();
    let token = token.trim_end_matches('s');
    if token.len() < 3 {
        return None;
    }
    DAYS.iter()
        .find(|(name, _)| name.starts_with(token))
        .map(|(_, day)| *day)
}

fn parse_days(schedule: &str) -> Result<Vec<u32>> {
    let schedule = schedule.strip_prefix("week on ").unwrap_or(schedule).trim();
    let mut days = Vec::new();
    let normalized = schedule.replace(" and ", ",");
    for segment in normalized.split(',') {
        let segment = segment.trim();
        if let Some((start, end)) = segment
            .split_once(" to ")
            .or_else(|| segment.split_once(" through "))
            .or_else(|| segment.split_once('-'))
        {
            let start =
                parse_day(start).ok_or_else(|| anyhow!("day: invalid range start '{start}'"))?;
            let end = parse_day(end).ok_or_else(|| anyhow!("day: invalid range end '{end}'"))?;
            if start <= end {
                days.extend(start..=end);
            } else {
                days.extend(start..=6);
                days.extend(0..=end);
            }
        } else {
            for token in segment.split_whitespace().filter(|w| *w != "on") {
                let day = parse_day(token)
                    .ok_or_else(|| anyhow!("day: unrecognized weekday '{token}'"))?;
                days.push(day);
            }
        }
    }
    days.sort_unstable();
    days.dedup();
    Ok(days)
}

fn cron_days(days: &[u32]) -> String {
    if days.len() > 1 && days.windows(2).all(|pair| pair[1] == pair[0] + 1) {
        format!("{}-{}", days[0], days[days.len() - 1])
    } else {
        days.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// How many occurrences of `cron` fell after `due` and up to `now`
/// besides the one being run now (capped): firings missed while the
/// daemon was down or the machine slept.
pub fn missed_since(cron: &str, due: DateTime<Local>, now: DateTime<Local>) -> usize {
    let Ok(c) = Cron::parse(cron) else {
        return 0;
    };
    let mut n = 0;
    let mut t = due;
    while let Some(next) = c.next_after(t) {
        if next > now || n >= 10_000 {
            break;
        }
        n += 1;
        t = next;
    }
    n
}

/// Deliver a finished firing's answer (SPEC §9.7): a desktop
/// notification, an appended file, and/or a webhook POST. Returns one
/// line per target saying how it went.
pub async fn deliver(
    target: &serde_json::Value,
    http: &reqwest::Client,
    job: &formless_protocol::JobInfo,
    status: &str,
    answer: &str,
) -> Vec<String> {
    let mut out = Vec::new();
    let title = format!("Job {}: {status}", job.id);
    if target["notify"] == true {
        let body: String = answer.chars().take(200).collect();
        let result =
            tokio::task::spawn_blocking(move || formless_runtime::desktop_notify(&title, &body))
                .await;
        out.push(match result {
            Ok(Ok(())) => "notified".into(),
            Ok(Err(error)) => format!("notify failed: {error}"),
            Err(error) => format!("notify failed: {error}"),
        });
    }
    if let Some(path) = target["file"].as_str() {
        let entry = format!(
            "\n## {} — {} ({status})\n\n{}\n",
            Local::now().format("%Y-%m-%d %H:%M"),
            job.prompt,
            answer.trim()
        );
        let wrote = (|| -> std::io::Result<()> {
            use std::io::Write;
            if let Some(dir) = std::path::Path::new(path).parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)?
                .write_all(entry.as_bytes())
        })();
        out.push(match wrote {
            Ok(()) => format!("appended to {path}"),
            Err(e) => format!("writing {path} failed: {e}"),
        });
    }
    if let Some(url) = target["webhook"].as_str() {
        let body = serde_json::json!({
            "job_id": job.id, "prompt": job.prompt, "status": status,
            "answer": answer, "session_id": job.session_id,
        });
        let sent = http
            .post(url)
            .json(&body)
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await;
        out.push(match sent {
            Ok(r) if r.status().is_success() => format!("posted to {url}"),
            Ok(r) => format!("webhook {url} answered {}", r.status()),
            Err(e) => format!("webhook {url} failed: {e}"),
        });
    }
    out
}

#[cfg(test)]
mod schedule_tests {
    use super::*;

    #[test]
    fn leading_wildcard_steps_constrain_day_field_matches() {
        let monday = Local.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap();
        let tuesday = Local.with_ymd_and_hms(2026, 1, 6, 9, 0, 0).unwrap();
        let cron = Cron::parse("0 9 */1 * 1").unwrap();
        assert!(cron.matches(&monday));
        assert!(
            !cron.matches(&tuesday),
            "wildcard-step DOM must still require Monday"
        );
    }

    #[test]
    fn day_field_flags_follow_leading_syntax_not_value_coverage() {
        for (expr, day, expected) in [
            ("0 9 */2 * 1", 5, true),
            ("0 9 */2 * 1", 12, false),
            ("0 9 */2 * 1", 19, true),
            ("0 9 15 * */1", 5, false),
            ("0 9 15 * */1", 15, true),
            ("0 9 15 * 1", 5, true),
            ("0 9 15 * 1", 15, true),
            ("0 9 15 * 1", 6, false),
            ("0 9 1-31 * 1", 6, true),
            ("0 9 15 * 0-7", 6, true),
            ("0 9 */2,2 * 1", 2, false),
            ("0 9 2,*/2 * 1", 2, true),
            ("0 9 */2,2 * 1", 12, false),
            ("0 9 2,*/2 * 1", 12, true),
            ("0 9 *,1 * 1", 6, false),
            ("0 9 1,* * 1", 6, true),
            ("0 9 15 * *,1", 6, false),
            ("0 9 15 * 1,*", 6, true),
            ("0 9 15 * */2,MON", 5, false),
            ("0 9 15 * MON,*/2", 5, true),
            ("0 9 */2 * */2", 1, true),
            ("0 9 */2 * */2", 5, false),
            ("0 9 */2 * */2", 6, false),
            ("0 9 * * 7", 4, true),
            ("0 9 * * 0", 4, true),
            ("0 9 */1 * MON", 5, true),
            ("0 9 */1 * MON", 6, false),
        ] {
            let at = Local.with_ymd_and_hms(2026, 1, day, 9, 0, 0).unwrap();
            assert_eq!(
                Cron::parse(expr).unwrap().matches(&at),
                expected,
                "{expr}, January {day}"
            );
        }
        for day in 1..=31 {
            let at = Local.with_ymd_and_hms(2026, 1, day, 9, 0, 0).unwrap();
            for (bare, step) in [
                ("0 9 * * 1", "0 9 */1 * 1"),
                ("0 9 15 * *", "0 9 15 * */1"),
                ("0 9 * * *", "0 9 */1 * */1"),
            ] {
                assert_eq!(
                    Cron::parse(bare).unwrap().matches(&at),
                    Cron::parse(step).unwrap().matches(&at)
                );
            }
        }
    }

    #[test]
    fn wildcard_step_first_run_and_previews_agree_without_rewriting_expression() {
        let now = Local.with_ymd_and_hms(2026, 1, 4, 8, 0, 0).unwrap();
        let expr = "0 9 */1 * 1";
        assert_eq!(to_cron(expr).unwrap(), expr);
        let runs = next_runs(expr, now, 3).unwrap();
        assert_eq!(
            runs.iter().map(|at| at.day()).collect::<Vec<_>>(),
            [5, 12, 19]
        );
        let mut previous = now;
        for expected in runs {
            assert_eq!(first_run(Some(expr), None, previous).unwrap(), expected);
            previous = expected;
        }
        let runs = next_runs("0 9 */2 * 1", now, 2).unwrap();
        assert_eq!(runs.iter().map(|at| at.day()).collect::<Vec<_>>(), [5, 19]);
    }

    #[test]
    fn schedule_preview_first_run_matches_for_generated_times_around_boundaries() {
        for (year, month, day) in [(2026, 1, 5), (2026, 3, 1), (2026, 11, 1), (2028, 2, 29)] {
            for hour in [6, 10, 14, 18] {
                for minute in [0, 17, 41] {
                    let Some(target) = Local
                        .with_ymd_and_hms(year, month, day, hour, minute, 0)
                        .single()
                    else {
                        continue;
                    };
                    let weekday = target.weekday().num_days_from_sunday();
                    let crons = [
                        "* * * * *".to_string(),
                        format!("{minute} {hour} * * *"),
                        format!("{minute} {hour} * * {weekday}"),
                        format!("{minute} {hour} {day} {month} *"),
                        "@daily".to_string(),
                    ];
                    for cron in crons {
                        for delta in [-1, 0, 1] {
                            let now = target + Duration::seconds(delta);
                            let preview = next_runs(&cron, now, 3).unwrap();
                            let stored_next_run = first_run(Some(&cron), None, now).unwrap();
                            assert_eq!(preview.first(), Some(&stored_next_run), "{cron} at {now}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn never_matching_schedules_and_conflicting_inputs_are_errors() {
        let now = Local.with_ymd_and_hms(2026, 1, 4, 8, 0, 0).unwrap();
        let never = "0 0 31 2 *";
        assert_eq!(
            first_run(Some(never), None, now).unwrap_err().to_string(),
            "cron never matches"
        );
        assert_eq!(
            next_runs(never, now, 3).unwrap_err().to_string(),
            "cron never matches"
        );
        assert_eq!(
            first_run(Some("* * * * *"), Some("in 30m"), now)
                .unwrap_err()
                .to_string(),
            "cron and at are mutually exclusive"
        );
    }

    #[test]
    fn plain_english_schedules_become_cron() {
        for (text, cron) in [
            ("every weekday at 9am", "0 9 * * 1-5"),
            ("Every 2 hours", "0 */2 * * *"),
            ("every 15 minutes", "*/15 * * * *"),
            ("daily at 18:30", "30 18 * * *"),
            ("hourly", "0 * * * *"),
            ("every monday and friday at noon", "0 12 * * 1,5"),
            ("every weekend at 8:15 pm", "15 20 * * 0,6"),
            ("0 3 * * *", "0 3 * * *"),
            ("@daily", "@daily"),
        ] {
            assert_eq!(to_cron(text).unwrap(), cron, "{text}");
        }
        assert!(to_cron("whenever you feel like it").is_err());
        assert!(to_cron("every day at 25:00").is_err());
    }

    #[test]
    fn natural_minute_and_hour_intervals_have_uniform_gaps_across_clock_boundaries() {
        let now = Local.with_ymd_and_hms(2026, 1, 14, 23, 35, 0).unwrap();
        for (cycle, unit, multiplier) in [(60, "minutes", 1), (24, "hours", 60)] {
            for n in 1..cycle {
                let text = format!("every {n} {unit}");
                let cron = to_cron(&text);
                if cycle % n == 0 {
                    let runs = next_runs(&cron.unwrap(), now, 6).unwrap();
                    assert_eq!(runs.len(), 6, "{text}");
                    assert!(
                        runs.windows(2)
                            .all(|pair| (pair[1] - pair[0]).num_minutes() == n * multiplier),
                        "{text}: {runs:?}"
                    );
                } else {
                    let message = cron.unwrap_err().to_string();
                    assert!(message.contains("uneven cron gaps"), "{text}: {message}");
                    assert!(message.contains(&format!("{cycle} {unit}")), "{message}");
                }
            }
        }
        assert_eq!(to_cron("*/45 * * * *").unwrap(), "*/45 * * * *");
        assert_eq!(to_cron("0 */7 * * *").unwrap(), "0 */7 * * *");
    }

    #[test]
    fn next_runs_and_missed_firings() {
        let now = Local.with_ymd_and_hms(2026, 10, 29, 8, 0, 0).unwrap();
        let next = next_runs("0 9 * * 1-5", now, 3).unwrap();
        assert_eq!(next.len(), 3);
        assert_eq!(next[0].format("%a %H:%M").to_string(), "Thu 09:00");
        assert_eq!(next[2].format("%a %H:%M").to_string(), "Mon 09:00");
        let due = Local.with_ymd_and_hms(2026, 10, 29, 3, 0, 0).unwrap();
        assert_eq!(missed_since("0 * * * *", due, now), 5);
    }
}

#[cfg(test)]
#[path = "job_input_tests.rs"]
mod input_schedule_tests;
