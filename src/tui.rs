//! Interactive search: query box, result list, message preview. Search-as-you-type; searches run on
//! a worker thread so key handling never waits on SQLite.

use crate::config::{Config, Mode as SearchMode};
use crate::db::{self, HL_END, HL_START};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use regex::Regex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fts,
    Regex,
    /// Plain-English request, parsed by `ask::parse`. Searches on Enter, not while typing.
    Ask,
    /// By meaning (vectors). Searches on Enter. Only offered when `semantic.enabled`.
    Semantic,
}

impl Mode {
    /// Modes that search on Enter instead of while typing.
    fn on_enter(self) -> bool {
        matches!(self, Mode::Ask | Mode::Semantic)
    }
}

/// A search request: the query, and for semantic mode the text to embed on the worker.
type Request = (u64, db::Query, Option<String>);

/// Search worker with its own read-only connection. Only the newest request runs; a new request
/// interrupts the one in flight (a one-letter prefix can take ~0.5 s to rank).
struct Searcher {
    tx: mpsc::Sender<Request>,
    rx: mpsc::Receiver<(u64, Result<Vec<db::Hit>>, Duration)>,
    interrupt: rusqlite::InterruptHandle,
}

impl Searcher {
    fn spawn(cfg: &Config) -> Result<Self> {
        let conn = db::open_ro(&cfg.db_path())?;
        let interrupt = conn.get_interrupt_handle();
        let (tx, req_rx) = mpsc::channel::<Request>();
        let (res_tx, rx) = mpsc::channel();
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            // Loaded on the first semantic search and kept (Core ML model load ~0.35 s).
            let mut embedder: Option<Box<dyn crate::embed::Embedder>> = None;
            while let Ok(mut req) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                let t = Instant::now();
                let res = (|| {
                    if let Some(text) = &req.2 {
                        if embedder.is_none() {
                            embedder = Some(crate::embed::load(&cfg)?);
                        }
                        crate::embed::prepare(&mut req.1, text, &**embedder.as_ref().unwrap())?;
                    }
                    db::search(&conn, &req.1)
                })();
                if res_tx.send((req.0, res, t.elapsed())).is_err() {
                    break;
                }
            }
        });
        Ok(Self { tx, rx, interrupt })
    }
}

/// The request whose result the UI is waiting for.
struct Pending {
    id: u64,
    query: db::Query,
    /// Ask mode: the parsed query shown in the status line.
    label: Option<String>,
    /// Semantic mode: text the worker turns into the query vector.
    embed_text: Option<String>,
}

struct App<'a> {
    cfg: &'a Config,
    conn: rusqlite::Connection,
    searcher: Searcher,
    next_id: u64,
    pending: Option<Pending>,
    /// Ask mode: the request changed since the last search; Enter searches instead of opening.
    ask_edited: bool,
    query: String,
    mode: Mode,
    hits: Vec<db::Hit>,
    list: ListState,
    status: String,
    index_status: Option<(Option<i64>, i64)>,
    dirty: Option<Instant>,
    hl: Option<Regex>,
    preview: Option<(i64, Option<db::Message>, Text<'static>)>,
    scroll: u16,
    keys: [KeyCode; 3], // open, toggle_mode, quit
    /// Ctrl-A: the on-device model's answer, shown in the preview pane until the next move or search.
    answer: Option<Text<'static>>,
    answer_rx: Option<mpsc::Receiver<Result<String>>>,
}

fn parse_key(s: &str) -> Result<KeyCode> {
    let k = match s.to_ascii_lowercase().as_str() {
        "enter" => KeyCode::Enter,
        "tab" => KeyCode::Tab,
        "esc" | "escape" => KeyCode::Esc,
        "backtab" => KeyCode::BackTab,
        f if f.starts_with('f') && f[1..].parse::<u8>().is_ok() => KeyCode::F(f[1..].parse()?),
        _ => {
            let mut c = s.chars();
            match (c.next(), c.next()) {
                (Some(ch), None) => KeyCode::Char(ch),
                _ => anyhow::bail!("unknown key {s:?} in tui.keys (use enter, tab, esc, f1..f12, or one character)"),
            }
        }
    };
    Ok(k)
}

/// Highlight regex for the preview: the query's regex, or the plain terms of its FTS query.
fn highlighter(q: &db::Query) -> Option<Regex> {
    match q.regex.as_deref() {
        Some(r) => db::build_regex(r).ok(),
        None => q.fts.as_deref().and_then(db::terms_regex),
    }
}

