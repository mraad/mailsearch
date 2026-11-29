//! `ask`: turn a plain-English request into a search query, with fixed rules (no model).
//! "the email from Alice Smith about the invoice 3 days ago"
//!   -> fts `from:"Alice Smith" invoice`, date in [3 days ago 00:00, 2 days ago 00:00).
//! shortcut: dates are YYYY-MM-DD or relative phrases only (no month names, weekdays); add when asked.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone};

#[derive(Debug, Default, PartialEq)]
pub struct Ask {
    /// FTS5 query for db::Query::fts (None when the prompt had no words to match).
    pub fts: Option<String>,
    pub since: Option<i64>,
    pub until: Option<i64>,
}

/// Words that carry no search meaning in a request.
const STOP: &[&str] = &[
    "a", "about", "all", "an", "and", "any", "anything", "are", "everything", "something", "stuff", "at", "containing", "did", "email", "emails", "find", "for", "get",
    "i", "in", "is", "look", "looking", "mail", "mails", "me", "mention", "mentioning", "mentions", "message",
    "messages", "my", "of", "on", "please", "re", "received", "regarding", "said", "sent", "show", "some", "that",
    "the", "there", "was", "were", "what", "where", "which", "who", "with", "wrote",
];
/// Words that end a sender/recipient name.
const NAME_END: &[&str] = &[
    "about", "regarding", "re", "with", "containing", "mentioning", "that", "which", "sent", "received", "on", "in",
    "since", "before", "after", "today", "yesterday", "last", "past", "this", "ago", "and", "to", "from", "by",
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
    let mut terms: Vec<String> = vec![];
    let mut i = 0;
    while i < toks.len() {
        let w = low[i].as_str();
        let next = low.get(i + 1).map(String::as_str);
        let next2 = low.get(i + 2).map(String::as_str);
        let unit_days = |u: Option<&str>| match u {
            Some("day" | "days") => Some(1),
            Some("week" | "weeks") => Some(7),
            Some("month" | "months") => Some(30),
            _ => None,
        };
        // Time phrases. Each sets since/until and skips the words it used.
        let used = match (w, next, next2) {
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
            (n, u, Some("ago")) if number(n).is_some() && unit_days(u).is_some() => {
                let span = unit_days(u).unwrap();
                let start = today - Duration::days(number(n).unwrap() * span);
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
    Ask { fts: (!terms.is_empty()).then(|| terms.join(" ")), since, until }
}

/// One-line summary of what will be searched, e.g. `from:"Alice Smith" invoice · 2026-11-26`.
pub fn explain(a: &Ask, date_fmt: &str) -> String {
    let d = |ts: i64| Local.timestamp_opt(ts, 0).single().map(|t| t.format(date_fmt).to_string()).unwrap_or_default();
    let when = match (a.since, a.until) {
        (Some(s), Some(u)) if u - s <= 90_000 => d(s), // one calendar day (DST-safe)
        (Some(s), Some(u)) => format!("{} – {}", d(s), d(u - 1)),
        (Some(s), None) => format!("since {}", d(s)),
        (None, Some(u)) => format!("before {}", d(u)),
        (None, None) => String::new(),
    };
    match (a.fts.as_deref(), when.is_empty()) {
        (Some(q), true) => q.to_string(),
        (Some(q), false) => format!("{q} · {when}"),
        (None, false) => when,
        (None, true) => "(nothing to search)".into(),
    }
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
    fn explain_forms() {
        assert_eq!(explain(&p("invoice past week"), "%Y-%m-%d"), "invoice · since 2026-11-22");
        assert_eq!(explain(&p("2 weeks ago"), "%Y-%m-%d"), "2026-11-15 – 2026-11-21");
        assert_eq!(explain(&p("the"), "%Y-%m-%d"), "(nothing to search)");
    }
}
