//! `ask`: turn a plain-English request into a search query, with fixed rules (no model).
//! "the email from Alice Smith about the invoice 3 days ago"
//!   -> fts `from:"Alice Smith" invoice`, date in [3 days ago 00:00, 2 days ago 00:00).
//! Recurring filters: weekdays ("every Monday") and hours of the day ("at 10 pm" = 22:00-22:59),
//! in this Mac's local time zone.
//! Dates: YYYY-MM-DD, relative phrases, and month names ("in March", "March 3", "3 March 2025").
//! A month name is a date only after a date word (in, on, during, since, after, before, last) or
//! next to a day or year number; a bare "march" or "may" stays a keyword.

use crate::db::Query;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};

const WEEKDAYS: [&str; 7] = ["sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday"];

/// "monday" / "mondays" -> 1.
fn weekday(s: &str) -> Option<u8> {
    let s = s.strip_suffix('s').filter(|t| t.ends_with("day")).unwrap_or(s);
    WEEKDAYS.iter().position(|d| *d == s).map(|i| i as u8)
}

/// Clock time at `low[i]`: "10pm", "10 pm", "10:30pm", "22:00", "noon", "midnight", or with `bare`
/// a plain hour ("at 10" = 10:00, 24-hour). Returns (hour 0-23, had am/pm or colon, words used).
fn clock(low: &[String], i: usize, bare: bool) -> Option<(u8, bool, usize)> {
    let w = low.get(i)?.as_str();
    let ampm = |m: &str, h: u32| match m {
        "am" | "a.m" if (1..=12).contains(&h) => Some(h % 12),
        "pm" | "p.m" if (1..=12).contains(&h) => Some(h % 12 + 12),
        _ => None,
    };
    let hour = |s: &str| -> Option<u32> {
        let h = s.split(':').next()?;
        let h: u32 = h.parse().ok().or_else(|| number(h).map(|n| n as u32))?;
        let mins_ok = s.split(':').nth(1).is_none_or(|m| m.len() == 2 && m.parse::<u32>().is_ok_and(|m| m < 60));
        (h < 24 && mins_ok).then_some(h)
    };
    let out = match w {
        "noon" => (12, true, 1),
        "midnight" => (0, true, 1),
        _ => {
            let split = w.find(|c: char| c.is_ascii_alphabetic() && !w.starts_with(|c: char| c.is_ascii_alphabetic()));
            if let Some(k) = split {
                (ampm(&w[k..], hour(&w[..k])?)?, true, 1) // "10pm", "10:30pm"
            } else if let Some(h) = low.get(i + 1).and_then(|m| ampm(m, hour(w)?)) {
                (h, true, 2) // "10 pm"
            } else if w.contains(':') {
                (hour(w)?, true, 1) // "22:00"
            } else if bare {
                (hour(w)?, false, 1) // "at 10"
            } else {
                return None;
            }
        }
    };
    Some((out.0 as u8, out.1, out.2))
}

/// Filler words with no search meaning. Words in NAME_END are dropped too (see `parse`).
const STOP: &[&str] = &[
    "a", "all", "an", "any", "anything", "are", "did", "during", "email", "emails", "everything", "find", "for", "get", "i",
    "is", "look", "looking", "mail", "mails", "me", "mention", "mentions", "message", "messages", "my", "o'clock",
    "of", "please", "said", "show", "some", "something", "stuff", "the", "there", "was", "were", "what", "where",
    "who", "wrote",
];
/// Words that end a sender/recipient name.
const NAME_END: &[&str] = &[
    "about", "regarding", "re", "with", "containing", "mentioning", "that", "which", "sent", "received", "on", "in",
    "since", "before", "after", "today", "yesterday", "last", "past", "this", "ago", "and", "to", "from", "by",
    "at", "between", "every", "sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday",
];

fn number(s: &str) -> Option<i64> {
    const WORDS: [&str; 12] = ["one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve"];
    s.parse().ok().or_else(|| WORDS.iter().position(|w| *w == s).map(|i| i as i64 + 1))
}

const MONTHS: [&str; 12] =
    ["january", "february", "march", "april", "may", "june", "july", "august", "september", "october", "november", "december"];

