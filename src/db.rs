//! SQLite store: `files` (sync state) + `msgs` (FTS5, rowid = files.id).

use crate::config::{Field, SearchCfg, Sort};
use crate::emlx::Parsed;
use anyhow::{Context, Result, bail};
use regex::{Regex, RegexBuilder};
use rusqlite::functions::FunctionFlags;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

/// Snippet highlight markers. Renderers replace them (ANSI, TUI styles) or strip them.
pub const HL_START: char = '\u{1}';
pub const HL_END: char = '\u{2}';

/// Load sqlite-vec into every connection this process opens (vector tables for semantic search).
fn register_vec() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        // SAFETY: sqlite3_vec_init has the extension-entry signature that sqlite3_auto_extension expects.
        rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<*const (), unsafe extern "C" fn(
            *mut rusqlite::ffi::sqlite3, *mut *mut std::os::raw::c_char, *const rusqlite::ffi::sqlite3_api_routines,
        ) -> std::os::raw::c_int>(sqlite_vec::sqlite3_vec_init as *const ())));
    });
}

pub fn open_rw(path: &Path, tokenizer: &str, rebuild: bool) -> Result<Connection> {
    register_vec();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    register_regexp(&conn)?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if rebuild {
        tx.execute_batch("DROP TABLE IF EXISTS msgs; DROP TABLE IF EXISTS files; DROP TABLE IF EXISTS meta;")?;
    }
    let tok_sql = tokenizer.replace('\'', "''");
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE IF NOT EXISTS files(id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL,
                                          mtime INTEGER NOT NULL, size INTEGER NOT NULL);
         CREATE VIRTUAL TABLE IF NOT EXISTS msgs USING fts5(
             \"from\", \"to\", cc, subject, body,
             date UNINDEXED, msgid UNINDEXED, mailbox UNINDEXED, path UNINDEXED,
             tokenize='{tok_sql}');"
    ))?;
    let stored: Option<String> =
        tx.query_row("SELECT v FROM meta WHERE k='tokenizer'", [], |r| r.get(0)).optional()?;
    match stored {
        None => {
            tx.execute("INSERT INTO meta VALUES('tokenizer', ?)", [tokenizer])?;
        }
        Some(s) if s != tokenizer => {
            bail!("index uses tokenizer {s:?} but config says {tokenizer:?}; run `mailsearch index --rebuild`")
        }
        _ => {}
    }
    tx.commit()?;
    Ok(conn)
}

pub fn open_ro(path: &Path) -> Result<Connection> {
    register_vec();
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("no index at {} (run `mailsearch index` first)", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    register_regexp(&conn)?;
    Ok(conn)
}

pub fn build_regex(pat: &str) -> Result<Regex> {
    // Case-insensitive by default; `(?-i)` in the pattern turns it off.
    RegexBuilder::new(pat).case_insensitive(true).build().with_context(|| format!("bad regex {pat:?}"))
}

/// `regexp(pattern, text)`; the compiled regex is cached per statement.
fn register_regexp(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "regexp",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let re: Arc<Regex> = ctx.get_or_create_aux(0, |v| {
                build_regex(v.as_str().map_err(|e| e.to_string())?).map_err(|e| format!("{e:#}"))
            })?;
            let text = ctx.get_raw(1).as_str_or_null()?.unwrap_or("");
            Ok(re.is_match(text))
        },
    )?;
    Ok(())
}

/// path -> (id, mtime, size)
pub fn load_files(conn: &Connection) -> Result<HashMap<String, (i64, i64, i64)>> {
    let mut st = conn.prepare("SELECT path, id, mtime, size FROM files")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?))))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

pub fn delete_id(conn: &Connection, id: i64) -> Result<()> {
    conn.prepare_cached("DELETE FROM msgs WHERE rowid = ?")?.execute([id])?;
    conn.prepare_cached("DELETE FROM files WHERE id = ?")?.execute([id])?;
    Ok(())
}

