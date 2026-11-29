# CLAUDE.md

Rust CLI/TUI/MCP server that indexes Apple Mail `.emlx` files into SQLite FTS5. See README.md for usage.

## Commands

- Test: `cargo test` (single: `cargo test db::tests::normalize`)
- Lint: `cargo clippy --all-targets` (keep it warning-free)
- Release: `cargo build --release`; install: `cargo install --path .`

## Rules

- Storage is SQLite only (decided: DuckDB FTS cannot update incrementally). Phase 2 vectors go in the same DB via `sqlite-vec`.
- All search paths (CLI, TUI, MCP) call `db::search` / `db::get_message`; add logic there, not in front ends.
- Every new setting goes in `Config` (src/config.rs) AND `config.example.yaml`; the test `example_file_parses_and_matches_defaults` enforces they match.
- Readers open the DB read-only; only `index`/`watch` write.
- Never write to `~/Library/Mail`. Test sync with a scratch `mail_root` (see `sync::tests`).
- `msgs` rowid == `files.id`. Changing the FTS schema or tokenizer needs `index --rebuild`.
- Phase 2 plan and status: tasks/todo.md.
