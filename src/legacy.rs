use crate::config::{default_platforms, default_transports, Config, DeviceConfig};
use std::collections::BTreeMap;

/// Migrate legacy binary overrides before current transport defaults are filled.
/// An explicit transport table always wins over the old device path fields.
pub(crate) fn migrate_transport_paths(cfg: &mut Config) {
    let mut defaults = default_transports();
    for (name, path) in [
        ("adb", cfg.device.adb_path.take()),
        ("hdc", cfg.device.hdc_path.take()),
    ] {
        let Some(path) = path else {
            continue;
        };
        if cfg.transports.contains_key(name) {
            continue;
        }
        if let Some(mut transport) = defaults.remove(name) {
            transport.bin = path;
            cfg.transports.insert(name.to_owned(), transport);
        }
    }
}

/// Migrate legacy per-backend command lists into platform-owned commands.
/// Platform lookup is driven by the bundled transport key, not builtin platform names.
pub(crate) fn migrate_commands(cfg: &mut Config) {
    let defaults = default_platforms();
    for (name, bundled) in &defaults {
        let legacy = legacy_commands(&cfg.device, &bundled.transport);
        if legacy.is_empty() {
            continue;
        }
        let Some(platform) = cfg.platforms.get_mut(name) else {
            continue;
        };
        let Some(template) = bundled.commands.first() else {
            continue;
        };

        for old in legacy {
            let cmd = migrate_legacy_command(old);
            if platform.commands.iter().any(|command| command.cmd == cmd) {
                continue;
            }
            let mut command = template.clone();
            command.cmd = cmd;
            platform.commands.push(command);
        }

        // Old lists could place the broad kernel command before the regular logs.
        // Restore the order declared by the bundled defaults without naming that command.
        let order: BTreeMap<&str, usize> = bundled
            .commands
            .iter()
            .enumerate()
            .map(|(index, command)| (command.cmd.as_str(), index))
            .collect();
        platform.commands.sort_by_key(|command| {
            order
                .get(command.cmd.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
    }
    cfg.device.selected_cmd = migrate_legacy_command(&cfg.device.selected_cmd);
}

fn legacy_commands<'a>(device: &'a DeviceConfig, transport: &str) -> &'a [String] {
    match transport {
        "adb" => &device.adb_commands,
        "hdc" => &device.hdc_commands,
        _ => &[],
    }
}

fn migrate_legacy_command(command: &str) -> String {
    if let Some(replacement) = legacy_hdc_preset(command) {
        format!("shell {replacement}")
    } else if command == "hilog" || command.starts_with("hilog ") {
        format!("shell {command}")
    } else {
        command.to_owned()
    }
}

pub(crate) fn legacy_hdc_preset(cmd: &str) -> Option<&'static str> {
    match cmd {
        "hilog -v threadtime -r" => Some("hilog"),
        "hilog -v time -r" => Some("hilog -v time"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{default_platforms, ensure_platforms};

    #[test]
    fn legacy_transport_paths_seed_defaults_without_overriding_explicit_entries() {
        let mut cfg = Config::default();
        cfg.device.adb_path = Some("/legacy/adb".into());
        cfg.device.hdc_path = Some("/legacy/hdc".into());
        let mut explicit = default_transports().remove("hdc").unwrap();
        explicit.bin = "/current/hdc".into();
        cfg.transports.insert("hdc".into(), explicit);

        migrate_transport_paths(&mut cfg);

        assert_eq!(cfg.transports["adb"].bin, "/legacy/adb");
        assert_eq!(cfg.transports["hdc"].bin, "/current/hdc");
        assert!(cfg.device.adb_path.is_none());
        assert!(cfg.device.hdc_path.is_none());
        let encoded = toml::to_string_pretty(&cfg).unwrap();
        assert!(!encoded.contains("adb_path"));
        assert!(!encoded.contains("hdc_path"));
    }

    #[test]
    fn legacy_command_lists_merge_without_duplicates() {
        let mut cfg = Config::default();
        cfg.device.adb_commands = vec!["logcat -b crash".into(), "logcat -b crash".into()];

        ensure_platforms(&mut cfg);
        migrate_commands(&mut cfg);

        let platform = &cfg.platforms["android"];
        assert_eq!(
            platform
                .commands
                .iter()
                .filter(|command| command.cmd == "logcat -b crash")
                .count(),
            1
        );
        let migrated = platform.command("logcat -b crash").unwrap();
        let bundled = &default_platforms()["android"].commands[0];
        assert_eq!(migrated.columns, bundled.columns);
        assert_eq!(migrated.patterns, bundled.patterns);

        let before = platform.commands.clone();
        migrate_commands(&mut cfg);
        assert_eq!(cfg.platforms["android"].commands, before);
    }

    #[test]
    fn legacy_hdc_presets_are_normalized_and_deduplicated() {
        let mut cfg = Config::default();
        cfg.device.hdc_commands = vec!["hilog -v threadtime -r".into(), "hilog -v time -r".into()];
        cfg.device.selected_cmd = "hilog -v time -r".into();

        ensure_platforms(&mut cfg);
        migrate_commands(&mut cfg);

        let commands: Vec<&str> = cfg.platforms["harmonyos"]
            .commands
            .iter()
            .map(|command| command.cmd.as_str())
            .collect();
        assert!(!commands.iter().any(|command| command.contains("-r")));
        assert!(!commands
            .iter()
            .any(|command| command.contains("threadtime")));
        assert_eq!(cfg.device.selected_cmd, "shell hilog -v time");
        assert_eq!(
            commands
                .iter()
                .filter(|command| **command == "shell hilog")
                .count(),
            1
        );
        assert_eq!(
            commands
                .iter()
                .filter(|command| **command == "shell hilog -v time")
                .count(),
            1
        );

        let before = cfg.platforms["harmonyos"].commands.clone();
        migrate_commands(&mut cfg);
        assert_eq!(cfg.platforms["harmonyos"].commands, before);
    }

    #[test]
    fn legacy_command_order_comes_from_bundled_defaults() {
        let mut cfg = Config::default();
        cfg.device.adb_commands =
            vec!["shell cat /proc/kmsg".into(), "logcat -v threadtime".into()];

        ensure_platforms(&mut cfg);
        migrate_commands(&mut cfg);

        assert_eq!(
            cfg.platforms["android"]
                .commands
                .last()
                .map(|command| command.cmd.as_str()),
            Some("shell cat /proc/kmsg")
        );
    }

    #[test]
    fn new_platform_order_is_not_treated_as_legacy_migration() {
        let mut cfg = Config::default();
        let mut android = default_platforms().remove("android").unwrap();
        android.commands.reverse();
        cfg.platforms.insert("android".into(), android);

        ensure_platforms(&mut cfg);
        let before = cfg.platforms["android"].commands.clone();
        migrate_commands(&mut cfg);

        assert_eq!(cfg.platforms["android"].commands, before);
        assert_eq!(
            cfg.platforms["android"].commands[0].cmd,
            "shell cat /proc/kmsg"
        );
    }

    #[test]
    fn default_device_does_not_synthesize_legacy_command_lists() {
        let device = DeviceConfig::default();
        assert!(device.adb_commands.is_empty());
        assert!(device.hdc_commands.is_empty());
    }
}