/// Insert or replace one file. `parsed = None` records the file (so it is not retried) without a message row.
pub fn upsert(conn: &Connection, path: &str, mtime: i64, size: i64, mailbox: &str, parsed: Option<&Parsed>) -> Result<()> {
    let id: i64 = conn
        .prepare_cached(
            "INSERT INTO files(path, mtime, size) VALUES(?1, ?2, ?3)
             ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime, size = excluded.size
             RETURNING id",
        )?
        .query_row(params![path, mtime, size], |r| r.get(0))?;
    conn.prepare_cached("DELETE FROM msgs WHERE rowid = ?")?.execute([id])?;
    if let Some(p) = parsed {
        conn.prepare_cached(
            "INSERT INTO msgs(rowid, \"from\", \"to\", cc, subject, body, date, msgid, mailbox, path)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(params![id, p.from, p.to, p.cc, p.subject, p.body, p.date, p.msgid, mailbox, path])?;
    }
    Ok(())
}

pub fn count(conn: &Connection) -> Result<i64> {
    // msgs_docsize: FTS5 shadow table, one small row per message. count(*) on msgs reads every body.
    Ok(conn.query_row("SELECT count(*) FROM msgs_docsize", [], |r| r.get(0))?)
}

/// The latest completed sync, in Unix milliseconds. Older indexes have no marker yet.
pub fn last_sync(conn: &Connection) -> Result<Option<i64>> {
    Ok(conn.query_row("SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'last_sync_ms'", [], |r| r.get(0)).optional()?)
}

pub fn record_sync(conn: &Connection, timestamp: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO meta(k, v) VALUES('last_sync_ms', ?)
         ON CONFLICT(k) DO UPDATE SET v = excluded.v",
        [timestamp],
    )?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct Query {
    pub fts: Option<String>,
    pub regex: Option<String>,
    pub field: Field,
    pub mailbox: Option<String>,
    pub since: Option<i64>,
    /// Exclusive upper bound on date (unix seconds).
    pub until: Option<i64>,
    /// Local day of week, 0 = Sunday .. 6 = Saturday.
    pub weekday: Option<u8>,
    /// Local hours [start, end); end may be 24.
    pub hours: Option<(u8, u8)>,
    pub limit: usize,
    pub sort: Sort,
}

impl Query {
    /// Empty query with field/limit/sort defaults from config; callers set what they were given.
    pub fn new(cfg: &SearchCfg) -> Self {
        Self { fts: None, regex: None, field: cfg.default_field, mailbox: None, since: None, until: None, weekday: None, hours: None, limit: cfg.limit, sort: cfg.sort }
    }

    /// Words, regex, mailbox, date, weekday or hour filter: what the request itself asked for.
    pub fn has_filters(&self) -> bool {
        let blank = |s: &Option<String>| s.as_deref().is_none_or(|s| s.trim().is_empty());
        !(blank(&self.fts)
            && blank(&self.regex)
            && blank(&self.mailbox)
            && self.since.is_none()
            && self.until.is_none()
            && self.weekday.is_none()
            && self.hours.is_none())
    }

    /// Nothing to run. A newest-first sort alone is a query: it is bounded by `limit`.
    pub fn is_empty(&self) -> bool {
        !self.has_filters() && self.sort != Sort::Date
    }
}

/// `YYYY-MM-DD` (local midnight) or `<N>d` (last N days) to a unix timestamp.
pub fn parse_since(s: &str) -> Result<i64> {
    if let Some(n) = s.strip_suffix('d') {
        let days: i64 = n.parse().with_context(|| format!("bad since {s:?}"))?;
        return days.checked_mul(86_400)
            .and_then(|span| chrono::Utc::now().timestamp().checked_sub(span))
            .with_context(|| format!("since is out of range: {s:?}"));
    }
    let d = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").with_context(|| format!("bad since {s:?} (use YYYY-MM-DD or 30d)"))?;
    Ok(d.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(chrono::Local).earliest().context("bad date")?.timestamp())
}

pub fn strip_hl(s: &str) -> String {
    s.replace([HL_START, HL_END], "")
}

fn ser_plain<S: serde::Serializer>(s: &str, ser: S) -> Result<S::Ok, S::Error> {
    ser.serialize_str(&strip_hl(s))
}

#[derive(Debug, Clone, Serialize)]
pub struct Hit {
    pub id: i64,
    pub msgid: String,
    pub date: i64,
    pub from: String,
    pub to: String,
    pub subject: String,
    pub mailbox: String,
    /// Holds HL_START/HL_END markers for renderers; JSON output is plain text.
    #[serde(serialize_with = "ser_plain")]
    pub snippet: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: i64,
    pub msgid: String,
    pub date: i64,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub mailbox: String,
    pub path: String,
    pub body: String,
}

const FTS_COLS: [&str; 5] = ["from", "to", "cc", "subject", "body"];

/// Make plain input valid FTS5: quote tokens with punctuation (emails, hyphens, dots)
/// so `alice@x.com` works, while keeping FTS5 syntax (AND/OR/NOT, "phrases", prefix*, col:term, parens).
pub fn normalize_fts(q: &str) -> String {
    let mut out = Vec::new();
    let mut in_quote = false;
    for tok in q.split_whitespace() {
        if in_quote || tok.contains(['"', '(', ')']) || matches!(tok, "AND" | "OR" | "NOT") {
            in_quote ^= tok.matches('"').count() % 2 == 1;
            out.push(tok.to_string());
            continue;
        }
        let (col, rest) = match tok.split_once(':') {
            Some((c, r)) if FTS_COLS.contains(&c) && !r.is_empty() => (Some(c), r),
            _ => (None, tok),
        };
        let (word, star) = match rest.strip_suffix('*') {
            Some(w) if !w.is_empty() => (w, "*"),
            _ => (rest, ""),
        };
        let bare = word.chars().all(|c| c.is_alphanumeric() || c == '_' || !c.is_ascii());
        let word = if bare { word.to_string() } else { format!("\"{}\"", word.replace('"', "\"\"")) };
        out.push(match col {
            Some(c) => format!("{c}:{word}{star}"),
            None => format!("{word}{star}"),
        });
    }
    out.join(" ")
}

fn field_expr(f: Field) -> &'static str {
    match f {
        Field::Any => "(\"from\" || ' ' || \"to\" || ' ' || cc || ' ' || subject || ' ' || body)",
        Field::Body => "body",
        Field::Subject => "subject",
        Field::From => "\"from\"",
        Field::To => "\"to\"",
        Field::Cc => "cc",
    }
}

