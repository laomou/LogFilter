# LogFilter

[![crates.io](https://img.shields.io/crates/v/logfilter.svg?logo=rust)](https://crates.io/crates/logfilter)
[![CI](https://github.com/laomou/LogFilter/actions/workflows/ci.yml/badge.svg)](https://github.com/laomou/LogFilter/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

[中文](README_zh.md)

LogFilter is a desktop viewer and filter for Android (logcat via adb) and HarmonyOS (hilog via hdc) logs, written in Rust with egui, focused on opening large log files, streaming device output, and quickly narrowing logs by level, process, thread, tag, and message text.

## Features

- Open local log files, including drag-and-drop and recent-file history.
- Browse large UTF-8 logs with an estimated-memory switch, a sparse disk index,
  and RAM-adaptive pages, without loading the complete file into memory.
- Stream logs from a device over adb (Android) or hdc (HarmonyOS), with selectable device and command presets.
- Automatically record original device output to disk, with a bounded live preview cache.
- Parse common Android logcat formats (`threadtime`, `time`, `brief`, kernel) and HarmonyOS `hilog`.
- Filter by log level, PID, TID, tag, message text, bookmarks, and errors.
- Highlight matching words separately from filtering.
- Toggle bookmarks by double-clicking rows and navigate via the right-side indicator.
- Save the currently filtered result to a timestamped text file.
- Customize visible columns, font size, table font, language, colors, encoding, and device command presets.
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

Or download a prebuilt binary for Windows / Linux / macOS from the [releases page](https://github.com/laomou/LogFilter/releases).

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
first 8 MiB and estimates full parsed memory from raw bytes, row count, per-row
structure/index overhead, and a 25% safety margin. It enters paging when that
estimate exceeds 60% of the log-memory budget. Files at least 4 GiB always page.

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

## adb Streaming

LogFilter can launch adb commands from the toolbar. By default it includes presets such as:

- `logcat -v threadtime`
- `logcat -v time`
- `logcat -b radio -v time`
- `logcat -b events -v time`
- `shell cat /proc/kmsg`

If `adb` is not on `PATH`, set `adb.adb_path` in the config file. On Windows, the app also checks the default Android Studio SDK location.

## HarmonyOS log compatibility

Built-in hdc log presets check tools in the device shell: use the original
preset with `hilog` when available, otherwise fall back to `hilogcat` default
streaming. Their flags are not interchangeable, so the fallback does not copy
`-v` or `-D`; a domain preset that cannot be applied emits a warning — use GUI
tag filters instead. Missing both tools is an explicit error. Custom commands
are unchanged. The two domain presets filter by subsystem: `0x2F00` (Security)
and `0x2D00` (DFX), named after the OpenHarmony hilog domain table.

Presets stream with plain `hilog` (or `hilog -v time`). They deliberately do
not use `-r`: per the official hilog source, `-r` clears the device log buffer
and exits, which would wipe the very log being captured. Older versions
shipped presets with `-r` (and the invalid `threadtime` format); configs saved
before the fix are migrated to the safe equivalents on load, and the old
strings still resolve to the safe commands if typed by hand.

hdc also reports protocol failures (no matching target, device dropped) as a
`[Fail] …` line on *stdout* while exiting 0; LogFilter detects that, records
nothing, and reports the failure instead of an ordinary "session ended".

This fallback still needs validation on the corresponding HarmonyOS NEXT device.

## Filtering

The main Find, Remove, and Highlight fields accept `|` separated terms. Matching is case-insensitive.

- Find: keep rows whose message contains any term.
- Remove: exclude rows whose message contains any term.
- Highlight: visually mark matching text without changing the filtered row set.
- Column headers for level, PID, thread, and tag can open picker panels for value-based filtering.
- Alt-click a tag cell to show only that tag; Alt-right-click a tag cell to exclude it.

## Configuration

Configuration is stored using the platform config directory:

- Linux: `~/.config/logfilter/config.toml`
- Windows: `%APPDATA%/logfilter/config/config.toml`
- macOS: `~/Library/Application Support/logfilter/config.toml`

Custom fonts can be dropped into the `fonts` subdirectory under the same config directory. The app loads `.ttf`, `.otf`, `.ttc`, and `.otc` files at startup and exposes them in the Format > Font menu.

### Platform columns and patterns

The complete defaults are in [config.default.toml](config.default.toml) at the repository root;
the application embeds this file as its default rule source. For a new setup, copy it
to the config directory above as `config.toml`. For an existing setup, merge or edit
only the platform sections rather than replacing your other settings.

Define each platform directly in the same `config.toml`, using only `columns` and
`patterns`, one regex per line. Run and exit once to save the full Android,
HarmonyOS and kernel defaults. Missing built-in platforms are added to older
configs without overwriting edited rules. **Exit before editing, then restart**;
there is no live reload, and autosave may overwrite external edits while running.
This abbreviated example replaces existing sections; do not declare a section twice:

```toml
[android]
columns = ["date", "time", "pid", "tid", "level", "tag", "message"]
patterns = [
    '^(?P<date>\d{2}-\d{2})\s+(?P<time>\d{2}:\d{2}:\d{2}\.\d+)\s+(?P<pid>\d+)\s+(?P<tid>\d+)\s+(?P<level>[VDIWEFA])\s+(?P<tag>[^:]+):\s?(?P<message>.*)$',
    '^(?P<level>[VDIWEFA])/(?P<tag>[^()]+)\(\s*(?P<pid>\d+)\s*\):\s?(?P<message>.*)$',
]

[harmonyos]
columns = ["date", "time", "pid", "tid", "level", "domain", "tag", "message"]
patterns = [
    '^(?P<date>\d{2}-\d{2})\s+(?P<time>\d{2}:\d{2}:\d{2}\.\d+)\s+(?P<pid>\d+)\s+(?P<tid>\d+)\s+(?P<level>[VDIWEFA])\s+(?P<domain>[^/\s]+)/(?P<tag>[^:]+):\s?(?P<message>.*)$',
]

[server]
columns = ["host", "level", "message"]
patterns = [
    '^(?P<host>\S+) (?P<level>\w+) (?P<message>.*)$',
]
```

- `columns` specifies names and display order. Named captures such as `(?P<host>...)`
  populate the corresponding column; missing captures stay blank.
- Patterns run in array order; the first match wins. Unmatched lines remain intact
  as the message. Column names use ASCII letters, digits and underscores, cannot
  start with a digit, and must be unique. `line` and `bookmark` are viewer-reserved.
- Select a platform in the toolbar to use its columns and rules. This selection is
  independent of adb/hdc and does not add a new device connector.
- Auto format retains the original column layout and tries HarmonyOS, Android,
  custom platforms in name order, then kernel. Select a platform explicitly to
  display custom columns such as `host`.
- `level` recognizes common abbreviations and names such as `I/INFO`, `W/WARN`,
  and `E/ERROR`. Find/Remove use `message`; existing PID/TID/tag filters remain.
  Other custom fields support display and copy, not generic field filters.
- Switching platforms reloads the local file or replays the recording preview,
  resetting row selection, bookmarks and column-value filters. It does not restart
  device capture or modify the recording. Paged and recording exports retain
  their parsing-rule snapshot. Invalid rules or columns are reported in the
  toolbar and kept in the configuration rather than silently discarded.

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
