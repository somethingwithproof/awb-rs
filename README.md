# awb-rs

[![CI](https://github.com/somethingwithproof/awb-rs/workflows/CI/badge.svg)](https://github.com/somethingwithproof/awb-rs/actions)
[![Release](https://img.shields.io/github/v/release/somethingwithproof/awb-rs)](https://github.com/somethingwithproof/awb-rs/releases)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![License: Apache 2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](https://opensource.org/licenses/Apache-2.0)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/somethingwithproof/awb-rs/badge)](https://scorecard.dev/viewer/?uri=github.com/somethingwithproof/awb-rs)

A modern, high-performance AutoWikiBrowser (AWB) rewrite in Rust, providing automated Wikipedia editing capabilities with a focus on safety, performance, and extensibility.

## Architecture

```text
awb-rs/
├── crates/
│   ├── awb_domain/     # Core types, rules, profiles and translations
│   ├── awb_mw_api/     # MediaWiki API client
│   ├── awb_engine/     # Text transformation and general fixes
│   ├── awb_bot/        # Unattended bot runner and checkpoints
│   ├── awb_cli/        # The awb-rs command
│   ├── awb_storage/    # Profile and configuration storage
│   ├── awb_security/   # Credential storage and redaction
│   ├── awb_telemetry/  # Logging and event export
│   ├── awb_plugins/    # Lua and WebAssembly plugin library
│   └── awb_ffi/        # C interface for native front ends
├── ui/                 # GTK4 (Linux), SwiftUI (macOS) and WPF (Windows) front ends
└── tests/              # End-to-end tests
```

## Features

- **Async client**: MediaWiki API access on the Tokio runtime, with rate-limit and maxlag retries
- **Page lists**: From a category, links to a page, a search, a file or a user's contributions
- **Transformation engine**: Rules and general fixes, in the `awb_engine` library
- **Bot runner**: Edit limits, dry-run and checkpoint files
- **Credentials**: Passwords and secrets from `login` and `o-auth setup` go to the OS keyring
- **Internationalization**: 48 display languages via `--lang`, `AWB_LANG`, or POSIX locale (`LC_ALL`/`LC_MESSAGES`/`LANG`), including right-to-left Arabic, Persian, Hebrew, and Urdu

## Supported Languages

The CLI, bot reports, and GTK4 UI support 48 languages (including 6 RTL locales: `ar`, `ar-EG`, `ar-MA`, `fa`, `he`, and `ur`). Pass `--lang <LANG>` in the CLI, or set `AWB_LANG` / POSIX locale variables (`LC_ALL`/`LC_MESSAGES`/`LANG`) for both the CLI and GTK4 UI.

The translated READMEs describe an older version. Follow the English one for commands.

| Code | Language | README | Code | Language | README | Code | Language | README |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `en` | English | [README](README.md) | `pl` | Polski | [README](docs/i18n/pl/README.md) | `so-SO` | Soomaali | [README](docs/i18n/so-SO/README.md) |
| `de` | Deutsch | [README](docs/i18n/de/README.md) | `tr` | Türkçe | [README](docs/i18n/tr/README.md) | `sw-KE` | Kiswahili | [README](docs/i18n/sw-KE/README.md) |
| `es` | Español | [README](docs/i18n/es/README.md) | `sv` | Svenska | [README](docs/i18n/sv/README.md) | `xh-ZA` | isiXhosa | [README](docs/i18n/xh-ZA/README.md) |
| `fr` | Français | [README](docs/i18n/fr/README.md) | `vi` | Tiếng Việt | [README](docs/i18n/vi/README.md) | `yo-NG` | Yorùbá | [README](docs/i18n/yo-NG/README.md) |
| `it` | Italiano | [README](docs/i18n/it/README.md) | `id` | Bahasa Indonesia | [README](docs/i18n/id/README.md) | `zu-ZA` | isiZulu | [README](docs/i18n/zu-ZA/README.md) |
| `pt-BR` | Português (Brasil) | [README](docs/i18n/pt-BR/README.md) | `af-ZA` | Afrikaans | [README](docs/i18n/af-ZA/README.md) | `bn` | বাংলা | [README](docs/i18n/bn/README.md) |
| `nl` | Nederlands | [README](docs/i18n/nl/README.md) | `am-ET` | አማርኛ | [README](docs/i18n/am-ET/README.md) | `fa` | فارسی (RTL) | [README](docs/i18n/fa/README.md) |
| `ru` | Русский | [README](docs/i18n/ru/README.md) | `ar-EG` | العربية (مصر) (RTL) | [README](docs/i18n/ar-EG/README.md) | `he` | עברית (RTL) | [README](docs/i18n/he/README.md) |
| `uk` | Українська | [README](docs/i18n/uk/README.md) | `ar-MA` | العربية (المغرب) (RTL) | [README](docs/i18n/ar-MA/README.md) | `mr` | मराठी | [README](docs/i18n/mr/README.md) |
| `ja` | 日本語 | [README](docs/i18n/ja/README.md) | `fr-MA` | Français (Maroc) | [README](docs/i18n/fr-MA/README.md) | `ta` | தமிழ் | [README](docs/i18n/ta/README.md) |
| `ko` | 한국어 | [README](docs/i18n/ko/README.md) | `fr-SN` | Français (Sénégal) | [README](docs/i18n/fr-SN/README.md) | `te` | తెలుగు | [README](docs/i18n/te/README.md) |
| `zh-CN` | 简体中文 | [README](docs/i18n/zh-CN/README.md) | `ha-NG` | Hausa | [README](docs/i18n/ha-NG/README.md) | `th` | ไทย | [README](docs/i18n/th/README.md) |
| `zh-TW` | 繁體中文 | [README](docs/i18n/zh-TW/README.md) | `ig-NG` | Igbo | [README](docs/i18n/ig-NG/README.md) | `ur` | اردو (RTL) | [README](docs/i18n/ur/README.md) |
| `ar` | العربية (RTL) | [README](docs/i18n/ar/README.md) | `mg-MG` | Malagasy | [README](docs/i18n/mg-MG/README.md) | `ms` | Bahasa Melayu | [README](docs/i18n/ms/README.md) |
| `hi` | हिन्दी | [README](docs/i18n/hi/README.md) | `rw-RW` | Kinyarwanda | [README](docs/i18n/rw-RW/README.md) | `fil` | Filipino | [README](docs/i18n/fil/README.md) |
| `bs` | Bosanski | [README](docs/i18n/bs/README.md) | `hr` | Hrvatski | [README](docs/i18n/hr/README.md) | `sr` | Српски | [README](docs/i18n/sr/README.md) |

## Prerequisites

- **Rust**: Version 1.94 or higher (MSRV)
- **Cargo**: Included with Rust installation
- **On Linux**: A C compiler, `pkg-config` and the D-Bus headers (`libdbus-1-dev` on Debian and Ubuntu), for the keyring

## Installation

This is a beta: the first version whose `run` and `bot` commands edit pages.

```bash
cargo install --locked --git https://github.com/somethingwithproof/awb-rs --tag v0.2.0-beta.1 awb_cli
awb-rs --version
```

### From Source

```bash
# Clone the repository
git clone https://github.com/somethingwithproof/awb-rs.git
cd awb-rs

# Build and install the awb-rs command
cargo install --locked --path crates/awb_cli
```

## Development

On Linux, `--workspace` includes the GTK app, which needs GTK 4, libadwaita and
GtkSourceView 5. macOS and Windows do not need them.

```bash
# Debian and Ubuntu
sudo apt-get install libglib2.0-dev libgtk-4-dev libadwaita-1-dev libgtksourceview-5-dev libdbus-1-dev pkg-config
```

### Build

```bash
# Debug build
cargo build --workspace

# Release build
cargo build --workspace --release
```

### Test

```bash
# Run all tests
cargo test --workspace

# Run tests with output
cargo test --workspace -- --nocapture
```

### Lint

```bash
# Check for linting issues
cargo clippy --workspace --all-targets --all-features

# Apply automatic fixes
cargo clippy --fix --allow-dirty --workspace
```

### Format

```bash
# Check formatting
cargo fmt --all -- --check

# Apply formatting
cargo fmt --all
```

## Usage

`run` and `bot` edit the pages you list. They are new, so start with `--dry-run`
and a short list. The following do not work yet:

- `export-log` writes an export with no events.
- `list --source watchlist` queries the watchlist without signing in, so it
  fails.
- `o-auth authorize` obtains and stores an OAuth 2.0 token, but no other
  command uses it yet. The same is true of OAuth 1.0a credentials from
  `o-auth setup`.

### Authentication

`run` and `bot` sign in with a bot password, not with the password of your account.
Create one at `Special:BotPasswords` on your wiki, and allow it only to edit existing
pages. It has its own name, such as `MyBot@awb`. Never enter the main password of the
account: `login` saves what you type.

The password and secrets are asked for interactively. The examples use
test.wikipedia.org, a wiki for trying things out.

```bash
awb-rs login --wiki https://test.wikipedia.org/w/api.php --username MyBot@awb

# OAuth 1.0a
awb-rs o-auth setup --wiki https://test.wikipedia.org/w/api.php \
  --consumer-key YOUR_KEY --access-token YOUR_TOKEN

# OAuth 2.0; register http://localhost:8080/callback as the redirect URI
awb-rs o-auth authorize --wiki https://test.wikipedia.org/w/api.php \
  --client-id YOUR_CLIENT_ID
```

`authorize` prints a URL to open. Nothing listens on the redirect URI, so copy
`code` and `state` from the address bar of the page you are sent to.

`login` needs a keyring service. macOS, Windows and most Linux desktops have one. On a
Linux server, start one first, such as `gnome-keyring` in a D-Bus session.

`--profile` of `run` and `bot` names a TOML file, and
`--auth-profile` (default `default`) picks the entry in it. Use the same name
as `login --profile`, which is the name the password is saved under. `--wiki`
must match the entry's `api_url`, and the wiki and username must be the ones you
logged in with. Use the wiki's final `https` address: redirects are not followed,
and plain `http` works only for this computer. If you logged in with an earlier
version, run `login` again.

```toml
[preferences]
default_profile = "default"
theme = "system"
diff_mode = "unified"
diff_context_lines = 3
auto_save_interval_secs = 30
confirm_large_change_threshold = 500
log_level = "info"

[profiles.default]
id = "default"
name = "My bot"
api_url = "https://test.wikipedia.org/w/api.php"
default_namespaces = []
auth_method = { type = "BotPassword", username = "MyBot@awb" }
throttle_policy = { min_edit_interval = 12, maxlag = 5, max_retries = 3, backoff_base = 2 }
```

`run` and `bot` also need `--pages`, a text file with one page title per line, and
`--rules`, a TOML file with the changes to make. They stop before signing in if
one of the files cannot be used. A `bot --checkpoint` file works only for the same
wiki and the same rules, so use a new one after you edit the rules. A dry run
needs its own checkpoint too.

```toml
# Optional. Put it above the rules.
fixes = ["trailing_whitespace"]

[[rules]]
find = "recieve"
replace = "receive"
comment = "fix typo"   # optional, for the edit summary

[[rules]]
find = '(\d+) ?km\b'
replace = "${1} km"
regex = true
ignore_case = true
```

Rules run in the order of the file, and match case unless `ignore_case` is set.
With `regex`, `$1` or `${1}` inserts a group and `$$` is a dollar sign. Put patterns
in single quotes, as TOML reads `"\b"` as a backspace. Patterns that can match empty
text, such as `^`, are refused, and so are very large ones.

Rules do not see templates, comments, links to files, opening tags with a name such
as `<ref name="x">`, or text in tags such as `<nowiki>`, `<pre>`, `<code>`, `<math>`
and `<gallery>`. A page is skipped if a rule would remove one of them, for example a
reference with a citation template. Templates and file links without their closing
braces or brackets are not recognized.

Rules do change link targets, web addresses and quotations, so check the result
with `--dry-run` first. A rule such as `USA` to `USA (country)` matches its own
result, so it adds more on each run.

The fixes run after the rules, and only if you name them. They are cosmetic:
`bot` and `run --batch` skip a page if nothing else would change.

| Fix | Effect |
| --- | --- |
| `trailing_whitespace` | Removes spaces at the end of lines |
| `whitespace_cleanup` | The same, and removes extra blank lines |
| `heading_spacing` | Adds a blank line before headings |

Both commands edit articles only. They skip redirects, pages that are not wikitext,
pages with `{{nobots}}`, and pages with a `{{bots}}` template that excludes the
signed-in account, `AWB` or `AWB-RS`. They never create pages. If the same text
changes on the wiki in the meantime, the wiki refuses the edit; changes to other
parts of the page are merged. If the answer to an edit is lost, it is sent again. An
edit that somebody reverts within those few seconds can be saved a second time.

`bot` and `run --batch` save without asking, so they have more limits:

| Limit | Option |
| --- | --- |
| Stop after 25 edits per run, also when resumed | `--max-edits N` |
| Skip changes that add and remove more than 500 bytes in total | `--allow-large-changes` |
| Stop when the account has new talk page messages, checked at most once a minute | `--ignore-talk-messages` |

They also stop when the wiki refuses three edits in a row, not counting
protected or deleted pages. If a resumed `bot` run stops at the same pages again,
remove them from the list. In languages written without spaces, a small fix
counts as a change of the whole sentence or paragraph.

Get the permission that your wiki requires for automated edits first. These
commands do not check it.

```bash
awb-rs run --wiki https://test.wikipedia.org/w/api.php --profile bot.toml \
  --pages pages.txt --rules rules.toml --dry-run
```

### Listing pages

```bash
awb-rs list --wiki https://test.wikipedia.org/w/api.php \
  --source category --query "Category:Stubs"

awb-rs list --wiki https://test.wikipedia.org/w/api.php \
  --source search --query "hastemplate:cleanup"

awb-rs list --wiki https://test.wikipedia.org/w/api.php \
  --source file --query pages.txt
```

`--source` is one of `category`, `what-links-here`, `search`, `file` or
`user-contribs`; `watchlist` is also accepted but fails (see above). `--limit` defaults to 100;
0 reads the whole list. A search on Wikipedia ends at 10,000 pages.

Run `awb-rs <command> --help` for every option.

## Plugins

`crates/awb_plugins` loads Lua and WebAssembly plugins with resource limits.
The `awb-rs` command does not use it yet.

## Security Model

- **Credential storage**: `login` and `o-auth setup` use the OS keyring
- **API rate limiting**: Page reads and edits that get HTTP 429 or a maxlag error wait at least the Retry-After time and are retried up to `max_retries` times. `run` and `bot` stop when the retries run out, or if the server asks for more than 300 seconds. `list` does not retry
- **OAuth support**: Setup (1.0a) and authorization (2.0) commands; editing commands do not use OAuth yet

## License

Licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or http://opensource.org/licenses/MIT)

at your option.

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## Project Status

This is an active rewrite of AutoWikiBrowser in Rust. Current status:

- [x] Core API client
- [x] Rule engine (library)
- [x] CLI editing commands (`run` and `bot`, new)
- [ ] CLI log export (`export-log` is a placeholder)
- [ ] Plugins in the CLI
- [ ] Graphical front ends (code under `ui/`, not released)
- [ ] Advanced diff visualization (planned)

## Links

- [Issue Tracker](https://github.com/somethingwithproof/awb-rs/issues)
- [Original AWB](https://en.wikipedia.org/wiki/Wikipedia:AutoWikiBrowser)