/// Whitespace runs to one space (no trim, so window edges keep their spacing).
fn collapse_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            if !space {
                out.push(' ');
            }
            space = true;
        } else {
            out.push(c);
            space = false;
        }
    }
    out
}

/// Regex matching the plain terms of an FTS query (prefixes included), for highlighting.
/// Approximate: no diacritic folding, so `cafe` does not highlight `café`.
pub fn terms_regex(q: &str) -> Option<Regex> {
    let terms: Vec<String> = q
        .split_whitespace()
        .filter(|t| !matches!(*t, "AND" | "OR" | "NOT"))
        .map(|t| match t.split_once(':') {
            Some((c, r)) if FTS_COLS.contains(&c) => r,
            _ => t,
        })
        .map(|t| t.trim_matches(|c: char| matches!(c, '"' | '*' | '(' | ')')))
        .filter(|t| !t.is_empty())
        .map(|t| regex::escape(rough_stem(t)))
        .collect();
    if terms.is_empty() {
        return None;
    }
    build_regex(&format!(r"\b(?:{})", terms.join("|"))).ok()
}

/// Drop one common English ending so a highlight matches the forms the porter tokenizer finds:
/// "invoices" -> "invoic" (prefix-matches invoice, invoiced). Keeps at least 3 characters.
fn rough_stem(w: &str) -> &str {
    ["ing", "ed", "es", "s"].iter().find_map(|x| w.strip_suffix(x).filter(|s| s.chars().count() >= 3)).unwrap_or(w)
}

/// ~`width` chars around the first match, with highlight markers. Only the window is copied.
fn regex_snippet(re: Option<&Regex>, text: &str, width: usize) -> String {
    let Some(m) = re.and_then(|re| re.find(text)) else {
        let end = text.char_indices().nth(width).map_or(text.len(), |(i, _)| i);
        return collapse_ws(&text[..end]).trim().to_string();
    };
    let start = text[..m.start()].char_indices().rev().take(width / 3).last().map_or(m.start(), |(i, _)| i);
    let end = text[m.end()..].char_indices().nth(width / 2).map_or(text.len(), |(i, _)| m.end() + i);
    let lead = if start > 0 { "…" } else { "" };
    let pre = collapse_ws(&text[start..m.start()]);
    format!(
        "{lead}{}{HL_START}{}{HL_END}{}…",
        pre.trim_start(),
        collapse_ws(m.as_str()),
        collapse_ws(&text[m.end()..end])
    )
}

