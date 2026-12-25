//! How much of the machine's memory the in-memory log may occupy.
//!
//! Local-file loading stops adding rows at its budget. Live device recording
//! writes directly to disk; its smaller preview cache evicts old rows without
//! affecting the raw recording. These are estimates of model memory, not RSS.

/// Divisor applied to the machine's available memory.
///
/// Half leaves room for the OS, other applications and the app's own non-model
/// allocations (UI, filter bitmap, export buffers) while still letting a big
/// machine capture far more than a small one.
const BUDGET_DIVISOR: u64 = 2;

/// Floor, so a machine (or container) that reports very little still gets a
/// usable window.
///
/// Deliberately small: with cgroup limits taken into account (see
/// [`platform_available`]) a container may legitimately report only a few
/// hundred MiB, and a floor larger than half of that would plan to hold more
/// memory than the container is allowed to use.
const MIN_BUDGET: u64 = 64 * 1024 * 1024;

/// Ceiling. Without one, a huge host would let the log grow until the machine
/// starts swapping — exactly the stall this budget exists to avoid.
const MAX_BUDGET: u64 = 32 * 1024 * 1024 * 1024;

/// Used when the platform cannot report memory.
const FALLBACK_BUDGET: u64 = 2 * 1024 * 1024 * 1024;

/// Bytes of system memory available to new allocations right now, if the platform
/// can tell us.
///
/// On Linux this is the smallest of what the host reports as available, the
/// host's total memory, and the headroom left inside a cgroup limit. Reading
/// only `/proc/meminfo` was wrong inside Docker/k8s/containers: `MemAvailable`
/// describes the *host*, so a 512 MiB container on a 64 GiB machine planned a
/// multi-gigabyte log and was OOM-killed instead of self-limiting.
#[cfg(target_os = "linux")]
fn platform_available() -> Option<u64> {
    combine_limits(
        meminfo_kib("MemAvailable"),
        meminfo_kib("MemTotal"),
        cgroup_available(),
    )
}

/// Smallest of the candidate limits; `None` only when no source reported one.
fn combine_limits(
    mem_available: Option<u64>,
    mem_total: Option<u64>,
    cgroup_available: Option<u64>,
) -> Option<u64> {
    [mem_available, mem_total, cgroup_available]
        .into_iter()
        .flatten()
        .min()
}

/// One `/proc/meminfo` field, in bytes.
#[cfg(target_os = "linux")]
fn meminfo_kib(field: &str) -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    parse_meminfo_kib(&meminfo, field).map(|kib| kib.saturating_mul(1024))
}

/// One `/proc/meminfo` field's value in KiB (the file's unit).
fn parse_meminfo_kib(meminfo: &str, field: &str) -> Option<u64> {
    meminfo.lines().find_map(|line| {
        let rest = line.strip_prefix(field)?.strip_prefix(':')?;
        rest.split_whitespace().next()?.parse().ok()
    })
}

/// Headroom left inside the process's cgroup memory limit, if one applies.
///
/// cgroup v2 exposes the limit and usage as separate files; v1 keeps them under
/// `memory/`. Both spell "unlimited" differently (v2: `max`, v1: a huge
/// page-aligned number), so [`parse_cgroup_value`] normalises that to `None`.
///
/// The mount root is not necessarily the process's cgroup: a container can be
/// placed in a child cgroup below it. Walk from the membership path reported by
/// `/proc/self/cgroup` up to the mount root and use the tightest finite limit.
#[cfg(target_os = "linux")]
fn cgroup_available() -> Option<u64> {
    let membership = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    cgroup_available_from(&membership, &mountinfo, |path| {
        std::fs::read_to_string(path).ok()
    })
}

