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

- [x] 56 unit tests, clippy clean
- [x] Real store (2026-11-29, Trash included): ~67,000 messages indexed in 24.8 s; no-op sync 1.0 s; index ~970 MiB
- [x] Recall vs raw `rg` on 2 words: equal (HTML parts always indexed; only miss is an img alt attribute)
- [x] Watch: add/delete visible in ~0.4 s (300 ms debounce), on a scratch store
- [x] MCP: initialize, tools/list, tools/call (success + tool error), tool filter
- [x] TUI in a pty: results, preview, mode toggle, Esc restores terminal
- [x] `open N`: URL unit-tested; `open` exits 0 (window content confirmed by user only)
- [ ] Watch against the live Mail store via launchd for a day (new mail arrives)

## Phase 2: semantic search (not started; storage stays SQLite)

- [ ] Spike: load `sqlite-vec` into bundled `rusqlite`; confirm KNN on 67k x 384 floats < 50 ms
- [ ] Pick model (`bge-small-en-v1.5` via `fastembed`); measure embed throughput on this Mac
- [x] Neural Engine spike, option 1 (ort CoreML EP vs CPU): CoreML loses, 16.8 vs 22.7 docs/s; graph splits into 38 partitions, ANE idle. See spikes/ane/RESULTS.md
- [x] Neural Engine spike, option 3 (coremltools ML Program, fp16): GPU wins, ~1,000 docs/s at 256x32 (~70 s for 67k), ~2,000 at 128x32; ANE ~300-870, beats CPU only at seq 128
- [ ] Rust: run the converted model via `objc2-core-ml` (CPU_AND_GPU for backfill); conversion stays offline (spikes/ane/coreml_spike.py)
- [ ] Measure power GPU vs ANE with `sudo powermetrics --samplers ane_power,gpu_power` (choose unit for `watch`)
- [ ] Choose seq 128 vs 256 by retrieval quality on ~20 known queries
  - Fixed input length (pad/truncate to 256 or 512 tokens): the ANE needs static shapes
  - Confirm ANE is actually used: `sudo powermetrics --samplers ane_power` during the run (CoreML EP silently falls back to CPU for unsupported ops)
  - Check vectors match CPU output (cosine > 0.99 on a sample) so the backend does not change results
  - Keep CoreML only if it wins on speed or power; CPU stays the fallback
- [ ] Fallback if bge-small maps poorly to the ANE: Apple `NLContextualEmbedding` (macOS 14+, built in, no download) via `objc2` bindings, mean-pooled; compare retrieval quality with bge-small on ~20 known queries
- [ ] Not ANE work (decided): FTS5/regex search, parsing, and sqlite-vec KNN stay on CPU
- [x] Word stems for FTS: default tokenizer is `porter unicode61 remove_diacritics 2` ("invoices" finds "invoice"); highlights use a rough stem
- [x] Chunker (`src/chunk.rs`, test-only until embeddings land): subject + up to 140 words, cut at paragraph > sentence > word, 24-word overlap, max 16 chunks; `clean` drops quotes, reply headers, signatures, URLs, HTML entities, and words with no letter/digit or over 30 chars
- [x] Measured on the real store (`cargo test --release chunk_stats -- --ignored --nocapture`): ~54,000 unique messages (~67,000 rows) -> ~232,000 chunks, mean 4.3, p50 2, p90 13; ~3,800 messages hit the cap; ~340 MiB of vectors; ~3.9 min at 995 chunks/s
- [x] Token calibration with the bge-small tokenizer: 1.6 tokens/word; at 140 words p50 177 / p90 251 tokens, 9.2% of chunks over 256 (180 words: 25%). Junk words over 30 chars were 0.7% of words but 10% of tokens, hence the filter
- [ ] Embed once per Message-ID (Gmail labels duplicate many rows)
- [ ] When the embedding step adds the bge tokenizer, cut chunks by tokens instead of words
- [ ] Schema: `chunks(id, msg_rowid, ord)` + `vecs` vec0 table keyed by chunk id; delete a message's chunks and vectors in the same transaction as `msgs`
- [ ] Ranking: message score = best chunk score (max), then hybrid with bm25 via reciprocal rank fusion; snippet = best chunk
- [ ] Backfill command `mailsearch embed` (resumable, batched, progress)
- [ ] Hook embedding into `index` / `watch` for new messages
- [ ] `search --semantic`, then hybrid (reciprocal rank fusion of bm25 + vector rank)
- [ ] Expose `semantic` in MCP `search_mail` and a TUI mode toggle
- [ ] Add `semantic` config keys (model, enabled) when the feature lands; the v1 placeholder was removed
- [ ] Tests: vector rows follow message deletes; hybrid ranking on fixtures
- [ ] README: model download size, disk use, first-run time

## Phase 3: plain-English requests

- [x] `ask` with a rule-based Rust parser (sender, recipient, keywords, phrases, OR/NOT, relative and absolute dates); `Query.until`; date-only queries
- [ ] TUI: an "ask" mode next to search/regex
- [ ] MCP: optional `ask_mail(prompt)` tool (agents can already call `search_mail`)
- [ ] Only if the rules miss real requests: model fallback (local LLM via candle/mistral.rs, or Apple Foundation Models via a Swift helper); always show the parsed query

## Later (only if needed)

- [ ] Per-path upserts in watch if full re-walk (1.1 s) becomes slow
- [ ] Attachment text (PDF/DOCX) indexing
