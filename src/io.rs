use crate::model::EncodingChoice;
use encoding_rs::{CoderResult, Decoder, Encoding};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial: Option<u32>,
    #[cfg(windows)]
    file_index: Option<u64>,
    #[cfg(windows)]
    created: u64,
    #[cfg(not(any(unix, windows)))]
    created: Option<SystemTime>,
}

pub(crate) fn file_identity(file: &File) -> std::io::Result<FileIdentity> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(FileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
    #[cfg(windows)]
    {
        use std::mem::MaybeUninit;
        use std::os::windows::fs::MetadataExt;
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        };

        let mut info = MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::zeroed();
        // SAFETY: `file` owns a valid Windows file handle, and `info` points to
        // writable storage of the exact structure required by this API.
        let ok =
            unsafe { GetFileInformationByHandle(file.as_raw_handle().cast(), info.as_mut_ptr()) };
        let (volume_serial, file_index) = if ok != 0 {
            // SAFETY: a nonzero return means the API initialized `info`.
            let info = unsafe { info.assume_init() };
            (
                Some(info.dwVolumeSerialNumber),
                Some(((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64),
            )
        } else {
            // Some remote filesystems do not provide a file index. Keep file
            // loading functional and use creation time as a weaker fallback.
            (None, None)
        };
        Ok(FileIdentity {
            volume_serial,
            file_index,
            created: metadata.creation_time(),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(FileIdentity {
            created: metadata.created().ok(),
        })
    }
}

/// How the tail/follow poller should pick up data appended after the initial
/// load, decided once from the encoding chosen for that load.
pub enum Tail {
    /// `offset` is the byte position just past the end of the initial load. For
    /// UTF-8 and byte-safe legacy codepages (GBK, Shift_JIS, EUC-KR, Big5,
    /// Windows-1252) appended data is split on raw `\n`; UTF-16 is decoded into
    /// code units and split on the '\n' character (see `read_appended`).
    Append {
        offset: u64,
        enc: &'static Encoding,
        identity: FileIdentity,
    },
    /// The initial read ended with an unterminated line. Keep showing that
    /// provisional final line, but reload on the next file change so appended
    /// bytes are joined to it instead of appearing as a second row.
    ReloadOnChange {
        loaded_len: u64,
        modified: Option<SystemTime>,
        enc: &'static Encoding,
        identity: FileIdentity,
    },
}

impl Tail {
    /// Canonical name of the encoding actually used for this load (e.g. "UTF-8",
    /// "GBK", "UTF-16LE"). Lets the UI show the detected encoding rather than the
    /// user's menu choice — notably "Local" resolves to whatever was sniffed.
    pub fn encoding_name(&self) -> &'static str {
        match self {
            Tail::Append { enc, .. } | Tail::ReloadOnChange { enc, .. } => enc.name(),
        }
    }
}

/// Upper bound on how much appended data one tail poll will buffer.
///
/// A followed file can grow by an arbitrary amount between two polls (the app or
/// the OS was suspended, the poll thread was starved, a burst writer, a slow
/// network filesystem). Reading that whole growth into memory at once made the
/// peak unbounded — large enough to abort the process on allocation failure.
/// Reads are chunked at this size instead, and [`Appended::more`] tells the
/// caller to continue immediately rather than wait for the next tick.
const MAX_TAIL_READ: u64 = 64 * 1024 * 1024;

/// Maximum decoded UTF-8 bytes in one line during initial loading (excluding
/// its newline). A missing newline or binary input must not grow a buffer until
/// allocation aborts. Stop with an error and retain previously emitted lines.
pub(crate) const MAX_INITIAL_LINE_BYTES: usize = 64 * 1024 * 1024;

// Compile-time guard: a larger budget re-opens the unbounded-peak issue the
// chunked read fixes, so raising it has to be a deliberate, reviewed change
// rather than a stray edit. `tail_default_budget_bounds_one_poll_end_to_end`
// covers the behavioural side of the same invariant.
const _: () = assert!(
    MAX_TAIL_READ <= 64 * 1024 * 1024,
    "raising MAX_TAIL_READ re-opens the tail read memory peak"
);

/// Bytes kept immediately before the tail offset to detect an in-place rewrite.
///
/// Size alone cannot see `copytruncate` rotation (same inode, and it can regrow
/// past the old offset within one poll) or a replacement of exactly the same
/// length — both would splice the new file's content onto the old offset.
pub(crate) const TAIL_ANCHOR_BYTES: u64 = 64;

/// The bytes immediately before `offset`, for [`read_appended_checked`].
///
/// Empty when `offset` is 0 (nothing consumed yet) or the file cannot be read;
/// an empty anchor disables the rewrite check rather than failing the poll.
pub(crate) fn tail_anchor(path: &Path, offset: u64) -> Vec<u8> {
    File::open(path)
        .and_then(|mut file| {
            let len = TAIL_ANCHOR_BYTES.min(offset);
            if len == 0 {
                return Ok(Vec::new());
            }
            let mut buf = vec![0u8; len as usize];
            file.seek(SeekFrom::Start(offset - len))?;
            file.read_exact(&mut buf)?;
            Ok(buf)
        })
        .unwrap_or_default()
}

/// Result of reading data appended since a previous tail offset.
pub struct Appended {
    /// New byte offset (just past the last complete line consumed).
    pub offset: u64,
    /// True if the path now points to a different file, or the same file is
    /// shorter than `offset` — the caller should reload instead of appending.
    pub truncated: bool,
    /// True while the file still holds data this call deliberately did not
    /// consume (the [`MAX_TAIL_READ`] budget was reached, or a partial line is
    /// still being held back).
    ///
    /// The caller should poll again immediately instead of sleeping, so a large
    /// backlog drains quickly while the memory per read stays bounded. `more` is
    /// never set when the call consumed nothing, so it cannot spin.
    pub more: bool,
    /// This call emitted an over-budget *fragment* — a prefix of a line longer
    /// than the read budget, without its terminating newline. The next read
    /// must drop one leading newline if the stream happens to start exactly at
    /// that terminator, or it would resurface as a phantom empty row.
    pub fragment_pending_newline: bool,
}

/// A tail-read failure that retrying is not expected to fix.
///
/// Carried as an [`std::io::Error`] payload so the follower can recognise *our*
/// deliberately-permanent failures instead of guessing from
/// [`std::io::ErrorKind`]. `ErrorKind` is a coarse vocabulary shared with the OS:
/// a `read`/`seek` failure that happens to report `InvalidData` — or any other
/// kind — must keep the follower polling, because reloading the file can
/// genuinely recover it.
#[derive(Debug)]
pub(crate) struct PermanentTailReadError(&'static str);

impl std::fmt::Display for PermanentTailReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PermanentTailReadError {}

/// An [`std::io::Error`] explicitly marked as unfixable by retrying.
pub(crate) fn permanent_io_error(message: &'static str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::OutOfMemory,
        PermanentTailReadError(message),
    )
}

/// Reserve a buffer for `want` bytes without ever aborting the process.
///
/// `Vec::with_capacity` routes an allocation failure to `handle_alloc_error`,
/// which aborts: no unwinding, no error message, unsaved work lost.
/// `try_reserve_exact` turns the same refusal into an `Err`. On `Err` no buffer
/// is handed back, so a failed reservation can never be read from or written to.
pub(crate) fn reserve_buffer(want: usize) -> std::io::Result<Vec<u8>> {
    let mut raw: Vec<u8> = Vec::new();
    raw.try_reserve_exact(want)
        .map_err(|_| permanent_io_error("not enough memory to buffer appended log data"))?;
    Ok(raw)
}

/// Buffer at most `want` bytes of the appended range starting at `offset`.
///
/// Reserves exactly `want` bytes up front and never reads past it, so a writer
/// that appends faster than we read cannot make the buffer grow without bound.
fn read_appended_bytes(file: &mut File, offset: u64, want: usize) -> std::io::Result<Vec<u8>> {
    let mut raw = reserve_buffer(want)?;
    // `reserve_buffer` already reserved the capacity, so this resize cannot
    // reallocate — and returning early on `Err` above means the buffer is never
    // touched when the reservation failed.
    raw.resize(want, 0);
    file.seek(SeekFrom::Start(offset))?;
    let mut filled = 0usize;
    while filled < want {
        match file.read(&mut raw[filled..]) {
            Ok(0) => break, // EOF (or the file was truncated under us)
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    raw.truncate(filled);
    Ok(raw)
}

/// Largest prefix of `raw` that ends on a complete character boundary for `enc`.
///
/// Used when an over-long line has to be split at the read budget: cutting a
/// character in half decodes its head to U+FFFD *and* leaves the orphaned tail
/// bytes to decay to a second U+FFFD on the next read, corrupting two rows
/// instead of one. The unconsumed tail is simply left for the next read.
///
/// Never returns 0 for non-empty `raw` unless the chunk genuinely holds no
/// complete character, so a caller that falls back to consuming the chunk can
/// always make progress.
fn floor_char_boundary(enc: &'static Encoding, raw: &[u8]) -> usize {
    if enc == encoding_rs::UTF_8 {
        return match std::str::from_utf8(raw) {
            Ok(_) => raw.len(),
            // `valid_up_to` is by definition the end of the last complete
            // character. A genuinely malformed byte lands here too; its position
            // is still the right place to stop and leave the rest for next time.
            Err(e) => e.valid_up_to(),
        };
    }
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        // Whole code units only; a trailing half code unit is held back.
        let units = raw.len() & !1;
        // A trailing high surrogate is probably paired with the first code unit
        // of the next chunk. Only hold it back when a unit precedes it: an empty
        // prefix would leave the offset unable to advance.
        if units >= 4 && is_high_surrogate(enc, &raw[units - 2..units]) {
            return units - 2;
        }
        return units;
    }
    // Legacy East-Asian codepages (GBK/Shift_JIS/EUC-KR/Big5, plus windows-1252)
    // keep the raw chunk: locating their boundaries needs decoder state that
    // `encoding_rs` does not expose, and splitting one costs a single U+FFFD in a
    // line already larger than the read budget.
    raw.len()
}

/// Whether the two bytes of one UTF-16 code unit are a high surrogate.
fn is_high_surrogate(enc: &'static Encoding, unit: &[u8]) -> bool {
    debug_assert_eq!(unit.len(), 2);
    let value = if enc == encoding_rs::UTF_16LE {
        u16::from_le_bytes([unit[0], unit[1]])
    } else {
        u16::from_be_bytes([unit[0], unit[1]])
    };
    (0xD800..=0xDBFF).contains(&value)
}

/// Stream a UTF-8 (or BOM-detected UTF-16) file's lines into `tx`.
///
/// Returns `Ok(Tail)` describing how to follow subsequent appends on clean EOF
/// (or when a newer source epoch supersedes this load). Read errors, oversized
/// lines and allocation failures return `Err` so the UI reports a partial load.
pub fn send_utf8_lines(
    file: File,
    tx: LineSender,
    epoch: u64,
    source_epoch: Arc<AtomicU64>,
    hold_partial_tail: bool,
) -> std::io::Result<Tail> {
    // Use the same fixed-size decoder and bounded line buffer for every file
    // encoding, including BOM-detected UTF-16 and lossy UTF-8.
    send_decoded_lines_with_enc(
        file,
        tx,
        epoch,
        source_epoch,
        encoding_rs::UTF_8,
        hold_partial_tail,
    )
}

pub fn send_decoded_lines(
    mut file: File,
    tx: LineSender,
    epoch: u64,
    source_epoch: Arc<AtomicU64>,
    choice: EncodingChoice,
    hold_partial_tail: bool,
) -> std::io::Result<Tail> {
    let enc = match choice {
        EncodingChoice::Utf8 => encoding_rs::UTF_8,
        EncodingChoice::Local => {
            // UTF-8 is self-validating: a legacy-encoded (GBK/Shift_JIS/…) file's
            // multibyte sequences almost never form valid UTF-8, while real UTF-8
            // virtually never validates by accident. So sniff a prefix first.
            // An all-ASCII prefix is conclusive for NEITHER encoding: decode it
            // with the locale's legacy codepage, which is also what a pure-ASCII
            // file produces under UTF-8 — so a legacy file that merely starts
            // with an English banner is no longer mojibaked from its first
            // non-ASCII byte onward.
            match sniff_utf8_prefix(&mut file)? {
                Utf8Prefix::Utf8 => encoding_rs::UTF_8,
                Utf8Prefix::NotUtf8 | Utf8Prefix::Inconclusive => {
                    let locale = sys_locale::get_locale().unwrap_or_else(|| "en-US".into());
                    pick_local_encoding(&locale)
                }
            }
        }
    };
    send_decoded_lines_with_enc(file, tx, epoch, source_epoch, enc, hold_partial_tail)
}

/// Outcome of the Local-encoding prefix sniff.
enum Utf8Prefix {
    /// The prefix holds non-ASCII bytes that validate as UTF-8.
    Utf8,
    /// The prefix holds non-ASCII bytes that are not valid UTF-8.
    NotUtf8,
    /// The prefix is pure ASCII: it decodes identically under UTF-8 and the
    /// locale codepage, so the sniff cannot choose between them.
    Inconclusive,
}

/// Peek up to 64 KiB from the start of `file` and classify its UTF-8-ness, then
/// rewind so the caller reads from the beginning. A truncated multibyte
/// sequence at the sniff boundary is tolerated: if the only error is an
/// incomplete tail, the prefix is still treated as UTF-8.
fn sniff_utf8_prefix(file: &mut File) -> std::io::Result<Utf8Prefix> {
    const SNIFF: usize = 64 * 1024;
    let mut buf = [0u8; SNIFF];
    let mut read = 0;
    // A single read() may return a short count; loop until the buffer is full or
    // EOF so a large file is actually sniffed on its first 64 KiB, not ~8 KiB.
    while read < buf.len() {
        let n = file.read(&mut buf[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    file.seek(SeekFrom::Start(0))?;
    let bytes = &buf[..read];
    if bytes.iter().all(|&b| b < 0x80) {
        return Ok(Utf8Prefix::Inconclusive);
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => Ok(Utf8Prefix::Utf8),
        // `valid_up_to` bytes decoded cleanly; if the remaining error is only a
        // multibyte char cut off by the 64 KiB boundary (no explicit error_len),
        // the content is still UTF-8 — the cut is our artifact, not the file's.
        Err(e) => Ok(if e.error_len().is_none() && e.valid_up_to() > 0 {
            Utf8Prefix::Utf8
        } else {
            Utf8Prefix::NotUtf8
        }),
    }
}

fn send_decoded_lines_with_enc(
    file: File,
    tx: LineSender,
    epoch: u64,
    source_epoch: Arc<AtomicU64>,
    enc: &'static Encoding,
    hold_partial_tail: bool,
) -> std::io::Result<Tail> {
    let identity = file_identity(&file)?;
    let mut reader = BufReader::with_capacity(8192, file);
    // A UTF-16 BOM carries byte-order information. A UTF-8 BOM, however,
    // must not override a legacy encoding chosen after the Local sniff found
    // invalid UTF-8 bytes. Strip that marker and decode with the chosen codec.
    let bom = Encoding::for_bom(reader.fill_buf()?);
    let mut bom_bytes = 0;
    let enc = match bom {
        Some((detected, len)) if detected == encoding_rs::UTF_8 && enc != encoding_rs::UTF_8 => {
            reader.consume(len);
            bom_bytes = len as u64;
            enc
        }
        Some((detected, len))
            if detected == encoding_rs::UTF_16LE || detected == encoding_rs::UTF_16BE =>
        {
            // Consume the UTF-16 BOM explicitly and include it in absolute file
            // offsets. This gives the held-tail anchor a code-unit-aligned floor.
            reader.consume(len);
            bom_bytes = len as u64;
            detected
        }
        Some((detected, _)) => detected,
        None => enc,
    };
    let mut decoder = enc.new_decoder_with_bom_removal();
    let mut lines = InitialLines::new(MAX_INITIAL_LINE_BYTES);
    let mut raw_buf = [0u8; 8192];
    let mut read_bytes: u64 = bom_bytes;
    // All encodings here tail incrementally: UTF-8 and the byte-safe legacy
    // codepages split on raw `\n`, and UTF-16 is handled specially in
    // `read_appended` (decode code units, split on the '\n' character).
    let is_utf16 = enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE;
    let tail_for = |bytes: u64| {
        // UTF-16 tails by whole code units, so a base offset caught mid-unit
        // (odd — the file was flushed half a code unit) would misalign every
        // later read and stall the tail. Round down to a whole code unit.
        let offset = if is_utf16 { bytes & !1 } else { bytes };
        Tail::Append {
            offset,
            enc,
            identity,
        }
    };
    let mut emit =
        |line| source_epoch.load(Ordering::Acquire) == epoch && send_throttled(&tx, epoch, line);
    loop {
        if source_epoch.load(Ordering::Acquire) != epoch {
            return Ok(tail_for(read_bytes));
        }
        let n = match reader.read(&mut raw_buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        read_bytes += n as u64;
        if !decode_chunk(&mut decoder, &raw_buf[..n], n == 0, &mut lines, &mut emit)? {
            return Ok(tail_for(read_bytes));
        }
        if n == 0 {
            break;
        }
    }
    // Emit any remaining text without a trailing newline as a final line.
    let has_partial_line = !lines.pending.is_empty();
    // `hold_partial_tail` is set for the reload pass — a file reopened after its
    // follower detected truncation/rotation. Emitting the tentative final line
    // here would re-arm `Tail::ReloadOnChange`, and every later change to that
    // live log would trigger ANOTHER whole-file reload (O(size) I/O per poll).
    // Instead, keep the partial line out of the model and tail from its start:
    // the first append read delivers the completed line exactly once.
    let hold = hold_partial_tail;
    if has_partial_line && !hold {
        // Match the UTF-8 reader's `read_until` behavior: a final logical line
        // is preserved even if CR/LF normalization leaves it empty (for example
        // a file ending in a lone `\r`).
        if !emit(lines.take_line()) {
            return Ok(tail_for(read_bytes));
        }
    }
    if has_partial_line {
        if hold {
            // The follower checks the epoch on every poll and this load just ran
            // with it, so the tail is safe to arm.
            let partial_start = partial_line_start(reader.get_mut(), read_bytes, bom_bytes, enc)?;
            return Ok(Tail::Append {
                offset: partial_start,
                enc,
                identity,
            });
        }
        let metadata = reader.get_ref().metadata()?;
        Ok(Tail::ReloadOnChange {
            loaded_len: read_bytes,
            modified: metadata.modified().ok(),
            enc,
            identity,
        })
    } else {
        Ok(tail_for(read_bytes))
    }
}

/// Byte offset of the start of the (unterminated) final line in a file whose
/// loaded prefix is `end` bytes long: the byte after the last `\n` at or before
/// `end`, never below `floor` (the load start, just past the BOM). Scans
/// backwards in 64 KiB chunks; the partial line is capped at
/// `MAX_INITIAL_LINE_BYTES` by the load itself, so the scan stays bounded.
fn partial_line_start(
    file: &mut File,
    end: u64,
    floor: u64,
    enc: &'static Encoding,
) -> std::io::Result<u64> {
    const CHUNK: u64 = 64 * 1024;
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        // UTF-16 newline detection must operate on aligned code units. Searching
        // for a raw 0x0A byte can match the high byte of an unrelated character
        // and, more importantly, return an odd offset that misaligns the tail.
        let mut pos = floor + ((end.saturating_sub(floor)) / 2) * 2;
        while pos > floor {
            let span = (pos - floor).min(CHUNK);
            let from = pos - (span / 2) * 2;
            let mut buf = vec![0u8; (pos - from) as usize];
            file.seek(SeekFrom::Start(from))?;
            file.read_exact(&mut buf)?;
            for i in (0..buf.len().saturating_sub(1)).step_by(2).rev() {
                let newline = if enc == encoding_rs::UTF_16LE {
                    buf[i] == b'\n' && buf[i + 1] == 0
                } else {
                    buf[i] == 0 && buf[i + 1] == b'\n'
                };
                if newline {
                    return Ok(from + i as u64 + 2);
                }
            }
            pos = from;
        }
        return Ok(floor);
    }
    let mut pos = end;
    loop {
        if pos <= floor {
            return Ok(floor);
        }
        let from = pos.saturating_sub(CHUNK).max(floor);
        let take = (pos - from) as usize;
        file.seek(SeekFrom::Start(from))?;
        let mut buf = vec![0u8; take];
        file.read_exact(&mut buf)?;
        if let Some(i) = buf.iter().rposition(|&b| b == b'\n') {
            return Ok(from + i as u64 + 1);
        }
        pos = from;
    }
}

/// Read bytes appended to `path` since `offset` and send each COMPLETE line
/// (terminated by `\n`) via `tx`, decoded with `enc`. A trailing partial line
/// (no newline yet — a log entry mid-write) is intentionally left unread so it
/// isn't shown truncated; it will be picked up once its newline arrives. This
/// is the "strategy A" tailing behavior.
///
/// Returns the new offset (advanced only past complete lines) and whether the
/// file is now shorter than `offset` (truncated → caller should reload).
#[cfg(test)]
pub fn read_appended(
    path: &Path,
    offset: u64,
    enc: &'static Encoding,
    tx: &LineSender,
    epoch: u64,
) -> std::io::Result<Appended> {
    read_appended_checked(
        path,
        offset,
        enc,
        tx,
        epoch,
        None,
        &tail_anchor(path, offset),
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn read_appended_checked(
    path: &Path,
    offset: u64,
    enc: &'static Encoding,
    tx: &LineSender,
    epoch: u64,
    expected_identity: Option<FileIdentity>,
    anchor: &[u8],
    skip_fragment_newline: bool,
) -> std::io::Result<Appended> {
    read_appended_with_budget(
        path,
        offset,
        enc,
        tx,
        epoch,
        expected_identity,
        anchor,
        MAX_TAIL_READ,
        skip_fragment_newline,
    )
}

/// [`read_appended_checked`] with an explicit per-call read budget.
///
/// Split out so tests can drive chunking, the `more` backlog, and over-long
/// lines with small inputs instead of multi-megabyte files.
#[allow(clippy::too_many_arguments)]
fn read_appended_with_budget(
    path: &Path,
    offset: u64,
    enc: &'static Encoding,
    tx: &LineSender,
    epoch: u64,
    expected_identity: Option<FileIdentity>,
    anchor: &[u8],
    max_read: u64,
    skip_fragment_newline: bool,
) -> std::io::Result<Appended> {
    let mut file = File::open(path)?;
    if expected_identity.is_some_and(|expected| file_identity(&file).ok() != Some(expected)) {
        return Ok(Appended {
            offset,
            truncated: true,
            more: false,
            fragment_pending_newline: false,
        });
    }
    let len = file.seek(SeekFrom::End(0))?;
    if len < offset {
        return Ok(Appended {
            offset,
            truncated: true,
            more: false,
            fragment_pending_newline: false,
        });
    }
    // The already-consumed prefix must still be the content we consumed. An
    // in-place rewrite keeps the inode and may even restore the same length, so
    // neither the identity nor the size check catches `copytruncate` rotation or
    // `cat new > log`; without this the head of the new file is skipped and the
    // first appended row is a mid-line splice.
    if !anchor.is_empty() {
        let start = offset.checked_sub(anchor.len() as u64);
        let mut seen = vec![0u8; anchor.len()];
        let unchanged = start.is_some_and(|start| {
            file.seek(SeekFrom::Start(start))
                .and_then(|_| file.read_exact(&mut seen))
                .is_ok()
                && seen == anchor
        });
        if !unchanged {
            return Ok(Appended {
                offset,
                truncated: true,
                more: false,
                fragment_pending_newline: false,
            });
        }
    }
    if len == offset {
        return Ok(Appended {
            offset,
            truncated: false,
            more: false,
            fragment_pending_newline: false,
        });
    }
    // Bounded, chunked read: buffer at most `max_read` of the growth, so the
    // peak no longer scales with how much the file grew between two polls. The
    // budget is capped at `MAX_TAIL_READ`, which fits in `usize` on every
    // supported target, so the range conversion below cannot actually overflow;
    // keeping it total avoids inventing an `InvalidData` error that a caller
    // could mistake for something a reload would recover.
    let budget = max_read.min(MAX_TAIL_READ);
    let want = usize::try_from((len - offset).min(budget)).unwrap_or(usize::MAX);
    let raw = read_appended_bytes(&mut file, offset, want)?;
    // The file held more bytes than this call was willing to read. Together with
    // an unterminated line below, that means a single line longer than the budget.
    let unconsumed_beyond = (offset + raw.len() as u64) < len;

    // UTF-16: `0x0A` also occurs as a byte inside unrelated code units, so we
    // can't split on raw newline bytes. Decode whole 2-byte code units, split on
    // the '\n' *character*, and advance the offset by the UTF-16 byte length of
    // what we consumed. (This lets UTF-16 files tail incrementally instead of
    // reloading the whole file on every size change.)
    if enc == encoding_rs::UTF_16LE || enc == encoding_rs::UTF_16BE {
        // Whole code units only, and a trailing high surrogate is left for the
        // next read (see `floor_char_boundary`).
        let usable = floor_char_boundary(enc, &raw);
        // decode_without_bom_handling: a plain decode() would BOM-sniff the chunk
        // and, if it happens to start with BOM-like bytes (a real U+FEFF char, or
        // 0xFFFE), drop a char or switch encoding — drifting the byte offset.
        let (text, _) = enc.decode_without_bom_handling(&raw[..usable]);
        // The previous read emitted an over-budget fragment. If the stream now
        // starts exactly at that fragment's terminator, the newline belongs to
        // the already-emitted row: count it in the offset and drop it so it
        // cannot resurface as a phantom empty row.
        let (text, skip_units) = if skip_fragment_newline && text.starts_with('\n') {
            (&text[1..], 2u64)
        } else {
            (text.as_ref(), 0u64)
        };
        let mut emitted_fragment = false;
        let consumed_chars = match text.rfind('\n') {
            Some(nl) => nl + 1,
            // No complete line in this chunk, and the file holds more than we
            // read: the line exceeds the budget. Emit what we buffered so the
            // tail keeps moving instead of retrying the same read forever.
            None if unconsumed_beyond => {
                emitted_fragment = true;
                text.len()
            }
            None => {
                return Ok(Appended {
                    offset: offset + skip_units,
                    truncated: false,
                    more: false,
                    fragment_pending_newline: false,
                })
            }
        };
        if consumed_chars == 0 {
            // Nothing consumable (e.g. only a stray half code unit): report no
            // progress so the caller does not spin.
            return Ok(Appended {
                offset: offset + skip_units,
                truncated: false,
                more: false,
                fragment_pending_newline: false,
            });
        }
        let consumed = &text[..consumed_chars];
        for chunk in consumed.split_inclusive('\n') {
            let line = chunk.trim_end_matches(['\r', '\n']).to_string();
            if !send_throttled(tx, epoch, line) {
                return Ok(Appended {
                    offset: offset + skip_units,
                    truncated: false,
                    more: false,
                    fragment_pending_newline: false,
                });
            }
        }
        let consumed_bytes = consumed.encode_utf16().count() as u64 * 2;
        let new_offset = offset + skip_units + consumed_bytes;
        return Ok(Appended {
            offset: new_offset,
            truncated: false,
            more: new_offset < len,
            fragment_pending_newline: emitted_fragment,
        });
    }

    // Same fragment-terminator handling as the UTF-16 arm above, for the
    // byte-safe codepages (UTF-8 and the legacy single/multibyte ones).
    let (raw, offset) = if skip_fragment_newline && raw.first() == Some(&b'\n') {
        (&raw[1..], offset + 1)
    } else {
        (&raw[..], offset)
    };
    // Only consume up to the last newline; bytes after it are a partial line.
    let mut emitted_fragment = false;
    let end = match raw.iter().rposition(|&b| b == b'\n') {
        Some(nl) => nl + 1,
        // No complete line in this chunk, and the file holds more than we read:
        // the line exceeds the budget. Emit a prefix so the tail keeps moving,
        // backing off to a character boundary so the split cannot halve a
        // character; the unconsumed tail is picked up by the next read.
        None if unconsumed_beyond => {
            emitted_fragment = true;
            let safe = floor_char_boundary(enc, raw);
            if safe == 0 {
                // The chunk is nothing but an incomplete character (only
                // reachable when the budget is smaller than one character).
                // Waiting cannot complete it because the file already holds more
                // bytes, so consume it lossily: one bad row beats an offset that
                // never advances.
                raw.len()
            } else {
                safe
            }
        }
        None => {
            // No complete line yet — leave the offset untouched.
            return Ok(Appended {
                offset,
                truncated: false,
                more: false,
                fragment_pending_newline: false,
            });
        }
    };
    if end == 0 {
        // The read raced a truncation and returned nothing: no progress.
        return Ok(Appended {
            offset,
            truncated: false,
            more: false,
            fragment_pending_newline: false,
        });
    }
    let complete = &raw[..end];
    for chunk in complete.split_inclusive(|&b| b == b'\n') {
        // `decode` sniffs a BOM at the start of *each* slice and would decode this
        // one line with whatever encoding that BOM names: a windows-1252/GBK row
        // starting with FF FE would be read as UTF-16, and a UTF-8 row starting
        // with EF BB BF would silently lose its U+FEFF. The file-level BOM was
        // already resolved for the initial load; here the bytes are content.
        let (cow, _) = enc.decode_without_bom_handling(chunk);
        let line = cow.trim_end_matches(['\r', '\n']).to_string();
        if !send_throttled(tx, epoch, line) {
            return Ok(Appended {
                offset,
                truncated: false,
                more: false,
                fragment_pending_newline: false,
            });
        }
    }
    let new_offset = offset + complete.len() as u64;
    Ok(Appended {
        offset: new_offset,
        truncated: false,
        more: new_offset < len,
        fragment_pending_newline: emitted_fragment,
    })
}

pub(crate) fn file_changed_since(
    path: &Path,
    loaded_len: u64,
    modified: Option<SystemTime>,
    identity: FileIdentity,
) -> std::io::Result<bool> {
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    Ok(metadata.len() != loaded_len
        || file_identity(&file)? != identity
        || metadata.modified().ok() != modified)
}

/// Buffer only the unfinished line, using fallible, capped growth. Completed
/// strings transfer directly to the channel without allocating a second copy.
struct InitialLines {
    pending: String,
    max_bytes: usize,
}

impl InitialLines {
    fn new(max_bytes: usize) -> Self {
        Self {
            pending: String::new(),
            max_bytes,
        }
    }

    fn push(&mut self, text: &str, emit: &mut impl FnMut(String) -> bool) -> std::io::Result<bool> {
        for part in text.split_inclusive('\n') {
            let content = part.strip_suffix('\n').unwrap_or(part);
            reserve_initial_line(&mut self.pending, content.len(), self.max_bytes)?;
            self.pending.push_str(content);
            if part.ends_with('\n') && !emit(self.take_line()) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn take_line(&mut self) -> String {
        self.pending
            .truncate(self.pending.trim_end_matches('\r').len());
        std::mem::take(&mut self.pending)
    }
}

fn reserve_initial_line(line: &mut String, additional: usize, limit: usize) -> std::io::Result<()> {
    let needed = line
        .len()
        .checked_add(additional)
        .filter(|&n| n <= limit)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("log line exceeds the {limit}-byte decoded limit; loading stopped"),
            )
        })?;
    if needed > line.capacity() {
        // Geometric growth avoids copying an ever longer prefix every 8 KiB;
        // capping the requested capacity prevents rounding above the limit.
        let capacity = needed.max(line.capacity().saturating_mul(2)).min(limit);
        line.try_reserve_exact(capacity - line.len()).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "not enough memory to buffer a log line; loading stopped",
            )
        })?;
    }
    Ok(())
}

/// Decode into a fixed-size scratch buffer. Decoder state retains incomplete
/// characters between chunks; only complete UTF-8 text reaches the line buffer.
fn decode_chunk(
    decoder: &mut Decoder,
    mut input: &[u8],
    last: bool,
    lines: &mut InitialLines,
    emit: &mut impl FnMut(String) -> bool,
) -> std::io::Result<bool> {
    let mut decoded = [0u8; 8192];
    loop {
        let (result, read, written, _) = decoder.decode_to_utf8(input, &mut decoded, last);
        input = &input[read..];
        let text = std::str::from_utf8(&decoded[..written]).expect("decoder produces valid UTF-8");
        if !lines.push(text, emit)? {
            return Ok(false);
        }
        if result == CoderResult::InputEmpty {
            return Ok(true);
        }
    }
}

/// Read one `\n`-terminated line into `out`, refusing to grow past `max_bytes`.
///
/// Returns the number of bytes read (`0` at end of input). Bytes are accumulated
/// in `out` so a caller can keep the original bytes instead of a decoded string —
/// the recording export writes them back verbatim. `cancelled` is polled between
/// buffer fills so a superseded request stops promptly, and `too_long` is the
/// error message for a line over the cap.
pub(crate) fn read_line_bounded(
    reader: &mut impl BufRead,
    out: &mut Vec<u8>,
    max_bytes: usize,
    cancelled: &impl Fn() -> bool,
    too_long: &str,
) -> std::io::Result<usize> {
    out.clear();
    let mut total = 0usize;
    loop {
        if cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "paged request cancelled",
            ));
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(total);
        }
        let take = available
            .iter()
            .position(|&b| b == b'\n')
            .map_or(available.len(), |i| i + 1);
        if total.saturating_add(take) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                too_long.to_string(),
            ));
        }
        if total + take > out.capacity() {
            let capacity = out
                .capacity()
                .saturating_mul(2)
                .max(total + take)
                .min(max_bytes);
            out.try_reserve_exact(capacity - out.len()).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::OutOfMemory, "cannot allocate log line")
            })?;
        }
        out.extend_from_slice(&available[..take]);
        reader.consume(take);
        total += take;
        if out.last() == Some(&b'\n') {
            return Ok(total);
        }
    }
}