fn spans(s: &str, hl: Option<&Regex>, base: Style) -> Line<'static> {
    let hl_style = base.add_modifier(Modifier::BOLD).yellow();
    let Some(re) = hl else { return Line::styled(s.to_string(), base) };
    let mut out = vec![];
    let mut last = 0;
    for m in re.find_iter(s) {
        if m.start() == m.end() {
            continue;
        }
        out.push(Span::styled(s[last..m.start()].to_string(), base));
        out.push(Span::styled(m.as_str().to_string(), hl_style));
        last = m.end();
    }
    out.push(Span::styled(s[last..].to_string(), base));
    Line::from(out)
}

impl<'a> App<'a> {
    fn clear_results(&mut self) {
        self.pending = None;
        self.hits.clear();
        self.list.select(None);
        self.hl = None;
        self.preview = None;
        self.scroll = 0;
    }

    /// Hand the current query to the worker; results arrive in `poll_results`.
    fn search(&mut self) {
        self.dirty = None;
        self.answer = None;
        if self.pending.is_some() {
            self.searcher.interrupt.interrupt();
        }
        let q = self.query.trim().to_string();
        if q.is_empty() {
            self.clear_results();
            self.status.clear();
            return;
        }
        let mut query = db::Query::new(&self.cfg.search);
        let mut label = None;
        let mut embed_text = None;
        match self.mode {
            Mode::Fts => query.fts = Some(prefix_last(&q)),
            Mode::Regex => query.regex = Some(q),
            Mode::Ask => {
                // Submitted with Enter, so words are complete: no prefix match.
                query = match crate::ask::parse(&q, chrono::Local::now(), query) {
                    Ok(query) => query,
                    Err(err) => {
                        self.clear_results();
                        self.status = format!("{err:#}");
                        return;
                    }
                };
                label = Some(crate::ask::explain(&query, "%Y-%m-%d"));
            }
            Mode::Semantic => {
                query.mode = SearchMode::Semantic;
                embed_text = Some(q);
                label = Some("by meaning".into());
            }
        }
        self.send(Pending { id: 0, query, label, embed_text });
    }

    fn send(&mut self, mut p: Pending) {
        self.next_id += 1;
        p.id = self.next_id;
        if self.searcher.tx.send((p.id, p.query.clone(), p.embed_text.clone())).is_err() {
            self.status = "search worker stopped".into();
            return;
        }
        self.status = "searching…".into();
        self.pending = Some(p);
    }

    /// Apply the result of the newest request; drop results of older ones.
    fn poll_results(&mut self) {
        while let Ok((id, res, took)) = self.searcher.rx.try_recv() {
            let Some(p) = self.pending.take_if(|p| p.id == id) else { continue };
            match res {
                Ok(h) => {
                    self.hits = h;
                    let stats = format!("{} hits, {} ms", self.hits.len(), took.as_millis());
                    self.status = match &p.label {
                        Some(l) => format!("{l} · {stats}"),
                        None => stats,
                    };
                    self.list.select(if self.hits.is_empty() { None } else { Some(0) });
                    self.hl = highlighter(&p.query);
                    self.preview = None;
                    self.scroll = 0;
                }
                // An interrupt meant for an older query can land on this one; run it again.
                Err(e) if format!("{e:#}").contains("interrupt") => self.send(p),
                // Keep old results while the user is mid-way through a query.
                Err(e) => self.status = format!("{e:#}"),
            }
        }
    }