/// "march", "mar", "mar.", "sept" -> 3 / 9. Only full names or 3-letter forms (plus "sept").
fn month(s: &str) -> Option<u32> {
    let s = s.trim_end_matches('.');
    let ok = |m: &str| m == s || ((s.len() == 3 || s == "sept") && m.starts_with(s));
    MONTHS.iter().position(|m| ok(m)).map(|i| i as u32 + 1)
}

/// "3", "03", "3rd", "21st" -> day of month.
fn day_num(s: &str) -> Option<u32> {
    let s = ["st", "nd", "rd", "th"].iter().find_map(|x| s.strip_suffix(x)).unwrap_or(s);
    s.parse().ok().filter(|d| (1..=31).contains(d))
}

fn year_num(s: &str) -> Option<i32> {
    (s.len() == 4).then(|| s.parse().ok()).flatten().filter(|y| (1970..=2100).contains(y))
}

/// A month-name date at `low[i]`, with an optional leading date word:
/// [in|on|during|since|after|before|last] (MONTH [DAY] [YEAR] | DAY MONTH [YEAR] | YEAR).
/// Returns (date word, first day, day after the span, words used). Without a year, the most
/// recent span that has started (with "last": that ended before this month or today).
fn month_phrase(low: &[String], i: usize, today: NaiveDate) -> Option<(Option<&'static str>, NaiveDate, NaiveDate, usize)> {
    const PREPS: [&str; 7] = ["in", "on", "during", "since", "after", "before", "last"];
    let prep = PREPS.iter().find(|p| **p == low[i]).copied();
    let j = i + usize::from(prep.is_some());
    let at = |k: usize| low.get(k).map(String::as_str);
    let (m, d, y, end) = if let Some(m) = at(j).and_then(month) {
        let d = at(j + 1).and_then(day_num);
        let k = j + 1 + usize::from(d.is_some());
        let y = at(k).and_then(year_num);
        (m, d, y, k + usize::from(y.is_some()))
    } else if let (Some(d), Some(m)) = (at(j).and_then(day_num), at(j + 1).and_then(month)) {
        let y = at(j + 2).and_then(year_num);
        (m, Some(d), y, j + 2 + usize::from(y.is_some()))
    } else if let (Some(p), Some(y)) = (prep.filter(|p| *p != "last"), at(j).and_then(year_num)) {
        // "in 2025", "since 2024": a whole year, only after a date word.
        return Some((Some(p), NaiveDate::from_ymd_opt(y, 1, 1)?, NaiveDate::from_ymd_opt(y + 1, 1, 1)?, j + 1 - i));
    } else {
        return None;
    };
    if prep.is_none() && d.is_none() && y.is_none() {
        return None; // a bare month name stays a keyword ("invoice march")
    }
    let span = |y: i32| -> Option<(NaiveDate, NaiveDate)> {
        match d {
            Some(d) => NaiveDate::from_ymd_opt(y, m, d).map(|s| (s, s + Duration::days(1))),
            None => {
                let s = NaiveDate::from_ymd_opt(y, m, 1)?;
                let e = if m == 12 { NaiveDate::from_ymd_opt(y + 1, 1, 1)? } else { NaiveDate::from_ymd_opt(y, m + 1, 1)? };
                Some((s, e))
            }
        }
    };
    let (start, end_date) = match y {
        Some(y) => span(y)?,
        None => {
            let this_month = today.with_day(1)?;
            let too_new = |s: NaiveDate, e: NaiveDate| match prep {
                Some("last") if d.is_none() => e > this_month, // "last November" in November = a year ago
                Some("last") => s >= today,
                _ => s > today,
            };
            // Feb 29 and similar: step back until the date exists and is not in the future.
            (0..8).filter_map(|back| span(today.year() - back)).find(|&(s, e)| !too_new(s, e))?
        }
    };
    Some((prep, start, end_date, end - i))
}

fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()
}

