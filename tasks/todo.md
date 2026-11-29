# mailsearch todo

## v1 (done)

- [x] `index`: walk store, diff (path, mtime, size), parallel parse, batched writes, delete gone/excluded
- [x] `watch`: reconcile on start, FSEvents, debounce, ignore MailData churn
- [x] `search`: FTS5 (words, phrases, prefix, col:term, AND/OR/NOT), auto-quote emails/punctuation, bm25 + date
- [x] `search --regex` with `--field`, combinable with FTS, case-insensitive default
- [x] `open N` (message:// URL, .emlx fallback), `show N|msgid`
- [x] `--json` everywhere, exit codes 0/1/2, color only on TTY
- [x] `mcp`: search_mail, get_message, open_in_mail; `mcp.enabled_tools` filter
- [x] `tui`: search-as-you-type, preview with highlights, configurable keys
- [x] YAML config with defaults, `config init/show`, deny unknown keys
- [x] launchd plist, README
- [x] Empty text/plain stub falls back to HTML part (found by recall check vs rg)

## Verified

- [x] 33 unit tests, clippy clean
- [x] Real store: ~39,000 messages indexed in 14 s; no-op sync 1.1 s
- [x] Recall vs raw `rg` on 2 words: equal (HTML parts always indexed; only miss is an img alt attribute)
- [x] Watch: add/delete visible in ~0.4 s (300 ms debounce), on a scratch store
- [x] MCP: initialize, tools/list, tools/call (success + tool error), tool filter
- [x] TUI in a pty: results, preview, mode toggle, Esc restores terminal
- [x] `open N`: URL unit-tested; `open` exits 0 (window content confirmed by user only)
- [ ] Watch against the live Mail store via launchd for a day (new mail arrives)

## Phase 2: semantic search (not started; storage stays SQLite)

- [ ] Spike: load `sqlite-vec` into bundled `rusqlite`; confirm KNN on 67k x 384 floats < 50 ms
- [ ] Pick model (`bge-small-en-v1.5` via `fastembed`); measure embed throughput on this Mac
- [ ] Schema: `vecs` vec0 table keyed by `msgs` rowid; delete in the same transaction as `msgs`
- [ ] Backfill command `mailsearch embed` (resumable, batched, progress)
- [ ] Hook embedding into `index` / `watch` for new messages
- [ ] `search --semantic`, then hybrid (reciprocal rank fusion of bm25 + vector rank)
- [ ] Expose `semantic` in MCP `search_mail` and a TUI mode toggle
- [ ] Wire `semantic.enabled` / `semantic.model` config keys (parsed, ignored in v1)
- [ ] Tests: vector rows follow message deletes; hybrid ranking on fixtures
- [ ] README: model download size, disk use, first-run time

## Later (only if needed)

- [ ] Per-path upserts in watch if full re-walk (1.1 s) becomes slow
- [ ] Attachment text (PDF/DOCX) indexing
