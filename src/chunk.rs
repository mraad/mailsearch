//! Phase 2: split a message into chunks for embedding.
//! Each chunk is "subject\n" + up to MAX_WORDS words of cleaned body, cut at paragraph, then
//! sentence, then word boundaries, with OVERLAP_WORDS words repeated from the previous chunk.
//! shortcut: sizes are in words, not model tokens; switch to the bge tokenizer when the embedding
//! step adds it (real mail averages 1.6 tokens per word after `clean`).

/// Words per chunk, subject included. Measured on 54k real messages with the bge-small tokenizer:
/// 140 words gives p50 177 / p90 251 tokens, 9.2% of chunks over 256 (180 words: 25%).
pub const MAX_WORDS: usize = 140;
/// Words repeated at the start of the next chunk, so a sentence cut in two is still found.
pub const OVERLAP_WORDS: usize = 24;
/// Chunks kept per message, so one huge newsletter does not dominate the vectors.
pub const MAX_CHUNKS: usize = 16;

/// Longest word kept. Longer "words" are entity runs, dividers, JSON or hashes: on real mail they
/// were 0.7% of words but 10% of model tokens (29 tokens each).
const MAX_WORD_CHARS: usize = 30;

/// Remove text that adds tokens but no meaning: quoted replies, reply headers, signatures, URLs,
/// leftover HTML entities, and words with no letter or digit or longer than MAX_WORD_CHARS.
pub fn clean(body: &str) -> String {
    static ENTITY: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"&#?[A-Za-z0-9]{1,10};").unwrap());
    let mut out = Vec::new();
    for line in body.lines() {
        if line == "-- " || line == "--" {
            break; // RFC 3676 signature delimiter: the rest is the signature
        }
        let t = line.trim_start();
        if t.starts_with('>') || (t.starts_with("On ") && t.trim_end().ends_with("wrote:")) {
            continue;
        }
        let line = ENTITY.replace_all(line, " ");
        let kept: Vec<&str> = line
            .split_whitespace()
            .filter(|w| !w.contains("://") && !w.starts_with("www."))
            .filter(|w| w.chars().count() <= MAX_WORD_CHARS && w.chars().any(char::is_alphanumeric))
            .collect();
        out.push(kept.join(" "));
    }
    out.join("\n")
}

/// Units that fit `budget` words: whole paragraphs, else sentences, else word windows.
fn units(text: &str, budget: usize) -> Vec<Vec<&str>> {
    let mut out = Vec::new();
    for para in text.split("\n\n") {
        let words: Vec<&str> = para.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        if words.len() <= budget {
            out.push(words);
            continue;
        }
        let mut sentence = Vec::new();
        for w in words {
            sentence.push(w);
            if w.ends_with(['.', '!', '?']) {
                out.push(std::mem::take(&mut sentence));
            }
        }
        if !sentence.is_empty() {
            out.push(sentence);
        }
    }
    // A sentence longer than the budget is cut into windows.
    out.into_iter().flat_map(|u| u.chunks(budget).map(<[&str]>::to_vec).collect::<Vec<_>>()).collect()
}

pub fn chunk(subject: &str, body: &str) -> Vec<String> {
    chunk_with(subject, body, MAX_WORDS)
}

