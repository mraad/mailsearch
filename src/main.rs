mod ask;
mod config;
mod db;
mod emlx;
mod mcp;
mod sync;
mod tui;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use config::{Color, Config, Field, Sort};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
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
        #[arg(short, long)]
        limit: Option<usize>,
        #[arg(long, value_enum)]
        sort: Option<Sort>,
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
    /// Print a message: N from the last search, or a Message-ID
    Show { key: String },
    /// Open a message in Mail.app: N from the last search, or a Message-ID
    Open { key: String },
    /// MCP server on stdio
    Mcp,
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
        Some(Cmd::Mcp) => mcp::run(cfg)?,
        Some(Cmd::Index { rebuild }) => {
            let mut conn = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, rebuild)?;
            let st = sync::reconcile(&mut conn, &cfg, std::io::stderr().is_terminal())?;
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
        Some(Cmd::Search { query, regex, field, since, limit, sort }) => {
            let mut q = db::Query { fts: query, regex, ..db::Query::new(&cfg.search) };
            q.since = since.as_deref().map(db::parse_since).transpose()?;
            q.field = field.unwrap_or(q.field);
            q.limit = limit.unwrap_or(q.limit);
            q.sort = sort.unwrap_or(q.sort);
            let conn = db::open_ro(&cfg.db_path())?;
            let hits = db::search(&conn, &q)?;
            save_last(&hits);
            out.hits(&hits)?;
            if hits.is_empty() {
                return Ok(ExitCode::from(1));
            }
        }
        Some(Cmd::Ask { prompt, limit, sort }) => {
            let a = ask::parse(&prompt.join(" "), chrono::Local::now());
            // stderr, so --json stdout stays one hit per line.
            eprintln!("query: {}", ask::explain(&a, "%Y-%m-%d"));
            if a.fts.is_none() && a.since.is_none() && a.until.is_none() {
                bail!("no search words or dates found in the request");
            }
            let mut q = db::Query { fts: a.fts, since: a.since, until: a.until, ..db::Query::new(&cfg.search) };
            q.limit = limit.unwrap_or(q.limit);
            q.sort = sort.unwrap_or(q.sort);
            let conn = db::open_ro(&cfg.db_path())?;
            let hits = db::search(&conn, &q)?;
            save_last(&hits);
            out.hits(&hits)?;
            if hits.is_empty() {
                return Ok(ExitCode::from(1));
            }
        }
        Some(Cmd::Show { key }) => {
            let conn = db::open_ro(&cfg.db_path())?;
            let m = lookup(&conn, &key)?;
            if out.json {
                println!("{}", serde_json::to_string(&m)?);
            } else {
                println!(
                    "From: {}\nTo: {}\nCc: {}\nDate: {}\nSubject: {}\nMailbox: {}\nMessage-ID: {}\nPath: {}\n\n{}",
                    m.from, m.to, m.cc, out.date(m.date), m.subject, m.mailbox, m.msgid, m.path, m.body
                );
            }
        }
        Some(Cmd::Open { key }) => {
            let conn = db::open_ro(&cfg.db_path())?;
            open_in_mail(&lookup(&conn, &key)?)?;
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

fn last_path() -> PathBuf {
    config::expand("~/Library/Caches/mailsearch/last.json")
}

/// Remember result ids so `show N` / `open N` work. Best effort.
fn save_last(hits: &[db::Hit]) {
    let p = last_path();
    let ids: Vec<i64> = hits.iter().map(|h| h.id).collect();
    let _ = std::fs::create_dir_all(p.parent().unwrap());
    let _ = std::fs::write(p, serde_json::to_string(&ids).unwrap_or_default());
}

/// Number = position in the last search; otherwise a Message-ID.
fn lookup(conn: &rusqlite::Connection, key: &str) -> Result<db::Message> {
    if let Ok(n) = key.parse::<usize>() {
        let ids: Vec<i64> = std::fs::read_to_string(last_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if n >= 1 && n <= ids.len() {
            return db::get_message_by_id(conn, ids[n - 1])?.context("message no longer indexed");
        }
        bail!("no result #{n} in the last search (or pass a Message-ID)");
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
            writeln!(w, "{b}{:>3}{r}  {d}{}{r}  {}  {b}{}{r}", i + 1, self.date(h.date), h.from, h.subject)?;
            let snip = if self.color {
                h.snippet.replace(db::HL_START, "\x1b[1;33m").replace(db::HL_END, "\x1b[0m")
            } else {
                db::strip_hl(&h.snippet)
            };
            writeln!(w, "     {d}[{}]{r} {snip}", h.mailbox)?;
        }
        Ok(())
    }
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
