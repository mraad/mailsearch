//! Interactive search: query box, result list, message preview. Single thread, search-as-you-type.

use crate::config::Config;
use crate::db::{self, HL_END, HL_START};
use anyhow::Result;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use regex::Regex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fts,
    Regex,
}

struct App<'a> {
    cfg: &'a Config,
    conn: rusqlite::Connection,
    query: String,
    mode: Mode,
    hits: Vec<db::Hit>,
    list: ListState,
    status: String,
    dirty: Option<Instant>,
    took: Duration,
    hl: Option<Regex>,
    preview: Option<(i64, Option<db::Message>, Text<'static>)>,
    scroll: u16,
    keys: [KeyCode; 3], // open, toggle_mode, quit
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

/// Highlight regex for the preview: the regex itself, or the plain terms of an FTS query.
fn highlighter(query: &str, mode: Mode) -> Option<Regex> {
    if mode == Mode::Regex {
        return db::build_regex(query).ok();
    }
    let terms: Vec<String> = query
        .split_whitespace()
        .filter(|t| !matches!(*t, "AND" | "OR" | "NOT"))
        .map(|t| t.rsplit(':').next().unwrap_or(t))
        .map(|t| t.trim_matches(|c: char| matches!(c, '"' | '*' | '(' | ')')))
        .filter(|t| !t.is_empty())
        .map(regex::escape)
        .collect();
    if terms.is_empty() {
        return None;
    }
    db::build_regex(&format!(r"\b(?:{})", terms.join("|"))).ok()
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
    fn search(&mut self) {
        self.dirty = None;
        let q = self.query.trim();
        if q.is_empty() {
            self.hits.clear();
            self.status.clear();
            self.hl = None;
            return;
        }
        let mut query = db::Query {
            fts: None,
            regex: None,
            field: self.cfg.search.default_field,
            since: None,
            limit: self.cfg.search.limit,
            sort: self.cfg.search.sort,
        };
        match self.mode {
            // Prefix-match the word being typed so results appear before it is complete.
            Mode::Fts if q.ends_with(|c: char| c.is_alphanumeric()) => query.fts = Some(format!("{q}*")),
            Mode::Fts => query.fts = Some(q.to_string()),
            Mode::Regex => query.regex = Some(q.to_string()),
        }
        let t = Instant::now();
        match db::search(&self.conn, &query) {
            Ok(h) => {
                self.took = t.elapsed();
                self.hits = h;
                self.status = format!("{} hits, {} ms", self.hits.len(), self.took.as_millis());
                self.list.select(if self.hits.is_empty() { None } else { Some(0) });
                self.hl = highlighter(q, self.mode);
                self.preview = None;
                self.scroll = 0;
            }
            // Keep old results while the user is mid-way through a query.
            Err(e) => self.status = format!("{e:#}"),
        }
    }

    fn selected(&self) -> Option<&db::Hit> {
        self.hits.get(self.list.selected()?)
    }

    fn load_preview(&mut self) {
        let Some(h) = self.selected() else { return };
        let id = h.id;
        if self.preview.as_ref().is_some_and(|p| p.0 == id) {
            return;
        }
        let msg = db::get_message(&self.conn, &id.to_string()).ok().flatten();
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

    fn draw(&mut self, f: &mut Frame) {
        let [top, mid, help] = Layout::vertical([Constraint::Length(3), Constraint::Min(0), Constraint::Length(1)]).areas(f.area());
        let mode = match self.mode {
            Mode::Fts => " Search ",
            Mode::Regex => " Regex ",
        };
        let input = Paragraph::new(self.query.as_str())
            .block(Block::bordered().title(mode.bold()).title_bottom(Line::from(format!(" {} ", self.status)).right_aligned()));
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
            let text = self.preview.as_ref().map(|p| p.2.clone()).unwrap_or_default();
            let p = Paragraph::new(text).wrap(Wrap { trim: false }).scroll((self.scroll, 0)).block(Block::bordered().title(" Preview "));
            f.render_widget(p, area);
        }
        let k = &self.cfg.tui.keys;
        f.render_widget(
            Line::from(format!(
                " {}: open in Mail  {}: search/regex  ↑↓: select  PgUp/PgDn: scroll preview  Ctrl-U: clear  {}: quit",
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
        let i = self.list.selected().unwrap_or(0) as isize + d;
        self.list.select(Some(i.clamp(0, self.hits.len() as isize - 1) as usize));
        self.scroll = 0;
    }

    /// Returns false to quit.
    fn key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        let [open, toggle, quit] = self.keys;
        let ctrl = mods.contains(KeyModifiers::CONTROL);
        match code {
            KeyCode::Char('c') if ctrl => return false,
            c if c == quit => return false,
            c if c == open => {
                self.load_preview();
                if let Some((_, Some(m), _)) = &self.preview
                    && let Err(e) = crate::open_in_mail(m)
                {
                    self.status = format!("{e:#}");
                }
            }
            c if c == toggle => {
                self.mode = if self.mode == Mode::Fts { Mode::Regex } else { Mode::Fts };
                self.dirty = Some(Instant::now());
            }
            KeyCode::Up => self.step(-1),
            KeyCode::Down => self.step(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(10),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(10),
            KeyCode::Char('u') if ctrl => {
                self.query.clear();
                self.dirty = Some(Instant::now());
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.dirty = Some(Instant::now());
            }
            KeyCode::Char(ch) if !ctrl => {
                self.query.push(ch);
                self.dirty = Some(Instant::now());
            }
            _ => {}
        }
        true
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
    loop {
        term.draw(|f| app.draw(f))?;
        let wait = match app.dirty {
            Some(t) => debounce.saturating_sub(t.elapsed()),
            None => Duration::from_secs(3600),
        };
        if event::poll(wait)? {
            if let Event::Key(k) = event::read()?
                && k.kind != KeyEventKind::Release
                && !app.key(k.code, k.modifiers)
            {
                return Ok(());
            }
        } else if app.dirty.is_some() {
            app.search();
        }
    }
}

pub fn run(cfg: &Config) -> Result<()> {
    let k = &cfg.tui.keys;
    let keys = [parse_key(&k.open)?, parse_key(&k.toggle_mode)?, parse_key(&k.quit)?];
    let conn = db::open_ro(&cfg.db_path())?;
    let total = db::count(&conn)?;
    let mut app = App {
        cfg,
        conn,
        query: String::new(),
        mode: Mode::Fts,
        hits: vec![],
        list: ListState::default(),
        status: format!("{total} messages indexed"),
        dirty: None,
        took: Duration::ZERO,
        hl: None,
        preview: None,
        scroll: 0,
        keys,
    };
    let mut term = ratatui::init();
    let res = event_loop(&mut term, &mut app);
    ratatui::restore();
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(parse_key("Enter").unwrap(), KeyCode::Enter);
        assert_eq!(parse_key("f5").unwrap(), KeyCode::F(5));
        assert_eq!(parse_key("q").unwrap(), KeyCode::Char('q'));
        assert!(parse_key("hyper").is_err());
    }

    #[test]
    fn highlight_terms() {
        let re = highlighter("from:bob \"pay invoice\" OR lunch*", Mode::Fts).unwrap();
        assert!(re.is_match("Lunch with Bob"));
        assert!(!re.is_match("OR"));
        assert!(highlighter("AND", Mode::Fts).is_none());
        assert!(highlighter(r"\d+", Mode::Regex).unwrap().is_match("x42"));
    }

    #[test]
    fn snippet_markers() {
        let l = snippet_line(&format!("pay {HL_START}invoice{HL_END} now"));
        let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "pay invoice now");
        assert_eq!(l.spans.len(), 3);
    }
}