/// Split into words; a "quoted phrase" stays one token (with its quotes).
fn tokens(prompt: &str) -> Vec<String> {
    let mut out = vec![];
    for (i, part) in prompt.split('"').enumerate() {
        if i % 2 == 1 {
            if !part.trim().is_empty() {
                out.push(format!("\"{}\"", part.trim()));
            }
        } else {
            out.extend(part.split_whitespace().map(|w| w.trim_matches(|c: char| ",.;!?".contains(c)).to_string()));
        }
    }
    out.retain(|t| !t.is_empty());
    out
}

/// FTS term for a sender/recipient name: one bare word or address as-is, several words as a phrase.
fn name_term(col: &str, words: &[String]) -> String {
    let words: Vec<&str> = words.iter().map(|w| w.trim_end_matches("'s").trim_matches('"')).collect();
    match words.as_slice() {
        [one] => format!("{col}:{one}"),
        many => format!("{col}:\"{}\"", many.join(" ")),
    }
}

/// Fill `base` (limit, sort, field from config) with the words and date/time filters of `prompt`.
pub fn parse(prompt: &str, now: DateTime<Local>, mut base: Query) -> Result<Query> {
    let day = |d: NaiveDate| {
        Local.from_local_datetime(&d.and_time(chrono::NaiveTime::MIN)).earliest()
            .map(|date| date.timestamp()).with_context(|| format!("no local midnight for {d}"))
    };
    let today = now.date_naive();
    let days_before = |count: i64, unit: i64| {
        count.checked_mul(unit).and_then(Duration::try_days)
            .and_then(|span| today.checked_sub_signed(span))
            .context("relative date is out of range")
    };
    let seconds_before = |count: i64, unit: i64| {
        count.checked_mul(unit).and_then(Duration::try_seconds)
            .and_then(|span| now.checked_sub_signed(span))
            .map(|date| date.timestamp()).context("relative date is out of range")
    };
    let toks = tokens(prompt);
    let low: Vec<String> = toks.iter().map(|t| t.to_lowercase()).collect();
    let (mut since, mut until) = (None, None);
    let (mut wday, mut hours): (Option<u8>, Option<(u8, u8)>) = (None, None);
    let mut newest: Option<usize> = None;
    let part_of_day = |s: &str| match s {
        "morning" | "mornings" => Some((5, 12)),
        "afternoon" | "afternoons" => Some((12, 17)),
        "evening" | "evenings" => Some((17, 22)),
        _ => None,
    };
    let mut terms: Vec<String> = vec![];
    let mut i = 0;
    while i < toks.len() {
        let w = low[i].as_str();
        let next = low.get(i + 1).map(String::as_str);
        let next2 = low.get(i + 2).map(String::as_str);
        if w == "in" && next == Some("mailbox") {
            let name = toks.get(i + 2).context("expected a name after in mailbox")?;
            base.mailbox = Some(name.trim_matches('"').to_string());
            i += 3;
            continue;
        }
        // Sub-day units count back from now; day units use calendar days.
        let unit_secs = |u: Option<&str>| match u {
            Some("minute" | "minutes" | "min" | "mins") => Some(60),
            Some("hour" | "hours" | "hr" | "hrs") => Some(3600),
            _ => None,
        };
        let unit_days = |u: Option<&str>| match u {
            Some("day" | "days") => Some(1),
            Some("week" | "weeks") => Some(7),
            Some("month" | "months") => Some(30),
            _ => None,
        };
        // "an hour ago", "a day ago": the article stands for 1.
        let count = |n: &str| number(n).or(matches!(n, "a" | "an").then_some(1));
        // "last email", "latest 3 messages", "most recent email": the newest N, newest first.
        let mail_word = |k: usize| matches!(low.get(k).map(String::as_str), Some("email" | "emails" | "message" | "messages" | "mail" | "mails" | "one"));
        let (k, first) = if w == "most" && next == Some("recent") { (i + 2, true) } else { (i + 1, matches!(w, "last" | "latest" | "newest")) };
        if first {
            // "latest 3 messages" (count + mail word), else "last email" / "newest one" (count 1).
            let noun_at = |start: usize| {
                let noun = match low.get(start).map(String::as_str) {
                    Some("sent" | "received") => start + 1,
                    _ => start,
                };
                mail_word(noun).then_some(noun)
            };
            let counted = low.get(k).and_then(|t| number(t)).filter(|n| *n > 0)
                .and_then(|n| noun_at(k + 1).map(|noun| (n as usize, noun)));
            if let Some((n, noun)) = counted.or_else(|| noun_at(k).map(|noun| (1, noun))) {
                newest = Some(n);
                i = noun + 1;
                continue;
            }
        }
        // Month-name dates: "in March", "March 3", "since Jan 2025", "in 2025".
        if let Some((prep, s, e, used)) = month_phrase(&low, i, today) {
            match prep {
                Some("since") => since = Some(day(s)?),
                Some("after") => since = Some(day(e)?),
                Some("before") => until = Some(day(s)?),
                _ => (since, until) = (Some(day(s)?), Some(day(e)?)),
            }
            i += used;
            continue;
        }
        // Recurring filters: weekday and hour of day.
        let recurring = if let Some(d) = weekday(w) {
            wday = Some(d); // "Monday", "Mondays", "every Monday", "on Mondays"
            1
        } else if let Some(span) = part_of_day(w) {
            hours = Some(span);
            1
        } else if let (Some("this"), Some(span)) = (Some(w), next.and_then(part_of_day)) {
            since = Some(day(today)?); // "this morning"
            hours = Some(span);
            2
        } else if w == "at" && let Some((h, _, u)) = clock(&low, i + 1, true) {
            hours = Some((h, h + 1));
            1 + u
        } else if w == "between"
            && let Some((a, a_ex, ua)) = clock(&low, i + 1, true)
            && low.get(i + 1 + ua).map(String::as_str) == Some("and")
            && let Some((b, b_ex, ub)) = clock(&low, i + 2 + ua, true)
        {
            // "between 9 and 11 pm": the pm of the end applies to a bare start.
            let a = if !a_ex && b_ex && b >= 12 && a < 12 && a + 12 <= b { a + 12 } else { a };
            let b = if b == 0 { 24 } else { b };
            if a < b {
                hours = Some((a, b));
            }
            2 + ua + ub
        } else if let Some((h, true, u)) = clock(&low, i, false) {
            hours = Some((h, h + 1)); // "10pm" without "at"
            u
        } else {
            0
        };
        if recurring > 0 {
            i += recurring;
            continue;
        }
        // Time phrases. Each sets since/until and skips the words it used.
        let used = match (w, next, next2) {
            // "2 hours ago", "an hour ago", "last hour", "past 30 minutes": since that moment.
            (n, u, Some("ago")) if count(n).is_some() && unit_secs(u).is_some() => {
                since = Some(seconds_before(count(n).unwrap(), unit_secs(u).unwrap())?);
                3
            }
            ("last" | "past", Some(n), u) if number(n).is_some() && unit_secs(u).is_some() => {
                since = Some(seconds_before(number(n).unwrap(), unit_secs(u).unwrap())?);
                3
            }
            ("last" | "past", u, _) if unit_secs(u).is_some() => {
                since = Some(seconds_before(1, unit_secs(u).unwrap())?);
                2
            }
            ("today", ..) => {
                since = Some(day(today)?);
                1
            }
            ("yesterday", ..) => {
                since = Some(day(days_before(1, 1)?)?);
                until = Some(day(today)?);
                1
            }
            // "3 days ago" = that calendar day; "2 weeks ago" = that 7-day span.
            (n, u, Some("ago")) if count(n).is_some() && unit_days(u).is_some() => {
                let span = unit_days(u).unwrap();
                let start = days_before(count(n).unwrap(), span)?;
                since = Some(day(start)?);
                until = Some(day(start.checked_add_signed(Duration::days(span)).context("relative date is out of range")?)?);
                3
            }
            // "last 3 days", "past two weeks"
            ("last" | "past", Some(n), u) if number(n).is_some() && unit_days(u).is_some() => {
                since = Some(day(days_before(number(n).unwrap(), unit_days(u).unwrap())?)?);
                3
            }
            ("last" | "past", u, _) if unit_days(u).is_some() => {
                since = Some(day(days_before(1, unit_days(u).unwrap())?)?);
                2
            }
            ("this", Some("week"), _) => {
                since = Some(day(days_before(today.weekday().num_days_from_monday() as i64, 1)?)?);
                2
            }
            ("this", Some("month"), _) => {
                since = Some(day(today.with_day(1).unwrap())?);
                2
            }
            ("since" | "after", Some(d), _) if date(d).is_some() => {
                let d = date(d).unwrap();
                since = Some(day(if w == "after" { d.succ_opt().context("date is out of range")? } else { d })?);
                2
            }
            ("before", Some(d), _) if date(d).is_some() => {
                until = Some(day(date(d).unwrap())?);
                2
            }
            ("on", Some(d), _) if date(d).is_some() => {
                let d = date(d).unwrap();
                since = Some(day(d)?);
                until = Some(day(d.succ_opt().context("date is out of range")?)?);
                2
            }
            _ => 0,
        };
        if used > 0 {
            i += used;
            continue;
        }
        // "from Alice Smith", "by bob@x.com", "to the team": the first word, plus up to 2 more
        // Capitalised words ("Alice Smith"). An address stands alone.
        let col = match w {
            "from" | "by" => Some("from"),
            "to" => Some("to"),
            _ => None,
        };
        if let Some(col) = col {
            // Skip a leading "the"/"my" ("to the team" -> to:team).
            let start = if matches!(next, Some("the" | "my")) { i + 2 } else { i + 1 };
            let ok = |k: usize| {
                k < toks.len() && !NAME_END.contains(&low[k].as_str()) && number(&low[k]).is_none() && month(&low[k]).is_none()
            };
            let mut j = start;
            if ok(j) {
                j += 1;
                while ok(j) && j - start < 3 && !toks[j - 1].contains('@') && toks[j].starts_with(char::is_uppercase) {
                    j += 1;
                }
            }
            if j > start {
                terms.push(name_term(col, &toks[start..j]));
                i = j;
                continue;
            }
        }
        match w {
            "or" => terms.push("OR".into()),
            "not" | "without" | "except" => terms.push("NOT".into()),
            _ if !STOP.contains(&w) && !NAME_END.contains(&w) => terms.push(toks[i].clone()),
            _ => {}
        }
        i += 1;
    }
    let mut q = Query { fts: (!terms.is_empty()).then(|| terms.join(" ")), since, until, weekday: wday, hours, ..base };
    // Judge the request, not the configured sort: with `search.sort: date`, filler words alone
    // would otherwise list the newest mail.
    if newest.is_none() && !q.has_filters() {
        bail!("no search words or dates found in the request");
    }
    if let Some(n) = newest {
        (q.sort, q.limit) = (crate::config::Sort::Date, n);
    }
    Ok(q)
}

