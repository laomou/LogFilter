use crate::model::{LevelMask, LogEntry, LogFormat};
use regex::Regex;
use std::sync::OnceLock;

fn re_threadtime() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("android", 0)).unwrap())
}

/// HarmonyOS `hilog`: `MM-DD HH:MM:SS.sss PID TID Level Domain/Tag: message`.
/// Differs from threadtime by the `Domain/Tag` field and a fractional-second
/// part that may be 3–9 digits (ms/µs/ns). The domain is a log-type letter
/// (`A`=app, `C`=core, `I`=init/system, …) followed by hex digits, e.g.
/// `A06666`, `C01719`, `I00000`; older tools also emit numeric-leading hex
/// domains such as `01FF3` and `00400`. Requiring at least five characters
/// means this doesn't claim an Android tag that merely starts with a short hex
/// word then a slash (e.g. `DB/query`); any that still slip through fall back to
/// lossless ThreadTime. Safe to try before threadtime.
fn re_hilog() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("harmonyos", 0)).unwrap())
}

fn re_time() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("android", 3)).unwrap())
}

fn re_brief() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("android", 4)).unwrap())
}

/// logcat `-v epoch`: `SECONDS.millis PID TID Level Tag: message`.
///
/// There is no calendar date or wall-clock time, so the epoch value is shown in
/// the time column and the date column stays empty.
fn re_epoch() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("android", 2)).unwrap())
}

/// logcat `-v long`: `[ MM-DD HH:MM:SS.mmm  PID:  TID LEVEL/TAG ] message`.
///
/// The message usually continues on the following lines, which this viewer shows
/// as separate rows (it parses one line at a time); the header row still carries
/// the level, tag, pid and tid, so level/tag filters no longer hide the whole
/// stream the way an unparsed `Unknown` row was.
fn re_long() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(&legacy_pattern("android", 1)).unwrap())
}

fn re_kernel() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        // The `<pri>` field is the full syslog priority (facility*8 + level,
        // 0–191 on real devices, e.g. `<14>` and `<38>` for audit/init), so
        // accept up to three digits and derive the level with `prio % 8`.
        // The timestamp must be bracketed (`[ 12.345]`): an unbracketed number
        // right after `<pri>` is message content (e.g. `<6>123 hello`), not a
        // timestamp.
        Regex::new(&legacy_pattern("kernel", 0)).unwrap()
    })
}

type Span = (u32, u32);
const EMPTY: Span = (0, 0);

/// Byte range of a named capture within the line (`(0,0)` if absent).
fn span(c: &regex::Captures, name: &str) -> Span {
    match c.name(name) {
        Some(m) => (m.start() as u32, m.end() as u32),
        None => EMPTY,
    }
}

/// Trim ASCII whitespace off both ends of a span, returning the tighter range.
fn trim_span(line: &str, sp: Span) -> Span {
    let sub = &line[sp.0 as usize..sp.1 as usize];
    let trimmed = sub.trim();
    if trimmed.is_empty() {
        return (sp.0, sp.0);
    }
    // `trimmed` is a subslice of `sub`; recover its offset by pointer delta.
    let start = sp.0 + (trimmed.as_ptr() as usize - sub.as_ptr() as usize) as u32;
    (start, start + trimmed.len() as u32)
}

#[allow(dead_code)]
pub fn parse_line(line: String) -> (LogEntry, LogFormat) {
    parse_line_hinted(line, LogFormat::Unknown)
}

