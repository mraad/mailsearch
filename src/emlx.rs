//! Apple Mail `.emlx` parsing.
//! Format: first line = byte count N, next N bytes = RFC 822 message, rest = XML plist (ignored).
//! shortcut: attachment text is not extracted; add it if attachment search is needed.

use anyhow::{Context, Result, bail};
use mail_parser::decoders::html::html_to_text;
use mail_parser::{Address, MessageParser, PartType};
use std::borrow::Cow;
use std::path::Path;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Parsed {
    pub msgid: String,
    pub date: i64,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub body: String,
}

/// Slice out the RFC 822 bytes from raw .emlx bytes.
pub fn rfc822(raw: &[u8]) -> Result<&[u8]> {
    let nl = raw.iter().position(|&b| b == b'\n').context("no length line")?;
    let n: usize = std::str::from_utf8(&raw[..nl])?.trim().parse().context("bad length line")?;
    let start = nl + 1;
    // Some files have a stale length; clamp instead of failing.
    Ok(&raw[start..raw.len().min(start + n)])
}

fn addrs(a: Option<&Address>) -> String {
    let Some(a) = a else { return String::new() };
    a.iter()
        .map(|x| match (x.name(), x.address()) {
            (Some(n), Some(e)) => format!("{n} <{e}>"),
            (None, Some(e)) => e.to_string(),
            (Some(n), None) => n.to_string(),
            (None, None) => String::new(),
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(", ")
}

fn truncate(mut s: String, max: usize) -> String {
    s.truncate(s.floor_char_boundary(max));
    s
}

pub fn parse_bytes(raw: &[u8], max_body: usize) -> Result<Parsed> {
    let msg = MessageParser::default().parse(rfc822(raw)?).context("unparseable message")?;
    // body_text falls back to HTML-to-text when there is no text/plain part.
    let parts: Vec<Cow<str>> = (0..msg.text_body_count()).filter_map(|i| msg.body_text(i)).collect();
    // multipart/alternative senders often ship a stub text/plain ("View in browser"); index the HTML
    // text too, but only when it adds words: a full plain part plus its HTML twin is the body twice.
    let mut body = parts.join("\n");
    let mut plain = None;
    let mut has_parts = !parts.is_empty();
    for id in msg.html_body.iter().filter(|id| !msg.text_body.contains(id)) {
        if let Some(PartType::Html(h)) = msg.part(*id).map(|p| &p.body) {
            let text = html_to_text(h);
            let plain = plain.get_or_insert_with(|| word_set(&body));
            if covered(plain, &word_set(&text)) < 0.8 {
                if has_parts {
                    body.push('\n');
                }
                body.push_str(&text);
                has_parts = true;
            }
        }
    }
    let p = Parsed {
        msgid: msg.message_id().unwrap_or_default().to_string(),
        date: msg.date().map(|d| d.to_timestamp()).unwrap_or(0),
        from: addrs(msg.from()),
        to: addrs(msg.to()),
        cc: addrs(msg.cc()),
        subject: msg.subject().unwrap_or_default().to_string(),
        body: truncate(body, max_body),
    };
    if p.msgid.is_empty() && p.from.is_empty() && p.subject.is_empty() && p.body.is_empty() {
        bail!("empty message");
    }
    Ok(p)
}

/// Lowercase words of 3+ characters.
fn word_set(s: &str) -> std::collections::HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| w.chars().count() >= 3).map(str::to_lowercase).collect()
}

/// Share of `other`'s words already in `base` (1.0 when `other` has none).
fn covered(base: &std::collections::HashSet<String>, other: &std::collections::HashSet<String>) -> f64 {
    if other.is_empty() {
        return 1.0;
    }
    other.iter().filter(|w| base.contains(*w)).count() as f64 / other.len() as f64
}

pub fn parse_file(path: &Path, max_body: usize) -> Result<Parsed> {
    parse_bytes(&std::fs::read(path)?, max_body)
}

