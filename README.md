# LogFilter

[![crates.io](https://img.shields.io/crates/v/logfilter.svg?logo=rust)](https://crates.io/crates/logfilter)
[![CI](https://github.com/laomou/LogFilter/actions/workflows/ci.yml/badge.svg)](https://github.com/laomou/LogFilter/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

[中文](README_zh.md)

LogFilter is a desktop viewer and filter for device logs, written in Rust with egui. It bundles Android (logcat via adb) and HarmonyOS (hilog via hdc) support, and additional platforms and connectors can be added through configuration. It focuses on opening large log files, streaming device output, and quickly narrowing logs by level, process, thread, tag, and message text.

## Features

- Open local log files, including drag-and-drop and recent-file history.
- Browse large UTF-8 logs with an estimated-memory switch, a sparse disk index,
  and RAM-adaptive pages, without loading the complete file into memory.
- Stream logs from a device through configurable transports, with selectable platforms, devices, and per-command parsing rules.
- Automatically record original device output to disk, with a bounded live preview cache.
- Parse common Android logcat formats (`threadtime`, `time`, `brief`, kernel), HarmonyOS `hilog`, and custom formats defined by named-capture regexes.
- Filter by log level, PID, TID, tag, message text, bookmarks, and errors.
- Highlight matching words separately from filtering.
- Toggle bookmarks by double-clicking rows and navigate via the right-side indicator.
- Save the currently filtered result to a timestamped text file.
- Customize visible columns, font size, table font, language, colors, encoding, platforms, commands, and device transports.
- Supports English and Chinese UI text.

## Device recording and exports

Each Run/Restart creates a persistent, timestamped `.log` file in `logs/` under
the app's per-user data directory (for example `~/.local/share/logfilter/logs` on
Linux, `%LOCALAPPDATA%\logfilter\logs` on Windows). Files are not temporary and
are not deleted on Clear or application exit. The GUI shows both the directory
and current full file path.

The reader writes original stdout bytes to disk before the preview reads them.
Rendering and filtering do not hold up the writer. Pause keeps draining the
device pipe but does not save logs received during the pause. On resume, the
remainder of a line received during pause is skipped; a saved partial line is
terminated with a newline before the next saved line, so the two cannot merge.
Clear starts the preview at the current recording position and preserves the
entire file.
Older preview rows (and their in-memory bookmarks) are evicted at the cache budget.
The disk backlog is displayed when the preview is behind. Lines larger than 1 MiB
are retained in the raw file but omitted from the preview with a visible count.

The File menu provides **Export filtered results**, which scans the full recorded
snapshot using the current filter settings, including rows evicted from the preview.
Matching rows are copied byte for byte, preserving their original line endings,
invalid UTF-8 bytes and any BOM in the first row if it matches. Individual raw
lines over 64 MiB cause a reported export error; the original `.log` remains intact.
Bookmarks exist only in the current preview, so bookmarks-only mode exports the
cached bookmarked rows as decoded UTF-8 text with LF line endings. Local-file
exports likewise preserve original bytes in paged mode, but export decoded UTF-8
text with LF line endings in in-memory mode. Ctrl/Cmd+S invokes the same export
behavior.

Exports run in the background with bounded buffers. A filter change or continued
recording does not alter an export's snapshot. Write, flush and sync failures stop
the recording and report the error; a partially written file is retained. Stop
finalizes in the background, and normal window close waits for final synchronization.
Periodic synchronization occurs during writes; sudden power loss can still lose
data not yet synchronized. Disk capacity and write throughput remain finite.

Capture keeps a 1 GiB free-space reserve on the disk by default and uses an
automatic memory preview budget. When the reserve is reached, capture stops
with an error and existing files remain intact. LogFilter does not silently
delete or overwrite old recordings.

Optional configuration:

```toml
[recording]
cache_mib = 0 # automatic; set e.g. 2048 for a larger preview cache
min_free_mib = 1024
```

The automatic cache budget is one fifth of the existing log-memory budget
(roughly 10% of available RAM where the platform reports it), capped at 2 GiB.
An explicit cache setting is constrained by the total log-memory budget.

## Install

Install the latest release with Cargo (needs a Rust toolchain):

```sh
cargo install logfilter
```

Or download a prebuilt binary for Windows / Linux, or a zipped `.app` bundle for macOS, from the [releases page](https://github.com/laomou/LogFilter/releases).

> **macOS note:** Release `.app` bundles are ad-hoc signed rather than notarized with an Apple Developer ID. On first launch, right-click `LogFilter.app` → **Open**, or run `xattr -dr com.apple.quarantine /path/to/LogFilter.app`.

## Build

Install a recent Rust toolchain, then run:

```sh
cargo build
```

For an optimized binary:

```sh
cargo build --release
```

The release executable is written under `target/release/`.

## Run

Start the application:

```sh
cargo run
```

Open a log file at startup:

```sh
cargo run -- path/to/log.txt
```

You can also open files from the File menu or drop a file onto the window.

### Large-file paging

Files under 256 MiB load normally. From 256 MiB to 4 GiB, LogFilter samples the
first and last 256 KiB and estimates full parsed memory from raw bytes, row count,
per-row structure/index overhead, and a 25% safety margin. The row-count estimate
uses the smaller average line length from the sampled regions, which biases the
decision toward paging but remains a heuristic, not a guarantee that every
in-memory load will fit. It enters paging when the estimate exceeds 60% of the
log-memory budget. Files at least 4 GiB always page.

Paged mode scans the file in the background and stores a byte-offset checkpoint
for each page. The parsed-row budget is half of the log-memory budget, clamped
to 32 MiB–8 GiB. Sampling selects a row cap of 20,000–5,000,000, but each page
also obeys a conservative byte budget, including invalid UTF-8 expansion and
row/index overhead. Long rows therefore produce smaller pages without skipping
source lines. Index memory grows with page count, not individual row count.
Pages become available progressively; Goto locates the page by its source-line
checkpoint. Superseded reads are cancelled, and only one page read per file
allocates at a time, alongside the currently displayed page.

Find, remove, level, PID, TID, and tag filters scan the complete file in the
background and build a separate sparse match index. Filtered pages preserve the
original source line numbers. Goto uses the source line number when no global
filter is active. Filtered export streams the complete file with a snapshot of
the current filters. Bookmarks are kept by source line across page changes;
bookmarks-only export includes bookmarked rows from every page and applies the
other filters too. Reopening or clearing the file resets bookmarks.
Column-picker counts and bookmark markers describe the loaded page; selecting a
column value still applies that value as a global disk filter.

Paged mode currently supports UTF-8. Files are treated as a snapshot: if they
change while indexed, reopen them. Page reads and exports validate the original
snapshot before and after reading; failed exports remove their partial output.
Source lines larger than 64 MiB, or too large for the page budget, produce an
explicit error. The budget estimates parsed data rather than total process RSS;
rendering, indexing, and bounded I/O buffers also use memory.

## Device streaming

LogFilter executes the selected platform command exactly as configured through
its configured transport. Bundled defaults include Android logcat presets and
HarmonyOS hilog presets, but any connector executable and command can be defined
in configuration. A bare `bin` name is resolved through `PATH` on every platform; set
an absolute path to use a specific executable. At runtime, there is no
connector-specific discovery, command rewriting, or fallback.

## HarmonyOS log compatibility

Bundled HDC commands include `shell` explicitly because the command runs on the
device. `hilog` and `hilogcat` are separate selectable presets; production
executes commands exactly as configured, without automatic fallback or shell
rewriting. The two domain presets filter by subsystem: `0x2F00` (Security) and
`0x2D00` (DFX), named after the OpenHarmony hilog domain table.

The default streaming presets deliberately do not use `-r`: per the official
hilog source, `-r` clears the device log buffer and exits, which would wipe the
very log being captured. Old configurations are not rewritten on load; replace
any saved `-r` preset manually with its safe equivalent.

The bundled hdc transport treats `[Fail] …` lines on *stdout* as protocol
failures, records nothing, and reports the failure instead of an ordinary
"session ended".

## Filtering

The main Find, Remove, and Highlight fields accept `|` separated terms. Matching is case-insensitive. Each field has an enable checkbox; disabled fields keep their text but do not filter. Omitted enable flags default to off.

- Find: keep rows whose message contains any term.
- Remove: exclude rows whose message contains any term.
- Highlight: visually mark matching text without changing the filtered row set.
- Column headers for level, PID, thread, and tag can open picker panels for value-based filtering.
- Alt-click a tag cell to show only that tag.

## Configuration

Configuration is stored using the platform config directory:

- Linux: `~/.config/logfilter/config.toml`
- Windows: `%APPDATA%/logfilter/config/config.toml`
- macOS: `~/Library/Application Support/logfilter/config.toml`

Custom fonts can be dropped into the `fonts` subdirectory under the same config directory. The app loads `.ttf`, `.otf`, `.ttc`, and `.otc` files at startup and exposes them in the Format > Font menu.

### View settings

The finite-choice view settings are typed: `lang` accepts `auto`, `en`, or `zh`;
`theme` accepts `light` or `dark`; and `encoding` accepts `utf-8` or `local`.
Other values are rejected instead of being silently coerced.

Line numbers are rendered in a fixed viewer gutter, not as a configurable table column.
Column widths are keyed by column name. The command's `columns` array still defines
display order, while `[view.columns]` stores only width overrides. Missing widths use
the built-in defaults, and custom fields default to 120 pixels. Older positional width
arrays are accepted on load and rewritten as named tables on the next save; their old
line-number width is ignored.

```toml
[view]
lang = "zh"
theme = "dark"
encoding = "utf-8"

[view.columns]
message = 720.0
custom_field = 180.0
```

### Platforms, commands, and transports

The complete defaults are in [config.default.toml](config.default.toml) at the repository root;
the application embeds this file as its default rule source and writes a compact
`config.toml` containing only overrides and non-default settings. Unchanged bundled
platforms and transports are omitted and restored at load time; modified builtins and
custom entries remain explicit. `device.transport` is derived from the selected
platform and is not persisted. For a new setup, an absent config is enough, or you can
copy `config.default.toml` to that path. For an existing setup, merge or edit only the
relevant sections rather than replacing your other settings. **Exit before editing, then restart**: there
is no live reload, and autosave may overwrite external edits while the app is running.

Platforms and connectors are both data. Adding another device ecosystem normally
requires only configuration changes: a `[transport.NAME]` table describes how to enumerate
and launch devices, and a `[platform.NAME]` table owns one or more commands. Each command
has its own `cmd`, `columns`, and ordered `patterns`.

This abbreviated example streams iOS system logs with the real third-party
[`tidevice`](https://github.com/alibaba/tidevice) command. Install and pair the tool first;
its upstream project is currently paused and notes that it does not support iOS 17.
Do not declare an existing section twice:

```toml
[transport.tidevice]
bin = "tidevice"
args = []
list_args = ["list", "--one"]
device_flag = "-u"
list_format = "lines"
stdout_error_prefixes = []
list_ignore_prefixes = []

[platform.ios]
name = "iOS"
transport = "tidevice"

[[platform.ios.commands]]
cmd = "syslog"
columns = ["message"]
patterns = ['^(?P<message>.*)$']
```

- `transport.bin` is the executable. Fixed `transport.args` are inserted before the device
  selector; `list_args` enumerates devices, and `device_flag` precedes the selected
  serial. `list_format` is `table` (serial/state tables such as adb) or `lines`
  (one device id per line). `stdout_error_prefixes` and `list_ignore_prefixes`
  handle connector-specific status lines.
- `platform.name` is the display name and `platform.transport` references a transport
  key. A command string is split into argv using shell quoting rules but is not run
  through a shell, so it must not repeat the transport executable. The default HDC
  commands include `shell` explicitly because they execute on the device.
- `enabled` defaults to `true`. Set `enabled = false` on a bundled command to disable it
  without deleting its definition; disabled commands remain in the configuration but cannot be
  selected or executed. Empty `columns` or `patterns` inherit the bundled defaults for a matching
  builtin command; custom commands must provide both.
- `columns` specifies names and display order. Named captures such as `(?P<host>...)`
  populate the corresponding column; missing captures stay blank. Standard names
  are `date`, `time`, `pid`, `tid`, `uid`, `level`, `tag`, and `message`;
  legacy `lv`/`msg` aliases are also accepted. Column names use ASCII letters,
  digits and underscores, cannot start with a digit, and must be unique. `line`
  and `bookmark` are viewer-reserved.
- Patterns run in array order; the first match wins. Keep one regex per line.
  Unmatched lines remain intact as the message. `level` recognizes common
  abbreviations and names such as `I/INFO`, `W/WARN`, and `E/ERROR`, plus
  numeric syslog priorities. Find/Remove use `message`; existing PID/TID/tag
  filters remain. Other custom fields support display and copy, not generic field
  filters.
- The toolbar always selects a concrete platform and command; only that command's
  patterns and columns are used, and the connector comes from `platform.transport`.
  There is no automatic cross-platform fallback. A missing or unknown saved platform
  falls back to Android, or to the first configured platform when Android is absent.
  Opening a local file uses the selected parser without executing the command or
  contacting a device.
- Switching platform or command reloads the local file or replays the recording
  preview, resetting row selection, bookmarks and column-value filters. It does not
  restart device capture or modify the recording. Paged and recording exports retain
  their parsing-rule snapshot. Invalid columns are reported in the toolbar and kept in the
  configuration rather than silently discarded.
- On load, duplicate command strings within a platform, unknown transport references, and invalid
  regexes in enabled commands make the configuration unreadable. The app runs with bundled defaults
  for that run and blocks autosave until the user explicitly replaces the file with a backup; the
  original configuration is preserved.
- Legacy `LogFilter*.ini` files are not imported. Removed fields such as
  `device.adb_commands`, `device.hdc_commands`, `device.adb_path`,
  `device.hdc_path`, and `view.columns_visible` are ignored. Older top-level
  platform tables are also ignored; move them under `[platform.NAME]`. Delete the
  old configuration and restart to regenerate current defaults. Missing built-ins
  are added without overwriting edited commands or patterns.

## Development

Run the test suite:

```sh
cargo test
```

Check formatting:

```sh
cargo fmt --check
```

Enable tracing logs with `RUST_LOG`, for example:

```sh
RUST_LOG=logfilter=debug cargo run
```

## License

Apache-2.0, see [LICENSE](LICENSE).