/// Like [`parse_line`] but tries `hint` first to avoid redundant regex attempts
/// on homogeneous log streams. Falls back to the full scan if the hint misses.
pub fn parse_line_hinted(line: String, hint: LogFormat) -> (LogEntry, LogFormat) {
    // Extract spans + level in an inner scope so the regex captures (which
    // borrow `line`) are dropped before we move `line` into the entry's buffer.
    let parsed: Option<(LogFormat, LevelMask, [Span; 7])> = {
        let s = line.as_str();

        // Helper closures — called at most once each.
        let try_threadtime = |s: &str| {
            re_threadtime().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::ThreadTime,
                    lv,
                    [
                        span(&c, "date"),
                        span(&c, "time"),
                        span(&c, "pid"),
                        span(&c, "tid"),
                        span(&c, "uid"),
                        trim_span(s, span(&c, "tag")),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_long = |s: &str| {
            re_long().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::ThreadTime,
                    lv,
                    [
                        span(&c, "date"),
                        span(&c, "time"),
                        span(&c, "pid"),
                        span(&c, "tid"),
                        EMPTY,
                        trim_span(s, span(&c, "tag")),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_epoch = |s: &str| {
            re_epoch().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::ThreadTime,
                    lv,
                    [
                        EMPTY,
                        span(&c, "time"),
                        span(&c, "pid"),
                        span(&c, "tid"),
                        EMPTY,
                        trim_span(s, span(&c, "tag")),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_hilog = |s: &str| {
            re_hilog().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::HiLog,
                    lv,
                    [
                        span(&c, "date"),
                        span(&c, "time"),
                        span(&c, "pid"),
                        span(&c, "tid"),
                        EMPTY,
                        // Tag column shows the full `domain/tag` (e.g.
                        // `I02C01/MyTag`) — the HarmonyOS domain identifies the
                        // subsystem, so keep it visible rather than dropping it.
                        trim_span(s, (span(&c, "domain").0, span(&c, "tag").1)),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_time = |s: &str| {
            re_time().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::Time,
                    lv,
                    [
                        span(&c, "date"),
                        span(&c, "time"),
                        span(&c, "pid"),
                        EMPTY,
                        EMPTY,
                        trim_span(s, span(&c, "tag")),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_brief = |s: &str| {
            re_brief().captures(s).map(|c| {
                let lv = c["lv"]
                    .chars()
                    .next()
                    .and_then(LevelMask::from_char)
                    .unwrap_or(LevelMask::V);
                (
                    LogFormat::Brief,
                    lv,
                    [
                        EMPTY,
                        EMPTY,
                        span(&c, "pid"),
                        EMPTY,
                        EMPTY,
                        trim_span(s, span(&c, "tag")),
                        span(&c, "msg"),
                    ],
                )
            })
        };
        let try_kernel = |s: &str| {
            re_kernel().captures(s).and_then(|c| {
                // Bare numbers are not kernel records without a syslog prefix.
                if c.name("time").is_none() && c.name("lv").is_none() {
                    return None;
                }
                let level = c
                    .name("lv")
                    .and_then(|m| m.as_str().parse::<u16>().ok())
                    .map(|prio| LevelMask::from_kernel_digit((prio % 8) as u8))
                    .unwrap_or_else(|| {
                        let message = c["msg"].to_ascii_lowercase();
                        if message.contains("kernel panic") {
                            LevelMask::F
                        } else if message.starts_with("oops:") || message.starts_with("bug:") {
                            LevelMask::E
                        } else {
                            LevelMask::I
                        }
                    });
                Some((
                    LogFormat::Kernel,
                    level,
                    [
                        EMPTY,
                        c.name("time")
                            .map_or(EMPTY, |m| (m.start() as u32, m.end() as u32)),
                        EMPTY,
                        span(&c, "tid"),
                        EMPTY,
                        EMPTY,
                        span(&c, "msg"),
                    ],
                ))
            })
        };

        // The `-v long`, `-v epoch` and plain threadtime layouts share the same
        // LogFormat: date/time + pid + tid + level, so one hint covers them all.
        let try_threadtime_family = |s: &str| {
            try_threadtime(s)
                .or_else(|| try_long(s))
                .or_else(|| try_epoch(s))
        };

        // Try the hinted format first; fall back to the full scan only on a miss.
        // For the ThreadTime hint, the hint branch already tried HiLog (a hilog
        // line would otherwise match threadtime with the domain glued onto the
        // tag), so the fallback must not try it a second time.
        let hinted = match hint {
            LogFormat::ThreadTime => try_hilog(s).or_else(|| try_threadtime_family(s)),
            LogFormat::HiLog => try_hilog(s),
            LogFormat::Time => try_time(s),
            LogFormat::Brief => try_brief(s),
            LogFormat::Kernel => try_kernel(s),
            LogFormat::Unknown => None,
        };

        if hinted.is_some() {
            hinted
        } else {
            // Full scan in priority order (HiLog → ThreadTime → Time → Brief →
            // Kernel), skipping whichever formats the hint already tried. HiLog
            // is tried before ThreadTime because a hilog line would otherwise
            // match threadtime with the domain glued onto the tag.
            match hint {
                LogFormat::HiLog => try_threadtime_family(s)
                    .or_else(|| try_time(s))
                    .or_else(|| try_brief(s))
                    .or_else(|| try_kernel(s)),
                LogFormat::ThreadTime => try_time(s)
                    .or_else(|| try_brief(s))
                    .or_else(|| try_kernel(s)),
                LogFormat::Time => try_hilog(s)
                    .or_else(|| try_threadtime_family(s))
                    .or_else(|| try_brief(s))
                    .or_else(|| try_kernel(s)),
                LogFormat::Brief => try_hilog(s)
                    .or_else(|| try_threadtime_family(s))
                    .or_else(|| try_time(s))
                    .or_else(|| try_kernel(s)),
                LogFormat::Kernel => try_hilog(s)
                    .or_else(|| try_threadtime_family(s))
                    .or_else(|| try_time(s))
                    .or_else(|| try_brief(s)),
                LogFormat::Unknown => try_hilog(s)
                    .or_else(|| try_threadtime_family(s))
                    .or_else(|| try_time(s))
                    .or_else(|| try_brief(s))
                    .or_else(|| try_kernel(s)),
            }
        }
    };

    match parsed {
        Some((fmt, level, [date, time, pid, tid, uid, tag, msg])) => (
            LogEntry::new(
                line.into_boxed_str(),
                level,
                date,
                time,
                pid,
                tid,
                uid,
                tag,
                msg,
            ),
            fmt,
        ),
        None => {
            // Unknown format: the whole line is the message.
            let end = line.len() as u32;
            (
                LogEntry::new(
                    line.into_boxed_str(),
                    LevelMask::V,
                    EMPTY,
                    EMPTY,
                    EMPTY,
                    EMPTY,
                    EMPTY,
                    EMPTY,
                    (0, end),
                ),
                LogFormat::Unknown,
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_threadtime() {
        let line = "01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "01-01");
        assert_eq!(e.time(), "12:34:56.789");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.tid(), "5678");
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.tag(), "ActivityManager");
        assert_eq!(e.message(), "Start proc");
    }

    #[test]
    fn parses_threadtime_with_microseconds() {
        // logcat -v usec: three extra fractional digits.
        let line = "01-01 12:34:56.789123  1234  5678 I ActivityManager: Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "01-01");
        assert_eq!(e.time(), "12:34:56.789123");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.tid(), "5678");
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.tag(), "ActivityManager");
        assert_eq!(e.message(), "Start proc");
    }

    #[test]
    fn parses_time_with_microseconds() {
        let line = "01-01 12:34:56.789123 I/ActivityManager( 1234): Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Time);
        assert_eq!(e.time(), "12:34:56.789123");
        assert_eq!(e.tag(), "ActivityManager");
        assert_eq!(e.message(), "Start proc");
    }

    #[test]
    fn parses_threadtime_with_a_year() {
        // logcat -v year:
        let line = "2024-01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "2024-01-01");
        assert_eq!(e.time(), "12:34:56.789");
        assert_eq!(e.tag(), "ActivityManager");
    }

    #[test]
    fn parses_time_with_a_year() {
        let line = "2024-01-01 12:34:56.789 E/ActivityManager( 1234): boom";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Time);
        assert_eq!(e.date(), "2024-01-01");
        assert_eq!(e.level, LevelMask::E);
        assert_eq!(e.message(), "boom");
    }

    #[test]
    fn parses_epoch_timestamps() {
        // logcat -v epoch: seconds since the Unix epoch, no calendar date.
        let line = "1704067200.123  1234  5678 W ActivityManager: Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "", "epoch carries no calendar date");
        assert_eq!(e.time(), "1704067200.123");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.tid(), "5678");
        assert_eq!(e.level, LevelMask::W);
        assert_eq!(e.tag(), "ActivityManager");
        assert_eq!(e.message(), "Start proc");
    }

    #[test]
    fn parses_long_format_headers() {
        // logcat -v long keeps the message on following lines; the header still
        // carries the fields the filters need.
        let with_message = "[ 08-07 12:02:47.453  1234:  5678 I/ActivityManager ] Start proc";
        let (e, f) = parse_line(with_message.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "08-07");
        assert_eq!(e.time(), "12:02:47.453");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.tid(), "5678");
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.tag(), "ActivityManager");
        assert_eq!(e.message(), "Start proc");

        let header_only = "[ 08-07 12:02:47.453  1234:  5678 E/MyTag ]";
        let (e, f) = parse_line(header_only.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.level, LevelMask::E);
        assert_eq!(e.tag(), "MyTag");
        assert_eq!(e.message(), "");
    }

    #[test]
    fn parses_hilog_harmonyos() {
        // HarmonyOS hilog: Domain/Tag field; tag column shows just the tag.
        let line = "08-06 15:43:53.405  1234  5678 I A03D00/MyApp: key frame id: 0";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.date(), "08-06");
        assert_eq!(e.time(), "15:43:53.405");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.tid(), "5678");
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.tag(), "A03D00/MyApp", "full domain/tag shown");
        assert_eq!(e.message(), "key frame id: 0");
    }

    #[test]
    fn parses_hilog_microsecond_timestamp() {
        // hilog timestamps can carry more than 3 fractional-second digits.
        let line = "08-06 15:43:53.405123  900  901 W C01719/HiSysEvent: warn body";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.time(), "15:43:53.405123");
        assert_eq!(e.level, LevelMask::W);
        assert_eq!(e.tag(), "C01719/HiSysEvent");
        assert_eq!(e.message(), "warn body");
    }

    #[test]
    fn parses_real_harmonyos_hilog_output() {
        // Verbatim lines from `hdc hilog` on a real HarmonyOS device (all -v
        // variants emit pid+tid and a `A#####/tag` field). The tag can be a
        // multi-segment path and the message can contain `:` and `[...]`.
        let (e, f) = parse_line(
            "08-07 12:02:47.453 23285 23285 W A06666/AppGalleryService/AG/AppGallery: \
             [AppRunModeImpl]:isAgreedFromSettings cache, return from:ServiceInstance"
                .to_string(),
        );
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.date(), "08-07");
        assert_eq!(e.time(), "12:02:47.453");
        assert_eq!(e.pid(), "23285");
        assert_eq!(e.tid(), "23285");
        assert_eq!(e.level, LevelMask::W);
        assert_eq!(e.tag(), "A06666/AppGalleryService/AG/AppGallery");
        assert_eq!(
            e.message(),
            "[AppRunModeImpl]:isAgreedFromSettings cache, return from:ServiceInstance"
        );

        // Package-name-style tag.
        let (e, f) = parse_line(
            "08-07 12:02:47.772 23643 23643 I \
             A02F08/com.huawei.hmos.brid/Security_BRID_Service: local RiskFactor is valid."
                .to_string(),
        );
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.tag(), "A02F08/com.huawei.hmos.brid/Security_BRID_Service");
        assert_eq!(e.message(), "local RiskFactor is valid.");

        // Message leads with bracketed hex trace ids — must not confuse tag/domain.
        let (e, f) = parse_line(
            "08-07 12:07:58.900 32181 32181 I A0A5A5/com.huawei.hmos.hiviewcare/Diagnosis: \
             [a92ab15a1ecb690 4ad1ee 3d06e79][HCWatchCloudRegister]allWatchInfo size is 0"
                .to_string(),
        );
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.tag(), "A0A5A5/com.huawei.hmos.hiviewcare/Diagnosis");
        assert_eq!(
            e.message(),
            "[a92ab15a1ecb690 4ad1ee 3d06e79][HCWatchCloudRegister]allWatchInfo size is 0"
        );

        // Init/system logs use a non-hex type-letter domain (`I…`), and pid/tid
        // can be 0 during early boot. Regression: the old hex-only domain pattern
        // rejected these, so they fell through to ThreadTime with the domain glued
        // into the tag.
        let (e, f) = parse_line(
            "08-07 13:33:33.641     0     0 I I00000/HiLog: ========Zeroth log of type: init"
                .to_string(),
        );
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.pid(), "0");
        assert_eq!(e.tag(), "I00000/HiLog", "type-letter domain kept in tag");
        assert_eq!(e.message(), "========Zeroth log of type: init");

        let (e, f) = parse_line(
            "08-07 13:33:33.556   532   532 I \
             I02C01/hmos_cust_carrier_mount/CustCarrierMount: MountCarrierToShared start"
                .to_string(),
        );
        assert_eq!(f, LogFormat::HiLog);
        assert_eq!(e.tag(), "I02C01/hmos_cust_carrier_mount/CustCarrierMount");
        assert_eq!(e.message(), "MountCarrierToShared start");
    }

    #[test]
    fn android_threadtime_not_misparsed_as_hilog() {
        // A plain Android tag has no "hexdomain/" prefix, so HiLog must not claim
        // it — it stays ThreadTime with the whole tag intact.
        let line = "01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.tag(), "ActivityManager");
    }

    #[test]
    fn short_hex_slash_tag_stays_threadtime() {
        // An Android tag that starts with a short hex word then a slash must NOT
        // be claimed by HiLog (its domain requires ≥5 hex digits) — the whole
        // "DB/query" tag stays intact under ThreadTime.
        let line = "01-01 12:34:56.789  1234  5678 I DB/query: run";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.tag(), "DB/query");
        assert_eq!(e.message(), "run");
    }

    #[test]
    fn parses_time() {
        let line = "01-01 12:34:56.789 D/MyTag( 1234): a message";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Time);
        assert_eq!(e.level, LevelMask::D);
        assert_eq!(e.tag(), "MyTag");
        assert_eq!(e.pid(), "1234");
        assert_eq!(e.message(), "a message");
    }

    #[test]
    fn parses_brief() {
        let line = "W/Tag(  42): hi";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Brief);
        assert_eq!(e.level, LevelMask::W);
        assert_eq!(e.tag(), "Tag");
        assert_eq!(e.pid(), "42");
    }

    #[test]
    fn parses_kernel() {
        let line = "<3>[  12.345] usb: disconnect";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::E);
        assert_eq!(e.message(), "usb: disconnect");
    }

    #[test]
    fn fallback_unknown() {
        let line = "totally random garbage";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::Unknown);
        assert_eq!(e.message(), "totally random garbage");
    }

    #[test]
    fn hinted_threadtime_hits_fast_path() {
        let line = "01-01 12:34:56.789  1 2 I Tag: msg";
        let (e, f) = parse_line_hinted(line.to_string(), LogFormat::ThreadTime);
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.tag(), "Tag");
        assert_eq!(e.message(), "msg");
    }

    #[test]
    fn hint_mismatch_falls_back() {
        // Hint says Brief, but it's actually ThreadTime — should still parse correctly.
        let line = "01-01 12:34:56.789  100  200 W SysUI: drawn";
        let (e, f) = parse_line_hinted(line.to_string(), LogFormat::Brief);
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.level, LevelMask::W);
        assert_eq!(e.tag(), "SysUI");
    }

    #[test]
    fn multibyte_tag() {
        let line = "01-01 12:34:56.789  1 2 I 日志Tag: 消息body";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.tag(), "日志Tag");
        assert_eq!(e.message(), "消息body");
    }

    #[test]
    fn empty_message_after_colon() {
        let line = "01-01 12:34:56.789  1 2 I Tag:";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.tag(), "Tag");
        assert_eq!(e.message(), "");
    }

    #[test]
    fn parses_threadtime_with_uid() {
        let line = "07-20 15:43:53.405  1047 17520 18175 I AncSDK  : key frame id: 0";
        let (e, f) = parse_line(line.to_string());
        assert_eq!(f, LogFormat::ThreadTime);
        assert_eq!(e.date(), "07-20");
        assert_eq!(e.time(), "15:43:53.405");
        assert_eq!(e.uid(), "1047");
        assert_eq!(e.pid(), "17520");
        assert_eq!(e.tid(), "18175");
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.tag(), "AncSDK");
        assert_eq!(e.message(), "key frame id: 0");
    }

    #[test]
    fn real_device_uid_kernel_and_numeric_domain_formats() {
        for uid in ["1000", "root", "system", "u0_a123"] {
            let line = format!("07-20 15:43:53.405 {uid} 17520 18175 I Tag: message");
            let (entry, format) = parse_line(line.clone());
            assert_eq!(format, LogFormat::ThreadTime);
            assert_eq!(
                (entry.uid(), entry.pid(), entry.tid()),
                (uid, "17520", "18175")
            );
            assert_eq!(entry.raw(), line);
        }
        for (line, level, tid, message) in [
            (
                "<3>[ 12.345] [T123] usb: disconnect",
                LevelMask::E,
                "123",
                "usb: disconnect",
            ),
            (
                "[ 12.345] [ T42] Kernel panic - not syncing",
                LevelMask::F,
                "42",
                "Kernel panic - not syncing",
            ),
            (
                "[ 12.345] Oops: bad state",
                LevelMask::E,
                "",
                "Oops: bad state",
            ),
            (
                "[ 12.345] Linux version 6.1",
                LevelMask::I,
                "",
                "Linux version 6.1",
            ),
        ] {
            let (entry, format) = parse_line(line.into());
            assert_eq!(format, LogFormat::Kernel);
            assert_eq!(entry.level, level);
            assert_eq!(entry.tid(), tid);
            assert_eq!(entry.message(), message);
            assert_eq!(entry.raw(), line);
        }
        for domain in ["01FF3", "00400"] {
            let line = format!("01-01 12:34:56.789 1234 5678 I {domain}/Tag: message");
            for hint in [LogFormat::Unknown, LogFormat::ThreadTime] {
                let (entry, format) = parse_line_hinted(line.clone(), hint);
                assert_eq!(format, LogFormat::HiLog);
                assert_eq!(entry.tag(), format!("{domain}/Tag"));
            }
        }
    }

    #[test]
    fn empty_and_whitespace_lines() {
        let (e1, f1) = parse_line(String::new());
        assert_eq!(f1, LogFormat::Unknown);
        assert_eq!(e1.message(), "");

        let (e2, f2) = parse_line("   ".to_string());
        assert_eq!(f2, LogFormat::Unknown);
        // Whitespace-only lines are preserved verbatim as Unknown entries
        assert_eq!(e2.message(), "   ");
    }

    #[test]
    fn kernel_level_digit_boundaries() {
        // <0> = Fatal
        let (e, f) = parse_line("<0>[0.001] critical".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::F);
        // <4> = Warning
        let (e, f) = parse_line("<4>[0.002] warn msg".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::W);
        // <7> = Debug
        let (e, f) = parse_line("<7>[0.003] debug msg".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::D);
    }

    #[test]
    fn kernel_multidigit_syslog_priority() {
        // Real MTK/Android kmsg carries the full syslog priority
        // (facility*8 + level): `<14>` and `<38>` both map to level 6 (Info).
        let (e, f) = parse_line(
            "<14>[81083.676255][    T1] init: starting service 'audioserver'".to_string(),
        );
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.time(), "81083.676255");
        assert_eq!(e.tid(), "1");
        assert_eq!(e.message(), "init: starting service 'audioserver'");

        let (e, f) =
            parse_line("<38>[81083.731142][  T534] type=1400 audit(0.0:42): denied".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::I);

        // facility 1, level 0 (KERN_EMERG) → Fatal
        let (e, f) = parse_line("<8>[1.2] oops".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::F);
    }

    #[test]
    fn kernel_priority_without_timestamp_keeps_numeric_message() {
        // No `[ts]` (CONFIG_PRINTK_TIME off): the number after `<pri>` is
        // message content, not a timestamp.
        let (e, f) = parse_line("<6>123 hello".to_string());
        assert_eq!(f, LogFormat::Kernel);
        assert_eq!(e.level, LevelMask::I);
        assert_eq!(e.time(), "");
        assert_eq!(e.message(), "123 hello");

        // A bare number with no syslog prefix is not a kernel record at all.
        let (_, f) = parse_line("123456: some message".to_string());
        assert_eq!(f, LogFormat::Unknown);
    }

    /// Field extraction must not depend on the hint.
    ///
    /// The hint only reorders which regex is tried first, and the paged reader
    /// relies on that being invisible: `scan_index` latches the hint from the
    /// first line of the *file*, while `load_page_cancellable` latches it from
    /// the first line of each *page*, so the two parse the same line with
    /// different hints. If a hint ever changed an extracted field, a filtered
    /// page would disagree with the row count the scan committed and rows would
    /// be silently skipped or shown twice.
    ///
    /// This holds because every pattern is `^`-anchored and mutually exclusive
    /// except hilog, whose matches are a subset of threadtime's that extract the
    /// same spans (the tag keeps the `domain/tag` prefix either way). Only the
    /// returned `LogFormat` label differs, and nothing outside this module's
    /// own dispatch consults it — `FilterSpec::matches` keys on level, pid, tid,
    /// tag and message.
    #[test]
    fn field_extraction_is_independent_of_the_hint() {
        let samples = [
            // ThreadTime, including -v usec / -v year / uid variants.
            "01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc",
            "01-01 12:34:56.789123  1234  5678 I ActivityManager: Start proc",
            "2024-01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc",
            "01-01 12:34:56.789  1234  5678 1000 I ActivityManager: Start proc",
            // Time, long, epoch, brief, kernel.
            "01-01 12:34:56.789123 I/ActivityManager( 1234): Start proc",
            "2024-01-01 12:34:56.789 E/ActivityManager( 1234): boom",
            "1704067200.123  1234  5678 W ActivityManager: Start proc",
            "[ 08-07 12:02:47.453  1234:  5678 I/ActivityManager ] Start proc",
            "[ 08-07 12:02:47.453  1234:  5678 E/MyTag ]",
            "I/ActivityManager( 1234): brief line",
            "<6>[12345.678901] kernel thing",
            // HiLog: the one family that also matches threadtime.
            "08-06 15:43:53.405  1234  5678 I A03D00/MyApp: key frame id: 0",
            "08-06 15:43:53.405123  900  901 W C01719/HiSysEvent: warn body",
            "08-07 13:33:33.641     0     0 I I00000/HiLog: ========Zeroth log",
            "08-07 12:02:47.772 23643 23643 I A02F08/com.huawei.hmos.brid/Sec: ok",
            "08-06 15:43:53.405  1234  5678 I ABCDEF/x: msg",
            // A short hex word before the slash must stay a plain Android tag.
            "08-06 15:43:53.405  1234  5678 I DB/query: short hex then slash",
            "not a log line at all",
            "",
        ];
        let hints = [
            LogFormat::Unknown,
            LogFormat::ThreadTime,
            LogFormat::HiLog,
            LogFormat::Time,
            LogFormat::Brief,
            LogFormat::Kernel,
        ];
        // Everything `FilterSpec::matches` and the table can observe.
        let fields = |hint: LogFormat, line: &str| {
            let (e, _) = parse_line_hinted(line.to_string(), hint);
            (
                e.date().to_string(),
                e.time().to_string(),
                e.pid().to_string(),
                e.tid().to_string(),
                e.uid().to_string(),
                e.tag().to_string(),
                e.message().to_string(),
                e.level,
            )
        };
        for line in samples {
            let expected = fields(LogFormat::Unknown, line);
            for hint in hints {
                assert_eq!(
                    fields(hint, line),
                    expected,
                    "hint {hint:?} changed field extraction for {line:?}"
                );
            }
        }
    }

    /// The ingest and paged-scan threads latch the hint on the first
    /// non-Unknown line and reuse it for the whole stream
    /// (`source_format_hint` / `scan_index`). Real captures are rarely
    /// homogeneous: a threadtime stream picks up hilog lines after a system
    /// reboot, kernel lines after a panic, and unparsed garbage around
    /// them. This regression pins that a *stale latched hint* never changes
    /// what a row of a different format yields.
    #[test]
    fn latched_hint_survives_a_real_mixed_format_stream() {
        // Verbatim shapes from real captures, interleaved the way they arrive:
        // the stream starts threadtime, latches, then hilog, kernel, epoch,
        // brief and unknown lines follow under the same stale hint.
        let stream = [
            "01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc 987",
            "01-01 12:34:56.790  1234  5679 D Gralloc: buffer acquired",
            "08-07 12:02:47.772 23643 23643 I A02F08/com.huawei.hmos.brid/Sec: local RiskFactor is valid.",
            "08-07 12:02:47.780     0     0 I I00000/HiLog: ========Zeroth log of type: init",
            "<6>[ 12345.678901] kernel: thermal throttling active",
            "1704067200.123  1234  5678 W ActivityManager: Start proc",
            "W/Tag(  42): hi",
            "01-01 12:34:56.789 I/ActivityManager( 1234): Start proc",
            "totally random garbage",
            "",
            "01-01 12:34:56.800  1234  5678 I ActivityManager: Start proc 1001",
        ];

        // Parse the stream first with a clean Unknown hint as the reference,
        // then replay it the way the latching threads do: hint = first
        // non-Unknown format, held for everything after.
        let mut reference = Vec::with_capacity(stream.len());
        let mut formats = Vec::with_capacity(stream.len());
        for line in &stream {
            let (e, f) = parse_line(line.to_string());
            reference.push((
                e.date().to_string(),
                e.time().to_string(),
                e.pid().to_string(),
                e.tid().to_string(),
                e.tag().to_string(),
                e.message().to_string(),
                e.level,
            ));
            formats.push(f);
        }

        let mut hint = LogFormat::Unknown;
        for (i, line) in stream.iter().enumerate() {
            if hint == LogFormat::Unknown {
                hint = formats[i];
            }
            let (e, _) = parse_line_hinted(line.to_string(), hint);
            // Compare everything `FilterSpec::matches` and the table observe.
            // The `LogFormat` label is deliberately excluded: a line that two
            // patterns both claim (hilog ⊂ threadtime) may be labelled by
            // whichever tried first, and nothing outside the parser consults
            // it.
            assert_eq!(
                (
                    e.date().to_string(),
                    e.time().to_string(),
                    e.pid().to_string(),
                    e.tid().to_string(),
                    e.tag().to_string(),
                    e.message().to_string(),
                    e.level,
                ),
                reference[i],
                "stale latched hint {hint:?} changed a row: {line:?}"
            );
        }
        assert_eq!(
            hint,
            LogFormat::ThreadTime,
            "the stream latches on its first line"
        );
        // The stream really is mixed: at least three different formats must
        // have been parsed, so the test is not a degenerate single-format run.
        // The stream really is mixed: at least three different formats must
        // have been parsed, so the test is not a degenerate single-format run.
        let mut distinct = 0;
        for (i, f) in formats.iter().enumerate() {
            if !formats[..i].contains(f) {
                distinct += 1;
            }
        }
        assert!(
            distinct >= 3,
            "expected a genuinely mixed stream, got {distinct} formats"
        );
    }
}

