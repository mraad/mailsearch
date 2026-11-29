//! Keep the index equal to the Mail store: full reconcile, then FSEvents-driven reconciles.

use crate::config::{Config, MailboxFilter};
use crate::{db, embed, emlx};
use anyhow::{Context, Result, ensure};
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

fn scan(root: &Path, filter: &MailboxFilter) -> Result<Vec<Entry>> {
    ensure!(root.metadata().with_context(|| format!("read mail root {}", root.display()))?.is_dir(),
        "mail root is not a directory: {}", root.display());

    let mut entries = Vec::new();
    for entry in WalkDir::new(root) {
        let e = entry?;
        if !e.file_type().is_file() || e.path().extension().is_none_or(|x| x != "emlx") {
            continue;
        }
        let mailbox = emlx::mailbox_of(e.path().strip_prefix(root)?);
        if !filter.allows(&mailbox) {
            continue;
        }
        let path = e.path().to_str().with_context(|| format!("non-UTF-8 mail path: {}", e.path().display()))?;
        let md = e.metadata()?;
        let mtime = md.modified()?.duration_since(UNIX_EPOCH)?.as_secs() as i64;
        entries.push(Entry { path: path.to_string(), mtime, size: md.len() as i64, mailbox });
    }
    Ok(entries)
}

pub fn index(cfg: &Config, rebuild: bool, progress: bool) -> Result<Stats> {
    let t = Instant::now();
    let entries = scan(&cfg.mail_root()?, &cfg.mailbox_filter()?)?;
    let mut conn = db::open_rw(&cfg.db_path(), &cfg.index.tokenizer, rebuild)?;
    let st = reconcile_entries(&mut conn, cfg, progress, entries, t)?;
    if let Some(e) = embedder(cfg) {
        embed_new(&mut conn, &*e, progress);
    }
    Ok(st)
}

/// The configured embedder when `semantic.enabled`; a load failure is reported, not fatal.
fn embedder(cfg: &Config) -> Option<Box<dyn embed::Embedder>> {
    if !cfg.semantic.enabled {
        return None;
    }
    embed::load(cfg).inspect_err(|e| eprintln!("semantic search off: {e:#}")).ok()
}

/// Embed new mail after a sync. Search by words keeps working if this fails.
fn embed_new(conn: &mut Connection, e: &dyn embed::Embedder, progress: bool) {
    match embed::sync(conn, e, false, progress) {
        Ok(st) if st.messages + st.removed > 0 => {
            eprintln!("embedded +{} messages ({} chunks) -{} old chunks ({:.2}s)", st.messages, st.chunks, st.removed, st.seconds)
        }
        Ok(_) => {}
        Err(err) => eprintln!("embed failed: {err:#}"),
    }
}

/// Make the index match the store: add new, re-parse changed (mtime/size), delete gone or now-excluded files.
/// Writes in batches so an interrupted first run keeps its progress.
pub fn reconcile(conn: &mut Connection, cfg: &Config, progress: bool) -> Result<Stats> {
    let t = Instant::now();
    let entries = scan(&cfg.mail_root()?, &cfg.mailbox_filter()?)?;
    reconcile_entries(conn, cfg, progress, entries, t)
}

fn reconcile_entries(conn: &mut Connection, cfg: &Config, progress: bool, entries: Vec<Entry>, t: Instant) -> Result<Stats> {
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
    let mut done = 0;
    for chunk in todo.chunks(cfg.index.batch_size.max(1)) {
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
        done += chunk.len();
        if progress {
            eprint!("\rindexed {done}/{total}");
        }
    }
    if progress && total > 0 {
        eprintln!();
    }
    st.total = db::count(conn)?;
    db::record_sync(conn, chrono::Utc::now().timestamp_millis())?;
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
    let embedder = embedder(cfg);
    if cfg.watch.reconcile_on_start {
        log(&reconcile(conn, cfg, std::io::stderr().is_terminal())?);
        if let Some(e) = &embedder {
            embed_new(conn, &**e, std::io::stderr().is_terminal());
        }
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
            if let Some(e) = &embedder {
                embed_new(conn, &**e, false);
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
        assert_eq!(db::last_sync(&c).unwrap(), None);
        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert_eq!((s.added, s.failed, s.total), (3, 1, 2), "Junk excluded, garbage recorded as failed");

        assert!(db::last_sync(&c).unwrap().is_some());
        db::record_sync(&c, 1).unwrap();
        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert!(db::last_sync(&c).unwrap().unwrap() > 1);
        assert_eq!((s.added, s.updated, s.deleted), (0, 0, 0), "no-op second run");

        write_emlx(&inbox.join("1.emlx"), "alphaprime-longer");
        std::fs::remove_file(inbox.join("2.emlx")).unwrap();
        let s = reconcile(&mut c, &cfg, false).unwrap();
        assert_eq!((s.updated, s.deleted, s.total), (1, 1, 1));
        let q = db::Query { fts: Some("alphaprime".into()), ..db::Query::new(&cfg.search) };
        assert_eq!(db::search(&c, &q).unwrap().len(), 1);

        let last_sync = db::last_sync(&c).unwrap();
        std::fs::rename(&root, d.path().join("offline")).unwrap();
        assert!(reconcile(&mut c, &cfg, false).is_err());
        assert!(index(&cfg, true, false).is_err());
        assert_eq!(db::count(&c).unwrap(), 1);
        assert_eq!(db::last_sync(&c).unwrap(), last_sync);
    }
}