#[cfg(target_os = "linux")]
fn cgroup_available_from(
    proc_cgroup: &str,
    mountinfo: &str,
    mut read: impl FnMut(&std::path::Path) -> Option<String>,
) -> Option<u64> {
    use std::path::{Component, Path, PathBuf};

    let mut available: Option<u64> = None;
    for line in mountinfo.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let Some(separator) = fields.iter().position(|field| *field == "-") else {
            continue;
        };
        if separator < 6 {
            continue;
        }
        let root = decode_mount_field(fields[3]);
        let mount_point = PathBuf::from(decode_mount_field(fields[4]));
        let fs_type = fields.get(separator + 1).copied().unwrap_or_default();
        let super_options = fields
            .get(separator + 3)
            .map(|field| decode_mount_field(field))
            .unwrap_or_default();

        let (membership, limit_name, usage_name) = if fs_type == "cgroup2" {
            let Some(path) = cgroup_membership(proc_cgroup, true) else {
                continue;
            };
            (path, "memory.max", "memory.current")
        } else if fs_type == "cgroup" && super_options.split(',').any(|option| option == "memory") {
            let Some(path) = cgroup_membership(proc_cgroup, false) else {
                continue;
            };
            (path, "memory.limit_in_bytes", "memory.usage_in_bytes")
        } else {
            continue;
        };
        let relative = match path_relative_to_root(membership, &root) {
            Some(relative) => relative,
            // An inherited mount can be rooted above the cgroup namespace root.
            // Its mount point is still an ancestor of the process, so keep the
            // limits readable there instead of discarding the whole mount.
            None if mount_root_is_namespace_ancestor(&root) => "",
            None => continue,
        };
        let relative = Path::new(relative);
        if relative
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            continue;
        }

        let mut current = mount_point.join(relative);
        while current.starts_with(&mount_point) {
            if let Some(limit_text) = read(&current.join(limit_name)) {
                if let Some(limit) = parse_cgroup_value(&limit_text) {
                    let usage = read(&current.join(usage_name))
                        .and_then(|text| parse_cgroup_value(&text))
                        .unwrap_or(0);
                    let headroom = limit.saturating_sub(usage);
                    available = Some(available.map_or(headroom, |best| best.min(headroom)));
                }
            }
            if current == mount_point || !current.pop() {
                break;
            }
        }
    }
    available
}

#[cfg(target_os = "linux")]
fn cgroup_membership(proc_cgroup: &str, v2: bool) -> Option<&str> {
    proc_cgroup.lines().find_map(|line| {
        let mut fields = line.splitn(3, ':');
        let hierarchy = fields.next()?;
        let controllers = fields.next()?;
        let path = fields.next()?;
        let matches = if v2 {
            hierarchy == "0" && controllers.is_empty()
        } else {
            hierarchy != "0" && controllers.split(',').any(|name| name == "memory")
        };
        matches.then_some(path)
    })
}

#[cfg(target_os = "linux")]
fn path_relative_to_root<'a>(membership: &'a str, root: &str) -> Option<&'a str> {
    let root = root.trim_end_matches('/');
    if root.is_empty() {
        return Some(membership.trim_start_matches('/'));
    }
    let rest = membership.strip_prefix(root)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

/// Whether an inherited cgroup mount is rooted above the cgroup namespace root.
///
/// Cgroup namespaces report such roots as `/..` (or deeper). The mount point is
/// then an ancestor of the process even though a namespace-relative membership
/// path cannot be stripped of the root prefix.
#[cfg(target_os = "linux")]
fn mount_root_is_namespace_ancestor(root: &str) -> bool {
    let root = root.trim_matches('/');
    !root.is_empty() && root.split('/').all(|component| component == "..")
}

#[cfg(target_os = "linux")]
fn decode_mount_field(field: &str) -> String {
    let mut decoded = String::with_capacity(field.len());
    let mut chars = field.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }
        let escape: String = chars.by_ref().take(3).collect();
        match u8::from_str_radix(&escape, 8) {
            Ok(byte) => decoded.push(byte as char),
            Err(_) => {
                decoded.push('\\');
                decoded.push_str(&escape);
            }
        }
    }
    decoded
}

/// A cgroup memory value in bytes; `None` means "no limit".
#[cfg(target_os = "linux")]
fn parse_cgroup_value(text: &str) -> Option<u64> {
    let text = text.trim();
    if text == "max" {
        return None;
    }
    let value: u64 = text.parse().ok()?;
    // cgroup v1 reports "unlimited" as a huge page-aligned count; treat anything
    // that large as no limit rather than as a real cap.
    (value < (1 << 62)).then_some(value)
}

#[cfg(windows)]
fn platform_available() -> Option<u64> {
    use std::mem::MaybeUninit;
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    let mut status = MaybeUninit::<MEMORYSTATUSEX>::zeroed();
    // SAFETY: `status` is valid writable storage for a `MEMORYSTATUSEX`, and
    // `dwLength` is set to its size as the API requires before the call.
    unsafe {
        let ptr = status.as_mut_ptr();
        (*ptr).dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(ptr) != 0 {
            Some((*ptr).ullAvailPhys)
        } else {
            None
        }
    }
}

/// Combine macOS VM page counts (free + inactive) with the system page size.
#[cfg(any(target_os = "macos", test))]
fn macos_available_from_pages(free_pages: u32, inactive_pages: u32, page_size: u64) -> Option<u64> {
    if page_size == 0 {
        return None;
    }
    let pages = u64::from(free_pages).saturating_add(u64::from(inactive_pages));
    let bytes = pages.saturating_mul(page_size);
    (bytes > 0).then_some(bytes)
}