#[cfg(test)]
mod parse_hint_independence {
    use crate::parser::{parse_line_hinted, LogFormat};

    /// The index scan latches its hint from the file's first line, while a
    /// paged load re-latches from its page's first line (H1). They can only
    /// agree if the parse result does not depend on the hint: every order
    /// tries HiLog before ThreadTime, and the kernel arm rejects lines
    /// without a `<pri>`/`[ts]` prefix, so no hint may change what a line
    /// parses into.
    #[test]
    fn parse_result_is_independent_of_the_hint() {
        let lines = [
            "07-20 12:00:00.000  1  2 I First: hello",
            "07-20 12:00:00.000 123 456 I A06666/MyTag: hilog msg",
            "<6>[    1.000] kernel line",
            "I/First(123): brief msg",
        ];
        let hints = [
            LogFormat::HiLog,
            LogFormat::ThreadTime,
            LogFormat::Time,
            LogFormat::Brief,
            LogFormat::Kernel,
        ];
        for line in lines {
            let (e, f) = parse_line_hinted(line.to_string(), LogFormat::Unknown);
            for hint in hints {
                let (e2, f2) = parse_line_hinted(line.to_string(), hint);
                assert_eq!(
                    (f2, e2.tag(), e2.level, e2.pid(), e2.tid()),
                    (f, e.tag(), e.level, e.pid(), e.tid()),
                    "hint {hint:?} changed the parse of {line:?}"
                );
            }
        }
    }
}

