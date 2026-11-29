//! YAML configuration. Every key is optional; a missing file means defaults.
//! Precedence: CLI flag > YAML > built-in default (CLI overrides are applied in main.rs).

use anyhow::{Context, Result, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_YAML: &str = include_str!("../config.example.yaml");

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Apple Mail store. Unset = newest ~/Library/Mail/V*.
    pub mail_root: Option<String>,
    pub db_path: String,
    pub include_mailboxes: Vec<String>,
    pub exclude_mailboxes: Vec<String>,
    pub index: IndexCfg,
    pub watch: WatchCfg,
    pub search: SearchCfg,
    pub output: OutputCfg,
    pub tui: TuiCfg,
    pub mcp: McpCfg,
    pub semantic: SemanticCfg,
    pub answer: AnswerCfg,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct IndexCfg {
    pub threads: usize,
    pub batch_size: usize,
    pub max_body_bytes: usize,
    pub tokenizer: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchCfg {
    pub debounce_ms: u64,
    pub reconcile_on_start: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Field {
    Any,
    Body,
    Subject,
    From,
    To,
    Cc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Sort {
    Rank,
    Date,
}

/// How `search` ranks: words (FTS5), meaning (vectors), or both fused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, clap::ValueEnum, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Keyword,
    Semantic,
    Hybrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbedderKind {
    Bge,
    Nl,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SemanticCfg {
    pub enabled: bool,
    pub embedder: EmbedderKind,
    pub model_dir: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct AnswerCfg {
    pub max_messages: usize,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct SearchCfg {
    pub limit: usize,
    pub default_field: Field,
    pub sort: Sort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    Auto,
    Always,
    Never,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputCfg {
    pub json: bool,
    pub color: Color,
    pub date_format: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TuiCfg {
    pub debounce_ms: u64,
    pub preview: bool,
    pub keys: TuiKeys,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct TuiKeys {
    pub open: String,
    pub toggle_mode: String,
    pub quit: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpCfg {
    pub enabled_tools: Vec<String>,
    pub max_limit: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mail_root: None,
            db_path: "~/Library/Application Support/mailsearch/index.db".into(),
            include_mailboxes: vec![],
            // Trash / Deleted Items are indexed so deleted mail stays findable; Junk / Spam are opt-in.
            exclude_mailboxes: vec!["*Junk*".into(), "*Spam*".into()],
            index: IndexCfg::default(),
            watch: WatchCfg::default(),
            search: SearchCfg::default(),
            output: OutputCfg::default(),
            tui: TuiCfg::default(),
            mcp: McpCfg::default(),
            semantic: SemanticCfg::default(),
            answer: AnswerCfg::default(),
        }
    }
}
impl Default for SemanticCfg {
    fn default() -> Self {
        Self { enabled: false, embedder: EmbedderKind::Bge, model_dir: "~/Library/Application Support/mailsearch/models".into() }
    }
}
impl Default for AnswerCfg {
    fn default() -> Self {
        Self { max_messages: 5 }
    }
}
impl Default for IndexCfg {
    fn default() -> Self {
        Self {
            threads: 0,
            batch_size: 500,
            max_body_bytes: 1 << 20,
            // porter: English stemming, so "invoices" finds "invoice".
            tokenizer: "porter unicode61 remove_diacritics 2".into(),
        }
    }
}
impl Default for WatchCfg {
    fn default() -> Self {
        Self { debounce_ms: 2000, reconcile_on_start: true }
    }
}
impl Default for SearchCfg {
    fn default() -> Self {
        Self { limit: 50, default_field: Field::Any, sort: Sort::Rank }
    }
}
impl Default for OutputCfg {
    fn default() -> Self {
        Self { json: false, color: Color::Auto, date_format: "%Y-%m-%d %H:%M".into() }
    }
}
impl Default for TuiCfg {
    fn default() -> Self {
        Self { debounce_ms: 100, preview: true, keys: TuiKeys::default() }
    }
}
impl Default for TuiKeys {
    fn default() -> Self {
        Self { open: "enter".into(), toggle_mode: "tab".into(), quit: "esc".into() }
    }
}
impl Default for McpCfg {
    fn default() -> Self {
        Self {
            enabled_tools: vec!["search_mail".into(), "get_message".into(), "open_in_mail".into()],
            max_limit: 200,
        }
    }
}
pub fn expand(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(p),
    }
}

/// Config file path: explicit flag, then $MAILSEARCH_CONFIG, then ~/.config/mailsearch/config.yaml.
pub fn config_path(flag: Option<&Path>) -> PathBuf {
    if let Some(p) = flag {
        return p.to_path_buf();
    }
    if let Ok(p) = std::env::var("MAILSEARCH_CONFIG") {
        return expand(&p);
    }
    expand("~/.config/mailsearch/config.yaml")
}

impl Config {
    pub fn parse(yaml: &str) -> Result<Self> {
        if yaml.trim().is_empty() {
            return Ok(Self::default());
        }
        Ok(serde_yaml_ng::from_str(yaml)?)
    }

    /// Missing file = defaults. Explicit path given but missing = error.
    pub fn load(path: &Path, explicit: bool) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(s) => Self::parse(&s).with_context(|| format!("invalid config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !explicit => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
        }
    }

    pub fn db_path(&self) -> PathBuf {
        expand(&self.db_path)
    }

    pub fn mail_root(&self) -> Result<PathBuf> {
        if let Some(r) = &self.mail_root {
            return Ok(expand(r));
        }
        // Newest V<number> folder; Apple bumps it on major schema changes.
        let base = expand("~/Library/Mail");
        let best = std::fs::read_dir(&base)
            .with_context(|| format!("cannot read {} (grant Full Disk Access?)", base.display()))?
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let n = e.file_name().to_string_lossy().strip_prefix('V')?.parse::<u32>().ok()?;
                Some((n, e.path()))
            })
            .max_by_key(|(n, _)| *n);
        match best {
            Some((_, p)) => Ok(p),
            None => bail!("no ~/Library/Mail/V* folder found; set mail_root in config"),
        }
    }

    pub fn mailbox_filter(&self) -> Result<MailboxFilter> {
        Ok(MailboxFilter {
            include: build_globs(&self.include_mailboxes)?,
            exclude: build_globs(&self.exclude_mailboxes)?,
        })
    }
}

fn build_globs(pats: &[String]) -> Result<Option<GlobSet>> {
    if pats.is_empty() {
        return Ok(None);
    }
    let mut b = GlobSetBuilder::new();
    for p in pats {
        b.add(Glob::new(p).with_context(|| format!("bad mailbox glob {p:?}"))?);
    }
    Ok(Some(b.build()?))
}

pub struct MailboxFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl MailboxFilter {
    pub fn allows(&self, mailbox: &str) -> bool {
        self.include.as_ref().is_none_or(|g| g.is_match(mailbox))
            && !self.exclude.as_ref().is_some_and(|g| g.is_match(mailbox))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_default() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.search.limit, 50);
        assert_eq!(c.index.tokenizer, "porter unicode61 remove_diacritics 2");
    }

    #[test]
    fn missing_file_is_default_unless_explicit() {
        let p = Path::new("/nonexistent/mailsearch.yaml");
        assert!(Config::load(p, false).is_ok());
        assert!(Config::load(p, true).is_err());
    }

    #[test]
    fn example_file_parses_and_matches_defaults() {
        let c = Config::parse(DEFAULT_YAML).unwrap();
        let d = Config::default();
        assert_eq!(serde_json::to_value(&c).unwrap(), serde_json::to_value(&d).unwrap());
    }

    #[test]
    fn partial_merges_with_defaults() {
        let c = Config::parse("search:\n  limit: 7\n").unwrap();
        assert_eq!(c.search.limit, 7);
        assert_eq!(c.search.sort, Sort::Rank);
        assert_eq!(c.watch.debounce_ms, 2000);
    }

    #[test]
    fn unknown_key_fails() {
        let e = Config::parse("serch:\n  limit: 7\n").unwrap_err().to_string();
        assert!(e.contains("serch"), "{e}");
        assert!(Config::parse("search:\n  limt: 7\n").is_err());
    }

    #[test]
    fn tilde_expands() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand("~/a b/c.db"), PathBuf::from(home).join("a b/c.db"));
        assert_eq!(expand("/abs/x"), PathBuf::from("/abs/x"));
    }

    #[test]
    fn mailbox_filter() {
        let c = Config::default();
        let f = c.mailbox_filter().unwrap();
        assert!(f.allows("INBOX"));
        assert!(!f.allows("Junk"));
        assert!(!f.allows("[Gmail]/Spam"));
        assert!(f.allows("Trash") && f.allows("Deleted Items") && f.allows("[Gmail]/Trash"));
        // Opting in to Junk / Spam: an empty exclude list indexes everything.
        let f = Config::parse("exclude_mailboxes: []").unwrap().mailbox_filter().unwrap();
        assert!(f.allows("Junk") && f.allows("[Gmail]/Spam"));
        let c = Config::parse("include_mailboxes: [\"INBOX*\"]\nexclude_mailboxes: []").unwrap();
        let f = c.mailbox_filter().unwrap();
        assert!(f.allows("INBOX"));
        assert!(!f.allows("Sent"));
    }
}
