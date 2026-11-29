//! SQLite store: `files` (sync state) + `msgs` (FTS5, rowid = files.id).

use crate::config::{Field, Sort};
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

pub fn open_rw(path: &Path, tokenizer: &str, rebuild: bool) -> Result<Connection> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")?;
    if rebuild {
        conn.execute_batch("DROP TABLE IF EXISTS msgs; DROP TABLE IF EXISTS files; DROP TABLE IF EXISTS meta;")?;
    }
    let tok_sql = tokenizer.replace('\'', "''");
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
         CREATE TABLE IF NOT EXISTS files(id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL,
                                          mtime INTEGER NOT NULL, size INTEGER NOT NULL);
         CREATE VIRTUAL TABLE IF NOT EXISTS msgs USING fts5(
             \"from\", \"to\", cc, subject, body,
             date UNINDEXED, msgid UNINDEXED, mailbox UNINDEXED, path UNINDEXED,
             tokenize='{tok_sql}');"
    ))?;
    let stored: Option<String> =
        conn.query_row("SELECT v FROM meta WHERE k='tokenizer'", [], |r| r.get(0)).optional()?;
    match stored {
        None => {
            conn.execute("INSERT INTO meta VALUES('tokenizer', ?)", [tokenizer])?;
        }
        Some(s) if s != tokenizer => {
            bail!("index uses tokenizer {s:?} but config says {tokenizer:?}; run `mailsearch index --rebuild`")
        }
        _ => {}
    }
    register_regexp(&conn)?;
    Ok(conn)
}

pub fn open_ro(path: &Path) -> Result<Connection> {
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
    conn.execute("DELETE FROM msgs WHERE rowid = ?", [id])?;
    conn.execute("DELETE FROM files WHERE id = ?", [id])?;
    Ok(())
}

/// Insert or replace one file. `parsed = None` records the file (so it is not retried) without a message row.
pub fn upsert(conn: &Connection, path: &str, mtime: i64, size: i64, mailbox: &str, parsed: Option<&Parsed>) -> Result<()> {
    let id: i64 = conn.query_row(
        "INSERT INTO files(path, mtime, size) VALUES(?1, ?2, ?3)
         ON CONFLICT(path) DO UPDATE SET mtime = excluded.mtime, size = excluded.size
         RETURNING id",
        params![path, mtime, size],
        |r| r.get(0),
    )?;
    conn.execute("DELETE FROM msgs WHERE rowid = ?", [id])?;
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
    Ok(conn.query_row("SELECT count(*) FROM msgs", [], |r| r.get(0))?)
}

