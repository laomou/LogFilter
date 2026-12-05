//! Immutable parsing rules shared by ingestion, preview, paging and export.
use crate::model::{LevelMask, LogEntry, LogFormat};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlatformConfig {
    pub name: String,
    pub transport: String,
    #[serde(default)]
    pub commands: Vec<CommandConfig>,
}

impl PlatformConfig {
    pub fn command(&self, cmd: &str) -> Option<&CommandConfig> {
        self.commands.iter().find(|command| command.cmd == cmd)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandConfig {
    pub cmd: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub patterns: Vec<String>,
}

#[derive(Clone, Default)]
pub struct Parser {
    rules: Arc<[Rule]>,
    extra_bytes: u64,
    /// Configuration errors from automatic mode. Those platforms or commands
    /// are skipped so one bad entry cannot disable every other rule.
    errors: Vec<String>,
}
struct Rule {
    regex: Regex,
    fields: Arc<[String]>,
    kernel: bool,
    hilog: bool,
    auto: bool,
}
impl Parser {
    /// Empty platform retains automatic detection across every configured command.
    /// An explicit platform compiles only the selected command, in array order.
    /// A hint never overrides configured priority.
    pub fn compile(
        platforms: &BTreeMap<String, PlatformConfig>,
        selected_platform: &str,
        selected_command: &str,
    ) -> Result<Self, String> {
        let defaults = crate::parser::default_platforms();
        let builtin_kernel = defaults
            .values()
            .flat_map(|platform| platform.commands.iter())
            .find(|command| command.cmd.contains("/kmsg"))
            .and_then(|command| command.patterns.first())
            .cloned()
            .unwrap_or_default();
        let mut rules = Vec::new();
        let mut extra_bytes = 0;
        let mut errors = Vec::new();
        if selected_platform.is_empty() {
            // Specific HiLog before the broader Android threadtime pattern.
            let names: Vec<&str> = ["harmonyos", "android"]
                .into_iter()
                .filter(|name| platforms.contains_key(*name))
                .chain(
                    platforms
                        .keys()
                        .map(String::as_str)
                        .filter(|name| !["harmonyos", "android"].contains(name)),
                )
                .collect();
            for name in names {
                let platform = &platforms[name];
                if platform.commands.is_empty() {
                    errors.push(format!("[platform.{name}]: commands must not be empty"));
                    continue;
                }
                for command in &platform.commands {
                    // compile_command appends one rule per pattern. Restore the
                    // checkpoints on failure so a malformed later pattern does
                    // not leave half a command's rules in automatic mode.
                    let rule_start = rules.len();
                    let extra_start = extra_bytes;
                    if let Err(error) = compile_command(
                        name,
                        command,
                        true,
                        &builtin_kernel,
                        &mut rules,
                        &mut extra_bytes,
                    ) {
                        rules.truncate(rule_start);
                        extra_bytes = extra_start;
                        errors.push(error);
                    }
                }
            }
            if rules.is_empty() && !errors.is_empty() {
                return Err(errors.join("\n"));
            }
        } else {
            let platform = platforms
                .get(selected_platform)
                .ok_or_else(|| format!("Unknown log platform: {selected_platform}"))?;
            let command = platform.command(selected_command).ok_or_else(|| {
                format!("Unknown command {selected_command:?} for log platform {selected_platform}")
            })?;
            compile_command(
                selected_platform,
                command,
                false,
                &builtin_kernel,
                &mut rules,
                &mut extra_bytes,
            )?;
        }
        Ok(Self {
            rules: rules.into(),
            extra_bytes,
            errors,
        })
    }
    /// Configuration errors skipped while compiling automatic mode. Explicit
    /// platform/command selection reports errors through the Err return.
    pub fn errors(&self) -> &[String] {
        &self.errors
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

#[allow(clippy::too_many_arguments)]
fn compile_command(
    name: &str,
    command: &CommandConfig,
    auto: bool,
    builtin_kernel: &str,
    rules: &mut Vec<Rule>,
    extra_bytes: &mut u64,
) -> Result<(), String> {
    let context = format!("platform.{name}.commands({:?})", command.cmd);
    if command.cmd.trim().is_empty() {
        return Err(format!("[{context}]: cmd must not be empty"));
    }
    if command.columns.is_empty() || command.patterns.is_empty() {
        return Err(format!(
            "[{context}]: columns and patterns must not be empty"
        ));
    }
    let mut seen = HashSet::new();
    for column in &command.columns {
        if column.is_empty()
            || !column
                .chars()
                .enumerate()
                .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
            || !seen.insert(column)
        {
            return Err(format!(
                "[{context}]: invalid or duplicate column {column:?}"
            ));
        }
        if ["line", "bookmark"].contains(&column.as_str()) {
            return Err(format!("[{context}]: {column} is reserved for the viewer"));
        }
    }
    for (index, pattern) in command.patterns.iter().enumerate() {
        let regex = Regex::new(pattern)
            .map_err(|error| format!("[{context}].patterns[{}]: {error}", index + 1))?;
        // Store only nonstandard fields; their names are shared by all rows.
        let fields: Arc<[String]> = regex
            .capture_names()
            .flatten()
            .filter(|field| {
                !["date", "time", "pid", "tid", "uid", "tag", "message"].contains(field)
            })
            .map(str::to_owned)
            .collect();
        if !fields.is_empty() {
            *extra_bytes = (*extra_bytes).max(64 + fields.len() as u64 * 8);
        }
        let hilog = auto && regex.capture_names().flatten().any(|name| name == "domain");
        rules.push(Rule {
            regex,
            fields,
            kernel: pattern == builtin_kernel,
            hilog,
            auto,
        });
    }
    Ok(())
}

#[cfg(test)]
pub fn test_parser() -> Parser {
    Parser::compile(
        &BTreeMap::from([(
            "server".into(),
            PlatformConfig {
                name: "Server".into(),
                transport: "adb".into(),
                commands: vec![CommandConfig {
                    cmd: "server-log".into(),
                    columns: vec![
                        "host".into(),
                        "level".into(),
                        "message".into(),
                        "missing".into(),
                    ],
                    patterns: vec![r"^(?P<host>\S+) (?P<level>\w+) (?P<message>.*)$".into()],
                }],
            },
        )]),
        "server",
        "server-log",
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
    fn platform(commands: Vec<CommandConfig>) -> PlatformConfig {
        PlatformConfig {
            name: "Test".into(),
            transport: "adb".into(),
            commands,
        }
    }
    fn command(cmd: &str, columns: &[&str], patterns: &[&str]) -> CommandConfig {
        CommandConfig {
            cmd: cmd.into(),
            columns: columns.iter().map(|value| (*value).into()).collect(),
            patterns: patterns.iter().map(|value| (*value).into()).collect(),
        }
    }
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
            platform(vec![command(
                "custom-log",
                &["tag", "message"],
                &[r"^(?P<tag>first) (?P<message>.*)$", r"^(?P<message>.*)$"],
            )]),
        )]);
        let parser = Parser::compile(&config, "custom", "custom-log").unwrap();
        for hint in [LogFormat::Kernel, LogFormat::HiLog, LogFormat::Unknown] {
            let (entry, _) = parser.parse("first hello".into(), hint);
            assert_eq!(entry.tag(), "first");
            assert_eq!(entry.message(), "hello");
        }
        assert_eq!(
            Parser::compile(&config, "absent", "custom-log")
                .err()
                .unwrap(),
            "Unknown log platform: absent"
        );
        assert!(Parser::compile(&config, "custom", "absent")
            .err()
            .unwrap()
            .contains("Unknown command"));
    }
    #[test]
    fn commands_on_one_platform_keep_columns_and_patterns_independent() {
        let config = BTreeMap::from([(
            "android".into(),
            platform(vec![
                command(
                    "logcat -v threadtime",
                    &["pid", "message"],
                    &[r"^(?P<pid>\d+) (?P<message>threadtime.*)$"],
                ),
                command(
                    "logcat -v brief",
                    &["tag", "message"],
                    &[r"^(?P<tag>\S+) (?P<message>brief.*)$"],
                ),
            ]),
        )]);
        let threadtime = Parser::compile(&config, "android", "logcat -v threadtime").unwrap();
        let brief = Parser::compile(&config, "android", "logcat -v brief").unwrap();
        let (entry, _) = threadtime.parse("42 threadtime hello".into(), LogFormat::Unknown);
        assert_eq!(entry.pid(), "42");
        assert_eq!(entry.message(), "threadtime hello");
        assert_eq!(entry.tag(), "");
        let (entry, _) = brief.parse("MyTag brief hello".into(), LogFormat::Unknown);
        assert_eq!(entry.tag(), "MyTag");
        assert_eq!(entry.message(), "brief hello");
        assert_eq!(entry.pid(), "");
        assert!(
            threadtime
                .parse("MyTag brief hello".into(), LogFormat::Unknown)
                .1
                == LogFormat::Unknown
        );
        assert!(
            brief
                .parse("42 threadtime hello".into(), LogFormat::Unknown)
                .1
                == LogFormat::Unknown
        );
    }
    #[test]
    fn platform_named_alias_columns_and_edited_kernel_rules_remain_configurable() {
        let config = BTreeMap::from([(
            "kernel".into(),
            platform(vec![command(
                "shell cat /proc/kmsg",
                &["lv", "msg"],
                &[r"^(?P<lv>\w+) (?P<msg>.*)$"],
            )]),
        )]);
        let entry = Parser::compile(&config, "kernel", "shell cat /proc/kmsg")
            .unwrap()
            .parse("ERROR text".into(), LogFormat::Unknown)
            .0;
        assert_eq!(entry.field("lv"), "ERROR");
        assert_eq!(entry.field("level"), "ERROR");
        assert_eq!(entry.field("msg"), "text");
        assert_eq!(entry.level, LevelMask::E);
        let config = BTreeMap::from([(
            "kernel".into(),
            platform(vec![command(
                "shell cat /proc/kmsg",
                &["message"],
                &[r"^(?P<message>.*)$"],
            )]),
        )]);
        assert_ne!(
            Parser::compile(&config, "kernel", "shell cat /proc/kmsg")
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
            platform(vec![command("broken-log", &["host"], &["("])]),
        )]);
        assert!(Parser::compile(&config, "broken", "broken-log")
            .err()
            .unwrap()
            .contains("[platform.broken.commands(\"broken-log\")].patterns[1]"));
        config.get_mut("broken").unwrap().commands[0].patterns = vec![".*".into()];
        for columns in [
            vec!["host", "host"],
            vec!["line"],
            vec!["bookmark"],
            vec!["bad name"],
            vec![],
        ] {
            config.get_mut("broken").unwrap().commands[0].columns =
                columns.into_iter().map(str::to_owned).collect();
            assert!(Parser::compile(&config, "broken", "broken-log").is_err());
        }
    }
    #[test]
    fn automatic_mode_skips_broken_platforms_and_keeps_valid_rules() {
        let config = BTreeMap::from([
            (
                "android".to_owned(),
                platform(vec![command(
                    "good-log",
                    &["message"],
                    &[r"^(?P<message>.*)$"],
                )]),
            ),
            (
                "broken".to_owned(),
                platform(vec![command("bad-log", &["message"], &["("])]),
            ),
            ("empty".to_owned(), platform(vec![])),
        ]);
        let parser = Parser::compile(&config, "", "").unwrap();
        assert!(parser
            .errors()
            .iter()
            .any(|error| error.contains("[platform.broken")));
        assert!(parser
            .errors()
            .iter()
            .any(|error| error.contains("[platform.empty")));
        let entry = parser.parse("still parsed".into(), LogFormat::Unknown).0;
        assert_eq!(entry.message(), "still parsed");
        assert!(Parser::compile(&config, "broken", "bad-log").is_err());
    }

    #[test]
    fn platform_defaults_preserve_existing_parsed_fields() {
        let parser = Parser::compile(&crate::parser::default_platforms(), "", "").unwrap();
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
        let parser = Parser::compile(
            &crate::parser::default_platforms(),
            "harmonyos",
            "shell hilog",
        )
        .unwrap();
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
                transport: "hdc".into(),
                commands: vec![command("hilog", &["domain"], &[r"^prefix (?P<domain>.*)$"])],
                ..PlatformConfig::default()
            },
        )]);
        let entry = Parser::compile(&config, "", "")
            .unwrap()
            .parse("prefix domain".into(), LogFormat::Unknown)
            .0;
        assert_eq!(entry.field("domain"), "domain");
        assert_eq!(entry.tag(), "");
    }
}
