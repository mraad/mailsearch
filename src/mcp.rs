//! MCP server over stdio. Thin wrapper over the same db functions the CLI uses.

use crate::config::{Config, Field, Sort};
use crate::db;
use anyhow::Result;
use rmcp::handler::server::{router::tool::ToolRouter, wrapper::Parameters};
use rmcp::model::{Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use serde::Deserialize;
use std::sync::Arc;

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
    /// Max results.
    #[serde(default)]
    pub limit: Option<usize>,
    /// rank (relevance) or date (newest first).
    #[serde(default)]
    pub sort: Option<Sort>,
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
        for name in ["search_mail", "get_message", "open_in_mail"] {
            if !cfg.mcp.enabled_tools.iter().any(|t| t == name) {
                tool_router.remove_route(name);
            }
        }
        Self { cfg: Arc::new(cfg), tool_router }
    }

    fn conn(&self) -> Result<rusqlite::Connection, String> {
        db::open_ro(&self.cfg.db_path()).map_err(err)
    }

    #[tool(description = "Search the user's Apple Mail (all accounts, From/To/Cc/Subject/body). Returns JSON lines: id, msgid, date (unix), from, to, subject, mailbox, snippet, path. Give query, regex, or both.")]
    async fn search_mail(&self, Parameters(a): Parameters<SearchArgs>) -> Result<String, String> {
        let limit = a.limit.unwrap_or(self.cfg.search.limit).min(self.cfg.mcp.max_limit);
        let q = db::Query {
            fts: a.query,
            regex: a.regex,
            field: a.field.unwrap_or(self.cfg.search.default_field),
            since: a.since.as_deref().map(crate::parse_since).transpose().map_err(err)?,
            limit,
            sort: a.sort.unwrap_or(self.cfg.search.sort),
        };
        let hits = db::search(&self.conn()?, &q).map_err(err)?;
        if hits.is_empty() {
            return Ok("no matches".into());
        }
        let mut out = String::new();
        for mut h in hits {
            h.snippet = crate::strip_hl(&h.snippet);
            out += &serde_json::to_string(&h).map_err(|e| e.to_string())?;
            out.push('\n');
        }
        Ok(out)
    }

    #[tool(description = "Get one message's full headers and body text as JSON, by id or msgid from search_mail.")]
    async fn get_message(&self, Parameters(a): Parameters<MsgArgs>) -> Result<String, String> {
        let m = db::get_message(&self.conn()?, &a.id).map_err(err)?.ok_or("no such message")?;
        serde_json::to_string(&m).map_err(|e| e.to_string())
    }

    #[tool(description = "Open a message in the Mail app on the user's screen, by id or msgid from search_mail.")]
    async fn open_in_mail(&self, Parameters(a): Parameters<MsgArgs>) -> Result<String, String> {
        let m = db::get_message(&self.conn()?, &a.id).map_err(err)?.ok_or("no such message")?;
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

pub fn run(cfg: Config) -> Result<()> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let svc = MailSearch::new(cfg).serve(rmcp::transport::stdio()).await?;
        svc.waiting().await?;
        Ok(())
    })
}
