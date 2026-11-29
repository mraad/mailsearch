mod answer;
mod ask;
mod chunk;
mod config;
mod db;
mod embed;
mod emlx;
mod fm;
mod mcp;
mod sync;
mod tui;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::{Color, Config, Field, Mode, Sort};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// Fast full-text and regex search over Apple Mail, kept in sync with the Mail store.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Config file [default: $MAILSEARCH_CONFIG or ~/.config/mailsearch/config.yaml]
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// JSON output (one object per line for search)
    #[arg(long, global = true)]
    json: bool,
    #[arg(long, global = true, value_enum)]
    color: Option<Color>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Sync the index with the Mail store (first run indexes everything)
    Index {
        /// Drop and rebuild the index (needed after changing index.tokenizer)
        #[arg(long)]
        rebuild: bool,
    },
    /// Sync, then keep syncing as mail arrives (run from launchd)
    Watch,
    /// Embed messages for semantic search (first run embeds everything; resumable)
    Embed {
        /// Drop all vectors and embed again (needed after changing semantic.embedder)
        #[arg(long)]
        rebuild: bool,
    },
    /// Search. QUERY uses FTS5 syntax: words, "phrase", prefix*, from:bob, AND/OR/NOT
    Search {
        query: Option<String>,
        /// Regex (case-insensitive unless (?-i)); combined with QUERY when both given
        #[arg(short, long)]
        regex: Option<String>,
        /// Field for --regex
        #[arg(short, long, value_enum)]
        field: Option<Field>,
        /// Only mail on/after YYYY-MM-DD, or the last N days ("30d")
        #[arg(short, long)]
        since: Option<String>,
        /// Only this mailbox, using its exact name as shown in results
        #[arg(long)]
        mailbox: Option<String>,
        #[arg(short, long)]
        limit: Option<usize>,
        #[arg(long, value_enum)]
        sort: Option<Sort>,
        /// keyword (words), semantic (meaning; needs `mailsearch embed`), or hybrid (both)
        #[arg(long, value_enum)]
        mode: Option<Mode>,
    },
    /// Search with a plain-English request: "from alice about the invoice 3 days ago"
    Ask {
        /// The request (quote it, or pass it as several words)
        #[arg(required = true, num_args = 1..)]
        prompt: Vec<String>,
        #[arg(short, long)]
        limit: Option<usize>,
        #[arg(long, value_enum)]
        sort: Option<Sort>,
    },
    /// Answer a question from your mail with Apple's on-device model (needs `mailsearch embed`)
    Answer {
        /// The question (quote it, or pass it as several words)
        #[arg(required = true, num_args = 1..)]
        question: Vec<String>,
    },
    /// Print a message: N from the last search, or a Message-ID
    Show { key: String },
    /// Open a message in Mail.app: N from the last search, or a Message-ID
    Open { key: String },
    /// MCP server over stdio or local Streamable HTTP
    #[command(after_long_help = r#"Client setup

  Stdio (default)
    Let the client start MailSearch. Set its command to the absolute path
    of the mailsearch binary and its args to ["mcp", "--transport", "stdio"].

    claude mcp add --transport stdio mailsearch -- ~/.cargo/bin/mailsearch mcp --transport stdio

  Streamable HTTP
    Start the server and leave it running.

    mailsearch mcp --transport http

    Set the client transport to Streamable HTTP and its URL to
    http://127.0.0.1:8787/mcp. Use the URL printed at startup if you change
    the port. The listener is local to this Mac and uses no authentication.

    claude mcp add --transport http mailsearch http://127.0.0.1:8787/mcp

  Run mailsearch index first if you do not have an index yet.
  To use a custom configuration, pass --config PATH to the server command."#)]
    Mcp {
        /// Connect via a client-launched process or an HTTP listener
        #[arg(long, value_enum, default_value = "stdio")]
        transport: mcp::Transport,
        /// Listen port for HTTP on 127.0.0.1
        #[arg(long, default_value_t = 8787)]
        port: u16,
    },
    /// Interactive search (default when run with no command in a terminal)
    Tui,
    /// Write or print the YAML config
    #[command(subcommand)]
    Config(ConfigCmd),
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write the default config file
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Print the effective config
    Show,
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let cfg_path = config::config_path(cli.config.as_deref());
    // `config init` creates the file, so it must not require (or parse) an existing one.
    let init = matches!(cli.cmd, Some(Cmd::Config(ConfigCmd::Init { .. })));
    let mut cfg = if init { Config::default() } else { Config::load(&cfg_path, cli.config.is_some())? };
    if cli.json {
        cfg.output.json = true;
    }
    if let Some(c) = cli.color {
        cfg.output.color = c;
    }
    if cfg.index.threads > 0 {
        rayon::ThreadPoolBuilder::new().num_threads(cfg.index.threads).build_global()?;
    }
    let out = Out::new(&cfg);

    match cli.cmd {
        None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => tui::run(&cfg)?,
        None => {
            use clap::CommandFactory;
            Cli::command().print_help()?;
        }
        Some(Cmd::Tui) => tui::run(&cfg)?,
        Some(Cmd::Mcp { transport, port }) => mcp::run(cfg, transport, port)?,
        Some(Cmd::Index { rebuild }) => {
            let st = sync::index(&cfg, rebuild, std::io::stderr().is_terminal())?;
            if out.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                println!(
                    "scanned {} added {} updated {} deleted {} failed {} | {} messages in {:.1}s",
                    st.scanned, st.added, st.updated, st.deleted, st.failed, st.total, st.seconds
                );
            }
        }
        Some(Cmd::Watch) => {
            let mut conn = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false)?;
            sync::watch(&mut conn, &cfg)?;
        }
        Some(Cmd::Embed { rebuild }) => {
            let embedder = embed::load(&cfg)?;
            let mut conn = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false)?;
            let st = embed::sync(&mut conn, &*embedder, rebuild, std::io::stderr().is_terminal())?;
            if out.json {
                println!("{}", serde_json::to_string(&st)?);
            } else {
                println!(
                    "embedded {} messages ({} chunks), removed {} old chunks in {:.1}s with {}",
                    st.messages, st.chunks, st.removed, st.seconds, embedder.id()
                );
            }
            if !cfg.semantic.enabled {
                eprintln!("note: semantic.enabled is false, so index and watch will not embed new mail");
            }
        }
        Some(Cmd::Search { query, regex, field, since, mailbox, limit, sort, mode }) => {
            let text = query.clone().unwrap_or_default();
            let mut q = db::Query { fts: query, regex, mailbox, mode: mode.unwrap_or_default(), ..db::Query::new(&cfg.search) };
            if q.mode != Mode::Keyword {
                embed::prepare(&mut q, &text, &*embed::load(&cfg)?)?;
            }
            q.since = since.as_deref().map(db::parse_since).transpose()?;
            q.field = field.unwrap_or(q.field);
            q.limit = limit.unwrap_or(q.limit);
            q.sort = sort.unwrap_or(q.sort);
            return run_search(&cfg.db_path(), &out, &q);
        }
        Some(Cmd::Ask { prompt, limit, sort }) => {
            let mut q = ask::parse(&prompt.join(" "), chrono::Local::now(), db::Query::new(&cfg.search))?;
            // stderr, so --json stdout stays one hit per line.
            eprintln!("query: {}", ask::explain(&q, "%Y-%m-%d"));
            q.limit = limit.unwrap_or(q.limit);
            q.sort = sort.unwrap_or(q.sort);
            return run_search(&cfg.db_path(), &out, &q);
        }
        Some(Cmd::Answer { question }) => {
            let question = question.join(" ");
            // Words, names and dates from the question narrow the search; meaning does the rest.
            let base = db::Query::new(&cfg.search);
            let mut q = ask::parse(&question, chrono::Local::now(), base.clone()).unwrap_or(base);
            (q.mode, q.limit) = (Mode::Hybrid, cfg.answer.max_messages);
            embed::prepare(&mut q, &question, &*embed::load(&cfg)?)?;
            let db_path = cfg.db_path();
            let conn = db::open_ro(&db_path)?;
            let hits = db::search(&conn, &q)?;
            let _ = save_last(&last_path(), &db_path, &hits);
            if hits.is_empty() {
                eprintln!("no matching mail");
                return Ok(ExitCode::from(1));
            }
            let answer = match fm::status() {
                fm::Status::Available => fm::answer(answer::INSTRUCTIONS, &answer::prompt(&question, &answer::sources(&conn, &hits)?)),
                s => Err(anyhow::anyhow!("{s}")),
            };
            if out.json {
                let (answer, error) = match &answer {
                    Ok(a) => (Some(a.as_str()), None),
                    Err(e) => (None, Some(format!("{e:#}"))),
                };
                println!("{}", serde_json::json!({ "answer": answer, "error": error, "sources": hits }));
                return Ok(ExitCode::SUCCESS);
            }
            match &answer {
                Ok(a) => println!("{}\n", printable(a)),
                Err(e) => eprintln!("answer unavailable: {e:#}\n"),
            }
            out.hits(&hits)?;
        }
        Some(Cmd::Show { key }) => {
            let db_path = cfg.db_path();
            let conn = db::open_ro(&db_path)?;
            let m = lookup(&conn, &db_path, &last_path(), &key)?;
            if out.json {
                println!("{}", serde_json::to_string(&m)?);
            } else {
                let p = printable;
                println!(
                    "From: {}\nTo: {}\nCc: {}\nDate: {}\nSubject: {}\nMailbox: {}\nMessage-ID: {}\nPath: {}\n\n{}",
                    p(&m.from), p(&m.to), p(&m.cc), out.date(m.date), p(&m.subject), p(&m.mailbox), p(&m.msgid), p(&m.path), p(&m.body)
                );
            }
        }
        Some(Cmd::Open { key }) => {
            let db_path = cfg.db_path();
            let conn = db::open_ro(&db_path)?;
            open_in_mail(&lookup(&conn, &db_path, &last_path(), &key)?)?;
        }
        Some(Cmd::Config(ConfigCmd::Init { force })) => {
            if cfg_path.exists() && !force {
                bail!("{} exists (use --force to overwrite)", cfg_path.display());
            }
            if let Some(d) = cfg_path.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&cfg_path, config::DEFAULT_YAML)?;
            println!("wrote {}", cfg_path.display());
        }
        Some(Cmd::Config(ConfigCmd::Show)) => {
            print!("# {}\n{}", cfg_path.display(), serde_yaml_ng::to_string(&cfg)?);
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_search(db_path: &Path, out: &Out, q: &db::Query) -> Result<ExitCode> {
    let conn = db::open_ro(db_path)?;
    let hits = db::search(&conn, q)?;
    let _ = save_last(&last_path(), db_path, &hits);
    out.hits(&hits)?;
    Ok(if hits.is_empty() { ExitCode::from(1) } else { ExitCode::SUCCESS })
}

fn last_path() -> PathBuf {
    config::expand("~/Library/Caches/mailsearch/last.json")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct LastSearch {
    index: PathBuf,
    hits: Vec<CachedHit>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedHit {
    id: i64,
    msgid: String,
    path: String,
}

/// Remember which index and messages `show N` / `open N` refer to. Best effort.
fn save_last(cache: &Path, db_path: &Path, hits: &[db::Hit]) -> Result<()> {
    let last = LastSearch {
        index: db_path.canonicalize()?,
        hits: hits.iter().map(|h| CachedHit { id: h.id, msgid: h.msgid.clone(), path: h.path.clone() }).collect(),
    };
    let dir = cache.parent().context("result cache needs a parent directory")?;
    std::fs::create_dir_all(dir)?;
    // Write beside the cache, then rename: readers never see half a file, and the process id keeps
    // two searches running at once from writing the same temporary file.
    let tmp = cache.with_extension(format!("json.{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&last)?)?;
    std::fs::rename(&tmp, cache).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

/// Number = position in the last search; otherwise a Message-ID.
fn lookup(conn: &rusqlite::Connection, db_path: &Path, cache: &Path, key: &str) -> Result<db::Message> {
    if let Ok(n) = key.parse::<usize>() {
        let no_result = || format!("no result #{n} in the last search (run a fresh search or pass a Message-ID)");
        let last: LastSearch = std::fs::File::open(cache).ok()
            .and_then(|file| serde_json::from_reader(file).ok())
            .with_context(no_result)?;
        let hit = n.checked_sub(1).and_then(|i| last.hits.get(i)).with_context(no_result)?;
        let stale = "last search result is stale or belongs to a different index (run a fresh search)";
        anyhow::ensure!(last.index == db_path.canonicalize()?, "{stale}");
        return db::get_message_by_id(conn, hit.id)?
            .filter(|message| message.msgid == hit.msgid && message.path == hit.path)
            .context(stale);
    }
    db::get_message(conn, key)?.with_context(|| format!("no message {key:?}"))
}

/// Mail.app `message:` URL; falls back to opening the .emlx file.
pub fn open_in_mail(m: &db::Message) -> Result<()> {
    let target = open_target(m);
    let ok = std::process::Command::new("open").arg(&target).status()?.success();
    if !ok {
        bail!("open {target} failed");
    }
    Ok(())
}

fn open_target(m: &db::Message) -> String {
    if m.msgid.is_empty() {
        return m.path.clone();
    }
    use std::fmt::Write;
    let mut url = String::from("message://");
    for b in format!("<{}>", m.msgid).bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => url.push(b as char),
            _ => write!(url, "%{b:02X}").unwrap(),
        }
    }
    url
}

pub struct Out {
    pub json: bool,
    color: bool,
    date_format: String,
}

impl Out {
    pub fn new(cfg: &Config) -> Self {
        let color = match cfg.output.color {
            Color::Always => true,
            Color::Never => false,
            Color::Auto => std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
        };
        Self { json: cfg.output.json, color: color && !cfg.output.json, date_format: cfg.output.date_format.clone() }
    }

    pub fn date(&self, ts: i64) -> String {
        fmt_date(ts, &self.date_format)
    }

    fn hits(&self, hits: &[db::Hit]) -> Result<()> {
        let mut w = std::io::stdout().lock();
        for (i, h) in hits.iter().enumerate() {
            if self.json {
                writeln!(w, "{}", serde_json::to_string(h)?)?;
                continue;
            }
            let (b, d, r) = if self.color { ("\x1b[1m", "\x1b[2m", "\x1b[0m") } else { ("", "", "") };
            let (from, subject) = (printable(&h.from), printable(&h.subject));
            writeln!(w, "{b}{:>3}{r}  {d}{}{r}  {from}  {b}{subject}{r}", i + 1, self.date(h.date))?;
            // Sanitize first: the highlight markers survive, then become ANSI codes we chose.
            let snippet = printable(&h.snippet);
            let snip = if self.color {
                snippet.replace(db::HL_START, "\x1b[1;33m").replace(db::HL_END, "\x1b[0m")
            } else {
                db::strip_hl(&snippet)
            };
            writeln!(w, "     {d}[{}]{r} {snip}", printable(&h.mailbox))?;
        }
        Ok(())
    }
}

/// Mail text is written by strangers: drop control characters (ESC sequences can clear the screen,
/// fake output or set the clipboard) before printing to a terminal. Keeps newline, tab and the
/// snippet highlight markers. The TUI needs no filter: ratatui skips control characters.
fn printable(s: &str) -> String {
    s.chars().filter(|&c| !c.is_control() || matches!(c, '\n' | '\t' | db::HL_START | db::HL_END)).collect()
}

pub fn fmt_date(ts: i64, f: &str) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_opt(ts, 0).single() {
        Some(d) if ts > 0 => d.format(f).to_string(),
        _ => "-".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_drops_terminal_control_sequences() {
        // Clear screen, set clipboard (OSC 52), bell, delete; keep text, newline, tab, highlight markers.
        let evil = "Invoice\x1b[2J due\x1b]52;c;ZXZpbA==\x07 now\x7f\n\tok \u{1}hit\u{2}";
        assert_eq!(printable(evil), "Invoice[2J due]52;c;ZXZpbA== now\n\tok \u{1}hit\u{2}");
        assert!(!printable(evil).contains('\x1b'));
    }

    #[test]
    fn numbered_results_require_the_original_index_and_message() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join("index.db");
        let other_index = dir.path().join("other.db");
        let cache = dir.path().join("cache/last.json");
        let tokenizer = Config::default().index.tokenizer;
        let conn = db::open_rw(&index, &tokenizer, false).unwrap();
        let other = db::open_rw(&other_index, &tokenizer, false).unwrap();
        let message = emlx::Parsed { msgid: "original@example.com".into(), subject: "invoice".into(), ..Default::default() };
        for c in [&conn, &other] {
            db::upsert(c, "/mail/1.emlx", 1, 1, "INBOX", Some(&message)).unwrap();
        }

        let query = db::Query { fts: Some("invoice".into()), ..db::Query::new(&Config::default().search) };
        let hits = db::search(&conn, &query).unwrap();
        save_last(&cache, &index, &hits).unwrap();
        assert_eq!(lookup(&conn, &index, &cache, "1").unwrap().msgid, message.msgid);
        assert!(lookup(&other, &other_index, &cache, "1").is_err());
        assert_eq!(lookup(&other, &other_index, &cache, "<original@example.com>").unwrap().msgid, message.msgid);

        let rebuilt = db::open_rw(&index, &tokenizer, true).unwrap();
        db::upsert(&rebuilt, "/mail/2.emlx", 1, 1, "INBOX", Some(&message)).unwrap();
        assert!(db::get_message_by_id(&rebuilt, hits[0].id).unwrap().is_some());
        assert!(lookup(&rebuilt, &index, &cache, "1").is_err());

        std::fs::write(&cache, "[1]").unwrap();
        assert!(lookup(&conn, &index, &cache, "1").is_err());
    }

    #[test]
    fn open_url() {
        let mut m = crate::db::Message {
            id: 1, msgid: "a+b/c@x.com".into(), date: 0, from: String::new(), to: String::new(),
            cc: String::new(), subject: String::new(), mailbox: String::new(), path: "/m/1.emlx".into(), body: String::new(),
        };
        assert_eq!(super::open_target(&m), "message://%3Ca%2Bb%2Fc%40x.com%3E");
        m.msgid.clear();
        assert_eq!(super::open_target(&m), "/m/1.emlx");
    }
}
