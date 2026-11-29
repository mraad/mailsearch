# mailsearch

Fast search for Apple Mail. Searches From, To, Cc, Subject, and body in all accounts. Supports words, phrases, prefixes, column filters, and regex. Stays in sync as new mail arrives. Works as a CLI, a TUI, and an MCP server for agents.

Mail.app search is unreliable. mailsearch reads the `.emlx` files directly and builds its own SQLite FTS5 index. It does not use Spotlight or Mail's `Envelope Index`.

Measured 2026-11-29 on a 67k-message store (Apple Silicon Mac):

| Operation | Time |
| --- | --- |
| First index (67k messages) | 25 s |
| Sync with no changes | 1.0 s |
| Word/phrase search | ~30 ms |
| Regex over all text | ~280 ms |
| New/deleted mail visible (watch) | debounce + ~0.1 s |

## Install

```sh
cargo install --path .          # puts mailsearch in ~/.cargo/bin
mailsearch config init          # optional: writes ~/.config/mailsearch/config.yaml
mailsearch index                # first full index
```

The process that runs mailsearch needs **Full Disk Access** to read `~/Library/Mail`. For a terminal: System Settings > Privacy & Security > Full Disk Access > add your terminal app. For launchd (below): add `~/.cargo/bin/mailsearch` itself.

## Search

```sh
mailsearch search invoice
mailsearch search '"exact phrase"'
mailsearch search 'invo*'                         # prefix
mailsearch search 'from:alice@example.com'        # email addresses work as-is
mailsearch search 'subject:invoice NOT paid'      # AND / OR / NOT, (parens)
mailsearch search --regex 'invoice\s+#?\d{5,}'    # regex, case-insensitive
mailsearch search --regex '(?-i)ACME' --field subject
mailsearch search invoice --regex '\$\d+' --since 90d --sort date --limit 20
mailsearch ask "from Alice Smith about the invoice 3 days ago"   # plain English, see below
mailsearch show 1     # full text of result 1 of the last search
mailsearch open 1     # open result 1 in Mail.app
```

Columns for `col:term`: `from`, `to`, `cc`, `subject`, `body`. Accents are folded (`cafe` matches `café`). Copies of one message in several mailboxes (Gmail labels) show once.

## Plain-English requests (`ask`)

`ask` turns a sentence into a search with fixed rules (no AI model, instant, deterministic). It prints the parsed query first, so you can see what it searched.

```sh
$ ms ask "emails from acme about the invoice in the last 6 months"
query: from:acme invoice · since 2026-06-02
```

| Words | Become |
| --- | --- |
| `from X`, `by X`, `to X` | `from:X` / `to:X`. X is one word or address, plus following Capitalised words (`from Alice Smith`). |
| `"a phrase"` | exact phrase |
| `or`, `not` / `without` | `OR`, `NOT` |
| `last hour`, `past 30 minutes`, `2 hours ago`, `an hour ago` | since that moment |
| `today`, `yesterday`, `3 days ago`, `2 weeks ago` | that day / that 7-day span |
| `last 10 days`, `past week`, `last month` | since then |
| `this week` (since Monday), `this month` | since then |
| `since / after / before / on YYYY-MM-DD` | date bounds |
| `Monday`, `every Monday`, `on Mondays` | that weekday, every week |
| `at 10 pm`, `10pm`, `at 22:00`, `at noon` | 22:00–22:59 (the whole hour), every day |
| `between 9 and 11 pm`, `between 9 am and 5 pm` | that span of hours |
| `mornings` (5–12), `afternoons` (12–17), `evenings` (17–22), `this morning` | that span of hours |
| filler (`the`, `email`, `about`, `find`, `anything`, ...) | ignored |

Everything else is a keyword. Not understood: month names. Weekdays and hours use this Mac's time zone, so a message sent at 10 pm in another time zone does not match `at 10 pm`. Example: `ms ask "every Monday at 10 pm"` shows `query: Mondays 22:00–22:59`.

## TUI

Run `mailsearch` (or `mailsearch tui`). Type to search; results update as you type.

| Key | Action |
| --- | --- |
| Enter | Open the selected message in Mail. In ask mode, Enter first runs the search; press it again to open. |
| Tab | Cycle mode: search → regex → ask (plain English, as in `ms ask`) |
| Up / Down | Select a result |
| PgUp / PgDn | Scroll the preview |
| Ctrl-U | Clear the query |
| Esc / Ctrl-C | Quit |

Keys are configurable (`tui.keys`).

## Agents

CLI: add `--json`. Search prints one JSON object per line: `id, msgid, date (unix), from, to, subject, mailbox, snippet, path`. Exit code: 0 = hits, 1 = no hits, 2 = error.

```sh
mailsearch search 'from:bank statement' --json --limit 5
mailsearch show '<message-id@host>' --json
```

MCP server (stdio). Tools: `search_mail`, `get_message`, `open_in_mail`.

```sh
claude mcp add mailsearch -- ~/.cargo/bin/mailsearch mcp
```

## Keep it in sync

`mailsearch watch` syncs once, then follows FSEvents on the Mail store. Run it at login with launchd:

```sh
sed "s|__HOME__|$HOME|g" launchd/local.mailsearch.plist > ~/Library/LaunchAgents/local.mailsearch.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.mailsearch.plist
tail -f ~/Library/Logs/mailsearch.log        # "+added ~updated -deleted !failed"
```

Stop it: `launchctl bootout gui/$(id -u)/local.mailsearch`.

Searches open the database read-only, so they never block the watcher.

## Configuration

`~/.config/mailsearch/config.yaml` (or `--config PATH`, or `$MAILSEARCH_CONFIG`). All keys are optional. CLI flags override the file. Unknown keys are an error. See [config.example.yaml](config.example.yaml) for every key and its default.

- `mailsearch config show` prints the effective config.
- Default excludes: `*Junk*`, `*Spam*`. Trash and Deleted Items are indexed, so deleted mail stays searchable (results show the mailbox). To index Junk/Spam too, set `exclude_mailboxes: []`. Changing include/exclude takes effect on the next sync (rows are added or removed).
- Changing `index.tokenizer` needs `mailsearch index --rebuild`.

## Limits (v1)

- Attachment contents are not indexed.
- Exchange calendar items with no mail headers are skipped (counted as `failed`).
- `.partial.emlx` files (headers + text, attachments on server) are indexed normally.
- Semantic (embedding) search is phase 2: see [tasks/todo.md](tasks/todo.md).

## Develop

```sh
cargo test
cargo clippy --all-targets
cargo build --release
```

Layout: `src/emlx.rs` parse, `src/db.rs` schema + search, `src/ask.rs` plain-English requests, `src/sync.rs` reconcile + watch, `src/tui.rs`, `src/mcp.rs`, `src/config.rs`, `src/main.rs` CLI.
