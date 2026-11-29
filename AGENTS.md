# Repository Guidelines

## Project Structure

MailSearch is a Rust 2024 application for macOS. It indexes Apple Mail `.emlx` files in SQLite FTS5 and exposes search through a CLI, a terminal UI, and an MCP server.

- `src/main.rs` defines CLI commands. `src/tui.rs` and `src/mcp.rs` handle their respective interfaces.
- `src/db.rs` owns storage and search. `src/sync.rs` reconciles the index, `src/emlx.rs` parses messages, and `src/ask.rs` translates plain-English queries. `src/chunk.rs` contains the experimental message chunker.
- `README.md` covers usage. `docs/images/` holds diagrams, `launchd/` contains the watcher service template, and `spikes/ane/` holds the Core ML experiment.

## Build, Test, and Run

- `cargo run -- --help` builds the debug binary and lists commands. Use `cargo run -- tui` to search an existing index interactively.
- `cargo test` runs the full test suite. Use `cargo test db::tests::normalize` to filter by test name.
- `cargo clippy --all-targets` checks application and test code. Keep it warning-free.
- `cargo build --release` builds the optimized binary. `cargo install --path .` installs it locally.

## Coding and Testing

Use four-space indentation, `snake_case` for functions and modules, and `PascalCase` for types. Follow surrounding formatting. Share search and message lookup through `db::search` and `db::get_message`. Update both `src/config.rs` and `config.example.yaml` when adding a setting. A test checks that the example matches the defaults.

Keep Rust tests in the source module's `#[cfg(test)]` block. Name tests for the behavior they verify, such as `reconcile_adds_updates_deletes_and_filters`. Use fictional messages, a temporary database, and a scratch `mail_root` for sync tests.

## Mail Store and Index

Keep `~/Library/Mail` read-only. Reading the live store requires macOS Full Disk Access. Only `index` and `watch` write to the index database. Preserve the link between `msgs.rowid` and `files.id`. Changes to the FTS schema or tokenizer require `mailsearch index --rebuild`.

## Commits and Pull Requests

Follow the existing Conventional Commits pattern, such as `feat(ask): support month names`. In pull requests, describe the behavior change, list the checks you ran, and link relevant issues. Include a screenshot for visible TUI changes using fictional mail.
