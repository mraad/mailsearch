//! MCP server over stdio or Streamable HTTP. Both use the same search functions as the CLI.

use crate::config::{Config, Field, Mode, Sort};
use crate::{db, embed};
use anyhow::{Context, Result};
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;
use std::net::Ipv4Addr;
use std::sync::Arc;

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Transport {
    Stdio,
    Http,
}

#[derive(Clone)]
pub struct MailSearch {
    cfg: Arc<Config>,
    tool_router: ToolRouter<Self>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct SearchArgs {
    /// FTS5 query: words, "exact phrase", prefix*, column filters from:/to:/cc:/subject:/body:, AND/OR/NOT. Email addresses work as-is.
    #[serde(default)]
    pub query: Option<String>,
    /// Regex (Rust syntax, case-insensitive unless (?-i)). Combined with query when both given. Full scan: slower than query.
    #[serde(default)]
    pub regex: Option<String>,
    /// Field the regex applies to: any, body, subject, from, to, cc.
    #[serde(default)]
    pub field: Option<Field>,
    /// Only mail on/after this date: YYYY-MM-DD, or "30d" for the last 30 days.
    #[serde(default)]
    pub since: Option<String>,
    /// Only this mailbox, using its exact name as shown in results.
    #[serde(default)]
    pub mailbox: Option<String>,
    /// Max results.
    #[serde(default)]
    pub limit: Option<usize>,
    /// rank (relevance) or date (newest first).
    #[serde(default)]
    pub sort: Option<Sort>,
    /// keyword (default), semantic (by meaning; uses `query` as the text), or hybrid (both).
    #[serde(default)]
    pub mode: Option<Mode>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct MsgArgs {
    /// `id` or `msgid` from search_mail results.
    pub id: String,
}

fn err(e: anyhow::Error) -> String {
    format!("{e:#}")
}

#[tool_router]
impl MailSearch {
    pub fn new(cfg: Config) -> Self {
        let mut tool_router = Self::tool_router();
        for tool in tool_router.list_all() {
            if !cfg.mcp.enabled_tools.iter().any(|t| *t == tool.name) {
                tool_router.remove_route(&tool.name);
            }
        }
        Self { cfg: Arc::new(cfg), tool_router }
    }

    fn conn(&self) -> Result<rusqlite::Connection, String> {
        db::open_ro(&self.cfg.db_path()).map_err(err)
    }

    fn message(&self, id: &str) -> Result<db::Message, String> {
        db::get_message(&self.conn()?, id).map_err(err)?.ok_or_else(|| "no such message".into())
    }

    #[tool(description = "Search the user's Apple Mail (all accounts, From/To/Cc/Subject/body). Returns JSON lines: id, msgid, date (unix), from, to, subject, mailbox, snippet, path. Give query, regex, mailbox, or a date filter. Filters can be combined. mode=semantic finds mail by meaning, hybrid combines both.")]
    async fn search_mail(&self, Parameters(a): Parameters<SearchArgs>) -> Result<String, String> {
        let text = a.query.clone().unwrap_or_default();
        let mode = a.mode.unwrap_or_default();
        let mut q = db::Query { fts: a.query, regex: a.regex, mailbox: a.mailbox, mode, ..db::Query::new(&self.cfg.search) };
        if mode != Mode::Keyword {
            // shortcut: loads the model per call (~0.35 s); cache it if agents call this in a loop.
            let embedder = embed::load(&self.cfg).map_err(err)?;
            embed::prepare(&mut q, &text, &*embedder).map_err(err)?;
        }
        q.since = a.since.as_deref().map(db::parse_since).transpose().map_err(err)?;
        q.field = a.field.unwrap_or(q.field);
        q.limit = a.limit.unwrap_or(q.limit).min(self.cfg.mcp.max_limit);
        q.sort = a.sort.unwrap_or(q.sort);
        let hits = db::search(&self.conn()?, &q).map_err(err)?;
        if hits.is_empty() {
            return Ok("no matches".into());
        }
        let mut out = String::new();
        for h in hits {
            out += &serde_json::to_string(&h).map_err(|e| e.to_string())?;
            out.push('\n');
        }
        Ok(out)
    }

    #[tool(description = "Get one message's full headers and body text as JSON, by id or msgid from search_mail.")]
    async fn get_message(&self, Parameters(a): Parameters<MsgArgs>) -> Result<String, String> {
        serde_json::to_string(&self.message(&a.id)?).map_err(|e| e.to_string())
    }

    #[tool(description = "Open a message in the Mail app on the user's screen, by id or msgid from search_mail.")]
    async fn open_in_mail(&self, Parameters(a): Parameters<MsgArgs>) -> Result<String, String> {
        let m = self.message(&a.id)?;
        crate::open_in_mail(&m).map_err(err)?;
        Ok(format!("opened: {}", m.subject))
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for MailSearch {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("mailsearch", env!("CARGO_PKG_VERSION")))
            .with_instructions("Search the user's local Apple Mail index. Use search_mail, then get_message for full text.")
    }
}

pub fn run(cfg: Config, transport: Transport, port: u16) -> Result<()> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let server = MailSearch::new(cfg);
        match transport {
            Transport::Stdio => {
                let svc = server.serve(rmcp::transport::stdio()).await?;
                svc.waiting().await?;
            }
            Transport::Http => {
                let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await
                    .with_context(|| format!("listen on 127.0.0.1:{port}"))?;
                let config = StreamableHttpServerConfig::default().enforce_origin_validation();
                let service = StreamableHttpService::new(
                    move || Ok(server.clone()),
                    Arc::new(LocalSessionManager::default()),
                    config,
                );
                let app = axum::Router::new().route_service("/mcp", service);
                eprintln!("MCP Streamable HTTP listening at http://{}/mcp", listener.local_addr()?);
                axum::serve(listener, app).await?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `mcp.enabled_tools` hides tools from agents, and `mcp.max_limit` caps what they can ask for.
    #[test]
    fn tool_filter_and_limit_cap() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config { db_path: d.path().join("i.db").to_str().unwrap().into(), ..Config::default() };
        let conn = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false).unwrap();
        for i in 0..5 {
            let p = crate::emlx::Parsed { msgid: format!("m{i}@x"), subject: format!("invoice {i}"), ..Default::default() };
            db::upsert(&conn, &format!("/{i}.emlx"), 1, 1, "INBOX", Some(&p)).unwrap();
        }
        cfg.mcp.enabled_tools = vec!["search_mail".into()];
        cfg.mcp.max_limit = 2;
        let server = MailSearch::new(cfg);
        let names: Vec<String> = server.tool_router.list_all().into_iter().map(|t| t.name.to_string()).collect();
        assert_eq!(names, ["search_mail"]);

        let args = SearchArgs { query: Some("invoice".into()), regex: None, field: None, since: None, mailbox: None, limit: Some(10_000), sort: None, mode: None };
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let out = rt.block_on(server.search_mail(Parameters(args))).unwrap();
        assert_eq!(out.lines().count(), 2, "{out}");
    }
}