pub(crate) fn same_file(a: &File, b: &File) -> std::io::Result<bool> {
    Ok(file_identity(a)? == file_identity(b)?)
}

/// Lines allowed to sit queued ahead of the ingest side before a *file* reader
/// waits.
///
/// The log channel is unbounded so the device reader never blocks on it (see
/// `transport::log_channel`) — there, waiting would let adb's pipe fill and cost
/// us logs on the device. The file paths have no pipe to protect, so they apply
/// their own backpressure instead: a fast disk read must not queue the whole file
/// as Strings ahead of the slower parse/append step.
pub(crate) const MAX_QUEUED_LINES: usize = 8192;
/// Bound queued text to 256 MiB while still allowing up to `MAX_QUEUED_LINES`
/// ordinary rows to buffer ahead of the ingest thread so 512-line batching stays
/// full without busy-spinning.
pub(crate) const MAX_QUEUED_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRecvTimeoutError {
    Timeout,
    Disconnected,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineRecvError {
    Disconnected,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineTryRecvError {
    Empty,
    Disconnected,
}

struct LineQueue {
    items: VecDeque<(u64, String)>,
    queued_bytes: usize,
    senders: usize,
    receiver_alive: bool,
}

struct LineChannelState {
    queue: Mutex<LineQueue>,
    not_full: Condvar,
    not_empty: Condvar,
    max_lines: usize,
    max_bytes: usize,
}

/// Sender half of the local-file line channel bounded by both line count and
/// queued string bytes. Blocks on a Condvar instead of busy-spinning.
pub struct LineSender {
    state: Arc<LineChannelState>,
}

/// Receiver half of the local-file line channel.
pub struct LineReceiver {
    state: Arc<LineChannelState>,
}

/// Create the production local-file line channel bounded by `MAX_QUEUED_LINES`
/// and `MAX_QUEUED_BYTES`.
pub(crate) fn file_line_channel() -> (LineSender, LineReceiver) {
    line_channel(MAX_QUEUED_LINES, MAX_QUEUED_BYTES)
}

/// Create a byte- and line-bounded channel with explicit limits.
pub(crate) fn line_channel(max_lines: usize, max_bytes: usize) -> (LineSender, LineReceiver) {
    let state = Arc::new(LineChannelState {
        queue: Mutex::new(LineQueue {
            items: VecDeque::new(),
            queued_bytes: 0,
            senders: 1,
            receiver_alive: true,
        }),
        not_full: Condvar::new(),
        not_empty: Condvar::new(),
        max_lines: max_lines.max(1),
        max_bytes: max_bytes.max(1),
    });
    (
        LineSender {
            state: Arc::clone(&state),
        },
        LineReceiver { state },
    )
}

impl Clone for LineSender {
    fn clone(&self) -> Self {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.senders += 1;
        drop(guard);
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl Drop for LineSender {
    fn drop(&mut self) {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.senders = guard.senders.saturating_sub(1);
        if guard.senders == 0 {
            self.state.not_empty.notify_all();
        }
    }
}

impl LineSender {
    /// Enqueue a line, blocking until both line-count and byte budgets allow it.
    /// A single line larger than `max_bytes` is still accepted when the queue is
    /// empty so forward progress is never wedged. Returns false if the receiver
    /// has been dropped.
    pub fn send_line(&self, epoch: u64, line: String) -> bool {
        let line_bytes = line.len();
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        while guard.receiver_alive
            && (guard.items.len() >= self.state.max_lines
                || (!guard.items.is_empty()
                    && guard.queued_bytes.saturating_add(line_bytes) > self.state.max_bytes))
        {
            guard = self
                .state
                .not_full
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
        if !guard.receiver_alive {
            return false;
        }
        guard.queued_bytes = guard.queued_bytes.saturating_add(line_bytes);
        guard.items.push_back((epoch, line));
        self.state.not_empty.notify_one();
        true
    }

    #[cfg(test)]
    pub fn send(&self, item: (u64, String)) -> Result<(), (u64, String)> {
        if self.send_line(item.0, item.1) {
            Ok(())
        } else {
            Err((0, String::new()))
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .is_empty()
    }
}

impl Drop for LineReceiver {
    fn drop(&mut self) {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        guard.receiver_alive = false;
        guard.items.clear();
        guard.queued_bytes = 0;
        self.state.not_full.notify_all();
    }
}

impl LineReceiver {
    fn pop_locked(&self, guard: &mut LineQueue) -> Option<(u64, String)> {
        let item = guard.items.pop_front()?;
        guard.queued_bytes = guard.queued_bytes.saturating_sub(item.1.len());
        self.state.not_full.notify_all();
        Some(item)
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<(u64, String), LineRecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = self.pop_locked(&mut guard) {
                return Ok(item);
            }
            if guard.senders == 0 {
                return Err(LineRecvTimeoutError::Disconnected);
            }
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                return Err(LineRecvTimeoutError::Timeout);
            }
            let (next, _) = self
                .state
                .not_empty
                .wait_timeout(guard, remain)
                .unwrap_or_else(|e| e.into_inner());
            guard = next;
        }
    }

    #[cfg(test)]
    pub fn recv(&self) -> Result<(u64, String), LineRecvError> {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = self.pop_locked(&mut guard) {
                return Ok(item);
            }
            if guard.senders == 0 {
                return Err(LineRecvError::Disconnected);
            }
            guard = self
                .state
                .not_empty
                .wait(guard)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .is_empty()
    }

    #[cfg(test)]
    pub fn try_recv(&self) -> Result<(u64, String), LineTryRecvError> {
        let mut guard = self.state.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = self.pop_locked(&mut guard) {
            Ok(item)
        } else if guard.senders == 0 {
            Err(LineTryRecvError::Disconnected)
        } else {
            Err(LineTryRecvError::Empty)
        }
    }

    #[cfg(test)]
    pub fn try_iter(&self) -> impl Iterator<Item = (u64, String)> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .items
            .len()
    }

    #[cfg(test)]
    pub fn queued_bytes(&self) -> usize {
        self.state
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .queued_bytes
    }
}

/// Hand a line to the ingest side, waiting on the channel's Condvar while the
/// queue is at either its line-count or byte ceiling.
///
/// Returns false when the receiver is gone.
fn send_throttled(tx: &LineSender, epoch: u64, line: String) -> bool {
    tx.send_line(epoch, line)
}

pub fn pick_local_encoding(locale: &str) -> &'static Encoding {
    let low = locale.to_ascii_lowercase();
    if low.starts_with("zh") {
        let is_traditional = low
            .split(['-', '_', '.', '@'])
            .any(|part| matches!(part, "tw" | "hk" | "mo" | "hant"));
        if is_traditional {
            encoding_rs::BIG5
        } else {
            encoding_rs::GBK
        }
    } else if low.starts_with("ja") {
        encoding_rs::SHIFT_JIS
    } else if low.starts_with("ko") {
        encoding_rs::EUC_KR
    } else {
        encoding_rs::WINDOWS_1252
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    #[test]
    fn initial_line_limit_allows_exact_fit_and_resets_after_newlines() {
        let mut lines = InitialLines::new(8);
        let mut got = Vec::new();
        let mut emit = |line| {
            got.push(line);
            true
        };
        lines.push("12345678", &mut emit).unwrap();
        lines.push("\n\nabc\r", &mut emit).unwrap();
        lines.push("\n", &mut emit).unwrap();
        for _ in 0..100 {
            lines.push("日志\n", &mut emit).unwrap();
        }
        assert!(lines.pending.is_empty());
        assert_eq!(&got[..3], ["12345678", "", "abc"]);
        assert_eq!(got.len(), 103);
        assert!(got[3..].iter().all(|line| line == "日志"));
    }

    #[test]
    fn initial_line_growth_is_capped_and_allocation_failure_is_recoverable() {
        let mut line = String::new();
        reserve_initial_line(&mut line, 7, 8).unwrap();
        line.push_str("1234567");
        let err = reserve_initial_line(&mut line, 2, 8).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(line, "1234567");
        assert!(line.capacity() <= 8);

        // An impossible reservation fails before allocation, instead of routing
        // through Rust's aborting allocation handler.
        let mut empty = String::new();
        let err = reserve_initial_line(&mut empty, usize::MAX, usize::MAX).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::OutOfMemory);
        assert!(empty.is_empty());
    }

    #[test]
    fn initial_decoding_limits_decoded_bytes_in_every_encoding() {
        for enc in [
            encoding_rs::UTF_8,
            encoding_rs::GBK,
            encoding_rs::UTF_16LE,
            encoding_rs::UTF_16BE,
        ] {
            let text = format!("first\n{}\nunread\n", "日志".repeat(32));
            let raw = if enc == encoding_rs::UTF_16LE {
                text.encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            } else if enc == encoding_rs::UTF_16BE {
                text.encode_utf16().flat_map(u16::to_be_bytes).collect()
            } else {
                enc.encode(&text).0.into_owned()
            };
            let mut decoder = enc.new_decoder();
            let mut lines = InitialLines::new(32);
            let mut got = Vec::new();
            let mut emit = |line| {
                got.push(line);
                true
            };
            let result = raw.chunks(3).try_for_each(|chunk| {
                decode_chunk(&mut decoder, chunk, false, &mut lines, &mut emit).map(|_| ())
            });
            let err = result.expect_err(enc.name());
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(lines.pending.len() <= 32);
            assert!(lines.pending.capacity() <= 32);
            assert_eq!(
                got,
                ["first"],
                "{} must retain only complete preceding rows",
                enc.name()
            );
        }
    }

    #[test]
    fn initial_lossy_decoding_limits_replacement_character_expansion() {
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut lines = InitialLines::new(64);
        let mut emit = |_| panic!("an oversized unfinished line must not be emitted");
        // 32 invalid input bytes expand to 96 UTF-8 bytes of U+FFFD.
        let err = decode_chunk(&mut decoder, &[0xff; 32], true, &mut lines, &mut emit).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(lines.pending.len() <= 64);
    }

    #[test]
    fn initial_decoder_handles_fragmented_unicode_and_final_flush() {
        let text = "\u{feff}日志😀\r\n\nlast";
        for enc in [
            encoding_rs::UTF_8,
            encoding_rs::UTF_16LE,
            encoding_rs::UTF_16BE,
        ] {
            let raw = if enc == encoding_rs::UTF_16LE {
                text.encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            } else if enc == encoding_rs::UTF_16BE {
                text.encode_utf16().flat_map(u16::to_be_bytes).collect()
            } else {
                text.as_bytes().to_vec()
            };
            let mut decoder = enc.new_decoder();
            let mut lines = InitialLines::new(64);
            let mut got = Vec::new();
            let mut emit = |line| {
                got.push(line);
                true
            };
            for chunk in raw.chunks(1) {
                assert!(decode_chunk(&mut decoder, chunk, false, &mut lines, &mut emit).unwrap());
            }
            assert!(decode_chunk(&mut decoder, b"", true, &mut lines, &mut emit).unwrap());
            assert_eq!(lines.take_line(), "last");
            assert_eq!(got, ["日志😀", ""]);
        }
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut lines = InitialLines::new(3);
        let mut emit = |_| true;
        decode_chunk(&mut decoder, &[0xe4, 0xbd], false, &mut lines, &mut emit).unwrap();
        decode_chunk(&mut decoder, b"", true, &mut lines, &mut emit).unwrap();
        assert_eq!(lines.take_line(), "\u{fffd}");
    }

    #[test]
    fn initial_decoder_stops_immediately_when_receiver_is_gone() {
        let mut decoder = encoding_rs::UTF_8.new_decoder();
        let mut lines = InitialLines::new(8);
        let mut emit = |_| false;
        // A disconnected consumer stops before the oversized second row.
        assert!(!decode_chunk(
            &mut decoder,
            b"first\nthis line would exceed the limit",
            true,
            &mut lines,
            &mut emit
        )
        .unwrap());
    }

    #[test]
    fn initial_load_default_limit_rejects_a_sparse_100mib_line() {
        let path = unique_tmp("initial_oversized");
        {
            let mut file = File::create(&path).unwrap();
            file.write_all(b"first\n").unwrap();
            // Sparse zeros simulate selecting a huge binary/no-newline file
            // without allocating a matching test fixture in memory.
            file.set_len(100 * 1024 * 1024).unwrap();
        }
        for local in [false, true] {
            let (tx, rx) = file_line_channel();
            let file = File::open(&path).unwrap();
            let epoch = Arc::new(AtomicU64::new(1));
            let result = if local {
                send_decoded_lines(file, tx, 1, epoch, EncodingChoice::Local, false)
            } else {
                send_utf8_lines(file, tx, 1, epoch, false)
            };
            let err = result
                .err()
                .expect("oversized input must fail at the production limit");
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(err
                .to_string()
                .contains(&MAX_INITIAL_LINE_BYTES.to_string()));
            assert_eq!(rx.try_iter().map(|(_, s)| s).collect::<Vec<_>>(), ["first"]);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn throttled_send_returns_when_the_receiver_is_gone() {
        let (tx, rx) = line_channel(1, MAX_QUEUED_BYTES);
        tx.send((0, String::new())).unwrap();
        drop(rx);
        assert!(!send_throttled(&tx, 1, "line".into()));
    }

    #[test]
    fn line_channel_enforces_byte_budget_while_allowing_full_batches_of_short_lines() {
        // Short lines should queue well past a single 512-line ingest batch.
        let (tx, rx) = file_line_channel();
        for i in 0..1024 {
            assert!(tx.send_line(1, format!("short line {i}")));
        }
        assert_eq!(rx.len(), 1024);
        drop(rx);

        // Large lines must park at the byte cap even when max_lines is high,
        // and dropping the receiver must wake the parked sender promptly.
        let (tx, rx) = line_channel(MAX_QUEUED_LINES, 1024);
        assert!(tx.send_line(1, "a".repeat(600)));
        assert_eq!(rx.queued_bytes(), 600);
        let parked_tx = tx.clone();
        let sender = std::thread::spawn(move || parked_tx.send_line(1, "b".repeat(600)));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            rx.len(),
            1,
            "second 600-byte line must block while 600 + 600 > 1024"
        );
        drop(rx);
        assert!(
            !sender.join().unwrap(),
            "dropping receiver must wake parked sender with false"
        );
    }

    #[test]
    fn pick_local_encoding_maps_locales() {
        assert_eq!(pick_local_encoding("zh-CN").name(), "GBK");
        assert_eq!(pick_local_encoding("zh_SG.UTF-8").name(), "GBK");
        assert_eq!(pick_local_encoding("zh-Hans").name(), "GBK");
        assert_eq!(pick_local_encoding("zh_TW.UTF-8").name(), "Big5");
        assert_eq!(pick_local_encoding("zh-HK").name(), "Big5");
        assert_eq!(pick_local_encoding("zh-MO").name(), "Big5");
        assert_eq!(pick_local_encoding("zh-Hant").name(), "Big5");
        assert_eq!(pick_local_encoding("ja_JP").name(), "Shift_JIS");
        assert_eq!(pick_local_encoding("ko_KR").name(), "EUC-KR");
        assert_eq!(pick_local_encoding("en-US").name(), "windows-1252");
        assert_eq!(pick_local_encoding("fr_FR").name(), "windows-1252");
    }

    #[test]
    fn utf16le_file_detected_and_delegated() {
        let tmp = std::env::temp_dir().join(format!("lf_utf16le_{}.log", std::process::id()));
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            let bom = [0xFF, 0xFE];
            let text: Vec<u8> = "hello\nworld"
                .encode_utf16()
                .flat_map(|u| u.to_le_bytes())
                .collect();
            f.write_all(&bom).unwrap();
            f.write_all(&text).unwrap();
        }
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let file = std::fs::File::open(&tmp).unwrap();
        // BOM sniffing must retain the buffered prefix so UTF-16 content is
        // decoded from the start, including when opened through the UTF-8 entry point.
        let tail = send_utf8_lines(file, tx, 1, epoch, false).unwrap();
        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            vec!["hello".to_string(), "world".to_string()],
            "UTF-16 content must be decoded from the start, not skipped"
        );
        assert_eq!(tail.encoding_name(), "UTF-16LE");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn local_utf16_bom_is_preserved_for_incremental_tail_decoding() {
        for enc in [encoding_rs::UTF_16LE, encoding_rs::UTF_16BE] {
            let path = unique_tmp(enc.name());
            let encode = |text: &str| {
                text.encode_utf16()
                    .flat_map(|unit| {
                        if enc == encoding_rs::UTF_16LE {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        }
                    })
                    .collect::<Vec<_>>()
            };
            std::fs::write(&path, encode("\u{feff}first\n")).unwrap();
            let (tx, rx) = file_line_channel();
            let source_epoch = Arc::new(AtomicU64::new(1));
            let tail = send_decoded_lines(
                File::open(&path).unwrap(),
                tx.clone(),
                1,
                source_epoch,
                EncodingChoice::Local,
                false,
            )
            .unwrap();
            assert_eq!(rx.try_iter().map(|(_, s)| s).collect::<Vec<_>>(), ["first"]);
            assert_eq!(tail.encoding_name(), enc.name());
            let Tail::Append {
                offset,
                enc: actual,
                ..
            } = tail
            else {
                panic!("newline-terminated file must tail incrementally");
            };
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            let appended = encode("日志😀\n");
            // Splitting a UTF-16 code unit between polls must hold back the row.
            file.write_all(&appended[..3]).unwrap();
            let partial = read_appended(&path, offset, actual, &tx, 1).unwrap();
            assert_eq!(partial.offset, offset);
            assert!(rx.is_empty());
            file.write_all(&appended[3..]).unwrap();
            let done = read_appended(&path, offset, actual, &tx, 1).unwrap();
            assert_eq!(done.offset, offset + appended.len() as u64);
            assert_eq!(
                rx.try_iter().map(|(_, s)| s).collect::<Vec<_>>(),
                ["日志😀"]
            );
            drop(file);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn local_utf16_partial_initial_line_is_held_and_completed_incrementally() {
        for enc in [encoding_rs::UTF_16LE, encoding_rs::UTF_16BE] {
            let path = unique_tmp(enc.name());
            let encode = |text: &str| {
                text.encode_utf16()
                    .flat_map(|unit| {
                        if enc == encoding_rs::UTF_16LE {
                            unit.to_le_bytes()
                        } else {
                            unit.to_be_bytes()
                        }
                    })
                    .collect::<Vec<_>>()
            };
            std::fs::write(&path, encode("\u{feff}first\npartial")).unwrap();
            let (tx, rx) = file_line_channel();
            let tail = send_decoded_lines(
                File::open(&path).unwrap(),
                tx.clone(),
                1,
                Arc::new(AtomicU64::new(1)),
                EncodingChoice::Local,
                true,
            )
            .unwrap();
            assert_eq!(tail.encoding_name(), enc.name());
            let Tail::Append {
                offset,
                enc: actual,
                ..
            } = tail
            else {
                panic!("reload pass must retain an unterminated UTF-16 line");
            };
            assert_eq!(offset, encode("\u{feff}first\n").len() as u64);
            assert_eq!(rx.try_iter().map(|(_, s)| s).collect::<Vec<_>>(), ["first"]);

            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(&encode(" done\n")).unwrap();
            let appended = read_appended(&path, offset, actual, &tx, 1).unwrap();
            assert_eq!(appended.offset, std::fs::metadata(&path).unwrap().len());
            assert_eq!(
                rx.try_iter().map(|(_, s)| s).collect::<Vec<_>>(),
                ["partial done"]
            );
            drop(file);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn epoch_cancels_mid_read() {
        let tmp = std::env::temp_dir().join(format!("lf_epoch_{}.log", std::process::id()));
        // Write a file with many lines
        {
            let mut f = std::fs::File::create(&tmp).unwrap();
            for i in 0..1000 {
                writeln!(f, "line {i}").unwrap();
            }
        }
        let (tx, rx) = line_channel(2048, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        // Immediately bump epoch so the reader sees a mismatch after first line
        epoch.store(2, std::sync::atomic::Ordering::Release);
        let file = std::fs::File::open(&tmp).unwrap();
        let _ = send_utf8_lines(file, tx, 1, epoch, false);
        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        let _ = std::fs::remove_file(&tmp);
        // Should have stopped early (at most 1 line read before epoch check)
        assert!(lines.len() <= 1, "expected <=1 lines, got {}", lines.len());
    }

    #[test]
    fn decoded_reader_preserves_empty_final_line_like_utf8_reader() {
        let tmp =
            std::env::temp_dir().join(format!("lf_final_empty_line_{}.log", std::process::id()));
        std::fs::write(&tmp, b"first\n\r").unwrap();

        let read_lines = |decoded: bool| {
            let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
            let epoch = Arc::new(AtomicU64::new(1));
            let file = std::fs::File::open(&tmp).unwrap();
            if decoded {
                send_decoded_lines_with_enc(file, tx, 1, epoch, encoding_rs::UTF_8, false).unwrap();
            } else {
                send_utf8_lines(file, tx, 1, epoch, false).unwrap();
            }
            rx.try_iter().map(|(_, line)| line).collect::<Vec<_>>()
        };

        let utf8_lines = read_lines(false);
        let decoded_lines = read_lines(true);
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(utf8_lines, vec!["first", ""]);
        assert_eq!(decoded_lines, utf8_lines);
    }

    #[test]
    fn decoded_reader_preserves_long_line_larger_than_initial_buffer() {
        let tmp =
            std::env::temp_dir().join(format!("lf_long_decoded_line_{}.log", std::process::id()));
        let line = "日志".repeat(16 * 1024);
        let (encoded, _, _) = encoding_rs::GBK.encode(&line);
        std::fs::write(&tmp, encoded.as_ref()).unwrap();

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let file = std::fs::File::open(&tmp).unwrap();
        send_decoded_lines_with_enc(file, tx, 1, epoch, encoding_rs::GBK, false).unwrap();
        let lines: Vec<String> = rx.try_iter().map(|(_, line)| line).collect();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(lines, vec![line]);
    }

    // Helper: run the full `Local` path against a file's raw bytes.
    fn decode_via_local(bytes: &[u8]) -> Vec<String> {
        let tmp = std::env::temp_dir().join(format!(
            "lf_local_path_{}_{}.log",
            std::process::id(),
            bytes.len()
        ));
        std::fs::write(&tmp, bytes).unwrap();
        let (tx, rx) = line_channel(64, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let file = std::fs::File::open(&tmp).unwrap();
        send_decoded_lines(file, tx, 1, epoch, EncodingChoice::Local, false).unwrap();
        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        let _ = std::fs::remove_file(&tmp);
        lines
    }

    #[test]
    fn local_sniffs_utf8_and_does_not_mojibake() {
        // A real UTF-8 file must decode correctly via Local even on a zh/ja/ko
        // locale (where the legacy guess would otherwise corrupt it).
        let line = "中文日志 テスト 한국어 abc";
        let lines = decode_via_local(line.as_bytes());
        assert_eq!(lines, vec![line.to_string()]);
    }

    #[test]
    fn local_falls_back_to_legacy_for_non_utf8() {
        // GBK bytes are not valid UTF-8, so the sniff fails and Local uses the
        // locale codepage. On CI the locale may not be zh; assert only that the
        // GBK path is taken when it is, otherwise that we didn't crash/empty.
        let line = "中文日志 abc";
        let (gbk, _, _) = encoding_rs::GBK.encode(line);
        let lines = decode_via_local(gbk.as_ref());
        assert_eq!(lines.len(), 1);
        let locale = sys_locale::get_locale().unwrap_or_default();
        if locale.to_lowercase().starts_with("zh") {
            assert_eq!(lines, vec![line.to_string()]);
        }
    }

    #[test]
    fn utf8_sniff_classifies_ascii_utf8_and_legacy() {
        let mk = |bytes: &[u8]| {
            let tmp = std::env::temp_dir().join(format!(
                "lf_sniff_{}_{}.bin",
                std::process::id(),
                bytes.len()
            ));
            std::fs::write(&tmp, bytes).unwrap();
            let mut f = std::fs::File::open(&tmp).unwrap();
            let r = sniff_utf8_prefix(&mut f).unwrap();
            // Sniff must rewind: a full read after it still sees all bytes.
            let mut all = Vec::new();
            f.read_to_end(&mut all).unwrap();
            let _ = std::fs::remove_file(&tmp);
            (r, all.len())
        };
        // Pure ASCII is conclusive for neither codec.
        let (r, len) = mk("plain ascii\nsecond".as_bytes());
        assert!(matches!(r, Utf8Prefix::Inconclusive));
        assert_eq!(len, "plain ascii\nsecond".len(), "must rewind after sniff");

        let (r, _) = mk("多字节 UTF-8 内容".as_bytes());
        assert!(matches!(r, Utf8Prefix::Utf8));

        // GBK bytes → not valid UTF-8.
        let (gbk, _, _) = encoding_rs::GBK.encode("中文");
        let (r, _) = mk(gbk.as_ref());
        assert!(matches!(r, Utf8Prefix::NotUtf8));
    }

    #[test]
    fn utf8_sniff_tolerates_truncated_tail() {
        // A valid multibyte char split by the sniff boundary must still count as
        // UTF-8 (error_len is None → incomplete tail, not a real error).
        let mut bytes = "ok ".as_bytes().to_vec();
        let full = "中".as_bytes(); // 3 bytes: E4 B8 AD
        bytes.extend_from_slice(&full[..2]); // drop the last continuation byte
        let tmp = std::env::temp_dir().join(format!("lf_trunc_{}.bin", std::process::id()));
        std::fs::write(&tmp, &bytes).unwrap();
        let mut f = std::fs::File::open(&tmp).unwrap();
        assert!(matches!(
            sniff_utf8_prefix(&mut f).unwrap(),
            Utf8Prefix::Utf8
        ));
        let _ = std::fs::remove_file(&tmp);
    }

    fn unique_tmp(tag: &str) -> std::path::PathBuf {
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let seq = NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("lf_{}_{}_{}.log", tag, std::process::id(), seq))
    }

    #[test]
    fn read_appended_streams_only_complete_lines() {
        // Strategy A: a trailing partial line (no newline) is NOT emitted and
        // the offset does not advance past it, so it's picked up once completed.
        let tmp = unique_tmp("append");
        std::fs::write(&tmp, b"one\ntwo\n").unwrap();
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);

        let a = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert!(!a.truncated);
        assert_eq!(a.offset, 8);
        let got: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(got, vec!["one".to_string(), "two".to_string()]);

        // Append a complete line plus a partial one.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(b"three\npar").unwrap();
        }
        let a2 = read_appended(&tmp, a.offset, encoding_rs::UTF_8, &tx, 1).unwrap();
        let got2: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(got2, vec!["three".to_string()], "partial 'par' withheld");
        assert_eq!(a2.offset, 8 + 6, "offset stops before the partial line");

        // Completing the partial line emits it.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(b"tial\n").unwrap();
        }
        let a3 = read_appended(&tmp, a2.offset, encoding_rs::UTF_8, &tx, 1).unwrap();
        let got3: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(got3, vec!["partial".to_string()]);
        assert!(!a3.truncated);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn read_appended_tails_utf16le_incrementally() {
        // UTF-16 now tails by append (was full-reload-on-change). Verify complete
        // lines are emitted, a partial line is withheld, and the offset advances
        // by the correct UTF-16 byte count.
        let enc16 =
            |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect() };
        let tmp = unique_tmp("append_u16");
        let initial = enc16("one\ntwo\n"); // 16 bytes
        std::fs::write(&tmp, &initial).unwrap();
        let off0 = initial.len() as u64;
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);

        // Append a complete line plus a partial one (no newline yet).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(&enc16("three\npar")).unwrap();
        }
        let a = read_appended(&tmp, off0, encoding_rs::UTF_16LE, &tx, 1).unwrap();
        let got: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(got, vec!["three".to_string()], "partial 'par' withheld");
        assert_eq!(
            a.offset,
            off0 + enc16("three\n").len() as u64,
            "offset stops before the partial line"
        );
        assert!(!a.truncated);

        // Completing the partial line emits it whole (not split).
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(&enc16("tial\n")).unwrap();
        }
        let a2 = read_appended(&tmp, a.offset, encoding_rs::UTF_16LE, &tx, 1).unwrap();
        let got2: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(got2, vec!["partial".to_string()]);
        assert!(!a2.truncated);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn read_appended_reports_truncation() {
        let tmp = unique_tmp("trunc");
        std::fs::write(&tmp, b"aaaa\nbbbb\n").unwrap(); // 10 bytes
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        // Pretend we'd already consumed 10 bytes, then the file shrinks.
        std::fs::write(&tmp, b"x\n").unwrap(); // now 2 bytes < 10
        let a = read_appended(&tmp, 10, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert!(a.truncated, "file shorter than offset ⇒ truncated");
        assert_eq!(a.offset, 10, "offset unchanged on truncation");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn unterminated_initial_line_is_reloaded_when_completed() {
        let tmp = unique_tmp("partial_initial");
        std::fs::write(&tmp, b"partial").unwrap();

        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let tail = send_utf8_lines(
            std::fs::File::open(&tmp).unwrap(),
            tx,
            1,
            epoch.clone(),
            false,
        )
        .unwrap();
        assert_eq!(
            rx.try_iter().map(|(_, line)| line).collect::<Vec<_>>(),
            vec!["partial".to_string()]
        );
        let (loaded_len, modified, identity) = match tail {
            Tail::ReloadOnChange {
                loaded_len,
                modified,
                identity,
                ..
            } => (loaded_len, modified, identity),
            Tail::Append { .. } => panic!("unterminated line must watch for a reload"),
        };
        assert_eq!(loaded_len, b"partial".len() as u64);

        {
            let mut file = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            file.write_all(b" line\n").unwrap();
        }
        assert!(file_changed_since(&tmp, loaded_len, modified, identity).unwrap());

        // The reload sees the original prefix and appended suffix as one row.
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let _tail =
            send_utf8_lines(std::fs::File::open(&tmp).unwrap(), tx, 1, epoch, false).unwrap();
        assert_eq!(
            rx.try_iter().map(|(_, line)| line).collect::<Vec<_>>(),
            vec!["partial line".to_string()]
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn replacement_file_at_old_offset_is_detected_as_rotation() {
        let tmp = unique_tmp("rotation_current");
        let backup = unique_tmp("rotation_backup");
        let initial = b"old file contents\n";
        std::fs::write(&tmp, initial).unwrap();

        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let tail = send_utf8_lines(
            std::fs::File::open(&tmp).unwrap(),
            tx.clone(),
            1,
            epoch,
            false,
        )
        .unwrap();
        let (offset, identity) = match tail {
            Tail::Append {
                offset, identity, ..
            } => (offset, identity),
            Tail::ReloadOnChange { .. } => panic!("newline-terminated file should append"),
        };

        std::fs::rename(&tmp, &backup).unwrap();
        let replacement = format!("new file header\n{}\n", "x".repeat(offset as usize));
        assert!(replacement.len() as u64 >= offset);
        std::fs::write(&tmp, replacement).unwrap();

        let result = read_appended_checked(
            &tmp,
            offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            Some(identity),
            &tail_anchor(&tmp, offset),
            false,
        )
        .unwrap();
        assert!(result.truncated, "replacement must trigger a full reload");
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&backup);
    }

    #[test]
    fn copytruncate_rotation_is_detected_even_when_the_file_regrows() {
        // `copytruncate` keeps the inode and a fast writer can regrow past the old
        // offset within one poll, so neither the identity nor the length check
        // sees it. Without the anchor the head of the new file would be skipped
        // and the next appended row would be a mid-line splice.
        let tmp = unique_tmp("anchor_regrow");
        std::fs::write(&tmp, b"one\ntwo\nthree\n").unwrap();
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let first = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert!(!first.truncated);
        assert_eq!(first.offset, 14);
        let anchor = tail_anchor(&tmp, first.offset);
        assert_eq!(anchor.len(), first.offset as usize);

        // Same inode, rewritten from the start and regrown well past the offset.
        let regrown = format!("new header\n{}\n", "z".repeat(first.offset as usize + 16));
        std::fs::write(&tmp, regrown).unwrap();
        let after = read_appended_with_budget(
            &tmp,
            first.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &anchor,
            4096,
            false,
        )
        .unwrap();
        assert!(
            after.truncated,
            "an in-place rewrite must ask for a reload, not append"
        );
        assert_eq!(after.offset, first.offset, "the offset must not move");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn a_same_length_rewrite_is_detected() {
        // `cat new > log` can produce exactly the same length; only the anchor
        // content proves the prefix changed.
        let tmp = unique_tmp("anchor_same_len");
        std::fs::write(&tmp, b"alpha\nbeta\n").unwrap();
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let first = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
        let anchor = tail_anchor(&tmp, first.offset);

        std::fs::write(&tmp, vec![b'X'; first.offset as usize]).unwrap();
        let after = read_appended_with_budget(
            &tmp,
            first.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &anchor,
            4096,
            false,
        )
        .unwrap();
        assert!(
            after.truncated,
            "a same-length rewrite must trigger a reload"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn appended_data_keeps_the_anchor_check_quiet() {
        let tmp = unique_tmp("anchor_append");
        std::fs::write(&tmp, b"first\n").unwrap();
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let first = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
        let anchor = tail_anchor(&tmp, first.offset);

        std::fs::write(&tmp, b"first\nsecond\n").unwrap();
        let after = read_appended_with_budget(
            &tmp,
            first.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &anchor,
            4096,
            false,
        )
        .unwrap();
        assert!(
            !after.truncated,
            "a plain append must not look like a rewrite"
        );
        assert_eq!(after.offset, 13);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn tail_lines_are_not_bom_sniffed() {
        // Each appended line is a slice, not a stream start: decoding it with the
        // BOM-sniffing API would switch encodings (or drop a U+FEFF) depending on
        // the line's first bytes.
        let tmp = unique_tmp("tail_bom");
        std::fs::write(&tmp, b"start\n").unwrap();
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);

        // windows-1252 (the "Local" fallback): FF FE are ordinary characters here,
        // not a UTF-16LE BOM.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&tmp)
            .unwrap()
            .write_all(b"\xff\xfeA\n")
            .unwrap();
        let appended = read_appended(&tmp, 6, encoding_rs::WINDOWS_1252, &tx, 1).unwrap();
        assert_eq!(appended.offset, 10);
        assert_eq!(rx.recv().unwrap().1, "\u{ff}\u{fe}A");

        // UTF-8: a line that legitimately starts with the BOM bytes keeps its
        // U+FEFF instead of having it stripped.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&tmp)
            .unwrap()
            .write_all(b"\xef\xbb\xbfHi\n")
            .unwrap();
        let appended = read_appended(&tmp, 10, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert_eq!(appended.offset, 16);
        assert_eq!(rx.recv().unwrap().1, "\u{feff}Hi");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn read_appended_no_growth_is_noop() {
        let tmp = unique_tmp("nogrow");
        std::fs::write(&tmp, b"a\nb\n").unwrap();
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let a = read_appended(&tmp, 4, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert!(!a.truncated);
        assert_eq!(a.offset, 4);
        assert!(rx.try_iter().next().is_none(), "no lines when unchanged");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn read_appended_decodes_gbk_lines() {
        let tmp = unique_tmp("gbk_tail");
        let (gbk, _, _) = encoding_rs::GBK.encode("日志\n");
        std::fs::write(&tmp, gbk.as_ref()).unwrap();
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let a = read_appended(&tmp, 0, encoding_rs::GBK, &tx, 9).unwrap();
        assert!(!a.truncated);
        let got: Vec<(u64, String)> = rx.try_iter().collect();
        assert_eq!(got, vec![(9, "日志".to_string())]);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn send_utf8_lines_returns_append_tail_with_byte_offset() {
        let tmp = unique_tmp("tail_utf8");
        std::fs::write(&tmp, b"hello\nworld\n").unwrap(); // 12 bytes
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let file = std::fs::File::open(&tmp).unwrap();
        let tail = send_utf8_lines(file, tx, 1, epoch, false).unwrap();
        match tail {
            Tail::Append { offset, enc, .. } => {
                assert_eq!(offset, 12);
                assert_eq!(enc.name(), "UTF-8");
            }
            Tail::ReloadOnChange { .. } => panic!("newline-terminated file should append"),
        }
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn tail_encoding_name_reports_actual_encoding() {
        assert_eq!(
            Tail::Append {
                offset: 0,
                enc: encoding_rs::GBK,
                identity: FileIdentity::default(),
            }
            .encoding_name(),
            "GBK"
        );
        assert_eq!(
            Tail::Append {
                offset: 0,
                enc: encoding_rs::UTF_16LE,
                identity: FileIdentity::default(),
            }
            .encoding_name(),
            "UTF-16LE"
        );
    }

    #[test]
    fn legacy_body_with_utf8_bom_keeps_selected_encoding_and_tail_offset() {
        let tmp = unique_tmp("legacy_utf8_bom");
        let (body, _, _) = encoding_rs::GBK.encode("中文\n");
        let mut bytes = vec![0xef, 0xbb, 0xbf];
        bytes.extend_from_slice(&body);
        std::fs::write(&tmp, &bytes).unwrap();
        assert!(matches!(
            sniff_utf8_prefix(&mut File::open(&tmp).unwrap()).unwrap(),
            Utf8Prefix::NotUtf8
        ));
        let (tx, rx) = file_line_channel();
        let tail = send_decoded_lines_with_enc(
            File::open(&tmp).unwrap(),
            tx,
            1,
            Arc::new(AtomicU64::new(1)),
            encoding_rs::GBK,
            false,
        )
        .unwrap();
        assert_eq!(rx.recv().unwrap().1, "中文");
        assert_eq!(tail.encoding_name(), "GBK");
        match tail {
            Tail::Append { offset, .. } => assert_eq!(offset, bytes.len() as u64),
            _ => panic!("expected append tail"),
        }
        std::fs::remove_file(tmp).unwrap();
    }

    #[test]
    fn local_load_reports_utf8_when_sniffed() {
        // A UTF-8 file opened as Local must report UTF-8 (not "Local"), proving
        // the status bar would show the sniffed encoding.
        let tmp = unique_tmp("local_reports");
        std::fs::write(&tmp, "中文 abc\n".as_bytes()).unwrap();
        let (tx, _rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let file = std::fs::File::open(&tmp).unwrap();
        let tail = send_decoded_lines(file, tx, 1, epoch, EncodingChoice::Local, false).unwrap();
        assert_eq!(tail.encoding_name(), "UTF-8");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn hold_partial_tail_anchors_append_at_partial_line_start() {
        // The reload pass: a partial final line must NOT be emitted (it was not
        // shown by the superseded load) and the tail must start at the partial
        // line's beginning, so the first append read delivers the completed line
        // exactly once.
        let tmp = unique_tmp("hold_partial_tail");
        std::fs::write(&tmp, "first\nsecond\npartial".as_bytes()).unwrap();

        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let epoch = Arc::new(AtomicU64::new(1));
        let tail = send_utf8_lines(
            File::open(&tmp).unwrap(),
            tx.clone(),
            1,
            epoch.clone(),
            true,
        )
        .unwrap();
        // Only the two complete lines arrived; "partial" was held back.
        assert_eq!(
            rx.try_iter().map(|(_, l)| l).collect::<Vec<_>>(),
            vec!["first", "second"]
        );
        let offset = match tail {
            Tail::Append { offset, .. } => offset,
            _ => panic!("hold must yield an append tail anchored at the partial line"),
        };
        assert_eq!(
            offset,
            "first\nsecond\n".len() as u64,
            "the anchor is the partial line's start, not the EOF"
        );

        // The writer finishes the partial line: it arrives exactly once, from the
        // anchored tail.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(b" line\n").unwrap();
        let a = read_appended_checked(&tmp, offset, encoding_rs::UTF_8, &tx, 1, None, &[], false)
            .unwrap();
        assert_eq!(a.offset, "first\nsecond\npartial line\n".len() as u64);
        let got = rx.try_iter().map(|(_, l)| l).collect::<Vec<_>>();
        assert_eq!(
            got,
            vec!["partial line"],
            "the completed line must arrive once"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn normal_open_still_arms_reload_on_change_for_partial_tail() {
        // The non-reload path is unchanged: a partial tail emits its final line
        // and returns ReloadOnChange, not an append tail.
        let tmp = unique_tmp("reload_arming");
        std::fs::write(&tmp, "a\nb".as_bytes()).unwrap();
        let (tx, rx) = line_channel(16, MAX_QUEUED_BYTES);
        let tail = send_utf8_lines(
            File::open(&tmp).unwrap(),
            tx,
            1,
            Arc::new(AtomicU64::new(1)),
            false,
        )
        .unwrap();
        assert_eq!(
            rx.try_iter().map(|(_, l)| l).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert!(
            matches!(tail, Tail::ReloadOnChange { .. }),
            "a normal open keeps the legacy reload-on-change arming"
        );
        let _ = std::fs::remove_file(&tmp);
    }

    // ---- tail-read memory bound and backlog continuity ----------------------
    //
    // These guard the invariants that keep a large log append from turning into an
    // unbounded (or aborting) allocation: one call never buffers more than its
    // budget, the backlog still drains completely and in order, and an over-long
    // line neither spins nor loses bytes.

    /// Drain `rx` on a helper thread so a bounded channel cannot deadlock the
    /// reader under test; returns the received lines in order.
    fn collect_lines(rx: LineReceiver) -> std::thread::JoinHandle<Vec<String>> {
        std::thread::spawn(move || {
            let mut got = Vec::new();
            while let Ok((_, line)) = rx.recv() {
                got.push(line);
            }
            got
        })
    }

    #[test]
    fn tail_chunked_reads_cover_the_backlog_in_order_without_loss() {
        let tmp = unique_tmp("tail_chunked");
        let expected: Vec<String> = (0..200).map(|i| format!("line-{i:04}")).collect();
        {
            let mut f = File::create(&tmp).unwrap();
            for line in &expected {
                writeln!(f, "{line}").unwrap();
            }
        }
        let len = std::fs::metadata(&tmp).unwrap().len();

        // A 64-byte budget over ~2 KiB forces many chunks; the small bounded
        // channel also makes the reader hit backpressure mid-chunk.
        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        let mut offset = 0u64;
        let mut calls = 0;
        loop {
            let a = read_appended_with_budget(
                &tmp,
                offset,
                encoding_rs::UTF_8,
                &tx,
                1,
                None,
                &[],
                64,
                false,
            )
            .unwrap();
            calls += 1;
            assert!(a.offset > offset, "every call must make progress");
            assert!(
                a.offset - offset <= 64,
                "buffered {} bytes with a 64-byte budget",
                a.offset - offset
            );
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(calls < 1000, "backlog never drained");
        }
        assert_eq!(offset, len, "all complete lines consumed");
        assert!(calls > 1, "expected several chunks, got {calls}");

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(
            got, expected,
            "no line may be lost, duplicated or reordered"
        );
    }

    #[test]
    fn tail_overlong_line_advances_without_spinning_or_truncating() {
        let tmp = unique_tmp("tail_overlong");
        let original = vec![b'z'; 250];
        std::fs::write(&tmp, &original).unwrap();

        let (tx, rx) = line_channel(8, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // 100-byte budget, 250 bytes with no newline anywhere.
        let mut offset = 0u64;
        let mut calls = 0;
        loop {
            let a = read_appended_with_budget(
                &tmp,
                offset,
                encoding_rs::UTF_8,
                &tx,
                1,
                None,
                &[],
                100,
                false,
            )
            .unwrap();
            calls += 1;
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(calls < 100, "an over-long line must not spin");
        }
        // Two budget-sized chunks are emitted; the trailing partial chunk is
        // withheld (the reader still cannot see a complete line).
        assert_eq!(offset, 200, "must advance by the budget, not stall at 0");
        assert_eq!(
            calls, 3,
            "the third call must report no progress and no more"
        );

        // Completing the line releases the withheld remainder intact.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(b"\n").unwrap();
        }
        let a = read_appended_with_budget(
            &tmp,
            offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &[],
            100,
            false,
        )
        .unwrap();
        assert_eq!(
            a.offset,
            original.len() as u64 + 1,
            "rest of the line consumed"
        );
        assert!(!a.more);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        let joined: String = got.concat();
        assert_eq!(
            joined.as_bytes(),
            original.as_slice(),
            "no byte of the over-long line may be lost"
        );
    }

    #[test]
    fn tail_force_split_lands_on_utf8_char_boundaries() {
        let tmp = unique_tmp("tail_utf8_boundary");
        let text = "中".repeat(12);
        std::fs::write(&tmp, format!("{text}\n").as_bytes()).unwrap();
        let len = std::fs::metadata(&tmp).unwrap().len();

        let (tx, rx) = line_channel(8, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // A 10-byte budget over 3-byte characters: every force-split would land
        // inside a character if the reader did not back off to a boundary.
        let mut offset = 0u64;
        let mut guard = 0;
        loop {
            let a = read_appended_with_budget(
                &tmp,
                offset,
                encoding_rs::UTF_8,
                &tx,
                1,
                None,
                &[],
                10,
                false,
            )
            .unwrap();
            guard += 1;
            assert!(a.offset > offset, "a force-split must still advance");
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(guard < 100, "must not spin");
        }
        assert_eq!(offset, len, "the whole line must be consumed");

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        let joined: String = got.concat();
        assert!(
            !joined.contains('\u{fffd}'),
            "splitting on a character boundary must not produce replacement characters"
        );
        assert_eq!(
            joined, text,
            "the unconsumed tail must survive to the next read"
        );
    }

    #[test]
    fn tail_budget_smaller_than_one_character_still_advances() {
        let tmp = unique_tmp("tail_tiny_budget");
        let content = "中中中\n"; // 10 bytes; every character is 3 bytes
        std::fs::write(&tmp, content.as_bytes()).unwrap();
        let len = std::fs::metadata(&tmp).unwrap().len();

        let (tx, rx) = line_channel(8, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // A 1-byte budget can never hold a complete character, so backing off to
        // a boundary would consume nothing. Each call must still make progress
        // (lossily) instead of stalling or spinning.
        let mut offset = 0u64;
        let mut calls = 0usize;
        loop {
            let a = read_appended_with_budget(
                &tmp,
                offset,
                encoding_rs::UTF_8,
                &tx,
                1,
                None,
                &[],
                1,
                false,
            )
            .unwrap();
            calls += 1;
            assert!(
                a.offset > offset || !a.more,
                "reporting `more` while consuming nothing is what spins the follower"
            );
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(calls <= len as usize + 1, "must not spin: {calls} calls");
        }
        assert_eq!(offset, len, "every byte must eventually be consumed");

        drop(tx);
        let _ = collector.join();
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn tail_force_split_keeps_utf16_surrogate_pairs_whole() {
        let tmp = unique_tmp("tail_utf16_surrogate");
        let text = "😀".repeat(3);
        let mut bytes: Vec<u8> = Vec::new();
        for unit in text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0x0Au16.to_le_bytes());
        std::fs::write(&tmp, &bytes).unwrap();
        let len = bytes.len() as u64;

        let (tx, rx) = line_channel(8, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // 6 bytes = 3 code units, which always lands between the halves of a
        // surrogate pair; the high half must be held back for the next read
        // rather than decoded as U+FFFD on this one.
        let mut offset = 0u64;
        let mut guard = 0;
        loop {
            let a = read_appended_with_budget(
                &tmp,
                offset,
                encoding_rs::UTF_16LE,
                &tx,
                1,
                None,
                &[],
                6,
                false,
            )
            .unwrap();
            guard += 1;
            assert!(a.offset > offset, "a force-split must still advance");
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(guard < 100, "must not spin");
        }
        assert_eq!(offset, len, "the whole line must be consumed");

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        let joined: String = got.concat();
        assert!(
            !joined.contains('\u{fffd}'),
            "splitting between surrogate halves must not produce replacement characters"
        );
        assert_eq!(joined, text);
    }

    #[test]
    fn tail_reserve_failure_returns_an_error_instead_of_aborting() {
        // `usize::MAX` cannot be a capacity, so this fails before touching the
        // allocator. What matters is that it comes back as `Err` rather than
        // reaching `handle_alloc_error` (which aborts) and that no buffer is
        // handed out for the caller to read or write unprepared memory.
        let err = reserve_buffer(usize::MAX).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::OutOfMemory);
        // The failure must also carry our marker, because that — not the kind —
        // is what tells the follower to stop instead of retrying.
        assert!(
            err.get_ref()
                .is_some_and(|inner| inner.is::<PermanentTailReadError>()),
            "reservation failures must be recognisable as deliberately permanent"
        );
    }

    #[test]
    fn tail_truncation_and_replacement_after_a_partial_backlog_are_detected() {
        let tmp = unique_tmp("tail_backlog_rotate");
        let backup = unique_tmp("tail_backlog_backup");
        let content: String = (0..100).map(|i| format!("row-{i:04}\n")).collect();
        std::fs::write(&tmp, &content).unwrap();

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);
        let identity = file_identity(&File::open(&tmp).unwrap()).unwrap();

        // Consume one budget-sized chunk: the offset is now mid-file and a
        // backlog is still pending.
        let first = read_appended_with_budget(
            &tmp,
            0,
            encoding_rs::UTF_8,
            &tx,
            1,
            Some(identity),
            &[],
            64,
            false,
        )
        .unwrap();
        assert!(first.more, "a backlog must still be pending");
        assert!(first.offset > 0 && first.offset < content.len() as u64);

        // Truncation below the consumed offset must ask for a reload instead of
        // appending at a now-invalid offset.
        std::fs::write(&tmp, b"tiny\n").unwrap();
        let after_trunc = read_appended_with_budget(
            &tmp,
            first.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            Some(identity),
            &tail_anchor(&tmp, first.offset),
            64,
            false,
        )
        .unwrap();
        assert!(after_trunc.truncated, "truncation must trigger a reload");
        assert_eq!(after_trunc.offset, first.offset, "offset must not move");

        // A replacement file (new inode) must also be detected, even when it is
        // longer than the offset so the length check alone would pass.
        std::fs::rename(&tmp, &backup).unwrap();
        let replacement = format!("new header\n{}\n", "y".repeat(first.offset as usize + 8));
        std::fs::write(&tmp, replacement).unwrap();
        let after_replace = read_appended_with_budget(
            &tmp,
            first.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            Some(identity),
            &[],
            64,
            false,
        )
        .unwrap();
        assert!(after_replace.truncated, "replacement must trigger a reload");

        drop(tx);
        let _ = collector.join();
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&backup);
    }

    /// Write `count` deterministic lines of `line_len` bytes each (including the
    /// newline) and return the file length. The index is baked into every line so
    /// a duplicated, dropped or reordered row is detectable.
    fn write_indexed_lines(path: &std::path::Path, count: u64, line_len: usize) -> u64 {
        let payload = "p".repeat(line_len - 17); // 16-byte index + payload + '\n'
        let mut f = std::io::BufWriter::with_capacity(1 << 20, File::create(path).unwrap());
        for i in 0..count {
            writeln!(f, "{i:016}{payload}").unwrap();
        }
        f.flush().unwrap();
        std::fs::metadata(path).unwrap().len()
    }

    #[test]
    fn tail_160mib_backlog_is_consumed_completely_without_loss_or_duplication() {
        // The production entry point with the real MAX_TAIL_READ: a backlog far
        // larger than one poll must arrive complete, in order, exactly once.
        const TARGET: u64 = 160 * 1024 * 1024;
        const LINE_LEN: usize = 4096;
        let tmp = unique_tmp("tail_backlog_160mib");
        let count = TARGET / LINE_LEN as u64;
        let len = write_indexed_lines(&tmp, count, LINE_LEN);

        let (tx, rx) = line_channel(8192, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        let mut offset = 0u64;
        let mut calls = 0;
        loop {
            let a = read_appended(&tmp, offset, encoding_rs::UTF_8, &tx, 1).unwrap();
            calls += 1;
            assert!(a.offset > offset, "must progress");
            assert!(
                a.offset - offset <= MAX_TAIL_READ,
                "one poll buffered {} bytes, over MAX_TAIL_READ",
                a.offset - offset
            );
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(calls < 100, "backlog never drained");
        }
        assert_eq!(offset, len, "the backlog must be consumed to EOF");
        assert!(
            calls >= 3,
            "160 MiB needs >= 3 polls of 64 MiB, took {calls}"
        );

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);

        assert_eq!(got.len() as u64, count, "line count must match exactly");
        for (i, line) in got.iter().enumerate() {
            assert_eq!(line.len(), LINE_LEN - 1, "line {i} has the wrong length");
            assert_eq!(
                &line[..16],
                format!("{i:016}").as_str(),
                "line {i} is out of order or duplicated"
            );
        }
        let bytes: u64 = got.iter().map(|l| l.len() as u64 + 1).sum();
        assert_eq!(bytes, len, "no byte may be lost or duplicated");
    }

    #[test]
    fn tail_100mib_line_without_newline_keeps_advancing() {
        const TOTAL: usize = 100 * 1024 * 1024;
        let tmp = unique_tmp("tail_100mib_nonewline");
        {
            let mut f = std::io::BufWriter::with_capacity(1 << 20, File::create(&tmp).unwrap());
            let block = vec![b'x'; 1 << 20];
            for _ in 0..(TOTAL >> 20) {
                f.write_all(&block).unwrap();
            }
            f.flush().unwrap();
        }
        let len = std::fs::metadata(&tmp).unwrap().len();
        assert_eq!(len as usize, TOTAL);

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // Poll 1: exactly one budget-sized chunk of the un-terminated line.
        let first = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert_eq!(
            first.offset, MAX_TAIL_READ,
            "must advance by the budget, not stall at 0"
        );
        assert!(first.more, "the rest of the line is still pending");

        // Poll 2: the remainder is still un-terminated with nothing beyond it, so
        // it is held back — but it must report no `more`, or the caller would spin.
        let second = read_appended(&tmp, first.offset, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert_eq!(
            second.offset, first.offset,
            "an unterminated tail is left for the next read"
        );
        assert!(!second.more, "no progress must never be reported as `more`");

        // Completing the line releases the remainder intact.
        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
            f.write_all(b"\n").unwrap();
        }
        let third = read_appended(&tmp, second.offset, encoding_rs::UTF_8, &tx, 1).unwrap();
        assert_eq!(third.offset, len + 1, "the whole line must be consumed");
        assert!(!third.more);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        let joined: String = got.concat();
        assert_eq!(joined.len(), TOTAL, "every byte must survive");
        assert!(
            joined.bytes().all(|b| b == b'x'),
            "content must be preserved exactly"
        );
    }

    #[test]
    fn fragment_terminator_at_chunk_boundary_is_not_a_phantom_line() {
        // A line of exactly `budget` + 1 bytes crosses the read boundary on its
        // newline: the first read emits the fragment (no terminator), and the
        // second read starts exactly at that newline. Without the
        // fragment_pending_newline handoff the newline would be emitted as a
        // phantom empty row.
        let tmp = unique_tmp("fragment_terminator");
        let budget: u64 = 64;
        let line: String = "A".repeat(64); // + '\n' = 65 bytes total
        std::fs::write(&tmp, format!("{line}\n").as_bytes()).unwrap();

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // Read 1: the whole budget is one un-terminated fragment; the newline
        // already exists just beyond the read boundary.
        let a = read_appended_with_budget(
            &tmp,
            0,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &[],
            budget,
            false,
        )
        .unwrap();
        assert_eq!(a.offset, budget);
        assert!(a.more);
        assert!(
            a.fragment_pending_newline,
            "an over-budget fragment must flag its pending terminator"
        );

        // Read 2: starts exactly at read 1's terminator; it must count the byte
        // and emit nothing.
        let b = read_appended_with_budget(
            &tmp,
            a.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &[],
            budget,
            true,
        )
        .unwrap();
        assert_eq!(b.offset, 65, "the terminator byte must be counted");
        assert!(!b.more);
        assert!(!b.fragment_pending_newline);

        // A normal follow-up line still arrives.
        let mut f = std::fs::OpenOptions::new().append(true).open(&tmp).unwrap();
        f.write_all(b"next\n").unwrap();
        let c = read_appended_with_budget(
            &tmp,
            b.offset,
            encoding_rs::UTF_8,
            &tx,
            1,
            None,
            &[],
            budget,
            false,
        )
        .unwrap();
        assert_eq!(c.offset, 70);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(
            got,
            vec![line, "next".to_string()],
            "the terminator must not resurface as an empty row"
        );
    }

    #[test]
    fn utf16_fragment_terminator_at_chunk_boundary_is_not_a_phantom_line() {
        // Same boundary case for the UTF-16 arm, where the terminator is the
        // '\n' *character* (two bytes) and the offset advances in code units.
        let tmp = unique_tmp("fragment_terminator_utf16");
        let mut bytes = "BBBB"
            .encode_utf16()
            .collect::<Vec<u16>>()
            .into_iter()
            .flat_map(|u| u.to_le_bytes())
            .collect::<Vec<u8>>(); // 4 code units = 8 bytes
        bytes.extend_from_slice(&10u16.to_le_bytes()); // + '\n' => 10 bytes total
        std::fs::write(&tmp, &bytes).unwrap();

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);
        let a =
            read_appended_with_budget(&tmp, 0, encoding_rs::UTF_16LE, &tx, 1, None, &[], 8, false)
                .unwrap();
        assert_eq!(a.offset, 8);
        assert!(a.fragment_pending_newline);

        let b = read_appended_with_budget(
            &tmp,
            a.offset,
            encoding_rs::UTF_16LE,
            &tx,
            1,
            None,
            &[],
            8,
            true,
        )
        .unwrap();
        assert_eq!(b.offset, 10, "the terminator unit must be counted");
        assert!(!b.more);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(got, vec!["BBBB"], "no phantom empty row for UTF-16 either");
    }

    #[test]
    fn tail_utf8_multibyte_char_straddling_the_budget_boundary_stays_intact() {
        let tmp = unique_tmp("tail_straddle");
        let budget = MAX_TAIL_READ as usize;
        // Start the emoji two bytes before the boundary, so the first poll reads
        // into it and would split it without the character-boundary back-off.
        let prefix = budget - 2;
        let expected = format!("{}😀中", "a".repeat(prefix));

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);
        {
            let mut f = std::io::BufWriter::with_capacity(1 << 20, File::create(&tmp).unwrap());
            f.write_all(expected.as_bytes()).unwrap();
            f.write_all(b"\n").unwrap();
            f.flush().unwrap();
        }
        let len = std::fs::metadata(&tmp).unwrap().len();

        let mut offset = 0u64;
        let mut calls = 0;
        loop {
            let a = read_appended(&tmp, offset, encoding_rs::UTF_8, &tx, 1).unwrap();
            calls += 1;
            assert!(a.offset > offset, "must progress");
            offset = a.offset;
            if !a.more {
                break;
            }
            assert!(calls < 10, "must not spin");
        }
        assert_eq!(offset, len);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        let joined: String = got.concat();
        assert!(
            calls >= 2,
            "the straddle must force a second poll, got {calls}"
        );
        assert!(
            !joined.contains('\u{fffd}'),
            "a character straddling the 64 MiB boundary must not be split"
        );
        assert_eq!(joined, expected, "content must survive the boundary intact");
    }

    #[test]
    fn tail_utf16_offsets_are_correct_at_chunk_boundaries_and_newlines() {
        let tmp = unique_tmp("tail_utf16_offsets");
        let budget = MAX_TAIL_READ as usize; // even, so a whole number of code units
                                             // A first line whose terminating newline sits exactly on the budget
                                             // boundary, followed by a surrogate pair that the next chunk must decode.
        let first_line = "a".repeat(budget / 2 - 1);
        let mut bytes: Vec<u8> = Vec::with_capacity(budget + 8);
        for unit in first_line.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0x0Au16.to_le_bytes());
        for unit in "😀b\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&tmp, &bytes).unwrap();
        let len = bytes.len() as u64;
        drop(bytes);

        let (tx, rx) = line_channel(4, MAX_QUEUED_BYTES);
        let collector = collect_lines(rx);

        // Poll 1 consumes the newline that sits exactly on the boundary, and not
        // a byte more.
        let a = read_appended(&tmp, 0, encoding_rs::UTF_16LE, &tx, 1).unwrap();
        assert_eq!(
            a.offset, MAX_TAIL_READ,
            "the newline on the boundary must be consumed exactly"
        );
        assert!(a.more, "the following line is still pending");

        // Poll 2 starts on a whole code unit and consumes the rest to EOF.
        let b = read_appended(&tmp, a.offset, encoding_rs::UTF_16LE, &tx, 1).unwrap();
        assert_eq!(b.offset, len, "the tail must be consumed exactly to EOF");
        assert!(!b.more);

        drop(tx);
        let got = collector.join().unwrap();
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(
            got,
            vec![first_line, "😀b".to_string()],
            "offsets and content must survive the boundary"
        );
    }

    #[test]
    fn tail_send_failure_reports_no_progress_instead_of_looping() {
        let tmp = unique_tmp("tail_send_closed");
        std::fs::write(&tmp, b"a\nb\nc\n").unwrap();

        // Receiver gone: every `send` fails immediately.
        let (tx, rx) = line_channel(1, MAX_QUEUED_BYTES);
        drop(rx);

        let start = std::time::Instant::now();
        for _ in 0..10 {
            let a = read_appended(&tmp, 0, encoding_rs::UTF_8, &tx, 1).unwrap();
            assert_eq!(a.offset, 0, "nothing was delivered, so nothing is consumed");
            assert!(
                !a.more,
                "a closed channel must not look like a pending backlog"
            );
        }
        let _ = std::fs::remove_file(&tmp);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(5),
            "a closed channel must not block or spin"
        );
    }

    #[test]
    fn file_sends_apply_backpressure_instead_of_queueing_the_whole_file() {
        let (tx, rx) = file_line_channel();
        let sender = std::thread::spawn(move || {
            let mut sent = 0usize;
            while sent < 100_000 && send_throttled(&tx, 1, String::from("line")) {
                sent += 1;
            }
            sent
        });

        // Nobody consumes: it must park at the line ceiling without queueing
        // all 100,000 lines.
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert!(
            rx.len() <= MAX_QUEUED_LINES,
            "queued {} lines with nobody consuming",
            rx.len()
        );
        assert!(
            rx.len() >= 512,
            "short lines must fill at least a full 512-line batch (got {})",
            rx.len()
        );

        // Consuming must let it continue all the way to the producer's limit.
        let mut drained = 0usize;
        while drained < 100_000 {
            match rx.recv_timeout(std::time::Duration::from_secs(2)) {
                Ok(_) => drained += 1,
                Err(_) => break,
            }
        }
        assert_eq!(drained, 100_000, "draining must unblock the file reader");
        assert_eq!(sender.join().unwrap(), 100_000);
    }
}