    /// Ctrl-A: give the top results to the on-device model on a background thread.
    fn ask_model(&mut self) {
        if self.hits.is_empty() || self.query.trim().is_empty() {
            self.status = "search first, then Ctrl-A asks the on-device model about the results".into();
            return;
        }
        let s = crate::fm::status();
        if s != crate::fm::Status::Available {
            self.status = format!("answer unavailable: {s}");
            return;
        }
        let top = &self.hits[..self.hits.len().min(self.cfg.answer.max_messages)];
        let sources = match crate::answer::sources(&self.conn, top) {
            Ok(s) => s,
            Err(e) => {
                self.status = format!("{e:#}");
                return;
            }
        };
        let prompt = crate::answer::prompt(self.query.trim(), &sources);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(crate::fm::answer(crate::answer::INSTRUCTIONS, &prompt));
        });
        self.answer_rx = Some(rx);
        self.status = "asking the on-device model…".into();
    }

    fn poll_answer(&mut self) {
        let Some(rx) = &self.answer_rx else { return };
        let Ok(res) = rx.try_recv() else { return };
        self.answer_rx = None;
        match res {
            Ok(a) => {
                let n = self.hits.len().min(self.cfg.answer.max_messages);
                let mut lines = vec![Line::styled(format!("Answer from the on-device model (sources: results 1-{n})"), Style::new().dim()), Line::default()];
                lines.extend(a.lines().map(|l| Line::from(l.to_string())));
                self.answer = Some(Text::from(lines));
                self.status = "answer ready · ↑↓ returns to the preview".into();
            }
            Err(e) => self.status = format!("{e:#}"),
        }
    }

    fn selected(&self) -> Option<&db::Hit> {
        self.hits.get(self.list.selected()?)
    }

    fn load_preview(&mut self) {
        let Some(h) = self.selected() else {
            self.preview = None;
            self.scroll = 0;
            return;
        };
        let id = h.id;
        if self.preview.as_ref().is_some_and(|p| p.0 == id) {
            return;
        }
        let msg = db::get_message_by_id(&self.conn, id).ok().flatten();
        let hl = self.hl.as_ref();
        let text = match &msg {
            Some(m) => {
                let head = Style::new().dim();
                let mut lines = vec![
                    spans(&format!("From:    {}", m.from), hl, head),
                    spans(&format!("To:      {}", m.to), hl, head),
                ];
                if !m.cc.is_empty() {
                    lines.push(spans(&format!("Cc:      {}", m.cc), hl, head));
                }
                lines.push(Line::styled(
                    format!("Date:    {}   [{}]", crate::fmt_date(m.date, &self.cfg.output.date_format), m.mailbox),
                    head,
                ));
                lines.push(spans(&m.subject, hl, Style::new().bold()));
                lines.push(Line::default());
                // Cap: the preview is cloned and re-wrapped every frame.
                lines.extend(m.body.lines().take(2000).map(|l| spans(l, hl, Style::new())));
                Text::from(lines)
            }
            None => Text::from("message no longer indexed"),
        };
        self.preview = Some((id, msg, text));
    }

    fn refresh_index_status(&mut self) -> Result<()> {
        let last_sync = db::last_sync(&self.conn)?;
        if self.index_status.is_none_or(|(previous, _)| previous != last_sync) {
            self.index_status = Some((last_sync, db::count(&self.conn)?));
        }
        Ok(())
    }

    fn draw(&mut self, f: &mut Frame) {
        let [top, mid, help] = Layout::vertical([Constraint::Length(3), Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
        let mode = match self.mode {
            Mode::Fts => " Search ",
            Mode::Regex => " Regex ",
            Mode::Ask => " Ask ",
            Mode::Semantic => " Semantic ",
        };
        let index_status = match self.index_status {
            Some((Some(ts), total)) => {
                let synced = crate::fmt_date(ts.div_euclid(1000), "%Y-%m-%d %H:%M:%S");
                format!(" {total} indexed · synced {synced} ")
            }
            Some((None, total)) => format!(" {total} indexed · last sync unknown "),
            None => " Index status unavailable ".into(),
        };
        let input = Paragraph::new(self.query.as_str()).block(
            Block::bordered().title(mode.bold())
                .title(Line::from(index_status).right_aligned())
                .title_bottom(Line::from(format!(" {} ", self.status)).right_aligned())
        );
        f.render_widget(input, top);
        f.set_cursor_position((top.x + 1 + self.query.chars().count() as u16, top.y + 1));

        let (list_area, prev_area) = if self.cfg.tui.preview {
            let [a, b] = Layout::horizontal([Constraint::Percentage(45), Constraint::Percentage(55)]).areas(mid);
            (a, Some(b))
        } else {
            (mid, None)
        };
        let df = &self.cfg.output.date_format;
        let items: Vec<ListItem> = self
            .hits
            .iter()
            .map(|h| {
                let from = h.from.split(" <").next().unwrap_or(&h.from);
                ListItem::new(vec![
                    Line::from(vec![
                        Span::styled(crate::fmt_date(h.date, df), Style::new().dim()),
                        Span::raw("  "),
                        Span::styled(from.to_string(), Style::new().cyan()),
                    ]),
                    Line::from(Span::styled(h.subject.clone(), Style::new().bold())),
                    snippet_line(&h.snippet),
                ])
            })
            .collect();
        let list = List::new(items)
            .block(Block::bordered().title(" Results "))
            .highlight_style(Style::new().reversed())
            .highlight_symbol("▌");
        f.render_stateful_widget(list, list_area, &mut self.list);

        if let Some(area) = prev_area {
            self.load_preview();
            let text = match &self.answer {
                Some(a) => a.clone(),
                None => self.preview.as_ref().map(|p| p.2.clone()).unwrap_or_default(),
            };
            let p = Paragraph::new(text).wrap(Wrap { trim: false }).scroll((self.scroll, 0)).block(Block::bordered().title(" Preview "));
            f.render_widget(p, area);
        }
        let k = &self.cfg.tui.keys;
        f.render_widget(
            Line::from(format!(
                " {}: open in Mail (ask/semantic: search first)  {}: change mode  ↑↓: select  PgUp/PgDn: scroll  Ctrl-A: answer  Ctrl-U: clear  {}: quit",
                k.open, k.toggle_mode, k.quit
            ))
            .dim(),
            help,
        );
    }

    fn step(&mut self, d: isize) {
        if self.hits.is_empty() {
            return;
        }
        self.answer = None;
        let i = self.list.selected().unwrap_or(0) as isize + d;
        self.list.select(Some(i.clamp(0, self.hits.len() as isize - 1) as usize));
        self.scroll = 0;
    }

    /// The query or mode changed: search after the debounce, or in ask mode wait for Enter.
    fn edited(&mut self) {
        if self.query.trim().is_empty() {
            self.ask_edited = false;
            self.search();
        } else if self.mode.on_enter() {
            self.dirty = None;
            self.ask_edited = true;
            self.status = format!("{}: search", self.cfg.tui.keys.open);
        } else {
            self.dirty = Some(Instant::now());
        }
    }

    /// Returns false to quit.
    fn key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        let [open, toggle, quit] = self.keys;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Char('c') if ctrl => return false,
            c if c == quit => return false,
            c if c == open && self.mode.on_enter() && self.ask_edited => {
                self.ask_edited = false;
                self.search();
            }
            c if c == open => {
                self.load_preview();
                if let Some((_, Some(m), _)) = &self.preview
                    && let Err(e) = crate::open_in_mail(m)
                {
                    self.status = format!("{e:#}");
                }
            }
            c if c == toggle => {
                self.mode = match self.mode {
                    Mode::Fts => Mode::Regex,
                    Mode::Regex => Mode::Ask,
                    Mode::Ask if self.cfg.semantic.enabled => Mode::Semantic,
                    Mode::Ask | Mode::Semantic => Mode::Fts,
                };
                self.edited();
            }
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Char('a') if ctrl => self.ask_model(),
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                self.edited();
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.edited();
            }
            KeyCode::Char(ch) if !ctrl => {
                self.query.push(ch);
                self.edited();
            }
            _ => {}
        }
        true
    }
}

