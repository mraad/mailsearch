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
- [x] Word stems for FTS: default tokenizer is `porter unicode61 remove_diacritics 2` ("invoices" finds "invoice"); highlights use a rough stem
- [x] `mcp --transport http`: local Streamable HTTP on 127.0.0.1 (default 8787); stdio stays default
- [x] `--mailbox` filter in search, ask ("in mailbox X", also TUI ask mode) and MCP `search_mail`
- [x] TUI title shows indexed count and last completed sync time

## Verified

- [x] 71 unit tests, clippy clean
- [x] Real store (2026-11-29, Trash included): ~67,000 messages indexed in 24.8 s; no-op sync 1.0 s; index ~970 MiB
- [x] Recall vs raw `rg` on 2 words: equal (HTML parts always indexed; only miss is an img alt attribute)
- [x] Watch: add/delete visible in ~0.4 s (300 ms debounce), on a scratch store
- [x] MCP: initialize, tools/list, tools/call (success + tool error), tool filter
- [x] TUI in a pty: results, preview, mode toggle, Esc restores terminal
- [x] `open N`: URL unit-tested; `open` exits 0 (window content confirmed by user only)
- [ ] Watch against the live Mail store via launchd for a day (new mail arrives)

## Phase 2: semantic search + on-device answers (plan approved 2026-11-29)

Decided:
- All embedding and search code is Rust. Swift is used only for Apple's Foundation Model (Swift-only API, no embedding API).
- The Foundation Model runs only from the CLI and TUI. MCP gets semantic search, never the model.
- On-device `SystemLanguageModel` only; never `PrivateCloudComputeLanguageModel` (a test enforces it).
- Nothing downloads at run time. Model conversion is an offline Python step on a connected Mac; copy the models dir to an air-gapped Mac.
- FTS5/regex search, parsing, and sqlite-vec KNN stay on CPU.

Done:
- [x] Model candidate: `bge-small-en-v1.5` as a converted Core ML ML Program (fp16, fixed shapes); the `fastembed`/ONNX path lost. See spikes/ane/RESULTS.md
- [x] Neural Engine spike, option 1 (ort CoreML EP vs CPU): CoreML loses, 16.8 vs 22.7 docs/s; graph splits into 38 partitions, ANE idle
- [x] Neural Engine spike, option 3 (coremltools ML Program, fp16): GPU wins, ~1,000 docs/s at 256x32 (~70 s for 67k), ~2,000 at 128x32; ANE ~300-870, beats CPU only at seq 128; every backend min cosine >= 0.9989 vs torch fp32
- [x] Chunker (`src/chunk.rs`, test-only until embeddings land): subject + up to 140 words, cut at paragraph > sentence > word, 24-word overlap, max 16 chunks; `clean` drops quotes, reply headers, signatures, URLs, HTML entities, and words with no letter/digit or over 30 chars
- [x] Measured on the real store (`cargo test --release chunk_stats -- --ignored --nocapture`): ~54,000 unique messages (~67,000 rows) -> ~232,000 chunks, mean 4.3, p50 2, p90 13; ~3,800 messages hit the cap; ~340 MiB of vectors; ~3.9 min at 995 chunks/s
- [x] Token calibration with the bge-small tokenizer: 1.6 tokens/word; at 140 words p50 177 / p90 251 tokens, 9.2% of chunks over 256 (180 words: 25%). Junk words over 30 chars were 0.7% of words but 10% of tokens, hence the filter

