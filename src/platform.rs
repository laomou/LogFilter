//! Immutable parsing rules shared by ingestion, preview, paging and export.
use crate::model::{LevelMask, LogEntry, LogFormat};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformConfig {
    pub columns: Vec<String>,
    pub patterns: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Parser {
    rules: Arc<[Rule]>,
    extra_bytes: u64,
}
struct Rule {
    regex: Regex,
    fields: Arc<[String]>,
    kernel: bool,
    hilog: bool,
    auto: bool,
}
impl Parser {
    /// Empty selection retains automatic detection. Explicit selection tries only
    /// that platform, in array order. A hint never overrides configured priority.
    pub fn compile(
        platforms: &BTreeMap<String, PlatformConfig>,
        selected: &str,
    ) -> Result<Self, String> {
        let builtin_kernel = crate::parser::default_platforms()["kernel"].patterns[0].clone();
        let mut rules = Vec::new();
        let mut extra_bytes = 0;
        let names: Vec<&str> = if selected.is_empty() {
            // Specific HiLog before the broader Android threadtime pattern.
            ["harmonyos", "android"]
                .into_iter()
                .filter(|n| platforms.contains_key(*n))
                .chain(
                    platforms
                        .keys()
                        .map(String::as_str)
                        .filter(|n| !["harmonyos", "android", "kernel"].contains(n)),
                )
                .chain(platforms.contains_key("kernel").then_some("kernel"))
                .collect()
        } else {
            if !platforms.contains_key(selected) {
                return Err(format!("Unknown log platform: {selected}"));
            }
            vec![selected]
        };
        for name in names {
            let config = &platforms[name];
            if config.columns.is_empty() || config.patterns.is_empty() {
                return Err(format!("[{name}]: columns and patterns must not be empty"));
            }
            let mut seen = HashSet::new();
            for column in &config.columns {
                if column.is_empty()
                    || !column.chars().enumerate().all(|(i, c)| {
                        c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())
                    })
                    || !seen.insert(column)
                {
                    return Err(format!("[{name}]: invalid or duplicate column {column:?}"));
                }
                if ["line", "bookmark"].contains(&column.as_str()) {
                    return Err(format!("[{name}]: {column} is reserved for the viewer"));
                }
            }
            for (i, pattern) in config.patterns.iter().enumerate() {
                let regex = Regex::new(pattern)
                    .map_err(|e| format!("[{name}].patterns[{}]: {e}", i + 1))?;
                // Store only nonstandard fields; their names are shared by all rows.
                let fields: Arc<[String]> = regex
                    .capture_names()
                    .flatten()
                    .filter(|n| {
                        !["date", "time", "pid", "tid", "uid", "tag", "message"].contains(n)
                    })
                    .map(str::to_owned)
                    .collect();
                if !fields.is_empty() {
                    extra_bytes = extra_bytes.max(64 + fields.len() as u64 * 8);
                }
                rules.push(Rule {
                    regex,
                    fields,
                    kernel: pattern == &builtin_kernel,
                    hilog: name == "harmonyos",
                    auto: selected.is_empty(),
                });
            }
        }
        Ok(Self {
            rules: rules.into(),
            extra_bytes,
        })
    }
    pub fn extra_bytes(&self) -> u64 {
        self.extra_bytes
    }
    pub fn parse(&self, line: String, hint: LogFormat) -> (LogEntry, LogFormat) {
        if self.rules.is_empty() {
            return crate::parser::parse_line_hinted(line, hint);
        }
        for rule in self.rules.iter() {
            let Some(c) = rule.regex.captures(&line) else {
                continue;
            };
            let get = |name: &str| {
                c.name(name)
                    .map_or((0, 0), |m| (m.start() as u32, m.end() as u32))
            };
            let message = c.name("message").or_else(|| c.name("msg"));
            let lv = c.name("level").or_else(|| c.name("lv")).map(|m| m.as_str());
            // The default kernel expression accepts optional prefixes; plain text
            // is not a kernel row. Keep the historical priority/severity behavior.
            if rule.kernel && lv.is_none() && c.name("time").is_none() {
                continue;
            }
            let level = lv.and_then(parse_level).unwrap_or_else(|| {
                if rule.kernel {
                    let text = message.map_or("", |m| m.as_str()).to_ascii_lowercase();
                    if text.contains("kernel panic") {
                        LevelMask::F
                    } else if text.starts_with("oops:") || text.starts_with("bug:") {
                        LevelMask::E
                    } else {
                        LevelMask::I
                    }
                } else {
                    LevelMask::V
                }
            });
            let mut tag = get("tag");
            if rule.hilog && rule.auto {
                if let (Some(domain), Some(tag_match)) = (c.name("domain"), c.name("tag")) {
                    if domain.start() <= tag_match.start() {
                        tag.0 = domain.start() as u32;
                    }
                }
            }
            let trimmed = line[tag.0 as usize..tag.1 as usize].trim();
            if !trimmed.is_empty() {
                tag = (
                    (trimmed.as_ptr() as usize - line.as_ptr() as usize) as u32,
                    (trimmed.as_ptr() as usize - line.as_ptr() as usize + trimmed.len()) as u32,
                );
            } else {
                tag.1 = tag.0;
            }
            let spans = [
                get("date"),
                get("time"),
                get("pid"),
                get("tid"),
                get("uid"),
                tag,
                message.map_or((0, 0), |m| (m.start() as u32, m.end() as u32)),
            ];
            let extra = rule.fields.iter().map(|name| get(name)).collect();
            let format = if rule.kernel {
                LogFormat::Kernel
            } else if rule.hilog {
                LogFormat::HiLog
            } else if c.name("tid").is_some() {
                LogFormat::ThreadTime
            } else if c.name("time").is_some() {
                LogFormat::Time
            } else {
                LogFormat::Brief
            };
            let mut entry = LogEntry::new(
                line.into_boxed_str(),
                level,
                spans[0],
                spans[1],
                spans[2],
                spans[3],
                spans[4],
                spans[5],
                spans[6],
            );
            entry.set_fields(rule.fields.clone(), extra);
            return (entry, format);
        }
        let len = line.len() as u32;
        (
            LogEntry::new(
                line.into_boxed_str(),
                LevelMask::V,
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, 0),
                (0, len),
            ),
            LogFormat::Unknown,
        )
    }
}
#[cfg(test)]
pub fn test_parser() -> Parser {
    Parser::compile(
        &BTreeMap::from([(
            "server".into(),
            PlatformConfig {
                columns: vec![
                    "host".into(),
                    "level".into(),
                    "message".into(),
                    "missing".into(),
                ],
                patterns: vec![r"^(?P<host>\S+) (?P<level>\w+) (?P<message>.*)$".into()],
            },
        )]),
        "server",
    )
    .unwrap()
}
fn parse_level(text: &str) -> Option<LevelMask> {
    if let Ok(priority) = text.parse::<u16>() {
        return Some(LevelMask::from_kernel_digit((priority % 8) as u8));
    }
    match text.to_ascii_uppercase().as_str() {
        "V" | "VERBOSE" | "TRACE" => Some(LevelMask::V),
        "D" | "DEBUG" => Some(LevelMask::D),
        "I" | "INFO" | "INFORMATION" => Some(LevelMask::I),
        "W" | "WARN" | "WARNING" => Some(LevelMask::W),
        "E" | "ERROR" => Some(LevelMask::E),
        "F" | "FATAL" | "A" | "ASSERT" | "CRITICAL" => Some(LevelMask::F),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn platform_columns_capture_unicode_and_preserve_raw_and_memory_accounting() {
        let parser = test_parser();
        let text = "主机 ERROR 连接失败";
        let (entry, _) = parser.parse(text.into(), LogFormat::Unknown);
        assert_eq!(entry.field("host"), "主机");
        assert_eq!(entry.field("level"), "ERROR");
        assert_eq!(entry.level, LevelMask::E);
        assert_eq!(entry.message(), "连接失败");
        assert_eq!(entry.field("missing"), "");
        assert_eq!(entry.raw(), text);
        assert!(entry.estimated_bytes() > text.len() as u64 + crate::model::ENTRY_OVERHEAD);
        assert!(
            entry.estimated_bytes()
                <= text.len() as u64 + crate::model::ENTRY_OVERHEAD + parser.extra_bytes()
        );
        assert!(std::mem::size_of::<LogEntry>() as u64 + 16 <= crate::model::ENTRY_OVERHEAD);
        let (unmatched, _) = parser.parse("unmatched".into(), LogFormat::Unknown);
        assert_eq!(unmatched.message(), "unmatched");
        assert_eq!(unmatched.field("host"), "");
    }
    #[test]
    fn platform_rules_respect_array_priority_even_with_a_conflicting_hint() {
        let config = BTreeMap::from([(
            "custom".into(),
            PlatformConfig {
                columns: vec!["tag".into(), "message".into()],
                patterns: vec![
                    r"^(?P<tag>first) (?P<message>.*)$".into(),
                    r"^(?P<message>.*)$".into(),
                ],
            },
        )]);
        let parser = Parser::compile(&config, "custom").unwrap();
        for hint in [LogFormat::Kernel, LogFormat::HiLog, LogFormat::Unknown] {
            let (entry, _) = parser.parse("first hello".into(), hint);
            assert_eq!(entry.tag(), "first");
            assert_eq!(entry.message(), "hello");
        }
        assert_eq!(
            Parser::compile(&config, "absent").err().unwrap(),
            "Unknown log platform: absent"
        );
    }

    #[test]
    fn platform_named_alias_columns_and_edited_kernel_rules_remain_configurable() {
        let config = BTreeMap::from([(
            "kernel".into(),
            PlatformConfig {
                columns: vec!["lv".into(), "msg".into()],
                patterns: vec![r"^(?P<lv>\w+) (?P<msg>.*)$".into()],
            },
        )]);
        let entry = Parser::compile(&config, "kernel")
            .unwrap()
            .parse("ERROR text".into(), LogFormat::Unknown)
            .0;
        assert_eq!(entry.field("lv"), "ERROR");
        assert_eq!(entry.field("msg"), "text");
        assert_eq!(entry.level, LevelMask::E);
        let config = BTreeMap::from([(
            "kernel".into(),
            PlatformConfig {
                columns: vec!["message".into()],
                patterns: vec![r"^(?P<message>.*)$".into()],
            },
        )]);
        assert_ne!(
            Parser::compile(&config, "kernel")
                .unwrap()
                .parse("no kernel prefix".into(), LogFormat::Unknown)
                .1,
            LogFormat::Unknown
        );
    }
    #[test]
    fn platform_validation_names_the_section_pattern_and_column() {
        let mut config = BTreeMap::from([(
            "broken".into(),
            PlatformConfig {
                columns: vec!["host".into()],
                patterns: vec!["(".into()],
            },
        )]);
        assert!(Parser::compile(&config, "broken")
            .err()
            .unwrap()
            .contains("[broken].patterns[1]"));
        config.get_mut("broken").unwrap().patterns = vec![".*".into()];
        for columns in [
            vec!["host", "host"],
            vec!["line"],
            vec!["bookmark"],
            vec!["bad name"],
            vec![],
        ] {
            config.get_mut("broken").unwrap().columns =
                columns.into_iter().map(str::to_owned).collect();
            assert!(Parser::compile(&config, "broken").is_err());
        }
    }
    #[test]
    fn platform_defaults_preserve_existing_parsed_fields() {
        let parser = Parser::compile(&crate::parser::default_platforms(), "").unwrap();
        for text in [
            "01-01 12:34:56.789  1234  5678 I ActivityManager: Start proc",
            "01-01 12:34:56.789  1234  5678 E A06666/MyTag: hello",
            "I/MyTag( 1234): hello",
            "01-01 12:34:56.789 I/MyTag( 1234): hello",
            "[ 01-01 12:34:56.789  1234: 5678 I/MyTag ]",
            "1735689600.123  1234  5678 W MyTag: hello",
            "<3>[ 12.345] failure",
            "[ 12.345] Kernel panic - fatal",
            "<6>hello",
            "plain text",
            "",
        ] {
            let old = crate::parser::parse_line(text.into()).0;
            let new = parser.parse(text.into(), LogFormat::Unknown).0;
            assert_eq!(
                (
                    new.date(),
                    new.time(),
                    new.pid(),
                    new.tid(),
                    new.uid(),
                    new.tag(),
                    new.message(),
                    new.level
                ),
                (
                    old.date(),
                    old.time(),
                    old.pid(),
                    old.tid(),
                    old.uid(),
                    old.tag(),
                    old.message(),
                    old.level
                ),
                "{text}"
            );
        }
    }
    #[test]
    fn platform_harmonyos_columns_split_domain_from_tag() {
        let parser = Parser::compile(&crate::parser::default_platforms(), "harmonyos").unwrap();
        let entry = parser
            .parse(
                "12-05 10:30:00.123 1234 5678 I A06666/MyApp: hello".into(),
                LogFormat::Unknown,
            )
            .0;
        assert_eq!(entry.field("domain"), "A06666");
        assert_eq!(entry.tag(), "MyApp");
        let config = BTreeMap::from([(
            "harmonyos".into(),
            PlatformConfig {
                columns: vec!["domain".into()],
                patterns: vec![r"^prefix (?P<domain>.*)$".into()],
            },
        )]);
        let entry = Parser::compile(&config, "")
            .unwrap()
            .parse("prefix domain".into(), LogFormat::Unknown)
            .0;
        assert_eq!(entry.field("domain"), "domain");
        assert_eq!(entry.tag(), "");
    }
}