/// Prefix-match the word being typed so results appear before it is complete.
/// Leaves phrases, `col:`-only input and trailing operators alone.
fn prefix_last(q: &str) -> String {
    let last = q.split_whitespace().last().unwrap_or("");
    if q.ends_with(|c: char| c.is_alphanumeric()) && !matches!(last, "AND" | "OR" | "NOT") {
        format!("{q}*")
    } else {
        q.to_string()
    }
}

fn snippet_line(s: &str) -> Line<'static> {
    let dim = Style::new().dim();
    let mut out = vec![];
    for (i, part) in s.split(HL_START).enumerate() {
        match part.split_once(HL_END) {
            Some((hit, rest)) if i > 0 => {
                out.push(Span::styled(hit.to_string(), Style::new().yellow().bold()));
                out.push(Span::styled(rest.to_string(), dim));
            }
            _ => out.push(Span::styled(part.replace(HL_END, ""), dim)),
        }
    }
    Line::from(out)
}

fn event_loop(term: &mut DefaultTerminal, app: &mut App) -> Result<()> {
    let debounce = Duration::from_millis(app.cfg.tui.debounce_ms);
    let mut refresh_at = Instant::now();
    loop {
        app.poll_results();
        app.poll_answer();
        if Instant::now() >= refresh_at {
            if app.refresh_index_status().is_err() {
                app.index_status = None;
            }
            refresh_at = Instant::now() + Duration::from_secs(5);
        }
        if app.dirty.is_some_and(|t| t.elapsed() >= debounce) {
            app.search();
        }
        term.draw(|f| app.draw(f))?;
        let mut wait = refresh_at.saturating_duration_since(Instant::now());
        if let Some(t) = app.dirty {
            wait = wait.min(debounce.saturating_sub(t.elapsed()));
        }
        if app.pending.is_some() || app.answer_rx.is_some() {
            wait = wait.min(Duration::from_millis(20)); // check for the worker's or the model's result
        }
        if event::poll(wait)?
            && let Event::Key(k) = event::read()?
            && k.kind != KeyEventKind::Release
            && !app.key(k.code, k.modifiers)
        {
            return Ok(());
        }
    }
}

