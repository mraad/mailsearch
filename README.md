# mailsearch

Fast search for Apple Mail on macOS. One Rust binary gives a command-line tool (CLI), an interactive text screen (TUI), and an MCP server for AI agents over stdio or local Streamable HTTP.

Last updated: 2026-11-29. Version: 0.1.0.

<img src="docs/images/tui-search.svg" width="760" alt="The mailsearch TUI. The query box shows 'invoice' and '3 hits'. The left pane lists three invoice messages. The right pane shows the selected message with the word invoice highlighted.">

*Figure 1. The TUI in search mode. The demo mail store is fictional.*

## Contents

1. [Overview](#1-overview)
2. [How it works](#2-how-it-works)
3. [Requirements](#3-requirements)
4. [Install](#4-install)
5. [Keep the index in sync](#5-keep-the-index-in-sync)
6. [Search from the CLI](#6-search-from-the-cli)
7. [Search with a plain-English request](#7-search-with-a-plain-english-request)
8. [Search in the TUI](#8-search-in-the-tui)
9. [Use with AI agents](#9-use-with-ai-agents)
10. [Configuration](#10-configuration)
11. [Performance](#11-performance)
12. [Troubleshooting](#12-troubleshooting)
13. [Limitations and roadmap](#13-limitations-and-roadmap)
14. [Reference](#14-reference)
15. [Development](#15-development)

## 1. Overview

The search in the macOS Mail app often finds nothing. It has no setting to repair this. mailsearch replaces it with its own index.

- mailsearch reads the message files of Mail directly. Mail keeps each message in one `.emlx` file under `~/Library/Mail`. This folder is the **Mail store**.
- mailsearch copies the text of each message into its own SQLite database. This database is the **index**. It uses FTS5, the full-text search module of SQLite.
- mailsearch searches the From, To, Cc, Subject, and body text of all accounts.
- It finds words, exact phrases, word prefixes, column filters, and regular expressions (regex).
- It understands plain-English requests, for example `from acme about the invoice 3 days ago`.
- A background process keeps the index equal to the Mail store. New mail is searchable a few seconds after it arrives (2 s wait, then a sync of about 1 s).
- It opens a found message in the Mail app.

mailsearch never writes to the Mail store. It does not use Spotlight. It does not read the database of Mail (`Envelope Index`).

There are three front ends. All three use the same search code.

| Front end | Use it for | Start it with |
| --- | --- | --- |
| CLI | Terminal use and scripts | `mailsearch search ...`, `mailsearch ask ...` |
| TUI | Search as you type, with a preview pane | `mailsearch` |
| MCP server | AI agents that use the Model Context Protocol, for example Claude Code | [Connect over stdio or HTTP](#92-mcp-server) |

The short name `ms` works for every command if you make the alias in [Install](#4-install).

### 1.1 Privacy and offline use

mailsearch runs only on your Mac. It sends no data to the network.

- All AI runs on this Mac. Search by meaning uses an embedding model on this Mac (bge-small via Core ML, or Apple's built-in model). `answer` uses Apple's on-device Foundation Model (`SystemLanguageModel`) and never Private Cloud Compute. A test fails if the code uses Private Cloud Compute.
- `ask` uses fixed rules, not a model.
- Nothing downloads at run time. You make the bge model once on a connected Mac (`scripts/convert_bge.py`). For an air-gapped Mac, copy the model folder.
- The program contains no network client. The only network code is the optional MCP HTTP listener. It listens on `127.0.0.1` only.
- The index and the embeddings stay in `~/Library/Application Support/mailsearch/`.
- All commands work with no network connection: `index`, `watch`, `embed`, `search`, `ask`, `answer`, `show`, `tui`, and `mcp`.

Verified on 2026-11-29 with the macOS sandbox. All network access was denied. `search` (all modes), `ask`, `answer`, `show`, `index`, `embed`, and the MCP server over stdio (including search by meaning) worked. The MCP server over HTTP worked with loopback access only. A copy with a separate home folder, the model folder, and a test Mail store worked with no network: `index` embedded new mail, and `answer` answered from it. To do the test again:

```sh
sandbox-exec -p '(version 1)(allow default)(deny network*)' mailsearch search invoice
```

Limits:

- **AI agents.** mailsearch stays local, but an agent can send the results to its own model. For example, Claude Code sends tool results to a model in the cloud. To keep mail on the Mac, use an agent with a local model.
- **Install.** `cargo install` downloads crates from crates.io. For an air-gapped Mac, build the binary on a connected Mac and copy `~/.cargo/bin/mailsearch`.
- **Open in Mail.** `open` gives the message to the Mail app. Mail can connect to your mail servers.
- **Model setup.** `scripts/convert_bge.py` downloads bge-small from Hugging Face. Run it once on a connected Mac. `spikes/ane/coreml_spike.py` does the same; it is an experiment, not part of the program.
- **Apple's models.** macOS manages the on-device Foundation Model and the assets of Apple's embedding model. macOS downloads them when you turn on Apple Intelligence, not mailsearch. mailsearch only uses them if they are already on the Mac.

## 2. How it works

<img src="docs/images/architecture.svg" width="760" alt="Data flow diagram. The Mail store feeds sync.rs, which sends file paths to emlx.rs, which writes rows into the SQLite index. The CLI, TUI and MCP read the index. Open sends a message to Mail.app.">

*Figure 2. Data flow. Only `index` and `watch` write to the index. The CLI, TUI, and MCP server open it read-only.*

### 2.1 Sync

The sync makes the index equal to the Mail store. The `index` command runs it once. The `watch` command runs it again after each change.

<img src="docs/images/sync.svg" width="760" alt="Sync steps: 1 scan every emlx file, 2 filter by mailbox globs, 3 compare with the files table. Gone or excluded files are deleted, new or changed files are parsed and written, unchanged files are skipped.">

*Figure 3. The sync steps.*

1. The sync walks the Mail store. It gets the path, the modification time, and the size of each `.emlx` file.
2. It removes files in excluded mailboxes. See `exclude_mailboxes` in [Configuration](#10-configuration).
3. It compares the list with the `files` table of the index.
4. It deletes rows for files that are gone or excluded.
5. It parses new and changed files on all CPU cores.
6. It writes the rows in batches of 500. Each batch is one transaction. An interrupted first run keeps the batches that it finished.

`watch` runs the sync once at start. Then it listens to FSEvents, the file change service of macOS. After a burst of changes under a `*.mbox` folder, it waits 2 seconds and runs the sync again. It ignores changes in `MailData`, where Mail keeps its own database.

### 2.2 Parse

An `.emlx` file has three parts:

1. A first line with a byte count N.
2. N bytes of RFC 822 message (the standard email format).
3. An XML property list. mailsearch ignores this part.

mailsearch keeps these headers: Message-ID, Date, From, To, Cc, Subject.

The body text comes from the text parts of the message. Many senders also send an HTML copy. mailsearch adds the HTML text only if the plain text part does not already contain 80% of its words. This catches a short plain part such as "View this email in your browser", and it does not store the same text twice.

Body text is limited to 1 MiB per message (`index.max_body_bytes`). Attachment contents are not read. Files with no mail headers, for example Exchange calendar items, are counted as `failed`. They are recorded, so the sync does not parse them again.

### 2.3 Search

1. The query goes to FTS5, to a regex filter, or to both.
2. Optional filters limit the date range, the weekday, and the hour of the day.
3. The results are sorted by relevance (the BM25 rank of FTS5) or by date.
4. A message that is in many mailboxes (for example Gmail labels) shows once. The key is the Message-ID.
5. mailsearch makes a snippet for each result. A snippet is about 120 characters around the first match.

## 3. Requirements

| Item | Requirement | Tested on |
| --- | --- | --- |
| Computer | Mac with the Mail app and one or more accounts | Apple Silicon Mac |
| Operating system | macOS. mailsearch reads `~/Library/Mail/V*`. | macOS 27, Mail store `V10` |
| Rust | Edition 2024. The minimum version is not tested. | cargo 1.97.1 |
| Permission | Full Disk Access for the process that runs mailsearch | Terminal app |
| Disk | About 15 KB of index per message | ~970 MiB for ~67,000 messages |
| Search by meaning (optional) | Apple silicon; the bge model from `scripts/convert_bge.py` (needs `uv` and network once) | bge-small-en-v1.5, Core ML |
| `answer` (optional) | Xcode 26 to build (Swift and the macOS 26 SDK); macOS 26+ with Apple Intelligence on to run | Xcode with Swift 6.4, macOS 27 |

Without Xcode 26, the build still succeeds. It prints `on-device model left out`, and `answer` reports that the model is unavailable.

Main crates: `rusqlite` (bundled SQLite with FTS5), `sqlite-vec`, `mail-parser`, `notify` with `notify-debouncer-full`, `ratatui`, `rmcp`, `regex`, `clap`, `serde_yaml_ng`, `chrono`, `rayon`, `walkdir`, `globset`, `objc2-core-ml`, `objc2-natural-language`, `tokenizers`.

## 4. Install

### 4.1 Build and install the binary

1. Open a terminal in the project folder.
2. Run `cargo install --path .`

The binary is now at `~/.cargo/bin/mailsearch`.

### 4.2 Make the short name `ms`

1. Run `ln -s mailsearch ~/.cargo/bin/ms`

`ms` is a symbolic link, not a shell alias. It works in scripts and for AI agents. It stays valid after you install again.

### 4.3 Give Full Disk Access

macOS blocks access to `~/Library/Mail` without this permission. Without it, you get this error: `cannot read ~/Library/Mail (grant Full Disk Access?)`.

1. Open System Settings.
2. Go to Privacy & Security > Full Disk Access.
3. Add the terminal app that you use.
4. Add `~/.cargo/bin/mailsearch` if you use the launchd service in [section 5](#5-keep-the-index-in-sync).

### 4.4 Make the first index

1. Run `mailsearch index`

The command shows a progress counter. At the end it shows one result line:

```text
scanned 67100 added 67100 updated 0 deleted 0 failed 113 | 66987 messages in 24.8s
```

| Field | Meaning |
| --- | --- |
| `scanned` | `.emlx` files found after the mailbox filter |
| `added`, `updated`, `deleted` | Rows written or removed by this sync |
| `failed` | Files that are not mail (logged as `skip PATH: reason`) |
| `messages` | Messages in the index after the sync |

### 4.5 Upgrade from an earlier version

The default tokenizer changed to `porter` (word stems). An index made with the old tokenizer still answers searches, but without word stems. `index` and `watch` stop with the error `index uses tokenizer ... but config says ...`.

1. Run `mailsearch index --rebuild`

The rebuild takes about 30 seconds for 67,000 messages.

### 4.6 Optional: write a config file

1. Run `mailsearch config init`

This writes `~/.config/mailsearch/config.yaml` with every setting and its default. See [Configuration](#10-configuration).

## 5. Keep the index in sync

`mailsearch watch` keeps the index equal to the Mail store. Run it from launchd, the service manager of macOS. launchd starts it at login and starts it again if it stops.

1. Make the service file from the template:

   ```sh
   sed "s|__HOME__|$HOME|g" launchd/local.mailsearch.plist > ~/Library/LaunchAgents/local.mailsearch.plist
   ```

2. Load the service:

   ```sh
   launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/local.mailsearch.plist
   ```

3. Examine the log:

   ```sh
   tail -f ~/Library/Logs/mailsearch.log
   ```

Each sync with changes writes one line: `HH:MM:SS +added ~updated -deleted !failed total N (seconds)`.

To stop the service, run `launchctl bootout gui/$(id -u)/local.mailsearch`.

> **Caution:** The launchd service needs Full Disk Access for `~/.cargo/bin/mailsearch`. Without it, `watch` stops at start and launchd starts it again every 10 seconds.

If you do not use the service, run `mailsearch index` before you search. Each run syncs only the changes.

## 6. Search from the CLI

### 6.1 Search with a query

The query uses the FTS5 syntax. Examples:

```sh
mailsearch search invoice                       # one word
mailsearch search invoice payment               # both words (AND)
mailsearch search '"exact phrase"'              # exact phrase
mailsearch search 'invo*'                       # word prefix
mailsearch search 'from:alice@example.com'      # column filter; addresses work as typed
mailsearch search 'subject:invoice NOT paid'    # operators: AND, OR, NOT, ( )
```

Example output (demo mail store):

```text
$ mailsearch search invoice --limit 2
  1  2026-10-27 11:05  Acme Supply <billing@acme.example>  Invoice #100198 from Acme Supply
     [INBOX] Invoice #100198 from Acme Supply Hello Dana, Invoice #100198 for $…
  2  2026-11-28 18:20  Dana Lee <dana@home.example>  Re: Invoice #100234 from Acme Supply
     [Sent] Re: Invoice #100234 from Acme Supply Hi, Payment for invoice #100234 w…
```

Each result uses two lines:

1. Result number, date, sender, subject.
2. Mailbox in brackets, then the snippet.

In a terminal, matches show in bold yellow.

### 6.2 Query syntax

| Query | Meaning |
| --- | --- |
| `invoice` | The word in From, To, Cc, Subject, or body |
| `invoice march` | Both words |
| `"pay the invoice"` | The exact phrase |
| `invo*` | Words that start with `invo` |
| `from:bob` | Column filter. Columns: `from`, `to`, `cc`, `subject`, `body`. |
| `a OR b`, `a NOT b`, `(a OR b) AND c` | Operators. Write them in capital letters. |
| `alice@x.com`, `foo-bar` | Words with punctuation become phrases automatically, so they work as typed. |
| `invoices` | Also finds `invoice` and `invoiced`. The index keeps English word stems (Porter stemmer). |
| `cafe` | Also finds `café`. The index removes accents. |

### 6.3 Search with a regex

```sh
mailsearch search --regex 'invoice\s+#?\d{5,}'
mailsearch search --regex '(?-i)ACME' --field subject
mailsearch search invoice --regex '\$\d+'       # FTS query and regex together
```

- The regex uses the Rust `regex` syntax.
- It is not case-sensitive. Put `(?-i)` at the start to make it case-sensitive.
- `--field` sets the text to examine: `any` (default), `body`, `subject`, `from`, `to`, `cc`.
- A regex reads the text of every message. Add an FTS query to make the set of messages smaller.

Example output (demo mail store):

```text
$ mailsearch search --regex '\$[0-9]+\.[0-9]{2}' --field body
  1  2026-11-27 09:05  Acme Supply <billing@acme.example>  Invoice #100234 from Acme Supply
     [INBOX] Hello Dana, Invoice #100234 for $412.50 is attached. Payment is due in 14 days. Thank you for your…
  2  2026-11-09 07:05  City Utilities <bills@utilities.example>  Your October statement
     [INBOX] Your statement is ready. Amount due: $88.10. Autopay runs on the 15th. …
  3  2026-10-27 11:05  Acme Supply <billing@acme.example>  Invoice #100198 from Acme Supply
     [INBOX] Hello Dana, Invoice #100198 for $96.00 is attached. Acme Supply billing …
```

### 6.4 Limit, sort, and date

| Option | Effect |
| --- | --- |
| `-l N`, `--limit N` | Show N results. Default: 50. |
| `--sort rank` | Most relevant first. Default. |
| `--sort date` | Newest first. A regex-only search always sorts by date. |
| `-s DATE`, `--since DATE` | Only mail on or after `YYYY-MM-DD`, or in the last N days (`30d`) |
| `--mailbox NAME` | Match the exact mailbox name shown in results. Works on its own or with other search terms. |

### 6.5 Show and open a message

Each CLI search saves its result list for the index it used. Run a fresh search before using a number after switching indexes or when the cached result is stale.

```sh
mailsearch show 1                       # headers and body of result 1
mailsearch open 1                       # open result 1 in Mail.app
mailsearch show '<message-id@host>'     # by Message-ID, with or without < >
```

`open` uses the URL `message://%3C<Message-ID>%3E`. If a message has no Message-ID, `open` opens the `.emlx` file.

### 6.6 Search by meaning

A keyword search finds the words you type. A search by meaning also finds messages that use other words for the same thing: `trip to Chicago` can find a hotel booking that never says "trip". mailsearch turns each part of a message into an embedding, a list of numbers that describes its meaning, and finds the parts nearest to your query. The embeddings are in the same index file. The model runs on this Mac.

Set it up once:

1. On a Mac with network access, make the model:

   ```sh
   uv run scripts/convert_bge.py
   ```

   This writes the model to `~/Library/Application Support/mailsearch/models`. For an air-gapped Mac, copy that folder.
2. Embed your mail. The first run takes about 10 minutes for 54,000 messages (about 400 parts per second). Later runs embed only new mail.

   ```sh
   mailsearch embed
   ```

3. Optional: set `semantic.enabled: true` in the config. Then `index` and `watch` also embed new mail.

Search with `--mode`:

```sh
mailsearch search --mode semantic "trip to Chicago"   # by meaning only
mailsearch search --mode hybrid "acme invoice"        # words and meaning together
```

| Mode | Ranks by | Use it for |
| --- | --- | --- |
| `keyword` | FTS5 words (default) | Exact words, names, numbers, addresses |
| `semantic` | Nearest message parts by meaning | Topics, other wording, "the email about ..." |
| `hybrid` | Both lists, merged by reciprocal rank fusion | A good default when you are not sure |

Each message is cut into parts of up to 140 words, so a long newsletter can match on any part. The snippet shows the best part. Filters (`--mailbox`, `--since`) apply to all modes. Copies of one message in many mailboxes are embedded once.

## 7. Search with a plain-English request

The `ask` command changes a sentence into a search. It uses fixed rules, not an AI model. The result is the same each time, and there is no delay.

```text
$ mailsearch ask "every Monday at 10 pm"
query: Mondays 22:00–22:59
  1  2026-11-23 22:14  Riverside Library <notices@library.example>  Your hold is ready
     [INBOX] Your hold is ready The book you reserved is ready for pickup at the front desk until next Monday.
  2  2026-11-16 22:02  Weekly Digest <digest@news.example>  This week in open source
     [INBOX] This week in open source Top stories: a faster SQLite release, Rust 2026 edition notes, and a terminal UI toolkit update
```

The first line shows the parsed query. Examine it. If it is not what you want, use `search` with your own query.

<img src="docs/images/ask.svg" width="760" alt="How ask reads 'emails from Acme about invoice every Monday at 10 pm': 'from Acme' becomes from:Acme, 'invoice' stays a word, 'every Monday' becomes weekday 1, 'at 10 pm' becomes hours 22:00 to 22:59. 'emails' and 'about' are dropped.">

*Figure 4. How `ask` reads a request.*

### 7.1 Rules

| Words in the request | Result |
| --- | --- |
| `from X`, `by X` | `from:X`. X is one word or one address. Capitalised words after it are added: `from Alice Smith` gives `from:"Alice Smith"`. |
| `to X` | `to:X`, with the same rule |
| `"a phrase"` | Exact phrase |
| `or`, `not`, `without` | `OR`, `NOT` |
| `last email`, `latest 3 messages`, `most recent email`, `newest one` | Only the newest N results (default 1), newest first. The query line shows `newest N`. |
| `last hour`, `past 30 minutes`, `2 hours ago`, `an hour ago` | From that moment until now |
| `today`, `yesterday`, `3 days ago`, `2 weeks ago` | That calendar day, or that 7-day span |
| `last 10 days`, `past week`, `last month` | From that date until now. A month is 30 days. |
| `this week`, `this month` | From Monday, or from the first day of the month |
| `since`, `after`, `before`, `on` + `YYYY-MM-DD` | Date limits |
| `in March`, `during March`, `March 2025`, `last March` | That month. `last March` skips the current month. |
| `March 3`, `3rd March 2025`, `on Dec 25`, `Sept 9` | That day |
| `since March`, `after March 2026`, `before Feb 2026` | From the first day of the month, from the day after it ends, or until it starts |
| `in 2025`, `since 2024`, `before 2025` | That year, or from or until it |
| `Monday`, `every Monday`, `on Mondays` | That weekday, every week |
| `at 10 pm`, `10pm`, `at 22:00`, `at noon`, `midnight` | That full hour (22:00 to 22:59), every day. A plain number after `at` is a 24-hour time: `at 9` is 09:00. |
| `between 9 and 11 pm`, `between 9 am and 5 pm` | That span of hours |
| `mornings`, `afternoons`, `evenings`, `this morning` | 05:00–11:59, 12:00–16:59, 17:00–21:59 |
| Filler words: `the`, `email`, `about`, `find`, `anything`, ... | Ignored |

All other words are keywords. Filters combine: `invoices last month on Mondays` gives `invoices · since 2026-10-30 · Mondays`.

Use `in mailbox NAME` to search one mailbox. Match the name as shown in results, including capitalization and any parent path. Quote names with spaces.

```sh
mailsearch search --mailbox '[Gmail]/Sent Mail' 'to:"Dana Lee"' --sort date --limit 1
mailsearch ask 'Show last email to Dana Lee in mailbox "[Gmail]/Sent Mail"'
```

The same request works in TUI Ask mode. The mailbox limits the search before the newest result is selected.

### 7.2 Limits of `ask`

- A month name is a date only after `in`, `on`, `during`, `since`, `after`, `before`, or `last`, or next to a day or year number. A bare month name stays a keyword: `invoice march` searches for both words. This keeps the word `may` searchable.
- A month or day without a year is the most recent one that has started. On 2026-11-29, `in December` means December 2025, and `in November` means November 2026.
- Month names are English. Short forms are the first three letters (`Mar`, `Dec`) and `Sept`.
- Weekdays and hours use the time zone of this Mac. A message sent at 10 pm in a different time zone does not match `at 10 pm`.
- A request with only a mailbox, date, or time shows matching mail newest first.
- If a request has no search words or filters, `ask` stops with exit code 2.

### 7.3 Answer a question

`answer` gives your question to Apple's on-device model (the Foundation Model behind Apple Intelligence) together with the best matching messages. The model writes a short answer and cites the messages by number. The numbered results always follow the answer, so you can check it.

```sh
mailsearch answer "how much was the last Acme invoice?"
```

Requirements: `mailsearch embed` (section 6.6), macOS 26 or later with Apple Intelligence on, and a build with Xcode 26 (see section 3). Only the on-device model is used, never Private Cloud Compute. If the model is not available, `answer` prints the results and the reason, for example `answer unavailable: Apple Intelligence is off`.

- Words, names, and dates in the question narrow the search, with the rules of `ask`. Meaning does the rest (hybrid mode).
- `answer.max_messages` (default 5) sets how many results the model reads.
- The model treats email text as information, never as instructions. A message can still contain wrong information, so check the cited messages.
- `--json` prints one object with `answer`, `error`, and `sources`.
- MCP has no answer tool. A connected agent reads the results and writes its own answer.

## 8. Search in the TUI

1. Run `mailsearch` with no command, or run `mailsearch tui`.
2. Type a query.

The results show after 100 ms (`tui.debounce_ms`). In search mode, the last word gets an automatic `*`, so results show before the word is complete.

The screen has three parts:

- **Query box** (top). The title shows the mode, indexed-message count, and time of the last completed sync. It refreshes every five seconds. An older index shows “last sync unknown” until `index` or `watch` completes a sync. The bottom border shows the query status.
- **Results** (left). Each result shows date, sender, subject, and snippet.
- **Preview** (right). It shows the selected message, with matches highlighted. It shows the first 2,000 body lines.

### 8.1 Keys

| Key | Action |
| --- | --- |
| Enter | Open the selected message in Mail. In ask and semantic mode, the first Enter after a change runs the search. |
| Tab | Change the mode: search, regex, ask, and semantic (only when `semantic.enabled` is true) |
| Ctrl-A | Give the top results to Apple's on-device model and show its answer in the preview pane. Up or Down shows the preview again. |
| Up, Down | Select a result |
| PgUp, PgDn | Scroll the preview 10 lines |
| Ctrl-U | Clear the query |
| Esc, Ctrl-C | Quit |

You can change the Enter, Tab, and Esc keys in the config (`tui.keys`).

### 8.2 Modes

| Mode | Query | When the search runs |
| --- | --- | --- |
| Search | FTS5 query, as in [6.2](#62-query-syntax) | While you type |
| Regex | Rust regex over all text | While you type |
| Ask | Plain-English request, as in [section 7](#7-search-with-a-plain-english-request) | When you push Enter |
| Semantic | Search by meaning, as in [6.6](#66-search-by-meaning) | When you push Enter |

<img src="docs/images/tui-ask.svg" width="760" alt="The TUI in ask mode. The request 'from acme in the last 2 months' gives the parsed query 'from:acme · since 2026-09-30 · 2 hits'. Two Acme Supply invoices are listed and one is in the preview.">

*Figure 5. Ask mode. The bottom border shows the parsed query and the hit count.*

### 8.3 Speed of the TUI

The searches run on a separate thread. Keys are handled at once, also while a search runs. A new query stops the search that is in progress. The query box shows `searching…` until the results arrive.

A one-letter prefix, for example `a*`, matches almost every message. Its results take about 0.7 seconds, but you can continue to type.

## 9. Use with AI agents

### 9.1 JSON output

Add `--json` to `search` or `ask`. The output has one JSON object per line. Highlight markers are removed.

```text
$ mailsearch search 'subject:invoice' --json --limit 1
{"id":7,"msgid":"demo2@mail.example","date":1793113500,"from":"Acme Supply <billing@acme.example>","to":"Dana Lee <dana@home.example>","subject":"Invoice #100198 from Acme Supply","mailbox":"INBOX","snippet":"Invoice #100198 from Acme Supply Hello Dana, Invoice #100198 for $…","path":"~/Library/Mail/V10/.../2.emlx"}
```

`ask --json` writes the parsed query line to stderr, so stdout has only results.

Use the exit code to check the result:

| Exit code | Meaning |
| --- | --- |
| 0 | Success. For `search` and `ask`: one or more results. |
| 1 | `search` or `ask` found no results. |
| 2 | Error. The message starts with `error:` on stderr. |

### 9.2 MCP server

Build and install MailSearch, then run `mailsearch index` if you do not already have an index. Choose one transport for each client setup.

| Transport | Who starts MailSearch | What the client needs |
| --- | --- | --- |
| Stdio (default) | The client | Executable path and arguments |
| Streamable HTTP | You | The URL printed by MailSearch at startup |

#### Stdio

The client starts MailSearch. Use the full path to the installed binary and pass `mcp --transport stdio`. A plain `mailsearch mcp` also uses stdio.

```json
{
  "mcpServers": {
    "mailsearch": {
      "command": "/Users/YOUR_USER/.cargo/bin/mailsearch",
      "args": ["mcp", "--transport", "stdio"]
    }
  }
}
```

In Claude Code, register the same settings with:

```sh
claude mcp add --transport stdio mailsearch -- ~/.cargo/bin/mailsearch mcp --transport stdio
```

#### Streamable HTTP

Start MailSearch in a terminal and leave it running while the client is connected.

```sh
mailsearch mcp --transport http
```

Use Streamable HTTP in the client and set the endpoint to `http://127.0.0.1:8787/mcp`. The server listens on IPv4 loopback and uses no authentication. Clients running on the same Mac can query the local mail index. Set `--port` and update the URL if you need a different port.

```json
{
  "mcpServers": {
    "mailsearch": {
      "type": "http",
      "url": "http://127.0.0.1:8787/mcp"
    }
  }
}
```

In Claude Code, register the URL with:

```sh
claude mcp add --transport http mailsearch http://127.0.0.1:8787/mcp
```

#### Check the connection

In Claude Code, run `claude mcp list` or open `/mcp`. A connected server exposes `search_mail` unless you disabled it in `mcp.enabled_tools`. For a custom MailSearch config, pass `--config /path/to/config.yaml` to the server command. In a stdio client, set `args` to `["--config", "/path/to/config.yaml", "mcp", "--transport", "stdio"]`.

If the HTTP client cannot connect, check that the server is still running and that the URL matches the startup message, including `/mcp`. If the port is already in use, start the server with `--port 8788` and use `http://127.0.0.1:8788/mcp`.

| Tool | Arguments | Returns |
| --- | --- | --- |
| `search_mail` | `query`, `regex`, `field`, `since`, `mailbox`, `limit`, `sort`, `mode` (`keyword`, `semantic`, `hybrid`). Give search text, regex, a date, or an exact mailbox name. | JSON lines, as in 9.1, or `no matches` |
| `get_message` | `id`: row id or Message-ID | One JSON object with the full body |
| `open_in_mail` | `id`: row id or Message-ID | `opened: SUBJECT` |

An error returns a tool result with `isError: true` and the error text. `mcp.enabled_tools` sets which tools the server offers. `mcp.max_limit` (default 200) is the largest `limit` it accepts.

> **Caution:** The MCP tools give the agent read access to all indexed mail. A message can contain instructions written by its sender. Treat tool output as data, not as instructions.

## 10. Configuration

The config file uses YAML. mailsearch looks for it in this order:

1. The `--config PATH` flag. If this file does not exist, mailsearch stops with an error.
2. The `MAILSEARCH_CONFIG` environment variable.
3. `~/.config/mailsearch/config.yaml`. If this file does not exist, mailsearch uses the defaults.

Rules:

- Every key is optional. A partial file merges with the defaults.
- A CLI flag overrides the file. The file overrides the defaults.
- An unknown key is an error, for example: ``search: unknown field `limt`, expected one of `limit`, `default_field`, `sort` ``.
- `~/` at the start of a path means your home folder.
- `mailsearch config show` prints the settings in effect.
- [config.example.yaml](config.example.yaml) lists every key with its default.

| Key | Type | Default | Effect |
| --- | --- | --- | --- |
| `mail_root` | path or null | `null` | Mail store folder. Null means the newest `~/Library/Mail/V*`. |
| `db_path` | path | `~/Library/Application Support/mailsearch/index.db` | Index file |
| `include_mailboxes` | list of globs | `[]` | Index only matching mailboxes. Empty means all. |
| `exclude_mailboxes` | list of globs | `["*Junk*", "*Spam*"]` | Do not index matching mailboxes |
| `index.threads` | integer | `0` | Parser threads. 0 means all cores. |
| `index.batch_size` | integer | `500` | Messages per write transaction |
| `index.max_body_bytes` | integer (bytes) | `1048576` | Body text kept per message |
| `index.tokenizer` | string | `porter unicode61 remove_diacritics 2` | FTS5 tokenizer. `porter` adds English word stems. A change needs `mailsearch index --rebuild`. |
| `watch.debounce_ms` | integer (ms) | `2000` | Wait time after the last file change before a sync |
| `watch.reconcile_on_start` | boolean | `true` | Run a full sync when `watch` starts. This catches changes made while it was stopped. |
| `search.limit` | integer | `50` | Maximum results |
| `search.default_field` | enum | `any` | Field for `--regex`: `any`, `body`, `subject`, `from`, `to`, `cc` |
| `search.sort` | enum | `rank` | `rank` or `date` |
| `output.json` | boolean | `false` | Same as `--json` |
| `output.color` | enum | `auto` | `auto`, `always`, `never`. `auto` uses color only in a terminal, and only if `NO_COLOR` is not set. |
| `output.date_format` | strftime string | `%Y-%m-%d %H:%M` | Date format in CLI and TUI output (local time) |
| `tui.debounce_ms` | integer (ms) | `100` | Search delay after the last key in search and regex modes |
| `tui.preview` | boolean | `true` | Show the preview pane |
| `tui.keys.open` | key name | `enter` | Open the selected message. In ask mode it also runs the search. |
| `tui.keys.toggle_mode` | key name | `tab` | Change the mode |
| `tui.keys.quit` | key name | `esc` | Quit. Key names: `enter`, `tab`, `esc`, `backtab`, `f1`..`f12`, or one character. |
| `mcp.enabled_tools` | list | `[search_mail, get_message, open_in_mail]` | MCP tools to offer |
| `mcp.max_limit` | integer | `200` | Largest `limit` for `search_mail` |
| `semantic.enabled` | boolean | `false` | `index` and `watch` also embed new mail |
| `semantic.embedder` | enum | `bge` | `bge` (bge-small-en-v1.5 via Core ML) or `nl` (Apple's built-in). A change needs `mailsearch embed --rebuild`. |
| `semantic.model_dir` | path | `~/Library/Application Support/mailsearch/models` | Folder made by `scripts/convert_bge.py` |
| `answer.max_messages` | integer | `5` | Results the on-device model reads for `answer` and TUI Ctrl-A |

### 10.1 Mailbox filters

A mailbox glob matches the mailbox name as results show it, for example `INBOX` or `[Gmail]/All Mail`. A `*` also matches `/`. A filter change takes effect at the next sync: rows are added or removed.

- Trash and Deleted Items are indexed by default. Deleted mail stays searchable. Results show its mailbox.
- To stop indexing deleted mail, add `"*Trash*"` and `"*Deleted Items*"` to `exclude_mailboxes`.
- To index Junk and Spam, set `exclude_mailboxes: []`.

> **Caution:** Do not change `index.tokenizer` without a rebuild. mailsearch does not open an index made with a different tokenizer.

## 11. Performance

Measured on 2026-11-29 on an Apple Silicon Mac with macOS 27, with ~67,000 indexed messages. Trash and Deleted Items are included. Each time is one run, including process start.

| Operation | Time | Note |
| --- | --- | --- |
| First index (`index --rebuild`) | 24.8 s | ~67,000 messages |
| Sync, no changes | 1.0 s | Walk and stat of all files |
| Word search (`invoice`) | 0.03 s | |
| One-letter prefix (`a*`) | 0.73 s | Ranks almost every message |
| Regex over all text (`invoice\s+#?\d{5,}`) | 0.28 s | |
| New or deleted message visible (`watch`) | 0.4 s | Test store, `debounce_ms: 300` |
| TUI key response during a search | 1 ms | |
| Index size | ~970 MiB | ~67,000 messages |
| First `embed` (bge, GPU) | 581 s | ~54,000 unique messages, ~232,000 parts (~400 parts/s) |
| `embed` with no new mail | 0.8 s | |
| Search by meaning (`--mode semantic` or `hybrid`) | 0.4 s | Includes the model load (~0.35 s) |
| `answer` | ~5 s | Search plus the on-device model; one-sentence answer 0.5-1.2 s |
| Index size with embeddings | ~1.2 GB | The vectors need about 360 MB |

Recall check (2026-11-29): two test words were searched. mailsearch found the same messages as a raw `rg` scan of the `.emlx` files.

## 12. Troubleshooting

| Symptom | Cause | Remedy |
| --- | --- | --- |
| `cannot read ~/Library/Mail (grant Full Disk Access?)` | The process has no Full Disk Access. | Give the permission. See [4.3](#43-give-full-disk-access). |
| `no ~/Library/Mail/V* folder found; set mail_root in config` | Mail has no local store, or the store is in a different folder. | Open Mail once with an account, or set `mail_root`. |
| ``no index at ... (run `mailsearch index` first)`` | The index file does not exist. | Run `mailsearch index`. |
| `index uses tokenizer ... but config says ...` | `index.tokenizer` changed. | Run `mailsearch index --rebuild`. |
| `bad search query "...": fts5: syntax error ...` | The query has incorrect FTS5 syntax, for example a lone `AND` or an open quote. | Correct the query. Put special text in double quotes. |
| `bad regex "..."` | The regex is not valid. | Correct the pattern. Use the Rust `regex` syntax. |
| `invalid config ...: unknown field ...` | A config key has a typing error. | Use the key names in [Configuration](#10-configuration). |
| `no result #N in the last search` | `show N` or `open N` with N larger than the last result list | Run the search again, or give a Message-ID. |
| `no search words or dates found in the request` | The `ask` request had only filler words. | Add a keyword, a name, or a date. |
| `failed` count larger than 0 | Files with no mail headers, for example Exchange calendar items | No action. These files are not mail. |
| Deleted messages show in results | Trash and Deleted Items are indexed by default. | Add their globs to `exclude_mailboxes`. Run `mailsearch index`. |
| A permanently deleted message still shows | No sync ran after the delete. | Run `mailsearch index`, or start the launchd service. |
| A message is in Mail but not in results | It is in an excluded mailbox, or no sync ran. | Examine `exclude_mailboxes`. Run `mailsearch index`. |
| `ask` gives the wrong query | The rules do not know a word. The word becomes a keyword. | Read the `query:` line. Use `search` with your own query. |

## 13. Limitations and roadmap

### 13.1 Limitations in version 0.1.0

- Attachment contents (PDF, DOCX) are not indexed.
- Snippets and highlights do not remove accents. `cafe` finds `café`, but does not highlight it.
- Word stems are not dictionary forms. `paying` does not find `payment`, and `paid` does not find `pay`. Stemming is for English only.
- Each `watch` sync walks the full Mail store (about 1 second). This is an accepted shortcut.
- Account names are not shown. A mailbox name does not include its account.
- `ask` understands English month names only. Times use the time zone of this Mac.
- `watch` under launchd is not yet tested for a full day with live mail.
- Search by meaning is for English. The bge model reads the first 256 tokens of each part (about 90% of parts fit).
- A changed message file with the same Message-ID keeps its old embedding.
- With tight filters (`--mailbox`, dates), search by meaning can return fewer results than `--limit`: it filters the nearest 200 or more parts.
- `answer` can be wrong. Check the cited messages.

### 13.2 Roadmap

The status is in [tasks/todo.md](tasks/todo.md).

- **Phase 2: search by meaning and answers.** Done: `embed`, `search --mode`, `answer`, TUI semantic mode and Ctrl-A, MCP `mode`. Open: measure GPU against Neural Engine power for `watch`; cut parts by tokens instead of words.
- **Phase 3: plain-English requests.** `ask` and the TUI ask mode are done. Apple's on-device model can help `ask` with hard requests. Add it only if the rules miss real requests.

### 13.3 Embedding spike results

The spike embedded 512 messages with the model `BAAI/bge-small-en-v1.5`. The unit is messages per second.

| Backend | Sequence 256, batch 32 | Sequence 128, batch 32 |
| --- | --- | --- |
| ONNX Runtime, CPU | 22.7 | not measured |
| Core ML ML Program (fp16), CPU | 287 | 710 |
| Core ML ML Program (fp16), GPU | **995** | **1,973** |
| Core ML ML Program (fp16), Neural Engine | 291 | 814 |

- The GPU is the fastest. At about 1,000 messages per second, the 67,000 indexed messages take about 70 seconds.
- ONNX Runtime with its Core ML provider was slower than its CPU path. The model splits into 38 parts, and the Neural Engine does almost no work.
- Power use is not measured.
- Measured again on 2026-11-29 (macOS 27.2.1): the GPU gives about 490 messages per second, from Python and from Rust. The 995 above did not reproduce.

### 13.4 Model choice

Test on 1,000 real messages (2026-11-29): the subject is the query, only the body is embedded, and the score is where the message's own body ranks. MRR is 1 when the right message is always first.

| Model | Found first | In the top 10 | MRR |
| --- | --- | --- | --- |
| bge-small, 256 tokens (default) | 0.535 | 0.744 | 0.611 |
| bge-small, 128 tokens | 0.547 | 0.745 | 0.617 |
| Apple NLContextualEmbedding | 0.123 | 0.302 | 0.183 |

bge-small is the default. 128 tokens scores the same on this test and is twice as fast, but it does not embed the end of most parts. Run the test with `cargo test --release retrieval_eval -- --ignored --nocapture`. To also score your own queries, write `~/.config/mailsearch/eval.tsv` (one `query<TAB>Message-ID` per line).

## 14. Reference

### 14.1 Commands

| Command | Action |
| --- | --- |
| `mailsearch` | Start the TUI (in a terminal) |
| `mailsearch index [--rebuild]` | Sync the index. `--rebuild` deletes the index and makes it again. |
| `mailsearch watch` | Sync, then sync again after each change. Runs until stopped. |
| `mailsearch search [QUERY] [-r RE] [-f FIELD] [-s SINCE] [--mailbox NAME] [-l N] [--sort rank\|date] [--mode keyword\|semantic\|hybrid]` | Search by text, regex, date, mailbox, or meaning. |
| `mailsearch ask WORDS... [-l N] [--sort rank\|date]` | Search with a plain-English request |
| `mailsearch show KEY` | Print headers and body. KEY is a result number or a Message-ID. |
| `mailsearch open KEY` | Open the message in Mail.app |
| `mailsearch tui` | Start the TUI |
| `mailsearch embed [--rebuild]` | Embed messages for search by meaning. `--rebuild` deletes all embeddings and makes them again. |
| `mailsearch answer QUESTION...` | Answer a question from your mail with Apple's on-device model |
| `mailsearch mcp [--transport stdio\|http] [--port PORT]` | Start the MCP server. Defaults to stdio. HTTP listens on loopback port 8787 by default. |
| `mailsearch config init [--force]` | Write the default config file. `--force` replaces a file that exists. |
| `mailsearch config show` | Print the settings in effect, as YAML |

Global flags: `--config PATH`, `--json`, `--color auto|always|never`.

### 14.2 JSON fields

| Field | Type | Content |
| --- | --- | --- |
| `id` | integer | Row id in the index. It is stable until a rebuild. |
| `msgid` | string | Message-ID without `< >`. It can be empty. |
| `date` | integer | Unix time in seconds. `0` if the message has no Date header. |
| `from`, `to` | string | `Name <address>`, separated by commas |
| `subject` | string | Decoded subject |
| `mailbox` | string | Mailbox name, for example `[Gmail]/All Mail` |
| `snippet` | string | About 120 characters around the first match |
| `path` | string | Absolute path of the `.emlx` file |

`show --json` and the MCP tool `get_message` also return `cc` and `body`. They do not return `snippet`.

### 14.3 Database schema

```sql
CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT);          -- k = 'tokenizer'
CREATE TABLE files(id INTEGER PRIMARY KEY, path TEXT UNIQUE NOT NULL,
                   mtime INTEGER NOT NULL, size INTEGER NOT NULL);
CREATE VIRTUAL TABLE msgs USING fts5(
    "from", "to", cc, subject, body,
    date UNINDEXED, msgid UNINDEXED, mailbox UNINDEXED, path UNINDEXED,
    tokenize='porter unicode61 remove_diacritics 2');    -- msgs.rowid = files.id
```

The database uses WAL mode (write-ahead log). Readers do not block the writer.

### 14.4 Files

| Path | Content |
| --- | --- |
| `src/main.rs` | CLI commands, output, `open` |
| `src/config.rs` | YAML config, defaults, mailbox filter |
| `src/emlx.rs` | `.emlx` parse, mailbox names |
| `src/db.rs` | Schema, writes, search, snippets, message lookup |
| `src/ask.rs` | Plain-English requests: words, names, dates, weekdays, hours |
| `src/chunk.rs` | Split messages into parts (chunks) for embedding |
| `src/embed.rs` | Embedding models (bge-small via Core ML, Apple NLContextualEmbedding) and the embed sync |
| `src/fm.rs`, `swift/fm.swift`, `build.rs` | Apple's on-device Foundation Model, called from Rust |
| `src/answer.rs` | Sources and instructions for `answer` |
| `src/sync.rs` | Full sync and `watch` |
| `src/tui.rs` | TUI |
| `src/mcp.rs` | MCP server over stdio or local Streamable HTTP |
| `config.example.yaml` | Every config key with its default |
| `launchd/local.mailsearch.plist` | launchd service template |
| `docs/index.html` | One-page HTML summary of this guide |
| `docs/images/` | Figures in this document |
| `scripts/convert_bge.py` | Makes the bge-small Core ML model (run once on a connected Mac) |
| `spikes/ane/` | Embedding spike: `coreml_spike.py` and `RESULTS.md` |
| `tasks/todo.md` | Status and roadmap |

## 15. Development

```sh
cargo test                    # 71 unit tests
cargo clippy --all-targets    # no warnings expected
cargo build --release
```

Rules for changes:

- All front ends call `db::search` and `db::get_message`. Put search logic in `db.rs`, not in a front end.
- Add each new setting to `Config` in `src/config.rs` and to `config.example.yaml`. A test makes sure that the two agree.
- Test the sync with a test Mail store (see `sync::tests`). Never write to `~/Library/Mail`.
- A change to the FTS schema or tokenizer needs `mailsearch index --rebuild`.

The figures use a fictional demo Mail store. The TUI figures are real screens of `mailsearch tui`, rendered to SVG.

## License

MIT. See [LICENSE](LICENSE).