#[cfg(target_os = "macos")]
fn platform_available() -> Option<u64> {
    use std::mem::MaybeUninit;

    // SAFETY: `sysconf(_SC_PAGESIZE)` has no pointer arguments and is thread-safe.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page_size > 0 {
        let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: `stats` is valid writable storage for `HOST_VM_INFO64_COUNT`
        // `integer_t` elements, and `count` carries its capacity.
        let kr = unsafe {
            #[allow(deprecated)]
            let host = libc::mach_host_self();
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                stats.as_mut_ptr().cast::<libc::integer_t>(),
                &mut count,
            )
        };
        if kr == libc::KERN_SUCCESS {
            // SAFETY: `host_statistics64` succeeded and populated `stats`.
            let stats = unsafe { stats.assume_init() };
            if let Some(avail) =
                macos_available_from_pages(stats.free_count, stats.inactive_count, page_size as u64)
            {
                return Some(avail);
            }
        }
    }

    // Fallback to physical memory size via `sysctl([CTL_HW, HW_MEMSIZE])` if
    // VM statistics are unavailable.
    let mut mib = [libc::CTL_HW, libc::HW_MEMSIZE];
    let mut memsize: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: `mib` has length 2 and `memsize` is valid writable storage of `len` bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::from_mut(&mut memsize).cast::<libc::c_void>(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == std::mem::size_of::<u64>() && memsize > 0).then_some(memsize)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn platform_available() -> Option<u64> {
    // No portable way to ask; `budget_from` falls back to a fixed default.
    None
}

/// Resident budget for the in-memory log, clamped so it is always usable and never
/// so large that the machine swaps before we stop.
fn budget_from(available: Option<u64>) -> u64 {
    match available {
        Some(available) => (available / BUDGET_DIVISOR).clamp(MIN_BUDGET, MAX_BUDGET),
        None => FALLBACK_BUDGET,
    }
}

/// Resident budget for the in-memory log on this machine, sampled once at startup.
pub fn log_budget() -> u64 {
    budget_from(platform_available())
}

/// Preview is a cache: roughly 10% of initially available memory, capped at
/// 2 GiB by default. Configuration can override it, still within the log budget.
pub fn preview_budget(configured_mib: u64, log_budget: u64) -> u64 {
    let requested = if configured_mib == 0 {
        (log_budget / 5).clamp(32 * 1024 * 1024, 2 * 1024 * 1024 * 1024)
    } else {
        configured_mib.saturating_mul(1024 * 1024)
    };
    requested.clamp(4 * 1024 * 1024, log_budget.max(4 * 1024 * 1024))
}