pub fn run(cfg: &Config) -> Result<()> {
    let k = &cfg.tui.keys;
    let keys = [parse_key(&k.open)?, parse_key(&k.toggle_mode)?, parse_key(&k.quit)?];
    let conn = db::open_ro(&cfg.db_path())?;
    let mut app = App {
        cfg,
        conn,
        searcher: Searcher::spawn(cfg)?,
        next_id: 0,
        pending: None,
        ask_edited: false,
        query: String::new(),
        mode: Mode::Fts,
        hits: vec![],
        list: ListState::default(),
        status: String::new(),
        index_status: None,
        dirty: None,
        hl: None,
        preview: None,
        scroll: 0,
        keys,
        answer: None,
        answer_rx: None,
    };
    let mut term = ratatui::init();
    let res = event_loop(&mut term, &mut app);
    ratatui::restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app_with_db(cfg: &Config) -> App<'_> {
        App {
            cfg,
            conn: db::open_ro(&cfg.db_path()).unwrap(),
            searcher: Searcher::spawn(cfg).unwrap(),
            next_id: 0,
            pending: None,
            ask_edited: false,
            query: String::new(),
            mode: Mode::Fts,
            hits: vec![],
            list: ListState::default(),
            status: String::new(),
            index_status: None,
            dirty: None,
            hl: None,
            preview: None,
            scroll: 0,
            keys: [KeyCode::Enter, KeyCode::Tab, KeyCode::Esc],
            answer: None,
            answer_rx: None,
        }
    }

    fn wait(app: &mut App) {
        let t = Instant::now();
        while app.pending.is_some() && t.elapsed() < Duration::from_secs(5) {
            app.poll_results();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.pending.is_none(), "no result: {}", app.status);
    }

    #[test]
    fn worker_search_and_newest_query_wins() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { db_path: d.path().join("i.db").to_str().unwrap().into(), ..Config::default() };
        let c = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false).unwrap();
        for (i, subj) in ["Invoice March", "Lunch plans"].iter().enumerate() {
            let p = crate::emlx::Parsed { msgid: format!("{i}@x"), subject: subj.to_string(), date: i as i64 + 1, to: "Witt".into(), body: "hello".into(), ..Default::default() };
            let mailbox = if i == 0 { "Sent Mail" } else { "INBOX" };
            db::upsert(&c, &format!("/{i}.emlx"), 1, 1, mailbox, Some(&p)).unwrap();
        }
        let mut app = app_with_db(&cfg);
        app.query = "invo".into();
        app.search();
        assert_eq!(app.status, "searching…", "search must not block the caller");
        wait(&mut app);
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.hits[0].subject, "Invoice March");

        app.query = "inv".into();
        app.search();
        app.query = "lun".into();
        app.search();
        wait(&mut app);
        assert_eq!(app.hits.len(), 1);
        assert_eq!(app.hits[0].subject, "Lunch plans", "older result must not overwrite newer");

        app.load_preview();
        assert!(app.preview.is_some());
        app.list.select(None);
        app.load_preview();
        assert!(app.preview.is_none(), "a deselected result must clear the preview");

        app.mode = Mode::Ask;
        app.list.select(Some(0));
        app.load_preview();
        assert!(app.preview.is_some());
        app.key(KeyCode::Char('u'), KeyModifiers::CONTROL);
        assert!(app.hits.is_empty() && app.pending.is_none());
        assert!(app.list.selected().is_none() && app.preview.is_none());

        for ch in "the email about lunch".chars() {
            app.key(KeyCode::Char(ch), KeyModifiers::NONE);
        }
        assert!(app.dirty.is_none() && app.pending.is_none(), "ask mode must not search while typing");
        assert_eq!(app.status, "enter: search");
        app.key(KeyCode::Enter, KeyModifiers::NONE);
        wait(&mut app);
        assert_eq!(app.hits.len(), 1, "{}", app.status);
        assert_eq!(app.hits[0].subject, "Lunch plans");
        assert!(app.status.starts_with("lunch · 1 hits"), "{}", app.status);
        assert!(!app.ask_edited, "a second Enter opens the message instead of searching again");

        app.query = "Show last sent email to Witt".into();
        app.search();
        wait(&mut app);
        assert_eq!(app.hits.len(), 1, "{}", app.status);
        assert_eq!(app.hits[0].subject, "Lunch plans");

        app.query = r#"Show last email to Witt in mailbox "Sent Mail""#.into();
        app.search();
        wait(&mut app);
        assert_eq!(app.hits.len(), 1, "{}", app.status);
        assert_eq!(app.hits[0].subject, "Invoice March");
        assert!(app.status.contains(r#"mailbox:"Sent Mail""#), "{}", app.status);

        app.load_preview();
        assert!(app.preview.is_some());
        app.query = "the email about".into();
        app.search();
        assert!(app.hits.is_empty() && app.pending.is_none());
        assert!(app.list.selected().is_none() && app.preview.is_none());
        assert_eq!(app.status, "no search words or dates found in the request");

        app.query = "last 999999999 months".into();
        app.search();
        assert!(app.pending.is_none());
        assert_eq!(app.status, "relative date is out of range");
    }

    #[test]
    fn prefix_rules() {
        assert_eq!(prefix_last("invo"), "invo*");
        assert_eq!(prefix_last("invoice NOT"), "invoice NOT");
        assert_eq!(prefix_last("\"pay invoice\""), "\"pay invoice\"");
        assert_eq!(prefix_last("from:acme"), "from:acme*");
    }

    #[test]
    fn semantic_mode_only_when_enabled_and_ctrl_a_needs_results() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config { db_path: d.path().join("i.db").to_str().unwrap().into(), ..Config::default() };
        db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false).unwrap();
        let modes = |cfg: &Config| {
            let mut app = app_with_db(cfg);
            (0..4).map(|_| { app.key(KeyCode::Tab, KeyModifiers::NONE); app.mode as u8 }).collect::<Vec<_>>()
        };
        let (fts, regex, ask, sem) = (Mode::Fts as u8, Mode::Regex as u8, Mode::Ask as u8, Mode::Semantic as u8);
        assert_eq!(modes(&cfg), [regex, ask, fts, regex], "no semantic mode while semantic.enabled is false");
        cfg.semantic.enabled = true;
        assert_eq!(modes(&cfg), [regex, ask, sem, fts]);

        let mut app = app_with_db(&cfg);
        app.key(KeyCode::Char('a'), KeyModifiers::CONTROL);
        assert!(app.answer_rx.is_none() && app.status.starts_with("search first"), "{}", app.status);
    }

    #[test]
    fn keys() {
        assert_eq!(parse_key("Enter").unwrap(), KeyCode::Enter);
        assert_eq!(parse_key("f5").unwrap(), KeyCode::F(5));
        assert_eq!(parse_key("q").unwrap(), KeyCode::Char('q'));
        assert!(parse_key("hyper").is_err());
    }

    #[test]
    fn highlight_terms() {
        let q = |fts: Option<&str>, regex: Option<&str>| db::Query {
            fts: fts.map(Into::into),
            regex: regex.map(Into::into),
            ..db::Query::new(&crate::config::SearchCfg::default())
        };
        let re = highlighter(&q(Some("from:bob \"pay invoice\" OR lunch*"), None)).unwrap();
        assert!(re.is_match("Lunch with Bob"));
        assert!(!re.is_match("OR"));
        assert!(highlighter(&q(Some("AND"), None)).is_none());
        assert!(highlighter(&q(None, Some(r"\d+"))).unwrap().is_match("x42"));
    }

    #[test]
    fn snippet_markers() {
        let l = snippet_line(&format!("pay {HL_START}invoice{HL_END} now"));
        let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "pay invoice now");
        assert_eq!(l.spans.len(), 3);
    }
}