fn chunk_with(subject: &str, body: &str, max_words: usize) -> Vec<String> {
    let subject = subject.split_whitespace().collect::<Vec<_>>().join(" ");
    let budget = max_words.saturating_sub(subject.split_whitespace().count()).max(32);
    let text = clean(body);
    let mut chunks: Vec<Vec<&str>> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    let mut fresh = 0; // words in `cur` that are not overlap from the previous chunk
    for unit in units(&text, budget) {
        if fresh > 0 && cur.len() + unit.len() > budget {
            let tail = cur[cur.len().saturating_sub(OVERLAP_WORDS)..].to_vec();
            chunks.push(std::mem::replace(&mut cur, tail));
            fresh = 0;
            if chunks.len() == MAX_CHUNKS {
                break;
            }
            // Keep the overlap only if the next unit still fits after it.
            if cur.len() + unit.len() > budget {
                cur.clear();
            }
        }
        cur.extend(unit.iter().copied());
        fresh += unit.len();
    }
    if fresh > 0 && chunks.len() < MAX_CHUNKS {
        chunks.push(cur);
    }
    if chunks.is_empty() {
        return vec![subject];
    }
    chunks.into_iter().map(|c| format!("{subject}\n{}", c.join(" "))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(n: usize, tag: &str) -> String {
        (0..n).map(|i| format!("{tag}{i}")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn short_message_is_one_chunk_with_subject() {
        assert_eq!(chunk("Lunch  on Friday?", "Are you free?\n\nSam"), vec!["Lunch on Friday?\nAre you free? Sam"]);
        assert_eq!(chunk("Only a subject", ""), vec!["Only a subject"]);
        assert_eq!(chunk("", "x"), vec!["\nx"]);
    }

    #[test]
    fn clean_drops_quotes_reply_headers_signatures_and_urls() {
        let body = "New text here, see https://x.example/a?b=1 or www.example.com\n\
                    On Mon, Nov 23, 2026 at 9:00 AM Bob <b@x> wrote:\n\
                    > old text\n  >> older\n-- \nDana\nPhone 555";
        assert_eq!(clean(body), "New text here, see or");
        let junk = "Fine&nbsp;&zwnj;&nbsp;print ------ | order A1B2C3 {\"outFields\":[\"BDNAME\"],\"statistics\":null} caf&#233;";
        assert_eq!(clean(junk), "Fine print order A1B2C3 caf");
    }

    #[test]
    fn long_message_splits_within_budget_with_overlap() {
        // Paragraph size chosen so overlap + one paragraph fits the budget (subject "Report" = 1 word).
        let n = MAX_WORDS - 1 - OVERLAP_WORDS;
        let body = format!("{}.\n\n{}.\n\n{}.", words(n, "a"), words(n, "b"), words(n, "c"));
        let cs = chunk("Report", &body);
        assert_eq!(cs.len(), 3);
        for c in &cs {
            assert!(c.starts_with("Report\n"));
            assert!(c.split_whitespace().count() <= MAX_WORDS, "{} words", c.split_whitespace().count());
        }
        // Every word is in some chunk, and chunk 2 starts with the last OVERLAP_WORDS words of paragraph a.
        let last = |t: &str| format!("{t}{}.", n - 1);
        for tag in ["a0".into(), last("a"), "b0".into(), last("b"), "c0".into(), last("c")] {
            assert!(cs.iter().any(|c| c.split_whitespace().any(|w| w == tag)), "{tag} missing");
        }
        let second: Vec<&str> = cs[1].split_whitespace().collect();
        assert_eq!((second[1].to_string(), second[OVERLAP_WORDS].to_string()), (format!("a{}", n - OVERLAP_WORDS), last("a")));
    }

    #[test]
    fn overlap_repeats_tail_of_previous_chunk() {
        // Short sentences pack into chunks; the next chunk starts with the last OVERLAP_WORDS words.
        let body = (0..60).map(|i| format!("w{i}a w{i}b w{i}c w{i}d w{i}e.")).collect::<Vec<_>>().join(" ");
        let cs = chunk("S", &body);
        assert!(cs.len() >= 2);
        let first: Vec<&str> = cs[0].split_whitespace().collect();
        let second: Vec<&str> = cs[1].split_whitespace().collect();
        let tail = &first[first.len() - OVERLAP_WORDS..];
        assert_eq!(&second[1..=OVERLAP_WORDS], tail, "second chunk starts (after subject) with the overlap");
    }

    /// Measure the chunker on the real index (one pass per unique Message-ID).
    /// `CHUNK_SAMPLE=path` also writes every 50th chunk as JSON lines, for token calibration.
    /// `CHUNK_MAX_WORDS=n` measures another chunk size.
    #[test]
    #[ignore = "reads the real index: cargo test chunk_stats -- --ignored --nocapture"]
    fn chunk_stats() {
        let max_words: usize = std::env::var("CHUNK_MAX_WORDS").ok().and_then(|v| v.parse().ok()).unwrap_or(MAX_WORDS);
        let conn = crate::db::open_ro(&crate::config::Config::default().db_path()).unwrap();
        let mut st = conn.prepare("SELECT msgid, subject, body FROM msgs").unwrap();
        let mut rows = st.query([]).unwrap();
        let (mut seen, mut counts) = (std::collections::HashSet::new(), Vec::new());
        let (mut raw_words, mut kept_words, mut n_rows, mut n_chunks, mut sample) = (0usize, 0usize, 0usize, 0usize, Vec::new());
        while let Some(r) = rows.next().unwrap() {
            n_rows += 1;
            let (msgid, subject, body): (String, String, String) = (r.get(0).unwrap(), r.get(1).unwrap(), r.get(2).unwrap());
            if !msgid.is_empty() && !seen.insert(msgid) {
                continue; // same message in another mailbox: embed once
            }
            raw_words += body.split_whitespace().count();
            kept_words += clean(&body).split_whitespace().count();
            let cs = chunk_with(&subject, &body, max_words);
            for c in &cs {
                if n_chunks % 50 == 0 {
                    sample.push(serde_json::json!({ "text": c }).to_string());
                }
                n_chunks += 1;
            }
            counts.push(cs.len());
        }
        counts.sort_unstable();
        let total: usize = counts.iter().sum();
        let pct = |p: f64| counts[((counts.len() - 1) as f64 * p) as usize];
        let capped = counts.iter().filter(|&&c| c == MAX_CHUNKS).count();
        println!("max_words {max_words}: rows {n_rows}, unique messages {}, chunks {total}", counts.len());
        println!("chunks/message: mean {:.2}, p50 {}, p90 {}, p99 {}, max {}, capped at {MAX_CHUNKS}: {capped}",
            total as f64 / counts.len() as f64, pct(0.5), pct(0.9), pct(0.99), counts[counts.len() - 1]);
        println!("cleaning keeps {:.1}% of body words", 100.0 * kept_words as f64 / raw_words.max(1) as f64);
        println!("vectors (384 x f32): {:.0} MiB; first run at 995 chunks/s: {:.1} min",
            (total * 384 * 4) as f64 / 1_048_576.0, total as f64 / 995.0 / 60.0);
        if let Ok(path) = std::env::var("CHUNK_SAMPLE") {
            std::fs::write(&path, sample.join("\n")).unwrap();
            println!("wrote {} sample chunks to {path}", sample.len());
        }
    }

    #[test]
    fn huge_sentence_is_windowed_and_chunks_are_capped() {
        let cs = chunk("Big", &words(10_000, "z"));
        assert_eq!(cs.len(), MAX_CHUNKS);
        assert!(cs.iter().all(|c| c.split_whitespace().count() <= MAX_WORDS));
    }
}