/// Parsed rows for one large-file page may use more RAM on larger machines,
/// while still leaving half of the overall log budget for the UI and indexes.
pub fn paged_file_budget(log_budget: u64) -> u64 {
    (log_budget / 2).clamp(32 * 1024 * 1024, 8 * 1024 * 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn budget_is_half_of_available_inside_the_clamp() {
        assert_eq!(budget_from(Some(16 * GIB)), 8 * GIB);
        assert_eq!(budget_from(Some(4 * GIB)), 2 * GIB);
    }

    #[test]
    fn budget_is_clamped_at_both_ends() {
        // A tiny machine or a constrained container still gets a usable window.
        assert_eq!(budget_from(Some(64 * 1024 * 1024)), MIN_BUDGET);
        // A huge host must not be allowed to grow until the machine swaps.
        assert_eq!(budget_from(Some(1024 * GIB)), MAX_BUDGET);
    }

    #[test]
    fn budget_falls_back_when_the_platform_cannot_report_memory() {
        assert_eq!(budget_from(None), FALLBACK_BUDGET);
    }

    #[test]
    fn paged_file_budget_scales_and_is_clamped() {
        assert_eq!(paged_file_budget(2 * GIB), GIB);
        assert_eq!(paged_file_budget(128 * 1024 * 1024), 64 * 1024 * 1024);
        assert_eq!(paged_file_budget(64 * GIB), 8 * GIB);
    }

    #[test]
    fn meminfo_fields_are_parsed_in_kib() {
        let meminfo = "MemTotal:       16316384 kB\nMemFree:         1234567 kB\nMemAvailable:    9876543 kB\n";
        assert_eq!(parse_meminfo_kib(meminfo, "MemAvailable"), Some(9_876_543));
        assert_eq!(parse_meminfo_kib(meminfo, "MemTotal"), Some(16_316_384));
        assert_eq!(parse_meminfo_kib(meminfo, "Missing"), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_values_normalise_unlimited() {
        assert_eq!(parse_cgroup_value("max\n"), None, "cgroup v2 unlimited");
        assert_eq!(
            parse_cgroup_value("9223372036854771712\n"),
            None,
            "cgroup v1 unlimited sentinel"
        );
        assert_eq!(parse_cgroup_value("536870912\n"), Some(536_870_912));
        assert_eq!(parse_cgroup_value("garbage"), None);
    }

    #[test]
    fn the_tightest_limit_wins() {
        const MIB: u64 = 1024 * 1024;
        // A container below its host: the cgroup headroom is what matters.
        assert_eq!(
            combine_limits(Some(60_000 * MIB), Some(64_000 * MIB), Some(300 * MIB)),
            Some(300 * MIB)
        );
        // No cgroup limit: host availability, capped by host total.
        assert_eq!(
            combine_limits(Some(1_000 * MIB), Some(800 * MIB), None),
            Some(800 * MIB)
        );
        // Nothing reported → fall back to the fixed default.
        assert_eq!(combine_limits(None, None, None), None);
    }

    #[test]
    fn a_tiny_cgroup_still_gets_a_usable_but_small_budget() {
        // A container with 400 MiB of headroom gets half of it. The old 256 MiB
        // floor would have planned to hold 256 MiB — most of the container.
        assert_eq!(budget_from(Some(400 * 1024 * 1024)), 200 * 1024 * 1024);
        // With even less headroom the floor still guarantees a usable window; at
        // 64 MiB it stays small relative to any real machine or container.
        assert_eq!(budget_from(Some(100 * 1024 * 1024)), MIN_BUDGET);
    }

    #[test]
    fn macos_available_combines_free_and_inactive_pages() {
        assert_eq!(
            macos_available_from_pages(1_000, 3_000, 16_384),
            Some(4_000 * 16_384)
        );
        assert_eq!(macos_available_from_pages(0, 0, 16_384), None);
        assert_eq!(macos_available_from_pages(1_000, 1_000, 0), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_uses_the_process_cgroup_not_just_the_mount_root() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory.max"),
            (4 * GIB).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory.current"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.max"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.current"),
            (256 * 1024 * 1024).to_string(),
        );
        let mountinfo = "37 28 0:31 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        let membership = "0::/system.slice/demo.scope\n";

        let available =
            cgroup_available_from(membership, mountinfo, |path| files.get(path).cloned());

        assert_eq!(available, Some(768 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_uses_the_tightest_ancestor_limit() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory.max"),
            (8 * GIB).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory.current"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/memory.max"),
            (2 * GIB).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/memory.current"),
            (1536 * 1024 * 1024).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.max"),
            (4 * GIB).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.current"),
            (256 * 1024 * 1024).to_string(),
        );
        let mountinfo = "37 28 0:31 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        let membership = "0::/system.slice/demo.scope\n";

        let available =
            cgroup_available_from(membership, mountinfo, |path| files.get(path).cloned());

        assert_eq!(available, Some(512 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_maps_the_process_path_relative_to_the_mount_root() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            (2 * GIB).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/worker/memory.limit_in_bytes"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/worker/memory.usage_in_bytes"),
            (900 * 1024 * 1024).to_string(),
        );
        let mountinfo =
            "31 22 0:27 /docker/abc /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n";
        let membership = "5:memory:/docker/abc/worker\n";

        let available =
            cgroup_available_from(membership, mountinfo, |path| files.get(path).cloned());

        assert_eq!(available, Some(124 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cgroup_headroom_keeps_limits_from_a_namespace_ancestor_mount() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut files = HashMap::new();
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/memory.limit_in_bytes"),
            (512 * 1024 * 1024).to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/memory/memory.usage_in_bytes"),
            (256 * 1024 * 1024).to_string(),
        );
        // The process is at the cgroup namespace root, while the inherited mount is
        // rooted at its parent subtree. The mount point still exposes an applicable
        // ancestor limit even though the membership path cannot be prefixed by `/..`.
        let mountinfo = "31 22 0:27 /.. /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n";
        let membership = "5:memory:/\n";

        let available =
            cgroup_available_from(membership, mountinfo, |path| files.get(path).cloned());

        assert_eq!(available, Some(256 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unlimited_ancestors_do_not_hide_a_finite_process_limit() {
        use std::collections::HashMap;
        use std::path::PathBuf;

        let mut files = HashMap::new();
        files.insert(PathBuf::from("/sys/fs/cgroup/memory.max"), "max".into());
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/memory.max"),
            "max".into(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.max"),
            GIB.to_string(),
        );
        files.insert(
            PathBuf::from("/sys/fs/cgroup/system.slice/demo.scope/memory.current"),
            (256 * 1024 * 1024).to_string(),
        );
        let mountinfo = "37 28 0:31 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        let membership = "0::/system.slice/demo.scope\n";

        let available =
            cgroup_available_from(membership, mountinfo, |path| files.get(path).cloned());

        assert_eq!(available, Some(768 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_reports_available_memory() {
        let available = platform_available().expect("MemAvailable should be readable here");
        assert!(available > 0);
        assert!(log_budget() >= MIN_BUDGET);
    }
}
