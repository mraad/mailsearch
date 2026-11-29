//! Keep the index equal to the Mail store: full reconcile, then FSEvents-driven reconciles.

use crate::config::{Config, MailboxFilter};
use crate::{db, emlx};
use anyhow::Result;
use notify::RecursiveMode;
use notify_debouncer_full::new_debouncer;
use rayon::prelude::*;
use rusqlite::Connection;
use serde::Serialize;
use std::io::IsTerminal;
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};
use walkdir::WalkDir;

#[derive(Debug, Default, Serialize)]
pub struct Stats {
    pub scanned: usize,
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
    pub failed: usize,
    pub total: i64,
    pub seconds: f64,
}

struct Entry {
    path: String,
    mtime: i64,
    size: i64,
    mailbox: String,
}

fn scan(root: &Path, filter: &MailboxFilter) -> Vec<Entry> {
    WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file() && e.path().extension().is_some_and(|x| x == "emlx"))
        .filter_map(|e| {
            let mailbox = emlx::mailbox_of(e.path().strip_prefix(root).ok()?);
            if !filter.allows(&mailbox) {
                return None;
            }
            let md = e.metadata().ok()?;
            let mtime = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
            Some(Entry { path: e.path().to_str()?.to_string(), mtime, size: md.len() as i64, mailbox })
        })
        .collect()
}

/// Make the index match the store: add new, re-parse changed (mtime/size), delete gone or now-excluded files.
/// Writes in batches so an interrupted first run keeps its progress.
pub fn reconcile(conn: &mut Connection, cfg: &Config, progress: bool) -> Result<Stats> {
    let t = Instant::now();
    let root = cfg.mail_root()?;
    let entries = scan(&root, &cfg.mailbox_filter()?);
    let mut known = db::load_files(conn)?;
    let mut st = Stats { scanned: entries.len(), ..Default::default() };

    let todo: Vec<(Entry, bool)> = entries
        .into_iter()
        .filter_map(|e| match known.remove(&e.path) {
            Some((_, m, s)) if m == e.mtime && s == e.size => None,
            Some(_) => Some((e, true)),
            None => Some((e, false)),
        })
        .collect();

    // Whatever is left in `known` is gone from disk or filtered out.
    if !known.is_empty() {
        let tx = conn.transaction()?;
        for (id, _, _) in known.values() {
            db::delete_id(&tx, *id)?;
        }
        tx.commit()?;
        st.deleted = known.len();
    }

    let max_body = cfg.index.max_body_bytes;
    let total = todo.len();
    for (n, chunk) in todo.chunks(cfg.index.batch_size.max(1)).enumerate() {
        let parsed: Vec<_> = chunk.par_iter().map(|(e, _)| emlx::parse_file(Path::new(&e.path), max_body)).collect();
        let tx = conn.transaction()?;
        for ((e, existed), p) in chunk.iter().zip(&parsed) {
            if let Err(err) = p {
                st.failed += 1;
                eprintln!("skip {}: {err:#}", e.path);
            }
            db::upsert(&tx, &e.path, e.mtime, e.size, &e.mailbox, p.as_ref().ok())?;
            if *existed { st.updated += 1 } else { st.added += 1 }
        }
        tx.commit()?;
        if progress {
            eprint!("\rindexed {}/{total}", (n * cfg.index.batch_size + chunk.len()).min(total));
        }
    }
    if progress && total > 0 {
        eprintln!();
    }
    st.total = db::count(conn)?;
    st.seconds = t.elapsed().as_secs_f64();
    Ok(st)
}

fn log(st: &Stats) {
    if st.added + st.updated + st.deleted + st.failed > 0 {
        eprintln!(
            "{} +{} ~{} -{} !{} total {} ({:.2}s)",
            chrono::Local::now().format("%H:%M:%S"),
            st.added, st.updated, st.deleted, st.failed, st.total, st.seconds
        );
    }
}

/// Reconcile, then reconcile again after every debounced burst of changes under `*.mbox` folders.
/// shortcut: each burst re-walks the whole store (~67k stats, sub-second); switch to per-path upserts if that gets slow.
pub fn watch(conn: &mut Connection, cfg: &Config) -> Result<()> {
    let root = cfg.mail_root()?;
    if cfg.watch.reconcile_on_start {
        log(&reconcile(conn, cfg, std::io::stderr().is_terminal())?);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let mut deb = new_debouncer(Duration::from_millis(cfg.watch.debounce_ms), None, tx)?;
    deb.watch(&root, RecursiveMode::Recursive)?;
    eprintln!("watching {}", root.display());
    for res in rx {
        let relevant = match res {
            // Ignore churn in MailData (Mail's own DB, WAL); only mailbox content matters.
            Ok(events) => events.iter().any(|e| {
                e.need_rescan() || e.paths.iter().any(|p| p.to_string_lossy().contains(".mbox"))
            }),
            Err(errs) => {
                eprintln!("watch error: {errs:?}");
                true
            }
        };
        if relevant {
            match reconcile(conn, cfg, false) {
                Ok(st) => log(&st),
                Err(e) => eprintln!("sync failed: {e:#}"),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_emlx(path: &Path, subject: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let m = format!("Message-ID: <{subject}@t>\r\nFrom: a@x\r\nSubject: {subject}\r\n\r\nbody {subject}\r\n");
        std::fs::write(path, format!("{}\n{m}<plist/>", m.len())).unwrap();
    }

    #[test]
    fn reconcile_adds_updates_deletes_and_filters() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("V10");
        let inbox = root.join("ACCT/INBOX.mbox/X/Data/Messages");
        write_emlx(&inbox.join("1.emlx"), "alpha");
        write_emlx(&inbox.join("2.emlx"), "beta");
        write_emlx(&root.join("ACCT/Junk.mbox/X/Data/Messages/3.emlx"), "spammy");
        std::fs::write(inbox.join("4.emlx"), "garbage").unwrap();

        let cfg = Config {
            mail_root: Some(root.to_str().unwrap().into()),
            db_path: d.path().join("i.db").to_str().unwrap().into(),
            ..Config::default()
        };
        let mut c = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, false).unwrap();
        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert_eq!((s.added, s.failed, s.total), (3, 1, 2), "Junk excluded, garbage recorded as failed");

        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert_eq!((s.added, s.updated, s.deleted), (0, 0, 0), "no-op second run");

        write_emlx(&inbox.join("1.emlx"), "alphaprime-longer");
        std::fs::remove_file(inbox.join("2.emlx")).unwrap();
        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert_eq!((s.updated, s.deleted, s.total), (1, 1, 1));
        let q = db::Query {
            fts: Some("alphaprime".into()), regex: None, field: crate::config::Field::Any,
            since: None, limit: 10, sort: crate::config::Sort::Rank,
        };
        assert_eq!(db::search(&c, &q).unwrap().len(), 1);
    }
}
