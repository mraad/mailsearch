//! `ask`: turn a plain-English request into a search query, with fixed rules (no model).
//! "the email from Alice Smith about the invoice 3 days ago"
//!   -> fts `from:"Alice Smith" invoice`, date in [3 days ago 00:00, 2 days ago 00:00).
//! Recurring filters: weekdays ("every Monday") and hours of the day ("at 10 pm" = 22:00-22:59),
//! in this Mac's local time zone.
//! shortcut: dates are YYYY-MM-DD or relative phrases only (no month names); add when asked.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};

#[derive(Debug, Default, PartialEq)]
pub struct Ask {
    /// FTS5 query for db::Query::fts (None when the prompt had no words to match).
    pub fts: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
    /// Day of week, 0 = Sunday .. 6 = Saturday (SQLite `strftime('%w')`).
    pub weekday: Option<u8>,
    /// Local hours [start, end), end may be 24.
    pub hours: Option<(u8, u8)>,
}

impl Ask {
    pub fn is_empty(&self) -> bool {
        self.fts.is_none() && self.since.is_none() && self.until.is_none() && self.weekday.is_none() && self.hours.is_none()
    }

    /// Copy the date and time filters into a query. `fts` is left to the caller (the TUI prefixes it).
    pub fn apply(&self, q: &mut crate::db::Query) {
        (q.since, q.until, q.weekday, q.hours) = (self.since, self.until, self.weekday, self.hours);
    }
}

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

/// Words that carry no search meaning in a request.
const STOP: &[&str] = &[
    "a", "about", "all", "an", "and", "any", "anything", "are", "between", "every", "o'clock", "everything", "something", "stuff", "at", "containing", "did", "email", "emails", "find", "for", "get",
    "i", "in", "is", "look", "looking", "mail", "mails", "me", "mention", "mentioning", "mentions", "message",
    "messages", "my", "of", "on", "please", "re", "received", "regarding", "said", "sent", "show", "some", "that",
    "the", "there", "was", "were", "what", "where", "which", "who", "with", "wrote",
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

pub fn parse(prompt: &str, now: DateTime<Local>) -> Ask {
    let day = |d: NaiveDate| Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).earliest().unwrap().timestamp();
    let today = now.date_naive();
    let toks = tokens(prompt);
    let low: Vec<String> = toks.iter().map(|t| t.to_lowercase()).collect();
    let (mut since, mut until) = (None, None);
    let (mut wday, mut hours): (Option<u8>, Option<(u8, u8)>) = (None, None);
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
        // Recurring filters: weekday and hour of day.
        let recurring = if let Some(d) = weekday(w) {
            wday = Some(d); // "Monday", "Mondays", "every Monday", "on Mondays"
            1
        } else if let Some(span) = part_of_day(w) {
            hours = Some(span);
            1
        } else if let (Some("this"), Some(span)) = (Some(w), next.and_then(part_of_day)) {
            since = Some(day(today)); // "this morning"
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
                since = Some(now.timestamp() - count(n).unwrap() * unit_secs(u).unwrap());
                3
            }
            ("last" | "past", Some(n), u) if number(n).is_some() && unit_secs(u).is_some() => {
                since = Some(now.timestamp() - number(n).unwrap() * unit_secs(u).unwrap());
                3
            }
            ("last" | "past", u, _) if unit_secs(u).is_some() => {
                since = Some(now.timestamp() - unit_secs(u).unwrap());
                2
            }
            ("today", ..) => {
                since = Some(day(today));
                1
            }
            ("yesterday", ..) => {
                since = Some(day(today - Duration::days(1)));
                until = Some(day(today));
                1
            }
            // "3 days ago" = that calendar day; "2 weeks ago" = that 7-day span.
            (n, u, Some("ago")) if count(n).is_some() && unit_days(u).is_some() => {
                let span = unit_days(u).unwrap();
                let start = today - Duration::days(count(n).unwrap() * span);
                since = Some(day(start));
                until = Some(day(start + Duration::days(span)));
                3
            }
            // "last 3 days", "past two weeks"
            ("last" | "past", Some(n), u) if number(n).is_some() && unit_days(u).is_some() => {
                since = Some(day(today - Duration::days(number(n).unwrap() * unit_days(u).unwrap())));
                3
            }
            ("last" | "past", u, _) if unit_days(u).is_some() => {
                since = Some(day(today - Duration::days(unit_days(u).unwrap())));
                2
            }
            ("this", Some("week"), _) => {
                since = Some(day(today - Duration::days(today.weekday().num_days_from_monday() as i64)));
                2
            }
            ("this", Some("month"), _) => {
                since = Some(day(today.with_day(1).unwrap()));
                2
            }
            ("since" | "after", Some(d), _) if date(d).is_some() => {
                let d = date(d).unwrap();
                since = Some(day(if w == "after" { d + Duration::days(1) } else { d }));
                2
            }
            ("before", Some(d), _) if date(d).is_some() => {
                until = Some(day(date(d).unwrap()));
                2
            }
            ("on", Some(d), _) if date(d).is_some() => {
                let d = date(d).unwrap();
                since = Some(day(d));
                until = Some(day(d + Duration::days(1)));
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
            let ok = |k: usize| k < toks.len() && !NAME_END.contains(&low[k].as_str()) && number(&low[k]).is_none();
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
    Ask { fts: (!terms.is_empty()).then(|| terms.join(" ")), since, until, weekday: wday, hours }
}

/// The calendar day before `ts` (DST-safe, unlike `ts - 86_400`).
fn prev_day(ts: i64, date_fmt: &str) -> String {
    Local.timestamp_opt(ts, 0).single().and_then(|t| t.date_naive().pred_opt()).map(|d| d.format(date_fmt).to_string()).unwrap_or_default()
}

/// One-line summary of what will be searched, e.g. `from:"Alice Smith" invoice · 2026-11-26`.
pub fn explain(a: &Ask, date_fmt: &str) -> String {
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
    let parts: Vec<&str> = [a.fts.as_deref().unwrap_or(""), &when, &every].into_iter().filter(|s| !s.is_empty()).collect();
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
    fn p(s: &str) -> Ask {
        parse(s, now())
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
        assert_eq!(p("anything from amazon yesterday").fts.as_deref(), Some("from:amazon"));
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
    fn explain_forms() {
        assert_eq!(explain(&p("invoice past week"), "%Y-%m-%d"), "invoice · since 2026-11-22");
        assert_eq!(explain(&p("2 weeks ago"), "%Y-%m-%d"), "2026-11-15 – 2026-11-21");
        assert_eq!(explain(&p("the"), "%Y-%m-%d"), "(nothing to search)");
    }
}