Steps (one PR each):
1. [x] Rewrite this section to the approved plan
2. [x] Spike: `sqlite-vec` 0.1.9 in bundled `rusqlite` (auto-extension in `db::open_rw`/`open_ro`). Brute-force KNN, k = 200, 384 floats, release build: 67k vectors 42 ms median (insert 1.1 s); 232k vectors (one per chunk) 148 ms median (insert 3.6 s). `cargo test --release knn_67k -- --ignored --nocapture`, `KNN_N=232000` for the chunk scale. If 148 ms is too slow in the TUI, try int8 or bit quantization with rerank in step 6
3. [x] Spike: FoundationModels from Rust. `build.rs` compiles `swift/fm.swift` with `swiftc` into a static lib (no `swift-rs`, no SwiftPM fetch); C ABI `fm_status`/`fm_context_size`/`fm_answer`/`fm_free`, wrapped in `src/fm.rs`. On this Mac: available, context 8,192 tokens, one-sentence answer 1.18 s cold, 0.51 s warm; same answers under `sandbox-exec` with all network denied. Guard test forbids `PrivateCloudCompute` in `swift/`. Build now needs Xcode (swiftc + macOS 26 SDK); run time needs macOS 26+ and Apple Intelligence on. `cargo test --release fm_hello -- --ignored --nocapture`
4. [x] `Embedder` trait + `Bge` in `src/embed.rs` (`objc2-core-ml` on CPU_AND_GPU, `tokenizers` with pure-Rust `fancy-regex`, compiled `.mlmodelc` cached beside the package) + `scripts/convert_bge.py` (writes `.mlpackage`, `tokenizer.json`, `reference.json` to `~/Library/Application Support/mailsearch/models`). Parity: token ids identical to Python on 8 fixed texts; cosine vs fp32 torch >= 0.999999. Load 0.35 s. Throughput on 1,024 real chunks: ~480-530 chunks/s on GPU (tokenize 0.11 s, model 1.87 s); CPU only 220, ALL 419, CPU_AND_NE 237. The spike's 995/s did not reproduce: Python on the same day gives 489/s, so Rust matches Python. Full store (~232k chunks) ~8 min first run. `cargo test --release bge_parity -- --ignored --nocapture`, `bge_throughput`
5. [x] `NlContextual` embedder (`objc2-natural-language`, mean-pooled, 512 dims, max 256 tokens); never calls `requestAssets`. Loads offline in 0.07-0.6 s; ~113 texts/s (one at a time). Ranks "invoice"~"hotel booking" (0.865) above "invoice"~"payment" (0.851): token vectors are not sentence embeddings. `cargo test --release nl_contextual -- --ignored --nocapture`
6. [x] Schema `chunks(id, key, ord)` + `vecs` vec0 (`db::ensure_vectors`, embedder + dim in `meta`), key = Message-ID or `#rowid` (`db::KEY_SQL`); `embed::sync` (64 messages per transaction, orphan cleanup); `mailsearch embed [--rebuild]`; `index`/`watch` embed new mail when `semantic.enabled`; `index --rebuild` drops vectors too; `semantic.*` config. Not done: cutting chunks by tokens (the word budget fits 256 tokens for ~91% of chunks; the tokenizer truncates the rest)
7. [x] Retrieval eval (`embed::tests::retrieval_eval`): known-item test on 1,000 real messages (subject -> body). MRR bge-256 0.611, bge-128 0.617, Apple NL 0.183. Default stays bge-small seq 256 (128 truncates most chunks). Full store embedded: 54,037 messages, 232,284 chunks, 581 s. Your own queries: add `~/.config/mailsearch/eval.tsv` (query<TAB>Message-ID, private) and rerun. See spikes/ane/RESULTS.md
8. [x] Semantic + hybrid (RRF, k = 60) in `db::search` (shared filters via `push_filters`); snippet = best chunk; bge query prefix; CLI `search --mode`; MCP `search_mail` `mode`; TUI Semantic mode (Tab, only when `semantic.enabled`; worker keeps the model loaded). Tests: `embed::tests::vectors_follow_messages` (label copies embedded once, filters, hybrid order, deleted mail never matches, embedder change needs rebuild)
9. [x] `mailsearch answer` (ask-parsed words + hybrid, top `answer.max_messages` -> on-device model with numbered best-chunk sources, cites [n], always prints the results, `--json`); TUI Ctrl-A (model on a background thread, answer in the preview pane); PCC guard test (step 3). `src/answer.rs`
10. [x] Docs: README §1.1 privacy (on-device only, never PCC, no run-time downloads, re-verified with network denied incl. air-gap copy), §3 requirements, §6.6 search by meaning, §7.3 answer, TUI/MCP/config/performance/limits/model choice/reference; docs/index.html; config.example.yaml
- [x] Measure power GPU vs ANE: Neural Engine 9.5 vs GPU 24.8 mJ/chunk (`scripts/sudo_powermetrics.sh`, spikes/ane/RESULTS.md)
- [ ] Run `watch` on the Neural Engine (2.6x less energy per chunk)

## Phase 3: plain-English requests

- [x] `ask` with a rule-based Rust parser (sender, recipient, keywords, phrases, OR/NOT, relative and absolute dates); `Query.until`; date-only queries
- [x] TUI: an "ask" mode next to search/regex
- [ ] MCP: optional `ask_mail(prompt)` tool (agents can already call `search_mail`)
- [ ] Only if the rules miss real requests: Foundation Model fallback for `ask` (guided generation, after step 3 of Phase 2); always show the parsed query

## Later (only if needed)

- [ ] Per-path upserts in watch if full re-walk (1.1 s) becomes slow
- [ ] Attachment text (PDF/DOCX) indexing