/// The calendar day before `ts` (DST-safe, unlike `ts - 86_400`).
fn prev_day(ts: i64, date_fmt: &str) -> String {
    Local.timestamp_opt(ts, 0).single().and_then(|t| t.date_naive().pred_opt()).map(|d| d.format(date_fmt).to_string()).unwrap_or_default()
}

/// One-line summary of what will be searched, e.g. `from:"Alice Smith" invoice · 2026-11-26`.
pub fn explain(a: &Query, date_fmt: &str) -> String {
    let d = |ts: i64| {
        let Some(t) = Local.timestamp_opt(ts, 0).single() else { return String::new() };
        let midnight = t.time() == chrono::NaiveTime::MIN;
        if midnight { t.format(date_fmt).to_string() } else { format!("{} {}", t.format(date_fmt), t.format("%H:%M")) }
    };
    let when = match (a.since, a.until) {
        (Some(s), Some(u)) if u - s <= 90_000 => d(s), // one calendar day (DST-safe)
        // An exclusive end at midnight reads as the day before ("– 2026-11-21").
        (Some(s), Some(u)) => format!("{} – {}", d(s), if d(u).contains(' ') { d(u) } else { prev_day(u, date_fmt) }),
        (Some(s), None) => format!("since {}", d(s)),
        (None, Some(u)) => format!("before {}", d(u)),
        (None, None) => String::new(),
    };
    let mut every = vec![];
    if let Some(d) = a.weekday {
        let n = WEEKDAYS[d as usize];
        every.push(format!("{}{}s", n[..1].to_uppercase(), &n[1..]));
    }
    if let Some((s, e)) = a.hours {
        every.push(format!("{s:02}:00–{:02}:59", e - 1));
    }
    let every = every.join(" ");
    let order = if a.sort == crate::config::Sort::Date { format!("newest {}", a.limit) } else { String::new() };
    let mailbox = a.mailbox.as_deref().filter(|s| !s.trim().is_empty())
        .map(|name| format!(r#"mailbox:"{name}""#)).unwrap_or_default();
    let parts: Vec<&str> =
        [a.fts.as_deref().unwrap_or(""), &mailbox, &when, &every, &order].into_iter().filter(|s| !s.is_empty()).collect();
    if parts.is_empty() { "(nothing to search)".into() } else { parts.join(" · ") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 11, 29, 15, 30, 0).unwrap() // a Sunday
    }
    fn ts(y: i32, m: u32, d: u32) -> i64 {
        Local.with_ymd_and_hms(y, m, d, 0, 0, 0).unwrap().timestamp()
    }
    fn p(s: &str) -> Query {
        parse(s, now(), Query::new(&crate::config::SearchCfg::default())).unwrap()
    }

    #[test]
    fn explicit_mailbox_scope() {
        let a = p(r#"Show last email to Dana Lee in mailbox "[Gmail]/Sent Mail""#);
        assert_eq!(a.fts.as_deref(), Some(r#"to:"Dana Lee""#));
        assert_eq!(a.mailbox.as_deref(), Some("[Gmail]/Sent Mail"));
        assert_eq!(explain(&a, "%Y-%m-%d"), r#"to:"Dana Lee" · mailbox:"[Gmail]/Sent Mail" · newest 1"#);
        assert_eq!(p("in mailbox INBOX").mailbox.as_deref(), Some("INBOX"));
    }

    #[test]
    fn users_example() {
        let a = p("the email from Alice Smith about the invoice 3 days ago");
        assert_eq!(a.fts.as_deref(), Some("from:\"Alice Smith\" invoice"));
        assert_eq!((a.since, a.until), (Some(ts(2026, 11, 26)), Some(ts(2026, 11, 27))));
        assert_eq!(explain(&a, "%Y-%m-%d"), "from:\"Alice Smith\" invoice · 2026-11-26");
    }

    #[test]
    fn senders_and_recipients() {
        assert_eq!(p("from bob@x.com invoice").fts.as_deref(), Some("from:bob@x.com invoice"));
        assert_eq!(p("mail by Carol's team").fts.as_deref(), Some("from:Carol team"));
        assert_eq!(p("from Mary Ann Lee re budget").fts.as_deref(), Some("from:\"Mary Ann Lee\" budget"));
        assert_eq!(p("sent to the team about launch").fts.as_deref(), Some("to:team launch"));
        assert_eq!(p("from last week").fts, None, "time word is not a sender");
        assert_eq!(p("emails from acme").fts.as_deref(), Some("from:acme"));
    }

    #[test]
    fn keywords_phrases_and_stopwords() {
        assert_eq!(p("find messages mentioning \"tax refund\" or receipts").fts.as_deref(), Some("\"tax refund\" OR receipts"));
        assert_eq!(p("invoices not paid").fts.as_deref(), Some("invoices NOT paid"));
        assert_eq!(p("show me the budget, please!").fts.as_deref(), Some("budget"));
        assert_eq!(p("anything from acme yesterday").fts.as_deref(), Some("from:acme"));
        assert_eq!(p("subject:invoice paid").fts.as_deref(), Some("subject:invoice paid"));
    }

    #[test]
    fn dates() {
        let r = |s: &str| {
            let a = p(s);
            (a.since, a.until)
        };
        assert_eq!(r("today"), (Some(ts(2026, 11, 29)), None));
        assert_eq!(r("yesterday"), (Some(ts(2026, 11, 28)), Some(ts(2026, 11, 29))));
        assert_eq!(r("three days ago"), (Some(ts(2026, 11, 26)), Some(ts(2026, 11, 27))));
        assert_eq!(r("2 weeks ago"), (Some(ts(2026, 11, 15)), Some(ts(2026, 11, 22))));
        assert_eq!(r("in the last 10 days"), (Some(ts(2026, 11, 19)), None));
        assert_eq!(r("past week"), (Some(ts(2026, 11, 22)), None));
        assert_eq!(r("this week"), (Some(ts(2026, 11, 23)), None));
        assert_eq!(r("this month"), (Some(ts(2026, 11, 1)), None));
        assert_eq!(r("since 2026-01-31"), (Some(ts(2026, 1, 31)), None));
        assert_eq!(r("before 2026-02-01"), (None, Some(ts(2026, 2, 1))));
        assert_eq!(r("on 2026-03-03"), (Some(ts(2026, 3, 3)), Some(ts(2026, 3, 4))));
        assert_eq!(r("invoice"), (None, None));
    }

    #[test]
    fn oversized_relative_dates_return_errors() {
        for prompt in ["last 999999999 months", "last 9223372036854775807 hours", "999999999 weeks ago"] {
            let base = Query::new(&crate::config::SearchCfg::default());
            let err = parse(prompt, now(), base).unwrap_err();
            assert_eq!(err.to_string(), "relative date is out of range");
        }
    }

    #[test]
    fn sub_day_units() {
        let n = now().timestamp();
        let a = p("Show all messages to Dana in the last hour");
        assert_eq!(a.fts.as_deref(), Some("to:Dana"), "hour must not become a keyword");
        assert_eq!((a.since, a.until), (Some(n - 3600), None));
        assert_eq!(explain(&a, "%Y-%m-%d"), "to:Dana · since 2026-11-29 14:30");
        assert_eq!(p("past 30 minutes").since, Some(n - 1800));
        assert_eq!(p("last 2 hours").since, Some(n - 7200));
        assert_eq!(p("from bob an hour ago").since, Some(n - 3600));
        assert_eq!(p("a day ago").since, Some(ts(2026, 11, 28)), "article = 1 for day units too");
    }

    #[test]
    fn weekdays_and_hours() {
        let a = p("all the messages that were sent every Monday at 10 pm");
        assert_eq!((a.fts.as_deref(), a.weekday, a.hours), (None, Some(1), Some((22, 23))));
        assert_eq!(explain(&a, "%Y-%m-%d"), "Mondays 22:00–22:59");
        let h = |s: &str| p(s).hours;
        assert_eq!(h("at 10pm"), Some((22, 23)));
        assert_eq!(h("10:30 p.m."), Some((22, 23)));
        assert_eq!(h("at 22:00"), Some((22, 23)));
        assert_eq!(h("at 9"), Some((9, 10)), "bare hour after 'at' is 24-hour");
        assert_eq!(h("at 12 am"), Some((0, 1)));
        assert_eq!(h("at noon"), Some((12, 13)));
        assert_eq!(h("between 9 and 11 pm"), Some((21, 23)));
        assert_eq!(h("between 9 am and 5 pm"), Some((9, 17)));
        assert_eq!(h("between 10 pm and midnight"), Some((22, 24)));
        assert_eq!(h("evenings"), Some((17, 22)));
        assert_eq!(h("invoice 4711"), None, "plain numbers stay keywords");
        assert_eq!(p("invoice 4711").fts.as_deref(), Some("invoice 4711"));
        let a = p("from Bob on Fridays in the morning about standup");
        assert_eq!((a.fts.as_deref(), a.weekday, a.hours), (Some("from:Bob standup"), Some(5), Some((5, 12))));
        let a = p("this morning");
        assert_eq!((a.since, a.hours), (Some(ts(2026, 11, 29)), Some((5, 12))));
        let a = p("invoices last month on Mondays");
        assert_eq!((a.since, a.weekday), (Some(ts(2026, 10, 30)), Some(1)));
        assert_eq!(explain(&a, "%Y-%m-%d"), "invoices · since 2026-10-30 · Mondays");
    }

    #[test]
    fn month_names() {
        let r = |s: &str| {
            let a = p(s);
            (a.since, a.until)
        };
        // now() is 2026-11-29.
        assert_eq!(r("in March"), (Some(ts(2026, 3, 1)), Some(ts(2026, 4, 1))));
        assert_eq!(r("during November"), (Some(ts(2026, 11, 1)), Some(ts(2026, 12, 1))), "current month has started");
        assert_eq!(r("in December"), (Some(ts(2025, 12, 1)), Some(ts(2026, 1, 1))), "future month = last year");
        assert_eq!(r("last November"), (Some(ts(2025, 11, 1)), Some(ts(2025, 12, 1))));
        assert_eq!(r("last March"), (Some(ts(2026, 3, 1)), Some(ts(2026, 4, 1))));
        assert_eq!(r("March 2025"), (Some(ts(2025, 3, 1)), Some(ts(2025, 4, 1))));
        assert_eq!(r("March 3"), (Some(ts(2026, 3, 3)), Some(ts(2026, 3, 4))));
        assert_eq!(r("3rd March 2025"), (Some(ts(2025, 3, 3)), Some(ts(2025, 3, 4))));
        assert_eq!(r("on Dec 25"), (Some(ts(2025, 12, 25)), Some(ts(2025, 12, 26))));
        assert_eq!(r("sept 9"), (Some(ts(2026, 9, 9)), Some(ts(2026, 9, 10))));
        assert_eq!(r("since March"), (Some(ts(2026, 3, 1)), None));
        assert_eq!(r("after March 2026"), (Some(ts(2026, 4, 1)), None));
        assert_eq!(r("before Feb 2026"), (None, Some(ts(2026, 2, 1))));
        assert_eq!(r("in 2025"), (Some(ts(2025, 1, 1)), Some(ts(2026, 1, 1))));
        assert_eq!(r("since 2024"), (Some(ts(2024, 1, 1)), None));
        assert_eq!(r("on Feb 29"), (Some(ts(2024, 2, 29)), Some(ts(2024, 3, 1))), "latest year with Feb 29");
        // Bare month names and other numbers stay keywords.
        let a = p("invoice march");
        assert_eq!((a.fts.as_deref(), a.since), (Some("invoice march"), None));
        assert_eq!(p("emails that may mention budgets").fts.as_deref(), Some("may budgets"));
        assert_eq!(p("report 2025").fts.as_deref(), Some("report 2025"));
        let a = p("from Bob March 3 about rent");
        assert_eq!((a.fts.as_deref(), a.since), (Some("from:Bob rent"), Some(ts(2026, 3, 3))));
        assert_eq!(explain(&p("invoices in March"), "%Y-%m-%d"), "invoices · 2026-03-01 – 2026-03-31");
    }

    #[test]
    fn newest_n() {
        let a = p("Show last email sent to Dana");
        assert_eq!((a.fts.as_deref(), a.sort, a.limit), (Some("to:Dana"), crate::config::Sort::Date, 1));
        assert_eq!(explain(&a, "%Y-%m-%d"), "to:Dana · newest 1");
        let a = p("latest 3 messages from Bob about rent");
        assert_eq!((a.fts.as_deref(), a.limit), (Some("from:Bob rent"), 3));
        assert_eq!(p("the most recent email from acme").limit, 1);
        assert_eq!(p("newest one from acme").limit, 1);
        let a = p("last email");
        assert!(a.fts.is_none() && !a.is_empty());
        assert_eq!(explain(&a, "%Y-%m-%d"), "newest 1");
        assert_eq!(p("latest two received messages from Bob").limit, 2);
        // "last" in time phrases is unchanged.
        let a = p("from acme last 3 days");
        assert_eq!((a.sort, a.limit, a.since.is_some()), (crate::config::Sort::Rank, 50, true));
        assert!(p("last March").since.is_some());
    }

    #[test]
    fn explain_forms() {
        assert_eq!(explain(&p("invoice past week"), "%Y-%m-%d"), "invoice · since 2026-11-22");
        assert_eq!(explain(&p("2 weeks ago"), "%Y-%m-%d"), "2026-11-15 – 2026-11-21");
    }

    #[test]
    fn filler_only_request_is_an_error_whatever_the_configured_sort() {
        for sort in [crate::config::Sort::Rank, crate::config::Sort::Date] {
            let base = Query { sort, ..Query::new(&crate::config::SearchCfg::default()) };
            let err = parse("find the emails", now(), base).unwrap_err();
            assert_eq!(err.to_string(), "no search words or dates found in the request");
        }
    }
}