/// Pretty mailbox name from a path: the `*.mbox` components, suffix removed.
/// `<root>/<UUID>/[Gmail].mbox/All Mail.mbox/<UUID>/Data/0/Messages/1.emlx` -> `[Gmail]/All Mail`.
pub fn mailbox_of(path: &Path) -> String {
    path.components()
        .filter_map(|c| c.as_os_str().to_str()?.strip_suffix(".mbox"))
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn emlx(msg: &str) -> Vec<u8> {
        format!("{}\n{}<?xml version=\"1.0\"?><plist><dict/></plist>", msg.len(), msg).into_bytes()
    }

    #[test]
    fn plain() {
        let m = "Message-ID: <abc@x.com>\r\nFrom: Alice Doe <alice@x.com>\r\nTo: bob@y.org, Carol <c@z.net>\r\nSubject: Quarterly invoice\r\nDate: Tue, 3 Mar 2026 10:00:00 +0000\r\n\r\nPlease pay the invoice.\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert_eq!(p.msgid, "abc@x.com");
        assert_eq!(p.from, "Alice Doe <alice@x.com>");
        assert_eq!(p.to, "bob@y.org, Carol <c@z.net>");
        assert_eq!(p.subject, "Quarterly invoice");
        assert_eq!(p.date, 1772532000);
        assert!(p.body.contains("pay the invoice"));
        assert!(!p.body.contains("plist"), "plist trailer leaked into body");
    }

    #[test]
    fn quoted_printable_and_charset() {
        let m = "Message-ID: <q@x>\r\nFrom: a@x\r\nSubject: =?iso-8859-1?Q?Caf=E9?=\r\nContent-Type: text/plain; charset=iso-8859-1\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nna=EFve r=E9sum=E9\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert_eq!(p.subject, "Café");
        assert!(p.body.contains("naïve résumé"), "{}", p.body);
    }

    #[test]
    fn html_only() {
        let m = "Message-ID: <h@x>\r\nFrom: a@x\r\nSubject: hi\r\nContent-Type: text/html\r\n\r\n<html><body><p>Hello <b>world</b></p></body></html>\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert!(p.body.contains("Hello") && p.body.contains("world"), "{}", p.body);
        assert!(!p.body.contains("<b>"));
    }

    #[test]
    fn empty_plain_stub_falls_back_to_html() {
        let m = "Message-ID: <e@x>\r\nFrom: a@x\r\nContent-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\n\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>Acme <b>Heating</b></p>\r\n--B--\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert!(p.body.contains("Acme") && p.body.contains("Heating"), "{:?}", p.body);
        assert!(!p.body.contains("<b>"));
    }

    #[test]
    fn stub_plain_part_keeps_html_text() {
        let m = "Message-ID: <s2@x>\r\nFrom: a@x\r\nContent-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\n[View in browser](https://x)\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>Back-to-School <b>Sale</b> 55%</p>\r\n--B--\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert!(p.body.contains("View in browser") && p.body.contains("Sale"), "{:?}", p.body);
        assert!(!p.body.contains("<b>"));
    }

    #[test]
    fn full_plain_part_not_duplicated_by_html() {
        let m = "Message-ID: <d@x>\r\nFrom: a@x\r\nContent-Type: multipart/alternative; boundary=\"B\"\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nQuarterly report attached, revenue grew nicely.\r\n--B\r\nContent-Type: text/html\r\n\r\n<p>Quarterly <b>report</b> attached, revenue grew nicely.</p>\r\n--B--\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert_eq!(p.body.matches("Quarterly").count(), 1, "{:?}", p.body);
    }

    #[test]
    fn html_only_not_indexed_twice() {
        let m = "Message-ID: <h2@x>\r\nFrom: a@x\r\nContent-Type: text/html\r\n\r\n<p>uniqueword</p>\r\n";
        let p = parse_bytes(&emlx(m), 1 << 20).unwrap();
        assert_eq!(p.body.matches("uniqueword").count(), 1, "{:?}", p.body);
    }

    #[test]
    fn body_truncated_on_char_boundary() {
        let m = "Message-ID: <t@x>\r\nFrom: a@x\r\nContent-Type: text/plain; charset=utf-8\r\n\r\néééééé\r\n";
        let p = parse_bytes(&emlx(m), 3).unwrap();
        assert_eq!(p.body, "é");
    }

    #[test]
    fn stale_length_is_clamped() {
        let m = "Message-ID: <s@x>\r\nFrom: a@x\r\n\r\nbody\r\n";
        let raw = format!("99999\n{m}").into_bytes();
        assert_eq!(parse_bytes(&raw, 100).unwrap().msgid, "s@x");
    }

    #[test]
    fn bad_header_line_fails() {
        assert!(parse_bytes(b"xyz\nFrom: a@x\r\n\r\nhi", 100).is_err());
    }

    #[test]
    fn mailbox_name() {
        let p = Path::new("/r/6BB0/[Gmail].mbox/All Mail.mbox/A1B2/Data/0/Messages/1.emlx");
        assert_eq!(mailbox_of(p), "[Gmail]/All Mail");
        assert_eq!(mailbox_of(Path::new("/r/UUID/INBOX.mbox/X/Data/Messages/2.emlx")), "INBOX");
    }
}