#[derive(Debug, Clone)]
pub struct Query {
    pub fts: Option<String>,
    pub regex: Option<String>,
    pub field: Field,
    pub since: Option<i64>,
    pub limit: usize,
    pub sort: Sort,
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

/// ~`width` chars around the first regex match, with highlight markers.
fn regex_snippet(re: &Regex, text: &str, width: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(m) = re.find(&flat) else {
        return flat.chars().take(width).collect();
    };
    let pre: String = flat[..m.start()].chars().rev().take(width / 3).collect::<Vec<_>>().into_iter().rev().collect();
    let post: String = flat[m.end()..].chars().take(width / 2).collect();
    let lead = if pre.len() < m.start() { "…" } else { "" };
    format!("{lead}{pre}{HL_START}{}{HL_END}{post}…", m.as_str())
}

pub fn search(conn: &Connection, q: &Query) -> Result<Vec<Hit>> {
    let fts = q.fts.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(normalize_fts);
    let regex = q.regex.as_deref().filter(|s| !s.is_empty());
    if fts.is_none() && regex.is_none() {
        bail!("empty query");
    }
    let re = regex.map(build_regex).transpose()?;
    let snip = if fts.is_some() {
        format!("snippet(msgs, -1, '{HL_START}', '{HL_END}', '…', 16)")
    } else {
        field_expr(q.field).to_string()
    };
    let mut sql = format!(
        "SELECT rowid, msgid, date, \"from\", \"to\", subject, mailbox, path, {snip} FROM msgs WHERE 1"
    );
    let mut args: Vec<rusqlite::types::Value> = vec![];
    if let Some(f) = &fts {
        sql += " AND msgs MATCH ?";
        args.push(f.clone().into());
    }
    if let Some(r) = regex {
        sql += &format!(" AND regexp(?, {})", field_expr(q.field));
        args.push(r.to_string().into());
    }
    if let Some(s) = q.since {
        sql += " AND date >= ?";
        args.push(s.into());
    }
    sql += match (q.sort, fts.is_some()) {
        (Sort::Rank, true) => " ORDER BY rank, date DESC",
        _ => " ORDER BY date DESC",
    };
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
        let raw: String = r.get(8)?;
        let snippet = match (&fts, &re) {
            (None, Some(re)) => regex_snippet(re, &raw, 120),
            _ => raw.split_whitespace().collect::<Vec<_>>().join(" "),
        };
        hits.push(Hit {
            id: r.get(0)?,
            msgid,
            date: r.get(2)?,
            from: r.get(3)?,
            to: r.get(4)?,
            subject: r.get(5)?,
            mailbox: r.get(6)?,
            path: r.get(7)?,
            snippet,
        });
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

/// Look up by row id (numeric) or Message-ID (with or without <>).
pub fn get_message(conn: &Connection, key: &str) -> Result<Option<Message>> {
    let sql = "SELECT rowid, msgid, date, \"from\", \"to\", cc, subject, mailbox, path, body FROM msgs WHERE ";
    let map = |r: &rusqlite::Row| {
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
    };
    if let Ok(id) = key.parse::<i64>() {
        return Ok(conn.query_row(&format!("{sql}rowid = ?"), [id], map).optional()?);
    }
    let key = key.trim().trim_start_matches('<').trim_end_matches('>');
    // msgid is UNINDEXED: full scan, ~tens of ms on 70k rows.
    Ok(conn.query_row(&format!("{sql}msgid = ? LIMIT 1"), [key], map).optional()?)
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
        let c = open_rw(&d.path().join("i.db"), "unicode61 remove_diacritics 2", false).unwrap();
        upsert(&c, "/a.emlx", 1, 1, "INBOX", Some(&p("a@x", "Alice <alice@x.com>", "Invoice March", "Please pay invoice 4711 by Friday", 100))).unwrap();
        upsert(&c, "/b.emlx", 1, 1, "INBOX", Some(&p("b@x", "Bob <bob@y.org>", "Lunch", "Café at noon? résumé attached", 200))).unwrap();
        upsert(&c, "/b2.emlx", 1, 1, "[Gmail]/All Mail", Some(&p("b@x", "Bob <bob@y.org>", "Lunch", "Café at noon? résumé attached", 200))).unwrap();
        (d, c)
    }

    fn q(fts: Option<&str>, regex: Option<&str>) -> Query {
        Query { fts: fts.map(Into::into), regex: regex.map(Into::into), field: Field::Any, since: None, limit: 50, sort: Sort::Rank }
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
        let e = open_rw(&d.path().join("i.db"), "porter unicode61", false).unwrap_err().to_string();
        assert!(e.contains("--rebuild"), "{e}");
        assert!(open_rw(&d.path().join("i.db"), "porter unicode61", true).is_ok());
    }

    #[test]
    fn bad_fts_query_is_friendly() {
        let (_d, c) = db();
        let e = search(&c, &q(Some("AND"), None)).unwrap_err().to_string();
        assert!(e.contains("bad search query"), "{e}");
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_fts("alice@x.com"), "\"alice@x.com\"");
        assert_eq!(normalize_fts("from:a.b@c.d invoice*"), "from:\"a.b@c.d\" invoice*");
        assert_eq!(normalize_fts("\"exact phrase\" OR foo-bar"), "\"exact phrase\" OR \"foo-bar\"");
        assert_eq!(normalize_fts("NOT (spam OR ham)"), "NOT (spam OR ham)");
        assert_eq!(normalize_fts("naïve"), "naïve");
    }
}