pub fn search(conn: &Connection, q: &Query) -> Result<Vec<Hit>> {
    let fts = q.fts.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(normalize_fts);
    let regex = q.regex.as_deref().filter(|s| !s.is_empty());
    if q.is_empty() {
        bail!("empty query");
    }
    let re = regex.map(build_regex).transpose()?;
    // Snippets are built afterwards in Rust for the kept hits only. FTS5 snippet() costs ~0.2 s
    // per row for short prefixes (`a*` expands to thousands of terms): 50 hits took ~10 s.
    let mut sql = "SELECT rowid, msgid, date, \"from\", \"to\", subject, mailbox, path FROM msgs WHERE 1".to_string();
    let mut args: Vec<rusqlite::types::Value> = vec![];
    if let Some(f) = &fts {
        sql += " AND msgs MATCH ?";
        args.push(f.clone().into());
    }
    if let Some(r) = regex {
        sql += &format!(" AND regexp(?, {})", field_expr(q.field));
        args.push(r.to_string().into());
    }
    if let Some(mailbox) = q.mailbox.as_deref().filter(|s| !s.trim().is_empty()) {
        sql += " AND mailbox = ?";
        args.push(mailbox.to_string().into());
    }
    if let Some(s) = q.since {
        sql += " AND date >= ?";
        args.push(s.into());
    }
    if let Some(u) = q.until {
        sql += " AND date < ?";
        args.push(u.into());
    }
    // Recurring filters on local time; date 0 means "no Date header", so it never matches.
    if let Some(w) = q.weekday {
        sql += " AND date > 0 AND CAST(strftime('%w', date, 'unixepoch', 'localtime') AS INTEGER) = ?";
        args.push(i64::from(w).into());
    }
    if let Some((a, b)) = q.hours {
        sql += " AND date > 0 AND CAST(strftime('%H', date, 'unixepoch', 'localtime') AS INTEGER) BETWEEN ? AND ?";
        args.push(i64::from(a).into());
        args.push((i64::from(b) - 1).into());
    }
    sql += match (q.sort, fts.is_some()) {
        (Sort::Rank, true) => " ORDER BY rank, date DESC",
        _ => " ORDER BY date DESC",
    };
    // The first row always survives Message-ID deduplication.
    if q.limit == 1 {
        sql += " LIMIT 1";
    }
    let mut st = conn.prepare(&sql).map_err(|e| friendly(e, &fts))?;
    let mut rows = st.query(rusqlite::params_from_iter(args)).map_err(|e| friendly(e, &fts))?;
    // Mail keeps one file per mailbox copy (Gmail labels); show each Message-ID once.
    let mut seen = HashSet::new();
    let mut hits = vec![];
    while hits.len() < q.limit
        && let Some(r) = rows.next().map_err(|e| friendly(e, &fts))?
    {
        let msgid: String = r.get(1)?;
        if !msgid.is_empty() && !seen.insert(msgid.clone()) {
            continue;
        }
        hits.push(Hit {
            id: r.get(0)?,
            msgid,
            date: r.get(2)?,
            from: r.get(3)?,
            to: r.get(4)?,
            subject: r.get(5)?,
            mailbox: r.get(6)?,
            path: r.get(7)?,
            snippet: String::new(),
        });
    }
    drop(rows);
    // User regex wins; otherwise highlight the FTS terms in subject + body.
    let (hl, text) = match re {
        Some(re) => (Some(re), field_expr(q.field)),
        None => (q.fts.as_deref().and_then(terms_regex), "(subject || ' ' || body)"),
    };
    let mut st = conn.prepare(&format!("SELECT {text} FROM msgs WHERE rowid = ?"))?;
    for h in &mut hits {
        let raw: String = st.query_row([h.id], |r| r.get(0))?;
        h.snippet = regex_snippet(hl.as_ref(), &raw, 120);
    }
    Ok(hits)
}

fn friendly(e: rusqlite::Error, fts: &Option<String>) -> anyhow::Error {
    let s = e.to_string();
    if s.contains("fts5") || s.contains("no such column") {
        anyhow::anyhow!("bad search query {:?}: {s}", fts.as_deref().unwrap_or(""))
    } else {
        e.into()
    }
}