/// The bundled, human-editable configuration is the single source of default rules.
pub fn default_platforms() -> std::collections::BTreeMap<String, crate::platform::PlatformConfig> {
    static DEFAULTS: OnceLock<std::collections::BTreeMap<String, crate::platform::PlatformConfig>> =
        OnceLock::new();
    DEFAULTS
        .get_or_init(|| {
            toml::from_str::<crate::config::Config>(include_str!("../config.default.toml"))
                .expect("bundled platform configuration must be valid")
                .platforms
        })
        .clone()
}

// The legacy parser's capture names remain internal; its patterns come from the
// same bundled file as the configurable parser rather than duplicate literals.
fn legacy_pattern(platform: &str, index: usize) -> String {
    let defaults = default_platforms();
    let command = match platform {
        "android" => [
            "logcat -v threadtime",
            "logcat -v long",
            "logcat -v epoch",
            "logcat -v time",
            "logcat -v brief",
        ][index],
        "harmonyos" => "shell hilog",
        "kernel" => "shell cat /proc/kmsg",
        other => panic!("unknown legacy platform: {other}"),
    };
    let platform = if platform == "kernel" {
        "android"
    } else {
        platform
    };
    defaults[platform]
        .command(command)
        .unwrap_or_else(|| {
            panic!(
                "bundled legacy command {command:?} must exist in {platform:?}; commands: {:?}",
                defaults[platform].commands
            )
        })
        .patterns[0]
        .replace("?P<level>", "?P<lv>")
        .replace("?P<message>", "?P<msg>")
}