const MESSAGE_SQL: &str = "SELECT rowid, msgid, date, \"from\", \"to\", cc, subject, mailbox, path, body FROM msgs WHERE ";

fn map_message(r: &rusqlite::Row) -> rusqlite::Result<Message> {
    Ok(Message {
        id: r.get(0)?,
        msgid: r.get(1)?,
        date: r.get(2)?,
        from: r.get(3)?,
        to: r.get(4)?,
        cc: r.get(5)?,
        subject: r.get(6)?,
        mailbox: r.get(7)?,
        path: r.get(8)?,
        body: r.get(9)?,
    })
}

pub fn get_message_by_id(conn: &Connection, id: i64) -> Result<Option<Message>> {
    Ok(conn.query_row(&format!("{MESSAGE_SQL}rowid = ?"), [id], map_message).optional()?)
}

/// Look up by row id (numeric) or Message-ID (with or without <>).
pub fn get_message(conn: &Connection, key: &str) -> Result<Option<Message>> {
    if let Ok(id) = key.parse::<i64>() {
        return get_message_by_id(conn, id);
    }
    let key = key.trim().trim_start_matches('<').trim_end_matches('>');
    // msgid is UNINDEXED: full scan, ~tens of ms on 70k rows.
    Ok(conn.query_row(&format!("{MESSAGE_SQL}msgid = ? LIMIT 1"), [key], map_message).optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(msgid: &str, from: &str, subject: &str, body: &str, date: i64) -> Parsed {
        Parsed {
            msgid: msgid.into(),
            date,
            from: from.into(),
            to: "me@home.org".into(),
            cc: String::new(),
            subject: subject.into(),
            body: body.into(),
        }
    }

    fn db() -> (tempfile::TempDir, Connection) {
        let d = tempfile::tempdir().unwrap();
        let c = open_rw(&d.path().join("i.db"), &crate::config::IndexCfg::default().tokenizer, false).unwrap();
        upsert(&c, "/a.emlx", 1, 1, "INBOX", Some(&p("a@x", "Alice <alice@x.com>", "Invoice March", "Please pay invoice 4711 by Friday", 100))).unwrap();
        upsert(&c, "/b.emlx", 1, 1, "INBOX", Some(&p("b@x", "Bob <bob@y.org>", "Lunch", "Café at noon? résumé attached", 200))).unwrap();
        upsert(&c, "/b2.emlx", 1, 1, "[Gmail]/All Mail", Some(&p("b@x", "Bob <bob@y.org>", "Lunch", "Café at noon? résumé attached", 200))).unwrap();
        (d, c)
    }

    fn q(fts: Option<&str>, regex: Option<&str>) -> Query {
        Query { fts: fts.map(Into::into), regex: regex.map(Into::into), ..Query::new(&SearchCfg::default()) }
    }

    #[test]
    fn newest_without_filters() {
        let (_d, c) = db();
        let mut query = q(None, None);
        assert!(search(&c, &query).is_err());
        (query.sort, query.limit) = (Sort::Date, 1);
        let hits = search(&c, &query).unwrap();
        let newest: i64 = c.query_row("SELECT max(date) FROM msgs", [], |r| r.get(0)).unwrap();
        assert_eq!((hits.len(), hits[0].date), (1, newest));
    }

    #[test]
    fn mailbox_filters_before_sorting_and_limiting() {
        let (_d, c) = db();
        let mut query = q(None, None);
        query.mailbox = Some("INBOX".into());
        query.limit = 1;
        assert_eq!(search(&c, &query).unwrap()[0].path, "/b.emlx");

        query.mailbox = Some("[Gmail]/All Mail".into());
        assert_eq!(search(&c, &query).unwrap()[0].path, "/b2.emlx");

        query.fts = Some("invoice".into());
        assert!(search(&c, &query).unwrap().is_empty());
        query.regex = Some("invoice".into());
        query.fts = None;
        query.mailbox = Some("INBOX".into());
        assert_eq!(search(&c, &query).unwrap()[0].path, "/a.emlx");
    }

    #[test]
    fn fts_word_phrase_prefix_column() {
        let (_d, c) = db();
        assert_eq!(search(&c, &q(Some("invoice"), None)).unwrap().len(), 1);
        assert_eq!(search(&c, &q(Some("\"pay invoice\""), None)).unwrap().len(), 1);
        assert_eq!(search(&c, &q(Some("invo*"), None)).unwrap().len(), 1);
        assert_eq!(search(&c, &q(Some("from:bob"), None)).unwrap()[0].msgid, "b@x");
        assert_eq!(search(&c, &q(Some("subject:pay"), None)).unwrap().len(), 0);
        assert_eq!(search(&c, &q(Some("cafe resume"), None)).unwrap().len(), 1, "diacritics folded");
    }

    #[test]
    fn porter_default_matches_plurals_and_highlights_them() {
        let (_d, c) = db();
        let h = search(&c, &q(Some("invoices"), None)).unwrap();
        assert_eq!(h.len(), 1, "invoices finds 'invoice'");
        assert!(h[0].snippet.contains(&format!("{HL_START}Invoic")), "{}", h[0].snippet);
        assert_eq!(search(&c, &q(Some("paid"), None)).unwrap().len(), 0, "stems, not dictionary forms: paid != pay");
        let re = terms_regex("invoices paying").unwrap();
        assert!(re.is_match("Invoice") && re.is_match("pay"));
    }

    #[test]
    fn email_address_query_is_quoted() {
        let (_d, c) = db();
        assert_eq!(search(&c, &q(Some("alice@x.com"), None)).unwrap().len(), 1);
        assert_eq!(search(&c, &q(Some("from:bob@y.org"), None)).unwrap().len(), 1);
    }

    #[test]
    fn duplicates_collapsed_by_msgid() {
        let (_d, c) = db();
        assert_eq!(search(&c, &q(Some("lunch"), None)).unwrap().len(), 1);
    }

    #[test]
    fn regex_and_combined() {
        let (_d, c) = db();
        let h = search(&c, &q(None, Some(r"invoice \d{4}"))).unwrap();
        assert_eq!(h.len(), 1);
        assert!(h[0].snippet.contains(&format!("{HL_START}invoice 4711{HL_END}")), "{}", h[0].snippet);
        assert_eq!(search(&c, &q(None, Some("INVOICE"))).unwrap().len(), 1, "case-insensitive default");
        assert_eq!(search(&c, &q(None, Some("(?-i)INVOICE"))).unwrap().len(), 0);
        assert_eq!(search(&c, &q(Some("lunch"), Some("noon"))).unwrap().len(), 1);
        assert_eq!(search(&c, &q(Some("lunch"), Some("invoice"))).unwrap().len(), 0);
        let mut by_subject = q(None, Some("pay"));
        by_subject.field = Field::Subject;
        assert_eq!(search(&c, &by_subject).unwrap().len(), 0);
        assert!(search(&c, &q(None, Some("("))).is_err());
        let mut zero = q(Some("invoice"), None);
        zero.limit = 0;
        assert!(search(&c, &zero).unwrap().is_empty(), "limit 0 returns nothing");
    }

    #[test]
    fn since_and_sort() {
        let (_d, c) = db();
        let mut x = q(None, Some("."));
        assert_eq!(search(&c, &x).unwrap()[0].msgid, "b@x", "newest first");
        x.since = Some(150);
        assert_eq!(search(&c, &x).unwrap().len(), 1);
        let mut dates_only = q(None, None);
        dates_only.since = Some(150);
        assert_eq!(search(&c, &dates_only).unwrap().len(), 1, "date range alone is a query");
        assert!(search(&c, &q(None, None)).is_err());
        x.since = None;
        x.until = Some(150);
        assert_eq!(search(&c, &x).unwrap()[0].msgid, "a@x", "until is exclusive upper bound");
        assert_eq!(search(&c, &x).unwrap().len(), 1);
    }

    #[test]
    fn weekday_and_hour_filters() {
        use chrono::TimeZone;
        let d = tempfile::tempdir().unwrap();
        let c = open_rw(&d.path().join("i.db"), &crate::config::IndexCfg::default().tokenizer, false).unwrap();
        let at = |day: u32, h: u32| chrono::Local.with_ymd_and_hms(2026, 11, day, h, 15, 0).unwrap().timestamp();
        // 2026-11-23 is a Monday.
        for (i, ts) in [at(23, 22), at(23, 10), at(24, 22), at(16, 22)].iter().enumerate() {
            upsert(&c, &format!("/{i}.emlx"), 1, 1, "INBOX", Some(&p(&format!("{i}@x"), "a", "s", "b", *ts))).unwrap();
        }
        let mut x = q(None, None);
        x.weekday = Some(1);
        x.hours = Some((22, 23));
        let ids: Vec<String> = search(&c, &x).unwrap().into_iter().map(|h| h.msgid).collect();
        assert_eq!(ids, ["0@x", "3@x"], "Mondays 22:xx only, newest first");
        x.weekday = None;
        assert_eq!(search(&c, &x).unwrap().len(), 3, "hours alone");
    }

    #[test]
    fn upsert_replaces_and_delete_removes() {
        let (_d, c) = db();
        upsert(&c, "/a.emlx", 2, 2, "INBOX", Some(&p("a@x", "Alice", "Changed", "nothing here", 100))).unwrap();
        assert_eq!(search(&c, &q(Some("invoice"), None)).unwrap().len(), 0);
        assert_eq!(search(&c, &q(Some("changed"), None)).unwrap().len(), 1);
        let files = load_files(&c).unwrap();
        assert_eq!(files["/a.emlx"].1, 2);
        delete_id(&c, files["/a.emlx"].0).unwrap();
        assert_eq!(search(&c, &q(Some("changed"), None)).unwrap().len(), 0);
        assert_eq!(count(&c).unwrap(), 2);
    }

    #[test]
    fn get_by_id_and_msgid() {
        let (_d, c) = db();
        let m = get_message(&c, "<a@x>").unwrap().unwrap();
        assert_eq!(m.subject, "Invoice March");
        assert_eq!(get_message(&c, &m.id.to_string()).unwrap().unwrap().msgid, "a@x");
        assert!(get_message(&c, "nope@x").unwrap().is_none());
    }

    #[test]
    fn tokenizer_mismatch_errors() {
        let (d, c) = db();
        drop(c);
        let e = open_rw(&d.path().join("i.db"), "unicode61", false).unwrap_err().to_string();
        assert!(e.contains("--rebuild"), "{e}");
        assert!(open_rw(&d.path().join("i.db"), "nonexistent", true).is_err());
        let original = open_ro(&d.path().join("i.db")).unwrap();
        assert_eq!(count(&original).unwrap(), 3);
        assert!(open_rw(&d.path().join("i.db"), "unicode61", true).is_ok());
    }

    #[test]
    fn bad_fts_query_is_friendly() {
        let (_d, c) = db();
        let e = search(&c, &q(Some("AND"), None)).unwrap_err().to_string();
        assert!(e.contains("bad search query"), "{e}");
    }

    #[test]
    fn since() {
        let now = chrono::Utc::now().timestamp();
        assert!((parse_since("2d").unwrap() - (now - 172_800)).abs() < 5);
        assert!(parse_since("2026-01-31").is_ok());
        assert!(parse_since("yesterday").is_err());
    }

    #[test]
    fn json_snippet_is_plain() {
        let (_d, c) = db();
        let h = &search(&c, &q(Some("invoice"), None)).unwrap()[0];
        assert!(h.snippet.contains(HL_START));
        let j = serde_json::to_string(h).unwrap();
        assert!(!j.contains("\\u0001") && j.contains("Please pay invoice"), "{j}");
    }

    #[test]
    fn regex_snippet_window() {
        let re = build_regex("needle").unwrap();
        let text = format!("{}  start\n\nof   needle here\t tail {}", "x ".repeat(500), "y ".repeat(500));
        let s = regex_snippet(Some(&re), &text, 30);
        assert!(s.starts_with('…') && s.contains(&format!("of needle{HL_END} here tail")) || s.contains(&format!("{HL_START}needle{HL_END} here")), "{s}");
        assert!(s.chars().count() < 60, "{s}");
        assert_eq!(regex_snippet(Some(&re), "needle", 30), format!("{HL_START}needle{HL_END}…"));
        assert_eq!(regex_snippet(None, "  a   b  ", 30), "a b");
    }

    #[test]
    fn terms() {
        let re = terms_regex("from:bob \"pay invoice\" OR lunch* x:y").unwrap();
        assert!(re.is_match("Lunch with Bob") && re.is_match("lunchtime"));
        assert!(re.is_match("x:y"), "non-column prefix kept as a term");
        assert!(!re.is_match("OR"));
        assert!(terms_regex("AND").is_none());
    }

    #[test]
    fn fts_snippet_highlights_prefix() {
        let (_d, c) = db();
        let h = &search(&c, &q(Some("invo*"), None)).unwrap()[0];
        assert!(h.snippet.contains(&format!("{HL_START}Invo{HL_END}")), "{}", h.snippet);
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_fts("alice@x.com"), "\"alice@x.com\"");
        assert_eq!(normalize_fts("from:a.b@c.d invoice*"), "from:\"a.b@c.d\" invoice*");
        assert_eq!(normalize_fts("\"exact phrase\" OR foo-bar"), "\"exact phrase\" OR \"foo-bar\"");
        assert_eq!(normalize_fts("NOT (spam OR ham)"), "NOT (spam OR ham)");
        assert_eq!(normalize_fts("naïve"), "naïve");
    }

    fn f32_blob(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn vec_extension_knn() {
        let d = tempfile::tempdir().unwrap();
        let c = open_rw(&d.path().join("i.db"), &crate::config::IndexCfg::default().tokenizer, false).unwrap();
        c.execute_batch("CREATE VIRTUAL TABLE v USING vec0(embedding float[3])").unwrap();
        for (id, e) in [(1, [1.0, 0.0, 0.0]), (2, [0.0, 1.0, 0.0]), (3, [0.0, 0.9, 0.1])] {
            c.execute("INSERT INTO v(rowid, embedding) VALUES(?, ?)", params![id, f32_blob(&e)]).unwrap();
        }
        let ids: Vec<i64> = c
            .prepare("SELECT rowid FROM v WHERE embedding MATCH ? AND k = 2 ORDER BY distance").unwrap()
            .query_map([f32_blob(&[0.0, 1.0, 0.05])], |r| r.get(0)).unwrap()
            .collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(ids, [2, 3]);
        // Readers get the extension too.
        let ro = open_ro(&d.path().join("i.db")).unwrap();
        let n: i64 = ro.query_row("SELECT count(*) FROM v", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 3);
    }

    /// Phase 2 spike: brute-force KNN at the real store's scale. Target < 50 ms at 67k messages;
    /// `KNN_N=232000` times one vector per chunk instead.
    #[test]
    #[ignore = "timing: cargo test --release knn_67k -- --ignored --nocapture"]
    fn knn_67k_x_384() {
        let n: usize = std::env::var("KNN_N").ok().and_then(|v| v.parse().ok()).unwrap_or(67_000);
        const DIM: usize = 384;
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 40) as f32 / (1u64 << 24) as f32 - 0.5
        };
        let d = tempfile::tempdir().unwrap();
        let mut c = open_rw(&d.path().join("i.db"), &crate::config::IndexCfg::default().tokenizer, false).unwrap();
        c.execute_batch(&format!("CREATE VIRTUAL TABLE v USING vec0(embedding float[{DIM}])")).unwrap();
        let t = std::time::Instant::now();
        let tx = c.transaction().unwrap();
        {
            let mut ins = tx.prepare("INSERT INTO v(rowid, embedding) VALUES(?, ?)").unwrap();
            for id in 1..=n as i64 {
                let e: Vec<f32> = (0..DIM).map(|_| next()).collect();
                ins.execute(params![id, f32_blob(&e)]).unwrap();
            }
        }
        tx.commit().unwrap();
        println!("insert {n} x {DIM}: {:.2} s", t.elapsed().as_secs_f64());
        let mut st = c.prepare("SELECT rowid, distance FROM v WHERE embedding MATCH ? AND k = 200").unwrap();
        let mut times = vec![];
        for _ in 0..21 {
            let q: Vec<f32> = (0..DIM).map(|_| next()).collect();
            let t = std::time::Instant::now();
            let n = st.query_map([f32_blob(&q)], |r| r.get::<_, i64>(0)).unwrap().count();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            assert_eq!(n, 200);
        }
        times.sort_by(f64::total_cmp);
        println!("knn k=200: median {:.1} ms, min {:.1}, max {:.1}", times[10], times[0], times[20]);
        if n <= 67_000 {
            assert!(times[10] < 50.0, "median {:.1} ms", times[10]);
        }
    }
}
