use crate::lock::MutexExt;
use crate::model::LogFormat;
use crate::recording;
use anyhow::{anyhow, Result};
use crossbeam_channel::{Receiver, Sender};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::io::Read;
#[cfg(test)]
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// Legacy preset names used to migrate old configs and build default transports.
/// Runtime execution always uses TransportConfig.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Transport {
    #[default]
    Adb,
    Hdc,
}

impl Transport {
    #[cfg(test)]
    pub fn binary(self) -> &'static str {
        match self {
            Transport::Adb => "adb",
            Transport::Hdc => "hdc",
        }
    }
    #[cfg(test)]
    pub fn list_args(self) -> &'static [&'static str] {
        match self {
            Transport::Adb => &["devices"],
            Transport::Hdc => &["list", "targets"],
        }
    }
    #[cfg(test)]
    pub fn device_flag(self) -> &'static str {
        match self {
            Transport::Adb => "-s",
            Transport::Hdc => "-t",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ListFormat {
    /// SERIAL<TAB>state tables, including adb's header and state labels.
    #[default]
    Table,
    /// One device id per line.
    Lines,
}

/// Everything needed to enumerate devices and execute a command. New connectors
/// are data: no platform name or binary is special-cased by the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportConfig {
    pub bin: String,
    /// Fixed arguments inserted before the device selector.
    #[serde(default)]
    pub args: Vec<String>,
    pub list_args: Vec<String>,
    pub device_flag: String,
    pub list_format: ListFormat,
    /// Protocol errors printed on stdout with a successful exit status.
    #[serde(default)]
    pub stdout_error_prefixes: Vec<String>,
    /// Non-device markers in list output, such as hdc's [Empty] or adb's
    /// "List of devices" header and daemon notices.
    #[serde(default)]
    pub list_ignore_prefixes: Vec<String>,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Transport::Adb.into()
    }
}

impl From<Transport> for TransportConfig {
    fn from(transport: Transport) -> Self {
        let key = match transport {
            Transport::Adb => "adb",
            Transport::Hdc => "hdc",
        };
        crate::config::default_transports()
            .remove(key)
            .unwrap_or_else(|| panic!("bundled {key} transport must exist"))
    }
}

impl From<&TransportConfig> for TransportConfig {
    fn from(config: &TransportConfig) -> Self {
        config.clone()
    }
}

/// A command shipped in the legacy command dropdown, tagged with its preset
/// transport and format. Kept for config migration and format hints only.
pub struct BuiltinCommand {
    pub cmd: &'static str,
    pub transport: Transport,
    pub format: LogFormat,
}

pub const BUILTIN_COMMANDS: &[BuiltinCommand] = &[
    BuiltinCommand {
        cmd: "logcat -v threadtime",
        transport: Transport::Adb,
        format: LogFormat::ThreadTime,
    },
    BuiltinCommand {
        cmd: "logcat -v time",
        transport: Transport::Adb,
        format: LogFormat::Time,
    },
    BuiltinCommand {
        cmd: "logcat -b radio -v time",
        transport: Transport::Adb,
        format: LogFormat::Time,
    },
    BuiltinCommand {
        cmd: "logcat -b events -v time",
        transport: Transport::Adb,
        format: LogFormat::Time,
    },
    BuiltinCommand {
        cmd: "hilog",
        transport: Transport::Hdc,
        format: LogFormat::HiLog,
    },
    BuiltinCommand {
        cmd: "hilog -v time",
        transport: Transport::Hdc,
        format: LogFormat::HiLog,
    },
    BuiltinCommand {
        cmd: "hilog -D 0x2F00 -v time",
        transport: Transport::Hdc,
        format: LogFormat::HiLog,
    },
    BuiltinCommand {
        cmd: "hilog -D 0x2D00 -v time",
        transport: Transport::Hdc,
        format: LogFormat::HiLog,
    },
    BuiltinCommand {
        cmd: "shell cat /proc/kmsg",
        transport: Transport::Adb,
        format: LogFormat::Kernel,
    },
];

pub fn builtin_command(cmd: &str) -> Option<&'static BuiltinCommand> {
    BUILTIN_COMMANDS.iter().find(|b| b.cmd == cmd)
}

pub fn display_command(cmd: &str) -> Cow<'_, str> {
    match cmd {
        "hilog -D 0x2F00 -v time" | "shell hilog -D 0x2F00 -v time" => {
            Cow::Owned(format!("{cmd} (Security)"))
        }
        "hilog -D 0x2D00 -v time" | "shell hilog -D 0x2D00 -v time" => {
            Cow::Owned(format!("{cmd} (DFX)"))
        }
        _ => Cow::Borrowed(cmd),
    }
}

pub fn default_commands(transport: Transport) -> Vec<String> {
    BUILTIN_COMMANDS
        .iter()
        .filter(|b| b.transport == transport)
        .map(|b| b.cmd.to_string())
        .collect()
}

pub fn legacy_hdc_preset(cmd: &str) -> Option<&'static str> {
    match cmd {
        "hilog -v threadtime -r" => Some("hilog"),
        "hilog -v time -r" => Some("hilog -v time"),
        _ => None,
    }
}

/// Split a configured command without invoking a shell.
pub fn command_args(cmd: &str) -> Result<Vec<String>> {
    shlex::split(cmd)
        .ok_or_else(|| anyhow!("unbalanced quotes or trailing backslash in command: {cmd}"))
}

/// Legacy test helper: older hdc presets were wrapped with a hilogcat fallback.
/// Production commands are executed exactly as configured.
#[cfg(test)]
fn device_command_args(transport: Transport, cmd: &str) -> Result<Vec<String>> {
    let args = command_args(cmd)?;
    if transport != Transport::Hdc {
        return Ok(args);
    }
    let effective_cmd = match legacy_hdc_preset(cmd) {
        Some(replacement) => replacement,
        None => match builtin_command(cmd) {
            Some(_) => cmd,
            None => return Ok(args),
        },
    };
    let effective_args = command_args(effective_cmd)?;
    let primary = effective_args
        .iter()
        .map(|arg| shlex::try_quote(arg).map(|q| q.into_owned()))
        .collect::<std::result::Result<Vec<_>, _>>()?
        .join(" ");
    let notice = if effective_args.iter().any(|a| a == "-D") {
        "LogFilter: hilog unavailable; using hilogcat defaults (domain preset not supported)"
    } else {
        "LogFilter: hilog unavailable; using hilogcat default output"
    };
    let script = format!(
        "if command -v hilog >/dev/null 2>&1; then exec {primary}; \
         elif command -v hilogcat >/dev/null 2>&1; then echo '{}' >&2; exec hilogcat; \
         else echo 'LogFilter: neither hilog nor hilogcat is available' >&2; exit 127; fi",
        notice,
    );
    Ok(vec!["shell".into(), script])
}

/// Windows CREATE_NO_WINDOW: suppresses the black cmd.exe window that would
/// otherwise flash for every child process when running as a GUI (windows
/// subsystem) executable.
#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Build a Command for the configured binary, suppressing console popups on Windows.
fn transport_command(
    transport: impl Into<TransportConfig>,
    override_path: Option<&str>,
) -> Result<Command> {
    let config = transport.into();
    #[allow(unused_mut)]
    let mut cmd = Command::new(binary_path(&config, override_path)?);
    cmd.args(&config.args);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    Ok(cmd)
}

/// Resolve the configured executable. An explicit path must be a file; a bare
/// name is resolved through PATH by std::process::Command.
pub fn binary_path(
    transport: impl Into<TransportConfig>,
    override_path: Option<&str>,
) -> Result<PathBuf> {
    let config = transport.into();
    if let Some(path) = override_path {
        let path = PathBuf::from(path);
        if !path.is_file() {
            return Err(anyhow!(
                "configured {} path is not a runnable file: {}",
                config.bin,
                path.display()
            ));
        }
        return Ok(path);
    }
    // Preserve the Android Studio discovery behavior for the bundled adb
    // connector. Custom binaries remain entirely configuration-driven.
    #[cfg(target_os = "windows")]
    if config.bin == "adb" {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let candidate = PathBuf::from(local).join("Android/Sdk/platform-tools/adb.exe");
            if candidate.exists() {
                return Ok(candidate);
            }
        }
    }
    Ok(PathBuf::from(&config.bin))
}

#[cfg(test)]
thread_local! {
    static DEVICE_LIST_LIMITS: std::cell::Cell<Option<(std::time::Duration, usize)>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(test)]
fn with_device_list_limits<T>(
    timeout: std::time::Duration,
    max_output: usize,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            DEVICE_LIST_LIMITS.with(|limits| limits.set(None));
        }
    }

    DEVICE_LIST_LIMITS.with(|limits| limits.set(Some((timeout, max_output))));
    let _reset = Reset;
    f()
}

/// Device enumeration is a short helper probe, not a capture session. A
/// wedged connector must not keep the UI worker alive forever, and a broken
/// connector must not be able to grow the process without bound.
const DEVICE_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
const DEVICE_LIST_MAX_OUTPUT: usize = 1024 * 1024;
const DEVICE_LIST_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_millis(100);

fn device_list_limits() -> (std::time::Duration, usize) {
    #[cfg(test)]
    if let Some(limits) = DEVICE_LIST_LIMITS.with(|limits| limits.get()) {
        return limits;
    }
    (DEVICE_LIST_TIMEOUT, DEVICE_LIST_MAX_OUTPUT)
}

#[derive(Default)]
struct DeviceListOutput {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    retained: usize,
    max_output: usize,
    exceeded: bool,
}

impl DeviceListOutput {
    fn new(max_output: usize) -> Self {
        Self {
            max_output,
            ..Self::default()
        }
    }

    fn push(&mut self, stdout: bool, bytes: &[u8]) {
        let remaining = self.max_output.saturating_sub(self.retained);
        let count = bytes.len().min(remaining);
        let target = if stdout {
            &mut self.stdout
        } else {
            &mut self.stderr
        };
        target.extend_from_slice(&bytes[..count]);
        self.retained += count;
        if count < bytes.len() {
            self.exceeded = true;
        }
    }
}

trait DevicePipe: Read {
    /// Read currently available bytes without waiting for more. Some(0) is
    /// EOF; None means the pipe is still open but temporarily empty.
    fn read_available(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>>;
}

macro_rules! impl_device_pipe {
    ($($ty:ty),* $(,)?) => {$(
        impl DevicePipe for $ty {
            fn read_available(&mut self, buf: &mut [u8]) -> std::io::Result<Option<usize>> {
                read_device_pipe_available(self, buf)
            }
        }
    )*};
}

impl_device_pipe!(std::process::ChildStdout, std::process::ChildStderr);

#[cfg(unix)]
fn read_device_pipe_available<R: Read>(
    pipe: &mut R,
    buf: &mut [u8],
) -> std::io::Result<Option<usize>> {
    match pipe.read(buf) {
        Ok(0) => Ok(Some(0)),
        Ok(count) => Ok(Some(count)),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(Some(0)),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn make_device_pipe_nonblocking<R: std::os::fd::AsRawFd>(pipe: &R) -> std::io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: fd belongs to the live pipe and F_GETFL does not mutate it.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd belongs to the live pipe and flags includes its current mode.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
fn read_device_pipe_available<R: Read + std::os::windows::io::AsRawHandle>(
    pipe: &mut R,
    buf: &mut [u8],
) -> std::io::Result<Option<usize>> {
    use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0u32;
    // SAFETY: the pipe owns a valid handle and available is writable.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
            return Ok(Some(0));
        }
        return Err(error);
    }
    if available == 0 {
        return Ok(None);
    }
    let count = (available as usize).min(buf.len());
    pipe.read(&mut buf[..count]).map(Some)
}

#[cfg(windows)]
fn make_device_pipe_nonblocking<R>(_pipe: &R) -> std::io::Result<()> {
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn read_device_pipe_available<R: Read>(
    pipe: &mut R,
    buf: &mut [u8],
) -> std::io::Result<Option<usize>> {
    pipe.read(buf).map(Some)
}

#[cfg(not(any(unix, windows)))]
fn make_device_pipe_nonblocking<R>(_pipe: &R) -> std::io::Result<()> {
    Ok(())
}

fn drain_device_pipe<P: DevicePipe>(
    pipe: &mut P,
    output: &mut DeviceListOutput,
    stdout: bool,
    open: &mut bool,
    buf: &mut [u8],
) -> std::io::Result<()> {
    while *open && !output.exceeded {
        match pipe.read_available(buf)? {
            Some(0) => *open = false,
            Some(count) => output.push(stdout, &buf[..count]),
            None => break,
        }
    }
    Ok(())
}

pub fn list_devices(
    transport: impl Into<TransportConfig>,
    override_path: Option<&str>,
) -> Result<Vec<String>> {
    let config = transport.into();
    let bin = config.bin.clone();
    let (timeout, max_output) = device_list_limits();
    let mut command = transport_command(&config, override_path)?;
    command
        .args(&config.list_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = command
        .spawn()
        .map_err(|e| anyhow!("failed to spawn {bin}: {e} (is {bin} on PATH?)"))?;
    let mut guard = ChildGuard::new(child);
    let child = guard.get();
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("failed to capture {bin} enumeration stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("failed to capture {bin} enumeration stderr"))?;
    make_device_pipe_nonblocking(&stdout)
        .and_then(|_| make_device_pipe_nonblocking(&stderr))
        .map_err(|e| anyhow!("failed to prepare {bin} enumeration pipes: {e}"))?;

    let mut output = DeviceListOutput::new(max_output);
    let mut stdout_open = true;
    let mut stderr_open = true;
    let mut buf = [0u8; 8192];
    let started = std::time::Instant::now();
    let mut status = None;
    let mut read_error = None;
    loop {
        if let Err(error) =
            drain_device_pipe(&mut stdout, &mut output, true, &mut stdout_open, &mut buf)
        {
            read_error = Some(error);
            break;
        }
        if let Err(error) =
            drain_device_pipe(&mut stderr, &mut output, false, &mut stderr_open, &mut buf)
        {
            read_error = Some(error);
            break;
        }
        if output.exceeded {
            break;
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                status = Some(exit);
                break;
            }
            Ok(None) => {}
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
        if started.elapsed() >= timeout {
            break;
        }
        thread::sleep(std::time::Duration::from_millis(5));
    }

    let timed_out = status.is_none() && read_error.is_none() && !output.exceeded;
    if timed_out || output.exceeded || read_error.is_some() {
        let _ = child.kill();
        let _ = child.wait();
    } else if status.is_some() {
        // The direct child may have exited while a descendant still holds a
        // pipe. Drain briefly, then close our ends rather than waiting forever.
        let deadline = std::time::Instant::now() + DEVICE_LIST_DRAIN_GRACE;
        while (stdout_open || stderr_open)
            && !output.exceeded
            && std::time::Instant::now() < deadline
        {
            let before = output.retained;
            if let Err(error) =
                drain_device_pipe(&mut stdout, &mut output, true, &mut stdout_open, &mut buf)
            {
                read_error = Some(error);
                break;
            }
            if let Err(error) =
                drain_device_pipe(&mut stderr, &mut output, false, &mut stderr_open, &mut buf)
            {
                read_error = Some(error);
                break;
            }
            if output.retained == before {
                thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
    drop(stdout);
    drop(stderr);

    if let Some(error) = read_error {
        return Err(anyhow!("failed to read {bin} enumeration output: {error}"));
    }
    if timed_out {
        return Err(anyhow!(
            "{bin} device enumeration timed out after {timeout:?}"
        ));
    }
    if output.exceeded {
        return Err(anyhow!(
            "{bin} device enumeration output limit exceeded ({max_output} bytes); connector stopped"
        ));
    }
    let status = status.expect("enumeration ends only after exit, timeout, or failure");
    if !status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "{bin} {} exited with {:?}: {}",
            config.list_args.join(" "),
            status.code(),
            stderr.trim()
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    if let Some(line) = text.lines().map(str::trim).find(|line| {
        config
            .stdout_error_prefixes
            .iter()
            .any(|prefix| line.starts_with(prefix))
    }) {
        return Err(anyhow!(
            "{bin} {} failed: {line}",
            config.list_args.join(" ")
        ));
    }
    Ok(match config.list_format {
        ListFormat::Table => parse_device_lines(&text, &config.list_ignore_prefixes),
        ListFormat::Lines => parse_device_ids(&text, &config.list_ignore_prefixes),
    })
}

fn parse_device_ids(text: &str, ignore_prefixes: &[String]) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !ignore_prefixes
                    .iter()
                    .any(|prefix| line.starts_with(prefix.as_str()))
        })
        .map(String::from)
        .collect()
}

/// Parse `hdc list targets` output: one connect key per line, or `[Empty]` when
/// no device is attached. `[Fail]` protocol-error lines are never devices.
#[cfg(test)]
fn parse_hdc_targets(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && *l != "[Empty]" && !l.starts_with("[Fail]"))
        .map(String::from)
        .collect()
}

/// Parse `adb devices` output into display entries. A ready device is just its
/// serial; any other state (unauthorized, offline, no permissions, recovery…) is
/// labeled `"SERIAL (state)"` so the user *sees* the device and why it may not
/// work — rather than it vanishing (a freshly plugged-in phone is "unauthorized"
/// until the user taps "allow", and hiding it looks like "no devices / broken").
/// Use [`device_serial`] to recover the bare serial for `adb -s`.
fn parse_device_lines(text: &str, ignore_prefixes: &[String]) -> Vec<String> {
    let mut devices = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty()
            || ignore_prefixes
                .iter()
                .any(|prefix| line.starts_with(prefix.as_str()))
        {
            continue;
        }
        // Real entries look like "SERIAL\tdevice" or "SERIAL\tunauthorized".
        if let Some((serial, state)) = line.split_once(|c: char| c.is_whitespace()) {
            let state = state.trim();
            if serial.is_empty() {
                continue;
            }
            if state == "device" {
                devices.push(serial.to_string());
            } else {
                devices.push(format!("{serial} ({state})"));
            }
        }
    }
    devices
}

/// Recover the bare serial from a (possibly labeled) device entry, e.g.
/// `"emulator-5554 (unauthorized)"` → `"emulator-5554"`. adb serials never
/// contain a space, so splitting on `" ("` is safe.
pub fn device_serial(entry: &str) -> &str {
    entry.split(" (").next().unwrap_or(entry)
}

#[cfg(unix)]
fn configure_capture_process(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    // Put the connector and every process it starts in one owned group. adb/hdc
    // daemons started earlier are in another group, so they are not touched when
    // this session stops.
    command.process_group(0);
}

#[cfg(unix)]
fn terminate_owned_child(child: &mut Child) {
    // The child still owns the pid here, which avoids retaining a reusable pgid
    // after wait(). Kill the group even when the direct child already exited:
    // descendants may otherwise keep both pipes open forever.
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_owned_child(child: &mut Child) {
    let _ = child.kill();
}

#[cfg(unix)]
fn child_exited_without_reaping(child: &Child) -> std::io::Result<bool> {
    let pid = child.id() as libc::id_t;
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    loop {
        // WNOWAIT keeps the pid reserved until the process group is terminated,
        // so a fast pid reuse cannot turn the group kill into an unrelated kill.
        let result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if result == 0 {
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

/// A kill-on-close Windows Job Object owns the connector and all descendants.
/// The handle is intentionally `Send`: sessions move between the UI and worker
/// threads, while the kernel remains responsible for the actual lifetime.
#[cfg(windows)]
struct CaptureJob {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for CaptureJob {}

#[cfg(windows)]
impl CaptureJob {
    fn new() -> std::io::Result<Self> {
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = Self { handle };
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let saved = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if saved == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }

    fn attach(&self, child: &Child) -> std::io::Result<()> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
        };
        use windows_sys::Win32::System::Threading::{
            OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
        };

        if unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                self.handle,
                child.as_raw_handle(),
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }

        // std created the direct child suspended, so assignment completes before
        // any code runs and can escape the job. Resume its original thread from
        // the snapshot; if that fails, ChildGuard/CaptureJob cleanup kills it.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        if unsafe { Thread32First(snapshot, &mut entry) } != 0 {
            loop {
                if entry.th32OwnerProcessID == child.id() {
                    let thread =
                        unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                    if thread.is_null() {
                        break;
                    }
                    let result = unsafe { ResumeThread(thread) };
                    unsafe { CloseHandle(thread) };
                    if result == u32::MAX {
                        let error = std::io::Error::last_os_error();
                        unsafe { CloseHandle(snapshot) };
                        return Err(error);
                    }
                    resumed = true;
                    break;
                }
                if unsafe { Thread32Next(snapshot, &mut entry) } == 0 {
                    break;
                }
            }
        }
        unsafe { CloseHandle(snapshot) };
        if resumed {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "failed to resume suspended connector thread",
            ))
        }
    }
}

#[cfg(windows)]
impl Drop for CaptureJob {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if !self.handle.is_null() {
            unsafe {
                TerminateJobObject(self.handle, 1);
                CloseHandle(self.handle);
            }
        }
    }
}

/// Kills and reaps a freshly spawned child unless the session takes ownership.
///
/// `Child::drop` neither kills nor waits, so a failure between `spawn()` and the
/// point where the `Session` owns the child would leave a live adb/hdc process
/// behind. Dropping this guard on the error path terminates it instead.
struct ChildGuard {
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<CaptureJob>,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child: Some(child),
            #[cfg(windows)]
            job: None,
        }
    }

    #[cfg(windows)]
    fn with_job(child: Child, job: CaptureJob) -> Self {
        Self {
            child: Some(child),
            job: Some(job),
        }
    }

    fn get(&mut self) -> &mut Child {
        self.child
            .as_mut()
            .expect("child is present until the session takes it")
    }

    fn take(&mut self) -> Child {
        self.child
            .take()
            .expect("child is present until the session takes it")
    }

    #[cfg(windows)]
    fn take_job(&mut self) -> Option<CaptureJob> {
        self.job.take()
    }

    #[cfg(windows)]
    fn attach_job(&mut self) -> std::io::Result<()> {
        match (&self.job, &mut self.child) {
            (Some(job), Some(child)) => job.attach(child),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "capture job ownership is incomplete",
            )),
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        // On Windows, closing the job also kills descendants that inherited the
        // pipes. On Unix the process-group signal below does the same.
        #[cfg(windows)]
        drop(self.job.take());
        if let Some(mut child) = self.child.take() {
            terminate_owned_child(&mut child);
            let _ = child.wait();
        }
    }
}

pub struct Session {
    child: Option<Child>,
    #[cfg(windows)]
    job: Option<CaptureJob>,
    /// Private to this session: clearing advances it without letting an old
    /// reader adopt the epoch of a replacement file or device session.
    epoch: Arc<AtomicU64>,
    paused: Arc<std::sync::atomic::AtomicBool>,
    reader_handle: Option<thread::JoinHandle<()>>,
    stderr_handle: Option<thread::JoinHandle<()>>,
    /// Stop forwarding lines while asynchronous cleanup waits for pipe closure.
    stop_requested: Arc<AtomicBool>,
    /// Recording state for a graceful stop. Line-oriented test sessions use an
    /// immediate stop flag instead and leave this empty.
    recording: Option<Arc<recording::Recording>>,
    /// Captured stderr from the adb child. Populated by a reader thread; read by
    /// the UI when the session ends to surface the reason (device offline,
    /// unknown command, etc.) instead of a silent empty stream.
    stderr: Arc<Mutex<String>>,
    /// Why the reader stopped, when it was not a normal end of stream. `None`
    /// means EOF: the device or the command simply finished. A failed stream and
    /// a finished one look identical from outside (stdout just stops being
    /// readable), so without this the UI can only say "ended".
    read_error: Arc<Mutex<Option<String>>>,
    /// When the child was first observed exited, used to bound how long
    /// completion waits on the stderr worker. `None` until then, and reset if a
    /// later `try_wait` shows the child still running.
    exited_at: Option<std::time::Instant>,
    /// Failure status observed during natural completion. User-requested Stop
    /// intentionally leaves this empty because killing the child is expected.
    exit_error: Option<String>,
}

/// How long completion waits for the stderr worker to reach EOF after the child
/// has exited and stdout has ended. Long enough for the ordinary case where the
/// pipe closes a moment after the process, short enough not to strand a session
/// whose descendant never closes it.
const STDERR_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

/// After Stop kills the direct child, keep draining stdout briefly so bytes
/// already in the pipe reach the recording. A descendant may hold the write end
/// open forever, so the reader enforces this deadline itself while polling.
const STOP_DRAIN_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

fn child_exit_error(status: std::process::ExitStatus) -> Option<String> {
    if status.success() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Some(format!("terminated by signal {signal}"));
        }
    }
    Some(match status.code() {
        Some(code) => format!("exited with status {code}"),
        None => "exited unsuccessfully".to_owned(),
    })
}

/// Graceful recording stops drain until EOF or the deadline; the test-only
/// line sink keeps its historical immediate-cancellation behavior.
enum StdoutStop {
    #[cfg(test)]
    Immediate(Arc<AtomicBool>),
    Drain(Arc<recording::DrainControl>),
}

impl StdoutStop {
    fn cancelled(&self) -> bool {
        match self {
            #[cfg(test)]
            Self::Immediate(stop) => stop.load(Ordering::Acquire),
            Self::Drain(drain) => drain.cancel_if_expired(),
        }
    }
}

/// Poll pipe readiness instead of blocking indefinitely on a silent descendant.
/// This reader is the pipe's sole consumer, so reading only ready bytes is safe.
struct CancellableStdout {
    pipe: std::process::ChildStdout,
    stop: StdoutStop,
}

impl Read for CancellableStdout {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.stop.cancelled() {
                return Ok(0);
            }
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                let mut fd = libc::pollfd {
                    fd: self.pipe.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: fd owns valid pollfd storage and the pipe remains open.
                let ready = unsafe { libc::poll(&mut fd, 1, 50) };
                if ready < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if ready > 0 {
                    if self.stop.cancelled() {
                        return Ok(0);
                    }
                    return self.pipe.read(buf);
                }
            }
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                use windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE;
                use windows_sys::Win32::System::Pipes::PeekNamedPipe;
                let mut available = 0;
                // SAFETY: the pipe owns a valid handle and available is writable.
                let ok = unsafe {
                    PeekNamedPipe(
                        self.pipe.as_raw_handle(),
                        std::ptr::null_mut(),
                        0,
                        std::ptr::null_mut(),
                        &mut available,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                        return Ok(0);
                    }
                    return Err(error);
                }
                if available > 0 {
                    if self.stop.cancelled() {
                        return Ok(0);
                    }
                    let count = buf.len().min(available as usize);
                    return self.pipe.read(&mut buf[..count]);
                }
                thread::sleep(std::time::Duration::from_millis(50));
            }
            #[cfg(not(any(unix, windows)))]
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "cancellable device pipes are unsupported on this platform",
            ));
        }
    }
}

/// Bound how much of an unterminated line is retained before its remainder can
/// be streamed without further prefix checks.
const FAILURE_PROBE_LIMIT: usize = 8192;

/// Some connectors report protocol errors on stdout while exiting successfully.
/// Configured prefixes turn the first matching line into a session read error.
struct FailureGuard<R: Read> {
    inner: R,
    prefixes: Vec<String>,
    max_prefix_len: usize,
    pending: Vec<u8>,
    /// The current line was already checked and only its remainder is being
    /// emitted. It must not be mistaken for a new line when the caller uses a
    /// small output buffer.
    skipping: bool,
    eof: bool,
    failed: bool,
    read_error: Arc<Mutex<Option<String>>>,
}

impl<R: Read> FailureGuard<R> {
    fn new(inner: R, prefixes: Vec<String>, read_error: Arc<Mutex<Option<String>>>) -> Self {
        let max_prefix_len = prefixes.iter().map(String::len).max().unwrap_or(0);
        Self {
            inner,
            prefixes,
            max_prefix_len,
            pending: Vec::new(),
            skipping: false,
            eof: false,
            failed: false,
            read_error,
        }
    }
}

impl<R: Read> Read for FailureGuard<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.failed || buf.is_empty() {
            return Ok(0);
        }

        loop {
            if !self.pending.is_empty() {
                if self.skipping {
                    let line_end = self
                        .pending
                        .iter()
                        .position(|&b| b == b'\n')
                        .map_or(self.pending.len(), |i| i + 1);
                    let line_ended = self.pending[line_end - 1] == b'\n';
                    let count = line_end.min(buf.len());
                    buf[..count].copy_from_slice(&self.pending[..count]);
                    self.pending.drain(..count);
                    if line_ended && count == line_end {
                        self.skipping = false;
                    }
                    return Ok(count);
                }

                let newline = self.pending.iter().position(|&b| b == b'\n');
                let line_end = newline.map_or(self.pending.len(), |i| i + 1);
                let line = String::from_utf8_lossy(&self.pending[..line_end]);
                let trimmed = line.trim_start();
                // Keep the full matching line for diagnostics. The extra
                // prefix-sized allowance prevents a match from straddling the
                // bounded probe at the end of a long whitespace prefix.
                let probe_limit = FAILURE_PROBE_LIMIT + self.max_prefix_len;
                if newline.is_some() || self.eof || line_end >= probe_limit {
                    if self
                        .prefixes
                        .iter()
                        .any(|prefix| trimmed.starts_with(prefix))
                    {
                        self.failed = true;
                        let message = line.trim().to_string();
                        *self.read_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message);
                        self.pending.clear();
                        return Ok(0);
                    }

                    let line_ended = newline.is_some() || self.eof;
                    let count = line_end.min(buf.len());
                    buf[..count].copy_from_slice(&self.pending[..count]);
                    self.pending.drain(..count);
                    self.skipping = !line_ended || count < line_end;
                    return Ok(count);
                }
            }

            if self.eof {
                return Ok(0);
            }
            let mut tmp = [0u8; 4096];
            let count = self.inner.read(&mut tmp)?;
            if count == 0 {
                self.eof = true;
            } else {
                self.pending.extend_from_slice(&tmp[..count]);
            }
        }
    }
}

enum Output {
    Recording(recording::Writer),
    #[cfg(test)]
    Lines(Sender<(u64, String)>),
}

impl Session {
    /// Spawn `<binary> [device-flag serial] <cmd_args...>` and stream stdout
    /// lines into `tx`, each tagged with `epoch` so the ingest side can drop
    /// lines from a superseded source. Blank lines are preserved; the reader
    /// thread exits when stdout closes.
    #[cfg(test)]
    pub fn start(
        transport: impl Into<TransportConfig>,
        override_path: Option<&str>,
        device: Option<&str>,
        cmd: &str,
        tx: Sender<(u64, String)>,
        epoch: u64,
    ) -> Result<Self> {
        Self::start_output(
            transport,
            override_path,
            device,
            cmd,
            Output::Lines(tx),
            epoch,
        )
    }

    pub fn start_recording(
        transport: impl Into<TransportConfig>,
        override_path: Option<&str>,
        device: Option<&str>,
        cmd: &str,
        writer: recording::Writer,
    ) -> Result<Self> {
        Self::start_output(
            transport,
            override_path,
            device,
            cmd,
            Output::Recording(writer),
            0,
        )
    }

    fn start_output(
        transport: impl Into<TransportConfig>,
        override_path: Option<&str>,
        device: Option<&str>,
        cmd: &str,
        output: Output,
        epoch: u64,
    ) -> Result<Self> {
        let transport = transport.into();
        let mut command = transport_command(&transport, override_path)?;
        if let Some(d) = device {
            command.arg(&transport.device_flag).arg(d);
        }
        // Split the command string respecting shell quoting (e.g. `logcat -s "My Tag"`).
        //
        // `shlex::split` returns None precisely when the string is not valid
        // shell syntax — an unbalanced quote or a trailing backslash. Falling
        // back to a whitespace split would pass the literal quote through as
        // argv (`-s "My Tag` becomes `-s`, `"My`, `Tag`), so the device filters
        // on the tag `"My` plus a stray operand and the user sees nothing but
        // "session ended". There is no injection risk either way — no shell is
        // involved — but a refusal is the only honest answer.
        let args = command_args(cmd)?;
        for tok in args {
            command.arg(tok);
        }
        // Capture stderr so device/command errors are visible instead of being
        // inherited into the parent's console (invisible in a GUI build).
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(unix)]
        configure_capture_process(&mut command);
        #[cfg(windows)]
        let job = CaptureJob::new().map_err(|e| {
            anyhow!(
                "failed to prepare capture process tree for {}: {e}",
                transport.bin
            )
        })?;
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(
                CREATE_NO_WINDOW | windows_sys::Win32::System::Threading::CREATE_SUSPENDED,
            );
        }
        // `Child::drop` neither kills nor waits, so without this guard every
        // fallible step between `spawn()` and the session taking ownership
        // (pipe setup, worker-thread spawn) would leak a running adb/hdc — and a
        // stderr-thread failure would additionally leave the already-started
        // reader draining a recording that nothing can ever stop.
        let spawned = command
            .spawn()
            .map_err(|e| anyhow!("failed to spawn {}: {e} (is it on PATH?)", transport.bin))?;
        #[cfg(windows)]
        let mut child = ChildGuard::with_job(spawned, job);
        #[cfg(not(windows))]
        let mut child = ChildGuard::new(spawned);
        #[cfg(windows)]
        child.attach_job().map_err(|e| {
            anyhow!(
                "failed to attach {} to its process tree: {e}",
                transport.bin
            )
        })?;
        let stdout = child
            .get()
            .stdout
            .take()
            .ok_or_else(|| anyhow!("no stdout"))?;
        let paused = match &output {
            Output::Recording(writer) => writer.state.paused.clone(),
            #[cfg(test)]
            Output::Lines(_) => Arc::new(AtomicBool::new(false)),
        };
        #[cfg(test)]
        let paused_thr = paused.clone();
        let read_error = Arc::new(Mutex::new(None));
        let read_error_thr = read_error.clone();
        let (stop_requested, stdout_stop, recording_state) = match &output {
            Output::Recording(writer) => {
                let state = writer.state.clone();
                (
                    state.stop.clone(),
                    StdoutStop::Drain(state.drain.clone()),
                    Some(state),
                )
            }
            #[cfg(test)]
            Output::Lines(_) => {
                let stop = Arc::new(AtomicBool::new(false));
                (stop.clone(), StdoutStop::Immediate(stop), None)
            }
        };
        let stdout = CancellableStdout {
            pipe: stdout,
            stop: stdout_stop,
        };
        #[cfg(test)]
        let reader_stop_requested = stop_requested.clone();
        let epoch = Arc::new(AtomicU64::new(epoch));
        #[cfg(test)]
        let reader_epoch = epoch.clone();
        // Configured connectors may report protocol failures on stdout while
        // exiting successfully. Surface those as capture failures, not log rows.
        let stdout: Box<dyn Read + Send> = if transport.stdout_error_prefixes.is_empty() {
            Box::new(stdout)
        } else {
            Box::new(FailureGuard::new(
                stdout,
                transport.stdout_error_prefixes.clone(),
                read_error_thr.clone(),
            ))
        };
        let handle = thread::Builder::new()
            .name("device-reader".into())
            .spawn(move || {
                match output {
                    Output::Recording(writer) => {
                        // Disk I/O is the only backpressure on the device pipe.
                        // Filters and rendering never gate this path. Pause keeps
                        // reading stdout but Writer deliberately skips disk writes.
                        let state = writer.state.clone();
                        writer.record(stdout);
                        let error = state.error.lock_recover().clone();
                        if let Some(error) = error {
                            *read_error_thr.lock().unwrap_or_else(|e| e.into_inner()) = Some(error);
                        }
                    }
                    #[cfg(test)]
                    Output::Lines(tx) => {
                        let reader = BufReader::new(stdout);
                        let outcome = stream_lossy_lines(reader, |line| {
                            if reader_stop_requested.load(Ordering::Acquire) {
                                return false;
                            }
                            // "Pause Capture" stops *recording*, not *reading*: keep
                            // draining the kernel pipe so adb doesn't back up and the
                            // device's logd doesn't rotate our logs away.
                            if paused_thr.load(Ordering::Relaxed) {
                                return true;
                            }
                            // Test-only legacy line sink for the epoch/cancellation tests.
                            // Production device capture always uses Output::Recording.
                            tx.send((reader_epoch.load(Ordering::Acquire), line))
                                .is_ok()
                        });
                        if let Err(e) = outcome {
                            // Record why, so the UI can say "capture failed" rather than
                            // reporting an I/O failure as an ordinary end of session.
                            if let Ok(mut slot) = read_error_thr.lock() {
                                *slot = Some(e.to_string());
                            }
                        }
                    }
                }
            })?;

        // Drain stderr on its own thread into a shared buffer.
        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_handle = if let Some(mut es) = child.get().stderr.take() {
            let buf = stderr_buf.clone();
            Some(
                thread::Builder::new()
                    .name("device-stderr".into())
                    .spawn(move || {
                        // Diagnostics are bounded too; keep draining after the
                        // retained prefix fills so stderr never blocks capture.
                        let mut retained = Vec::new();
                        let mut block = [0u8; 8192];
                        loop {
                            match es.read(&mut block) {
                                Ok(0) => break,
                                Ok(n) => {
                                    let keep =
                                        n.min((256 * 1024usize).saturating_sub(retained.len()));
                                    if keep == 0 {
                                        continue;
                                    }
                                    retained.extend_from_slice(&block[..keep]);
                                    // Publish as it arrives, not at EOF: a
                                    // descendant can hold this pipe open for the
                                    // whole life of the session, and the reason a
                                    // capture is failing (device offline, unknown
                                    // command) is needed while it is still running.
                                    *buf.lock_recover() =
                                        String::from_utf8_lossy(&retained).into_owned();
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                Err(_) => break,
                            }
                        }
                        *buf.lock_recover() = String::from_utf8_lossy(&retained).into_owned();
                    })?,
            )
        } else {
            None
        };

        let owned_child = child.take();
        #[cfg(windows)]
        let owned_job = child.take_job();
        Ok(Self {
            child: Some(owned_child),
            #[cfg(windows)]
            job: owned_job,
            epoch,
            paused,
            reader_handle: Some(handle),
            stderr_handle,
            stop_requested,
            recording: recording_state,
            stderr: stderr_buf,
            read_error,
            exited_at: None,
            exit_error: None,
        })
    }

    /// Tag future lines with the epoch installed by the UI's clear operation.
    pub fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
    }

    /// The stdout reader has finished. This does not imply the child exited:
    /// a command can close stdout and keep running or only write to stderr.
    pub fn stdout_ended(&self) -> bool {
        self.reader_handle.as_ref().is_none_or(|h| h.is_finished())
    }

    /// The I/O error that stopped the reader, if it stopped for that reason.
    ///
    /// `None` means the stream ended normally (EOF); see [`Self::stdout_ended`].
    /// A poisoned lock still yields its value: the writer sets this *before* it
    /// can panic elsewhere, and reporting "ended normally" for a capture that
    /// failed is the one answer that is certainly wrong.
    pub fn read_error_text(&self) -> Option<String> {
        self.read_error.lock_recover().clone()
    }

    /// Failure status of a naturally completed child, when it did not exit
    /// successfully. `None` also covers user-requested stops.
    pub fn exit_error_text(&self) -> Option<String> {
        self.exit_error.clone()
    }

    /// Snapshot of any stderr captured from the adb child so far.
    pub fn stderr_text(&self) -> String {
        self.stderr.lock_recover().trim().to_string()
    }

    pub fn set_paused(&self, p: bool) {
        // Pausing stops *recording*, not *reading*: the reader thread never
        // parks, it keeps draining the pipe so the device's logd does not
        // rotate logs away while we hold them back from disk.
        self.paused.store(p, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn stop(&mut self) {
        // Closing the Windows job terminates every process in the owned tree.
        // Do this before the early return so a repeated Stop still cleans up a
        // descendant left behind by an earlier cleanup attempt.
        #[cfg(windows)]
        drop(self.job.take());
        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Some(recording) = &self.recording {
            recording.request_stop(STOP_DRAIN_GRACE);
        } else {
            self.stop_requested.store(true, Ordering::Release);
        }
        terminate_owned_child(&mut child);
        let reader = self.reader_handle.take();
        let stderr = self.stderr_handle.take();
        // Neither process exit nor pipe closure is guaranteed to be immediate.
        // In particular, descendants may retain stdout/stderr after the direct
        // child dies. Stop, Restart, file-open and Drop must never join on the UI.
        // The child lives in a slot shared with the error path: the worker
        // takes it out when it runs, and if spawning the worker itself fails
        // the slot is what lets stop() recover the child instead of dropping
        // it (a dropped `Child` is never reaped by std and stays a zombie).
        let child_slot = Arc::new(Mutex::new(Some(child)));
        if let Err(e) = thread::Builder::new().name("device-reap".into()).spawn({
            let slot = child_slot.clone();
            move || {
                if let Some(mut child) = slot.lock().unwrap_or_else(|p| p.into_inner()).take() {
                    let _ = child.wait();
                }
                if let Some(handle) = reader {
                    let _ = handle.join();
                }
                if let Some(handle) = stderr {
                    let _ = handle.join();
                }
            }
        }) {
            // Degraded cleanup. `wait()` is off the table — stop must never
            // block the UI — so:
            //  1. reap inline if the child has already exited (non-blocking);
            //  2. otherwise hand the child back to the session so the next
            //     `stop()`/`try_reap()` — including the session's `Drop` when
            //     the UI releases it — retries the cleanup.
            // The reader/stderr handles are abandoned: those threads exit on
            // pipe EOF on their own, and the UI has stopped polling them.
            // The slot is shared with the worker above, but a spawn failure
            // means the worker never ran, so the child is still here — unless
            // this ever becomes impossible, in which case there is simply
            // nothing left to recover.
            let child = child_slot.lock().unwrap_or_else(|p| p.into_inner()).take();
            match child {
                Some(mut child) => {
                    let reaped = child.try_wait().is_ok_and(|status| status.is_some());
                    if !reaped {
                        self.child = Some(child);
                    }
                    tracing::warn!(
                        "failed to spawn device cleanup worker: {e}; {}",
                        if reaped {
                            "child was reaped inline"
                        } else {
                            "child kept for the next reap poll"
                        }
                    );
                }
                None => tracing::warn!(
                    "failed to spawn device cleanup worker: {e}; no child handle left to recover"
                ),
            }
        }
    }

    /// Non-blocking natural completion check, safe to call from the UI. Keep
    /// the session stoppable until both the process and its pipe workers end.
    /// Completed workers are joined before the UI reads their final diagnostics.
    ///
    /// The stderr worker only gets a short grace period, not a veto: a surviving
    /// descendant can hold that pipe open indefinitely (see
    /// `inherited_stderr_does_not_block_completion`), and waiting for its EOF
    /// would keep every exited session "running" forever — no end-of-capture in
    /// the UI, and the worker and its buffer never released. Since stderr is now
    /// published as it arrives, giving up on the EOF costs no diagnostics.
    ///
    /// The grace period is measured against these calls, not in the background:
    /// while the UI is not rendering (window hidden or the event loop starved)
    /// nothing polls, so completion is deferred to the next repaint rather than
    /// lost — the UI is the only consumer of it, and `exited_at` is real time,
    /// so a long deferral costs nothing on the first poll after it.
    pub fn try_reap(&mut self) -> std::io::Result<bool> {
        if self.stop_requested.load(Ordering::Acquire) {
            self.stop();
            return Ok(self
                .recording
                .as_ref()
                .is_none_or(|recording| recording.finished.load(Ordering::Acquire)));
        }
        if self.child.is_none() {
            return Ok(true);
        }
        #[cfg(unix)]
        let exited =
            child_exited_without_reaping(self.child.as_ref().expect("child checked above"))?;
        #[cfg(not(unix))]
        let status = self
            .child
            .as_mut()
            .expect("child checked above")
            .try_wait()?;
        #[cfg(unix)]
        if !exited {
            self.exited_at = None;
            return Ok(false);
        }
        #[cfg(not(unix))]
        if status.is_none() {
            self.exited_at = None;
            return Ok(false);
        }
        if !self.stdout_ended() {
            return Ok(false);
        }
        let stderr_pending = self
            .stderr_handle
            .as_ref()
            .is_some_and(|h| !h.is_finished());
        if stderr_pending {
            let waited = self
                .exited_at
                .get_or_insert_with(std::time::Instant::now)
                .elapsed();
            if waited < STDERR_GRACE {
                return Ok(false);
            }
        }
        // Terminate the Unix group while the direct child is still an unreaped
        // zombie, so its pid cannot have been reused. Windows closes the
        // kill-on-close job here. Only then may the pipe workers be joined.
        #[cfg(unix)]
        let status = {
            let child = self.child.as_mut().expect("child checked above");
            terminate_owned_child(child);
            child
                .try_wait()?
                .expect("child exit was observed without reaping")
        };
        #[cfg(not(unix))]
        let status = status.expect("child exit checked above");
        self.exit_error = child_exit_error(status);
        #[cfg(windows)]
        drop(self.job.take());
        self.release_workers();
        self.child = None;
        self.exited_at = None;
        Ok(true)
    }

    /// Join the workers that have finished and hand any straggler to a detached
    /// thread, so this never blocks the UI.
    fn release_workers(&mut self) {
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
        let Some(stderr) = self.stderr_handle.take() else {
            return;
        };
        if stderr.is_finished() {
            let _ = stderr.join();
        } else if let Err(e) = thread::Builder::new()
            .name("device-stderr-reap".into())
            .spawn(move || {
                let _ = stderr.join();
            })
        {
            // Degraded cleanup: abandon the drain thread instead of blocking
            // the UI on `join()`. It exits on its own when the pipe's last
            // holder closes it (the child is already gone), and the captured
            // stderr text stays readable through `stderr_text()` because the
            // buffer is shared — only this thread handle leaks, and only for
            // as long as a descendant keeps the pipe open.
            tracing::warn!("failed to spawn stderr cleanup worker: {e}; abandoning drain thread");
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One streamed device line, tagged with the epoch of the source session that
/// produced it, so the ingest thread can drop lines from a superseded one.
pub type LogLine = (u64, String);

/// Local-file loader channel, throttled by io::send_throttled. Production device
/// capture does not use this channel: raw bytes go directly to the recording
/// file, and preview batches use recording::preview's bounded single-slot queue.
pub fn log_channel() -> (Sender<LogLine>, Receiver<LogLine>) {
    crossbeam_channel::unbounded()
}

/// Read `reader` line by line, decoding each line lossily (invalid UTF-8 bytes
/// become U+FFFD) and handing it — sans trailing CR/LF — to `emit`, which returns
/// false to stop.
///
/// Returns `Ok(())` when the stream ended normally (EOF) or `emit` asked to stop,
/// and the I/O error otherwise — so the caller can tell a finished stream apart
/// from a failed one instead of reporting both as "ended".
///
/// This deliberately avoids `BufRead::lines()`: that decoder yields `Err` on the
/// first line with a non-UTF-8 byte, and the previous `map_while(Result::ok)`
/// turned that single bad line into a premature end-of-stream — silently losing
/// it and everything after. Lossy decoding keeps the line and the stream alive.
#[cfg(test)]
fn stream_lossy_lines<R: BufRead>(
    mut reader: R,
    mut emit: impl FnMut(String) -> bool,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // No `Interrupted` handling is needed here: `read_until` already loops on
        // `fill_buf` internally, so a signal never surfaces as an error from it.
        // Anything that reaches this match is a real read failure.
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => return Ok(()), // EOF: stdout closed.
            Ok(_) => {}
            Err(e) => return Err(e),
        }
        let line = String::from_utf8_lossy(&buf)
            .trim_end_matches(['\n', '\r'])
            .to_string();
        if !emit(line) {
            return Ok(()); // receiver gone
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn wait_until(mut ready: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !ready() {
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not finish"
            );
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn wait_for_reap(session: &mut Session) {
        wait_until(|| session.try_reap().unwrap());
    }

    const DEVICE_LIST_HELPER_PID_ENV: &str = "LOGFILTER_DEVICE_LIST_HELPER_PID";
    static DEVICE_LIST_HELPER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn device_list_helper_config(test_name: &str) -> TransportConfig {
        TransportConfig {
            bin: std::env::current_exe()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            args: Vec::new(),
            list_args: vec![
                "--exact".into(),
                format!("transport::tests::{test_name}"),
                "--ignored".into(),
                "--quiet".into(),
            ],
            device_flag: "-s".into(),
            list_format: ListFormat::Lines,
            stdout_error_prefixes: Vec::new(),
            list_ignore_prefixes: Vec::new(),
        }
    }

    #[test]
    fn transport_config_requires_execution_fields() {
        let required = [
            r#"bin = "adb""#,
            r#"list_args = ["devices"]"#,
            r#"device_flag = "-s""#,
            r#"list_format = "table""#,
        ];
        for missing in required {
            let source = required
                .iter()
                .filter(|field| **field != missing)
                .copied()
                .collect::<Vec<_>>()
                .join("\n");
            let error = toml::from_str::<TransportConfig>(&source)
                .expect_err("required transport field must not be silently defaulted")
                .to_string();
            let field = missing.split('=').next().unwrap().trim();
            assert!(
                error.contains(&format!("missing field `{field}`")),
                "{error}"
            );
        }
    }

    fn record_device_helper_pid() {
        let Ok(path) = std::env::var(DEVICE_LIST_HELPER_PID_ENV) else {
            return;
        };
        std::fs::write(path, std::process::id().to_string()).unwrap();
    }

    fn read_device_helper_pid(path: &std::path::Path) -> Option<i32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    fn device_helper_is_running(pid: i32) -> bool {
        // SAFETY: pid is published by the helper process spawned by this test.
        unsafe {
            libc::kill(pid, 0) == 0
                || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
    }

    fn kill_device_helper(pid: i32) {
        // SAFETY: pid is published by the helper process spawned by this test.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }

    struct DeviceHelperCleanup {
        pid_path: std::path::PathBuf,
    }

    impl Drop for DeviceHelperCleanup {
        fn drop(&mut self) {
            if let Some(pid) = read_device_helper_pid(&self.pid_path) {
                if device_helper_is_running(pid) {
                    kill_device_helper(pid);
                }
            }
            let _ = std::fs::remove_file(&self.pid_path);
        }
    }

    fn run_device_list_helper(
        test_name: &str,
        timeout: std::time::Duration,
        max_output: usize,
    ) -> std::result::Result<Vec<String>, String> {
        let _guard = DEVICE_LIST_HELPER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pid_path = gate_path("device_list_helper");
        let _ = std::fs::remove_file(&pid_path);
        let cleanup = DeviceHelperCleanup {
            pid_path: pid_path.clone(),
        };
        let config = device_list_helper_config(test_name);
        std::env::set_var(DEVICE_LIST_HELPER_PID_ENV, &pid_path);
        let (tx, rx) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let result =
                with_device_list_limits(timeout, max_output, || list_devices(&config, None));
            let _ = tx.send(result.map_err(|error| error.to_string()));
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(3));
        std::env::remove_var(DEVICE_LIST_HELPER_PID_ENV);
        if result.is_err() {
            if let Some(pid) = read_device_helper_pid(&pid_path) {
                kill_device_helper(pid);
            }
        }
        let result = result.expect("list_devices exceeded the test safety deadline");
        worker.join().unwrap();
        let pid = read_device_helper_pid(&pid_path).expect("helper did not publish its pid");
        assert!(
            !device_helper_is_running(pid),
            "enumeration must terminate and reap its child"
        );
        drop(cleanup);
        result
    }

    #[test]
    #[ignore = "spawned by the device enumeration regression tests"]
    fn helper_device_list_stall() {
        record_device_helper_pid();
        thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    #[ignore = "spawned by the device enumeration regression tests"]
    fn helper_device_list_flood() {
        use std::io::Write;

        record_device_helper_pid();
        let chunk = vec![b'x'; 64 * 1024];
        let mut stdout = std::io::stdout().lock();
        let mut stderr = std::io::stderr().lock();
        for _ in 0..128 {
            stdout.write_all(&chunk).unwrap();
            stderr.write_all(&chunk).unwrap();
        }
        stdout.flush().unwrap();
        stderr.flush().unwrap();
        thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    fn device_list_times_out_and_reaps_a_stalled_helper() {
        let error = run_device_list_helper(
            "helper_device_list_stall",
            std::time::Duration::from_millis(500),
            1024,
        )
        .expect_err("a stalled connector must time out");
        assert!(
            error.contains("timed out"),
            "unexpected diagnostic: {error}"
        );
    }

    #[test]
    fn device_list_caps_output_and_reaps_a_flooding_helper() {
        let error = run_device_list_helper(
            "helper_device_list_flood",
            std::time::Duration::from_secs(2),
            1024,
        )
        .expect_err("a flooding connector must hit the output limit");
        assert!(
            error.contains("output limit"),
            "unexpected diagnostic: {error}"
        );
    }

    #[test]
    fn graceful_stop_drains_stdout_backlog() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf backlog")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let drain = recording::DrainControl::new();
        drain.request(std::time::Duration::from_secs(1));
        let mut reader = CancellableStdout {
            pipe: child.stdout.take().unwrap(),
            stop: StdoutStop::Drain(drain),
        };

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();

        assert_eq!(bytes, b"backlog");
    }

    #[test]
    fn hard_cancel_discards_stdout_backlog() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("printf backlog")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.wait().unwrap();
        let drain = recording::DrainControl::new();
        drain.cancel();
        let mut reader = CancellableStdout {
            pipe: child.stdout.take().unwrap(),
            stop: StdoutStop::Drain(drain),
        };

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();

        assert!(bytes.is_empty());
    }

    #[test]
    fn graceful_stop_times_out_on_a_silent_pipe() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 30")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let drain = recording::DrainControl::new();
        drain.request(std::time::Duration::ZERO);
        let mut reader = CancellableStdout {
            pipe: child.stdout.take().unwrap(),
            stop: StdoutStop::Drain(drain.clone()),
        };

        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        let _ = child.kill();
        let _ = child.wait();

        assert!(bytes.is_empty());
        assert!(drain.timed_out.load(Ordering::Acquire));
    }

    fn gate_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "lf_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[cfg(unix)]
    #[test]
    fn custom_transport_builds_listing_and_stream_argv_from_config() {
        let config = TransportConfig {
            bin: "/bin/echo".into(),
            args: vec!["--fixed".into()],
            list_args: vec!["list-targets".into()],
            device_flag: "--device".into(),
            list_format: ListFormat::Lines,
            stdout_error_prefixes: vec!["ERROR:".into()],
            list_ignore_prefixes: vec!["IGNORE:".into()],
        };
        assert_eq!(
            list_devices(&config, None).unwrap(),
            ["--fixed list-targets"]
        );

        let (tx, rx) = crossbeam_channel::bounded(8);
        let mut session =
            Session::start(&config, None, Some("serial-1"), r#"log "two words""#, tx, 7).unwrap();
        wait_for_reap(&mut session);
        let (epoch, line) = rx.recv_timeout(std::time::Duration::from_secs(1)).unwrap();
        assert_eq!(epoch, 7);
        assert_eq!(line, "--fixed --device serial-1 log two words");
        assert!(session.read_error_text().is_none());
    }

    #[test]
    fn stop_finishes_recording_while_a_silent_descendant_holds_stdout() {
        for paused in [false, true] {
            let dir = gate_path("silent_stdout");
            let writer = recording::Writer::create(&dir).unwrap();
            let state = writer.state.clone();
            // The descendant inherits stdout. Stop must terminate the owned
            // process group so this pipe closes without waiting for the deadline.
            let script = "sleep 30 & printf '%s' $! >&2; printf 'prefix\\n'; wait";
            let cmd = format!("-c {}", shlex::try_quote(script).unwrap());
            let mut session =
                Session::start_recording(Transport::Adb, Some("/bin/sh"), None, &cmd, writer)
                    .unwrap();
            wait_until(|| !session.stderr_text().is_empty());
            session.stderr_text().parse::<i32>().unwrap();
            wait_until(|| state.written.load(Ordering::Acquire) >= 7);
            state.paused.store(paused, Ordering::Release);
            session.stop();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !state.finished.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                thread::sleep(std::time::Duration::from_millis(5));
            }
            let finished = state.finished.load(Ordering::Acquire);
            assert!(
                finished,
                "Stop must not depend on a descendant closing stdout"
            );
            assert!(state.error.lock_recover().is_none());
            assert!(
                !state.drain.timed_out.load(Ordering::Acquire),
                "Stop must terminate the owned descendant instead of waiting for the drain deadline"
            );
            assert_eq!(std::fs::read(&state.path).unwrap(), b"prefix\n");
            std::fs::remove_file(&state.path).unwrap();
            std::fs::remove_dir(&dir).unwrap();
        }
    }

    #[test]
    fn stop_terminates_owned_descendants_and_reaps_the_direct_child() {
        // A process started outside the session is more like a separately managed
        // adb/hdc daemon: stopping this capture must not signal it.
        let unrelated = Command::new("sleep").arg("30").spawn().unwrap();
        let unrelated_pid = unrelated.id() as i32;
        let _unrelated = ChildGuard::new(unrelated);

        let dir = gate_path("owned_process_tree");
        let writer = recording::Writer::create(&dir).unwrap();
        let state = writer.state.clone();
        let script = "sleep 30 & printf '%s' $! >&2; wait";
        let cmd = format!("-c {}", shlex::try_quote(script).unwrap());
        let mut session =
            Session::start_recording(Transport::Adb, Some("/bin/sh"), None, &cmd, writer).unwrap();
        let direct_pid = session.child.as_ref().unwrap().id() as i32;
        wait_until(|| !session.stderr_text().is_empty());
        let descendant_pid: i32 = session.stderr_text().parse().unwrap();

        session.stop();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while (device_helper_is_running(direct_pid) || device_helper_is_running(descendant_pid))
            && std::time::Instant::now() < deadline
        {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let direct_running = device_helper_is_running(direct_pid);
        let descendant_running = device_helper_is_running(descendant_pid);
        // Keep a regressed test from leaking its helper process.
        kill_device_helper(descendant_pid);

        assert!(!direct_running, "Stop must reap the direct connector child");
        assert!(
            !descendant_running,
            "Stop must terminate descendants owned by the connector"
        );
        assert!(
            device_helper_is_running(unrelated_pid),
            "Stop must not terminate separately managed processes"
        );
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn hdc_fallback_script_executes_hilogcat_and_reports_missing_tools() {
        use std::os::unix::fs::PermissionsExt;
        let dir = gate_path("hdc_tools");
        std::fs::create_dir(&dir).unwrap();
        let tool = dir.join("hilogcat");
        std::fs::write(
            &tool,
            "#!/bin/sh\nprintf '01-01 12:34:56.789 1 2 I 00400/Tag: next log\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = device_command_args(Transport::Hdc, "hilog -D 0x2F00 -v time").unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&args[1])
            .env("PATH", &dir)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("domain preset not supported"));
        let (_, format) =
            crate::parser::parse_line(String::from_utf8(output.stdout).unwrap().trim_end().into());
        assert_eq!(format, LogFormat::HiLog);
        std::fs::remove_file(&tool).unwrap();
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(&args[1])
            .env("PATH", &dir)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(127));
        assert!(String::from_utf8_lossy(&output.stderr).contains("neither hilog nor hilogcat"));
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn hdc_presets_resolve_device_tools_without_reusing_hilogcat_flags() {
        for cmd in default_commands(Transport::Hdc) {
            let args = device_command_args(Transport::Hdc, &cmd).unwrap();
            assert_eq!(args[0], "shell");
            assert!(args[1].contains(&format!("exec {cmd};")));
            assert!(args[1].contains("exec hilogcat;"));
            assert!(!args[1].contains("exec hilogcat -"));
            if cmd.contains("-D") {
                assert!(args[1].contains("domain preset not supported"));
            }
        }
        assert_eq!(
            device_command_args(Transport::Hdc, "shell echo custom").unwrap(),
            ["shell", "echo", "custom"]
        );
        assert_eq!(
            device_command_args(Transport::Adb, "logcat -v threadtime").unwrap(),
            ["logcat", "-v", "threadtime"]
        );
    }

    #[test]
    fn display_command_annotates_opaque_domain_presets() {
        // The two `-D` presets select subsystems by numeric domain id only;
        // the UI label must say which one (names from the OpenHarmony hilog
        // domain table). Unknown and custom commands render verbatim.
        assert_eq!(
            display_command("hilog -D 0x2F00 -v time").as_ref(),
            "hilog -D 0x2F00 -v time (Security)"
        );
        assert_eq!(
            display_command("hilog -D 0x2D00 -v time").as_ref(),
            "hilog -D 0x2D00 -v time (DFX)"
        );
        assert_eq!(
            display_command("logcat -v threadtime").as_ref(),
            "logcat -v threadtime"
        );
        assert_eq!(display_command("hilog").as_ref(), "hilog");
    }

    #[test]
    fn legacy_hdc_presets_resolve_to_safe_streaming() {
        // Configs saved before the fix (or retyped by hand) still carry the
        // old presets, whose `-r` flag CLEARS the device buffer. They must
        // resolve to the safe streaming equivalents, never run verbatim.
        let args = device_command_args(Transport::Hdc, "hilog -v time -r").unwrap();
        assert_eq!(args[0], "shell");
        assert!(args[1].contains("exec hilog -v time;"), "{}", args[1]);
        assert!(!args[1].contains("-r"), "{}", args[1]);

        let args = device_command_args(Transport::Hdc, "hilog -v threadtime -r").unwrap();
        assert!(args[1].contains("exec hilog;"), "{}", args[1]);
        assert!(!args[1].contains("threadtime"), "{}", args[1]);

        // A different command that merely contains the old string untouched.
        assert_eq!(
            device_command_args(Transport::Hdc, "hilog -v time -r extra").unwrap(),
            ["hilog", "-v", "time", "-r", "extra"]
        );
    }

    #[test]
    fn parse_hdc_targets_skips_failure_lines() {
        assert_eq!(parse_hdc_targets("[Empty]"), Vec::<String>::new());
        assert_eq!(
            parse_hdc_targets("FAKE123\n[Fail]Not match target founded\n"),
            vec!["FAKE123"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_devices_reports_hdc_stdout_failures() {
        // hdc exits 0 even when the daemon reports a protocol failure; the
        // error text arrives on stdout. Use system binaries rather than a
        // generated script so parallel test runs cannot race executable writes.
        let mut config = crate::config::default_transports()
            .remove("hdc")
            .expect("bundled hdc transport");
        config.bin = "/bin/echo".into();
        config.args.clear();
        config.list_args = vec!["[Fail]Not match target founded".into()];
        let err = list_devices(&config, None).unwrap_err();
        assert!(err.to_string().contains("[Fail]"), "{err}");

        // A newline-only empty list is still a normal result. `/bin/echo` is
        // available on both Linux and macOS; `/bin/true` is not on macOS.
        config.list_args.clear();
        assert_eq!(list_devices(&config, None).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn failure_guard_checks_later_lines_in_the_same_read() {
        let read_error = Arc::new(Mutex::new(None));
        let mut guard = FailureGuard::new(
            std::io::Cursor::new(b"first\nsecond\n[Fail]later\nthird\n"),
            vec!["[Fail]".into()],
            read_error.clone(),
        );

        let mut output = Vec::new();
        guard.read_to_end(&mut output).unwrap();

        assert_eq!(output, b"first\nsecond\n");
        assert_eq!(read_error.lock().unwrap().as_deref(), Some("[Fail]later"));
    }

    #[test]
    fn failure_guard_checks_later_lines_across_reads() {
        struct ChunkedReader {
            data: &'static [u8],
            offset: usize,
        }

        impl std::io::Read for ChunkedReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.offset == self.data.len() {
                    return Ok(0);
                }
                let count = buf.len().min(3).min(self.data.len() - self.offset);
                buf[..count].copy_from_slice(&self.data[self.offset..self.offset + count]);
                self.offset += count;
                Ok(count)
            }
        }

        let read_error = Arc::new(Mutex::new(None));
        let mut guard = FailureGuard::new(
            ChunkedReader {
                data: b"first\n[Fail]later\nthird\n",
                offset: 0,
            },
            vec!["[Fail]".into()],
            read_error.clone(),
        );

        let mut output = Vec::new();
        guard.read_to_end(&mut output).unwrap();

        assert_eq!(output, b"first\n");
        assert_eq!(read_error.lock().unwrap().as_deref(), Some("[Fail]later"));
    }

    #[test]
    fn failure_guard_checks_a_prefix_straddling_the_probe_boundary() {
        let read_error = Arc::new(Mutex::new(None));
        let mut input = vec![b' '; 8190];
        input.extend_from_slice(b"[Fail]later\n");
        let mut guard = FailureGuard::new(
            std::io::Cursor::new(input),
            vec!["[Fail]".into()],
            read_error.clone(),
        );

        let mut output = Vec::new();
        guard.read_to_end(&mut output).unwrap();

        assert!(output.is_empty(), "the failing line must not be emitted");
        assert_eq!(read_error.lock().unwrap().as_deref(), Some("[Fail]later"));
    }

    #[test]
    fn failure_guard_preserves_checked_line_remainders_with_small_buffers() {
        let read_error = Arc::new(Mutex::new(None));
        let mut guard = FailureGuard::new(
            std::io::Cursor::new(b"good [Fail] inline\n[Fail] real\n"),
            vec!["[Fail]".into()],
            read_error.clone(),
        );

        let mut output = Vec::new();
        let mut buf = [0u8; 4];
        loop {
            let count = guard.read(&mut buf).unwrap();
            if count == 0 {
                break;
            }
            output.extend_from_slice(&buf[..count]);
        }

        assert_eq!(output, b"good [Fail] inline\n");
        assert_eq!(read_error.lock().unwrap().as_deref(), Some("[Fail] real"));
    }

    #[cfg(unix)]
    #[test]
    fn hdc_fail_on_stdout_is_reported_not_recorded() {
        use std::os::unix::fs::PermissionsExt;
        let dir = gate_path("hdc_capture_fail");
        std::fs::create_dir(&dir).unwrap();
        let bin = dir.join("hdc");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho 'normal output'\necho '[Fail]Not match target founded, check connect-key please'\nexit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let writer = recording::Writer::create(&dir).unwrap();
        let state = writer.state.clone();
        let mut session = Session::start_recording(
            Transport::Hdc,
            Some(bin.to_str().unwrap()),
            None,
            "hilog",
            writer,
        )
        .unwrap();
        // The failure text must surface as a diagnostic, not vanish.
        wait_until(|| {
            session
                .read_error_text()
                .is_some_and(|e| e.contains("[Fail]"))
        });
        wait_for_reap(&mut session);
        // And it must not be recorded as a row of log data.
        wait_until(|| state.finished.load(Ordering::Acquire));
        assert_eq!(std::fs::read(&state.path).unwrap(), b"normal output\n");
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_file(&bin).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn hdc_guard_passes_real_log_lines_through() {
        use std::os::unix::fs::PermissionsExt;
        let dir = gate_path("hdc_capture_ok");
        std::fs::create_dir(&dir).unwrap();
        let bin = dir.join("hdc");
        std::fs::write(
            &bin,
            "#!/bin/sh\necho '01-01 12:34:56.789 1 2 I 00400/Tag: first line'\necho '01-01 12:34:56.790 1 2 I 00400/Tag: second line'\n",
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let writer = recording::Writer::create(&dir).unwrap();
        let state = writer.state.clone();
        let mut session = Session::start_recording(
            Transport::Hdc,
            Some(bin.to_str().unwrap()),
            None,
            "hilog",
            writer,
        )
        .unwrap();
        wait_for_reap(&mut session);
        wait_until(|| state.finished.load(Ordering::Acquire));
        assert_eq!(
            std::fs::read(&state.path).unwrap(),
            b"01-01 12:34:56.789 1 2 I 00400/Tag: first line\n01-01 12:34:56.790 1 2 I 00400/Tag: second line\n"
        );
        assert!(session.read_error_text().is_none());
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_file(&bin).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn parse_device_lines_labels_non_ready_states() {
        let out = "List of devices attached\n\
                   emulator-5554\tdevice\n\
                   ABC123\tunauthorized\n\
                   DEF456\toffline\n\
                   GHI789\tno permissions\n\
                   * daemon started successfully *\n";
        let config = crate::config::default_transports()
            .remove("adb")
            .expect("bundled adb transport");
        let devices = parse_device_lines(out, &config.list_ignore_prefixes);
        assert_eq!(
            devices,
            vec![
                "emulator-5554".to_string(),
                "ABC123 (unauthorized)".to_string(),
                "DEF456 (offline)".to_string(),
                "GHI789 (no permissions)".to_string(),
            ],
            "a ready device is bare; others are labeled and none are dropped"
        );
    }

    #[test]
    fn table_device_parser_uses_connector_specific_ignore_prefixes() {
        let out = "Custom targets\nready-1\tdevice\nready-2\toffline\n! daemon notice\n";
        let ignore = vec!["Custom targets".to_string(), "!".to_string()];
        assert_eq!(
            parse_device_lines(out, &ignore),
            ["ready-1", "ready-2 (offline)"]
        );
        assert!(parse_device_lines(out, &[])
            .iter()
            .any(|line| line.starts_with("Custom (")));
    }

    #[test]
    fn display_command_labels_shell_wrapped_security_and_dfx_presets() {
        assert!(display_command("shell hilog -D 0x2F00 -v time").ends_with(" (Security)"));
        assert!(display_command("shell hilog -D 0x2D00 -v time").ends_with(" (DFX)"));
    }

    #[test]
    fn device_serial_strips_state_label() {
        assert_eq!(device_serial("emulator-5554"), "emulator-5554");
        assert_eq!(device_serial("ABC123 (unauthorized)"), "ABC123");
        assert_eq!(device_serial("DEF456 (offline)"), "DEF456");
    }

    #[test]
    fn parse_hdc_targets_lists_keys_and_handles_empty() {
        // Real hdc emits CRLF line endings and prints `[Empty]` with no device.
        assert_eq!(parse_hdc_targets("[Empty]\r\n"), Vec::<String>::new());
        assert_eq!(
            parse_hdc_targets("key123\r\nabc-def\r\n"),
            vec!["key123".to_string(), "abc-def".to_string()]
        );
        assert_eq!(parse_hdc_targets("  \n key1 \n"), vec!["key1".to_string()]);
    }

    /// End-to-end check against a real hdc binary. Ignored by default; run with:
    /// `HDC_BIN=/path/to/hdc LD_LIBRARY_PATH=/path/to/hdc-libs \
    ///  cargo test -- --ignored real_hdc_list_devices --nocapture`
    /// With no device connected hdc prints `[Empty]`, so the parsed list is empty.
    #[test]
    #[ignore = "requires a real hdc binary; set HDC_BIN"]
    fn real_hdc_list_devices() {
        let Ok(bin) = std::env::var("HDC_BIN") else {
            return;
        };
        let devices = list_devices(Transport::Hdc, Some(&bin)).expect("`hdc list targets` runs");
        eprintln!("real hdc reported devices: {devices:?}");
    }

    /// Full data-path check against a real HarmonyOS device: start a `hilog`
    /// session through [`Session::start`], read what streams in, and confirm the
    /// lines parse as HiLog. Ignored by default; run with:
    /// `HDC_BIN=/path/to/hdc LD_LIBRARY_PATH=/path/to/hdc-libs \
    ///  cargo test -- --ignored real_hdc_streams_and_parses_hilog --nocapture`
    #[test]
    #[ignore = "requires a real hdc binary + connected HarmonyOS device; set HDC_BIN"]
    fn real_hdc_streams_and_parses_hilog() {
        use std::time::{Duration, Instant};
        let Ok(bin) = std::env::var("HDC_BIN") else {
            return;
        };
        let devices = list_devices(Transport::Hdc, Some(&bin)).expect("list targets");
        let Some(dev) = devices.first() else {
            eprintln!("no HarmonyOS device connected — skipping stream check");
            return;
        };
        let (tx, rx) = crossbeam_channel::bounded(8192);
        let mut session = Session::start(
            Transport::Hdc,
            Some(&bin),
            Some(device_serial(dev)),
            "hilog -v time",
            tx,
            1,
        )
        .expect("hilog session starts");

        let mut lines = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline && lines.len() < 200 {
            if let Ok((_, line)) = rx.recv_timeout(Duration::from_millis(500)) {
                lines.push(line);
            }
        }
        session.stop();

        assert!(!lines.is_empty(), "expected hilog lines from the device");
        let hilog = lines
            .iter()
            .filter(|l| crate::parser::parse_line((*l).clone()).1 == LogFormat::HiLog)
            .count();
        eprintln!(
            "hilog stream: {hilog}/{} lines parsed as HiLog",
            lines.len()
        );
        assert!(
            hilog * 2 >= lines.len(),
            "majority of streamed lines should parse as HiLog"
        );
    }

    #[test]
    fn transport_binary_list_args_and_device_flag() {
        assert_eq!(Transport::Adb.binary(), "adb");
        assert_eq!(Transport::Hdc.binary(), "hdc");
        assert_eq!(Transport::Adb.device_flag(), "-s");
        assert_eq!(Transport::Hdc.device_flag(), "-t");
        assert_eq!(Transport::Adb.list_args(), ["devices"]);
        assert_eq!(Transport::Hdc.list_args(), ["list", "targets"]);
    }

    /// A configured binary path must be honoured or reported, never silently
    /// replaced by whatever `adb` happens to be on PATH: that would be a
    /// different server with a different set of visible devices, and a typo
    /// would present as "no devices found".
    #[test]
    fn a_bad_binary_override_is_reported_instead_of_falling_back_to_path() {
        // No override: the bare name, resolved against PATH by Command.
        assert_eq!(
            binary_path(Transport::Adb, None).unwrap(),
            PathBuf::from("adb")
        );

        // A real file is used as given.
        assert_eq!(
            binary_path(Transport::Adb, Some("/bin/sh")).unwrap(),
            PathBuf::from("/bin/sh")
        );

        for bad in ["/nonexistent/path/to/adb", "", "/tmp"] {
            let err = binary_path(Transport::Adb, Some(bad))
                .expect_err("a non-file override must be an error");
            assert!(
                err.to_string().contains("not a runnable file"),
                "unexpected error for {bad:?}: {err}"
            );
        }
    }

    /// `shlex::split` returns None exactly when the command is not valid shell
    /// syntax. The old whitespace-split fallback passed the literal quote
    /// through as argv, so `-s "My Tag` filtered on the tag `"My` and the user
    /// saw only "session ended".
    #[test]
    fn an_unbalanced_quote_in_the_command_is_refused() {
        let (tx, _rx) = log_channel();
        let result = Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            "-c 'logcat -s \"My Tag",
            tx,
            1,
        );
        match result {
            Ok(_) => panic!("an unbalanced quote must not be split on whitespace"),
            Err(e) => assert!(
                e.to_string().contains("unbalanced quotes"),
                "unexpected error: {e}"
            ),
        }
    }

    #[test]
    fn default_commands_split_by_backend() {
        let adb = default_commands(Transport::Adb);
        let hdc = default_commands(Transport::Hdc);
        // logcat + kmsg are adb-only; hilog is hdc-only; no overlap.
        assert!(adb
            .iter()
            .all(|c| c.starts_with("logcat") || c.starts_with("shell")));
        assert!(hdc.iter().all(|c| c.starts_with("hilog")));
        assert!(!adb.is_empty() && !hdc.is_empty());
        assert!(adb.iter().all(|c| !hdc.contains(c)));
        // Kernel-log command sits last in the adb list.
        assert_eq!(adb.last().map(String::as_str), Some("shell cat /proc/kmsg"));
    }

    #[test]
    fn stop_hands_off_stdout_and_stderr_cleanup() {
        let (tx, rx) = crossbeam_channel::bounded(4);
        let mut session = Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            "-c 'printf output; printf error >&2'",
            tx,
            1,
        )
        .expect("shell-backed session should start");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !session.stdout_ended() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            session.stdout_ended(),
            "stdout worker should observe process exit"
        );

        session.stop();

        assert_eq!(rx.try_recv(), Ok((1, "output".into())));
        wait_until(|| session.stderr_text() == "error");
        assert_eq!(session.stderr_text(), "error");
        assert!(session.child.is_none());
        assert!(session.reader_handle.is_none());
        assert!(session.stderr_handle.is_none());
    }

    #[test]
    fn session_epoch_changes_only_future_lines_without_restarting_reader() {
        let gate = std::env::temp_dir().join(format!(
            "lf_epoch_gate_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let script = format!(
            "printf 'before\\n'; while [ ! -e {} ]; do sleep 0.01; done; printf 'after\\n'",
            shlex::try_quote(gate.to_str().unwrap()).unwrap()
        );
        let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
        let (tx, rx) = log_channel();
        let mut session =
            Session::start(Transport::Adb, Some("/bin/sh"), None, &cmd, tx, 1).unwrap();
        let timeout = std::time::Duration::from_secs(5);
        // Leave the first line queued across the epoch change.
        let deadline = std::time::Instant::now() + timeout;
        while rx.is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        session.set_epoch(2);
        std::fs::write(&gate, b"").unwrap();
        assert_eq!(rx.recv_timeout(timeout).unwrap(), (1, "before".into()));
        assert_eq!(rx.recv_timeout(timeout).unwrap(), (2, "after".into()));
        wait_for_reap(&mut session);
        std::fs::remove_file(gate).unwrap();
    }

    #[test]
    fn try_reap_waits_for_complete_stderr_of_a_self_ended_session() {
        let (tx, _rx) = crossbeam_channel::bounded(4);
        let mut session = Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            "-c 'printf \"device offline\" >&2'",
            tx,
            1,
        )
        .expect("shell-backed session should start");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !session.stdout_ended() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(session.stdout_ended(), "stdout reader should finish");

        wait_for_reap(&mut session);
        assert_eq!(
            session.stderr_text(),
            "device offline",
            "reap must join the stderr worker so the reason is complete"
        );
        assert!(session.stderr_handle.is_none(), "stderr worker joined");
        assert!(session.reader_handle.is_none(), "stdout worker joined");
    }

    #[test]
    fn stdout_eof_does_not_block_on_a_running_child_or_lose_late_stderr() {
        let gate = gate_path("stdout_eof");
        let script = format!(
            "exec 1>&-; while [ ! -e {} ]; do sleep 0.01; done; printf 'late error' >&2",
            shlex::try_quote(gate.to_str().unwrap()).unwrap()
        );
        let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
        let (tx, _rx) = log_channel();
        let mut session =
            Session::start(Transport::Adb, Some("/bin/sh"), None, &cmd, tx, 1).unwrap();
        wait_until(|| session.stdout_ended());
        assert!(!child_exited_without_reaping(session.child.as_ref().unwrap()).unwrap());

        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        let worker = thread::spawn(move || {
            let done = session.try_reap().unwrap();
            done_tx.send((done, session)).unwrap();
        });
        let result = done_rx.recv_timeout(std::time::Duration::from_secs(2));
        // Release even on failure, so a regressed blocking wait can unwind.
        std::fs::write(&gate, b"").unwrap();
        let (done, mut session) = result.expect("try_reap blocked waiting for child exit");
        assert!(!done, "stdout EOF must not be treated as process exit");
        worker.join().unwrap();
        wait_for_reap(&mut session);
        assert_eq!(session.stderr_text(), "late error");
        assert!(session.child.is_none());
        assert!(session.try_reap().unwrap(), "completion is idempotent");
        std::fs::remove_file(gate).unwrap();
    }

    #[test]
    fn inherited_stderr_does_not_block_poll_stop_or_drop() {
        for drop_session in [false, true] {
            let gate = gate_path("inherited_stderr");
            let script = format!(
                "exec 1>&-; (while [ ! -e {} ]; do sleep 0.01; done; printf 'descendant error' >&2) & exit 0",
                shlex::try_quote(gate.to_str().unwrap()).unwrap());
            let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
            let (tx, _rx) = log_channel();
            let mut session =
                Session::start(Transport::Adb, Some("/bin/sh"), None, &cmd, tx, 1).unwrap();
            wait_until(|| session.stdout_ended());
            wait_until(|| child_exited_without_reaping(session.child.as_ref().unwrap()).unwrap());
            let stderr = session.stderr.clone();
            let (done_tx, done_rx) = crossbeam_channel::bounded(1);
            let worker = thread::spawn(move || {
                // The direct child has exited, but its descendant still owns
                // stderr. Stop/Drop must terminate that owned descendant and
                // finish pipe cleanup without blocking the caller.
                assert!(!session.try_reap().unwrap());
                if !drop_session {
                    session.stop();
                    session.stop();
                }
                drop(session);
                done_tx.send(()).unwrap();
            });
            let result = done_rx.recv_timeout(std::time::Duration::from_secs(2));
            std::fs::write(&gate, b"").unwrap();
            result.expect("pipe cleanup blocked the caller");
            worker.join().unwrap();
            assert!(
                !stderr.lock().unwrap().contains("descendant error"),
                "an owned descendant must not survive long enough to write late stderr"
            );
            std::fs::remove_file(gate).unwrap();
        }
    }

    /// A descendant holding stderr open must not strand the session.
    ///
    /// Completion used to be gated on the stderr worker reaching EOF, so a
    /// surviving descendant kept `try_reap` returning `false` forever: the UI
    /// never saw the capture end, and the worker plus its 256 KiB buffer were
    /// never released. Diagnostics written before the hang must also already be
    /// readable, since they used to be published only at EOF.
    #[test]
    fn a_descendant_holding_stderr_cannot_strand_a_finished_session() {
        let gate = gate_path("stderr_grace");
        let script = format!(
            "exec 1>&-; printf 'early error' >&2; \
             (while [ ! -e {} ]; do sleep 0.01; done) & exit 0",
            shlex::try_quote(gate.to_str().unwrap()).unwrap()
        );
        let cmd = format!("-c {}", shlex::try_quote(&script).unwrap());
        let (tx, _rx) = log_channel();
        let mut session =
            Session::start(Transport::Adb, Some("/bin/sh"), None, &cmd, tx, 1).unwrap();
        wait_until(|| session.stdout_ended());
        wait_until(|| child_exited_without_reaping(session.child.as_ref().unwrap()).unwrap());

        // Published while the pipe is still held open by the descendant.
        wait_until(|| session.stderr_text() == "early error");
        // The first check only starts the grace period.
        assert!(
            !session.try_reap().unwrap(),
            "completion should not be declared before the grace period"
        );
        assert!(
            session.stderr_handle.is_some(),
            "the stderr worker is still draining the inherited pipe"
        );

        // And completion arrives anyway, without waiting on that pipe.
        wait_for_reap(&mut session);
        assert_eq!(
            session.stderr_text(),
            "early error",
            "diagnostics survive the handoff"
        );
        assert!(session.child.is_none(), "session reports itself finished");

        std::fs::write(&gate, b"").unwrap();
        std::fs::remove_file(gate).unwrap();
    }

    /// A `Read` that replays scripted steps, so a mid-stream I/O error or a
    /// signal-induced `Interrupted` can be injected without a real device.
    enum Step {
        Data(&'static [u8]),
        Err(std::io::ErrorKind),
    }

    struct ScriptedRead {
        steps: Vec<Step>,
        next: usize,
        /// Bytes of the current step not yet handed over.
        pending: &'static [u8],
    }

    impl ScriptedRead {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps,
                next: 0,
                pending: &[],
            }
        }
    }

    impl std::io::Read for ScriptedRead {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            if self.pending.is_empty() {
                let Some(step) = self.steps.get(self.next) else {
                    return Ok(0);
                };
                self.next += 1;
                match step {
                    Step::Data(d) => self.pending = d,
                    Step::Err(kind) => return Err(std::io::Error::from(*kind)),
                }
            }
            let n = self.pending.len().min(out.len());
            out[..n].copy_from_slice(&self.pending[..n]);
            self.pending = &self.pending[n..];
            Ok(n)
        }
    }

    fn collect(reader: ScriptedRead) -> (std::io::Result<()>, Vec<String>) {
        let mut got = Vec::new();
        let outcome = stream_lossy_lines(std::io::BufReader::new(reader), |line| {
            got.push(line);
            true
        });
        (outcome, got)
    }

    #[test]
    fn stream_lossy_lines_surfaces_read_errors_instead_of_ending_quietly() {
        // A genuine I/O failure must not look like a normal end of stream: the
        // caller has to be able to report "capture failed" rather than "ended".
        let (outcome, got) = collect(ScriptedRead::new(vec![
            Step::Data(b"first\n"),
            Step::Err(std::io::ErrorKind::BrokenPipe),
        ]));
        let err = outcome.expect_err("an I/O error must be returned, not swallowed");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(got, vec!["first"], "lines before the failure are kept");
    }

    #[test]
    fn stream_lossy_lines_ends_cleanly_at_eof() {
        let (outcome, got) = collect(ScriptedRead::new(vec![Step::Data(b"only\n")]));
        outcome.expect("EOF is a normal end of stream");
        assert_eq!(got, vec!["only"]);
    }

    #[test]
    fn stream_lossy_lines_keeps_all_lines_across_invalid_utf8() {
        // A stray non-UTF-8 byte (0xFF) sits in the middle line. The old
        // lines()+map_while(ok) path would drop that line AND every line after
        // it. Lossy decoding must keep all three lines and replace the bad byte.
        let mut data = Vec::new();
        data.extend_from_slice(b"first\n");
        data.extend_from_slice(b"bad\xFFbyte\n");
        data.extend_from_slice(b"third\n");

        let (tx, rx) = crossbeam_channel::bounded(16);
        stream_lossy_lines(std::io::Cursor::new(data), |line| {
            tx.send((7, line)).is_ok()
        })
        .expect("reading from a Cursor cannot fail");
        drop(tx);

        let lines: Vec<(u64, String)> = rx.try_iter().collect();
        assert_eq!(lines.len(), 3, "no line should be dropped");
        assert_eq!(lines[0], (7, "first".to_string()));
        assert_eq!(lines[1].0, 7);
        assert!(
            lines[1].1.starts_with("bad") && lines[1].1.ends_with("byte"),
            "bad byte line kept with replacement char: {:?}",
            lines[1].1
        );
        assert!(lines[1].1.contains('\u{FFFD}'), "0xFF → U+FFFD");
        assert_eq!(lines[2], (7, "third".to_string()));
    }

    #[test]
    fn stream_lossy_lines_trims_crlf_and_handles_no_final_newline() {
        let data = b"has\r\nno-newline-tail".to_vec();
        let (tx, rx) = crossbeam_channel::bounded(16);
        stream_lossy_lines(std::io::Cursor::new(data), |line| {
            tx.send((1, line)).is_ok()
        })
        .expect("reading from a Cursor cannot fail");
        drop(tx);
        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(
            lines,
            vec!["has".to_string(), "no-newline-tail".to_string()]
        );
    }

    #[test]
    fn stream_lossy_lines_stops_when_receiver_dropped() {
        // If the ingest side goes away, the reader must stop rather than spin.
        let data = b"a\nb\nc\n".to_vec();
        let (tx, rx) = crossbeam_channel::bounded(16);
        drop(rx);
        stream_lossy_lines(std::io::Cursor::new(data), |line| {
            tx.send((1, line)).is_ok()
        })
        .expect("reading from a Cursor cannot fail");
        // Returning at all (no hang/panic) is the assertion.
    }

    #[test]
    fn log_channel_never_blocks_a_producer_that_is_not_drained() {
        // Nobody receives. A bounded channel would block (or time out) once its
        // capacity was reached, which is exactly the pipe backup this prevents.
        let (tx, _rx) = log_channel();
        for i in 0..100_000 {
            assert!(
                tx.send_timeout(
                    (1u64, format!("line {i}")),
                    std::time::Duration::from_secs(5)
                )
                .is_ok(),
                "the log channel must never block the device reader"
            );
        }
    }

    #[test]
    fn the_reader_never_blocks_and_loses_nothing_when_nobody_drains() {
        // 20k lines with nothing consuming them. A bounded channel would block the
        // reader part-way through, so it would never reach EOF; the unbounded one
        // buffers them all and loses none.
        let (tx, rx) = log_channel();
        let mut session = Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            "-c 'yes line | head -n 20000'",
            tx,
            1,
        )
        .expect("shell-backed session should start");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !session.stdout_ended() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            session.stdout_ended(),
            "the reader must not wait for the log channel"
        );
        wait_for_reap(&mut session);

        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert_eq!(lines.len(), 20_000, "no line may be lost");
        assert!(lines.iter().all(|l| l == "line"), "content must be intact");
    }

    #[test]
    fn paused_capture_drops_lines_but_still_drains_the_stream() {
        // Pause before the child emits: every line is dropped, and the reader must
        // still run to EOF. Stopping the read instead would back adb's pipe up and
        // make the device's logd rotate our logs away.
        let (tx, rx) = crossbeam_channel::bounded(16);
        let mut session = Session::start(
            Transport::Adb,
            Some("/bin/sh"),
            None,
            "-c 'sleep 0.1; printf \"a\\nb\\nc\\n\"'",
            tx,
            1,
        )
        .expect("shell-backed session should start");
        session.set_paused(true);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !session.stdout_ended() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            session.stdout_ended(),
            "a paused reader must still drain to EOF, not stall the pipe"
        );
        wait_for_reap(&mut session);

        let lines: Vec<String> = rx.try_iter().map(|(_, l)| l).collect();
        assert!(
            lines.is_empty(),
            "paused capture must not record the pause window, got {lines:?}"
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    const HELPER_PID_ENV: &str = "LOGFILTER_WINDOWS_TREE_HELPER_PID";

    fn windows_gate_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "lf_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn helper_args(test_name: &str) -> Vec<String> {
        vec![
            "--exact".into(),
            format!("transport::windows_tests::{test_name}"),
            "--ignored".into(),
            "--quiet".into(),
        ]
    }

    fn process_exists(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: pid belongs to a helper process started by this test.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        unsafe { CloseHandle(handle) };
        true
    }

    fn process_is_running(pid: u32) -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
        use windows_sys::Win32::System::Threading::{
            GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: pid belongs to a helper process started by this test.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return false;
        }
        let mut exit_code = 0;
        let ok = unsafe { GetExitCodeProcess(handle, &mut exit_code) };
        unsafe { CloseHandle(handle) };
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }

    fn terminate_process(pid: u32) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, TerminateProcess, PROCESS_TERMINATE,
        };

        // SAFETY: pid belongs to a helper process started by this test.
        let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
        if !handle.is_null() {
            unsafe {
                TerminateProcess(handle, 1);
                CloseHandle(handle);
            }
        }
    }

    struct HelperCleanup {
        pids: Vec<u32>,
        pid_path: PathBuf,
    }

    impl Drop for HelperCleanup {
        fn drop(&mut self) {
            for pid in &self.pids {
                if process_is_running(*pid) {
                    terminate_process(*pid);
                }
            }
            let _ = std::fs::remove_file(&self.pid_path);
        }
    }

    #[test]
    #[ignore = "spawned by the Windows process-tree regression test"]
    fn helper_windows_descendant() {
        thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    #[ignore = "spawned by the Windows process-tree regression test"]
    fn helper_windows_connector() {
        let pid_path = std::env::var_os(HELPER_PID_ENV).expect("helper pid path is configured");
        let descendant = Command::new(std::env::current_exe().unwrap())
            .args(helper_args("helper_windows_descendant"))
            .spawn()
            .unwrap();
        std::fs::write(
            pid_path,
            format!("{}\n{}\n", std::process::id(), descendant.id()),
        )
        .unwrap();
        thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    fn stop_terminates_owned_descendants_and_reaps_the_direct_child() {
        // A separately started process models an already-running adb/hdc daemon.
        // It is not in the capture job and must survive Stop.
        let unrelated = Command::new(std::env::current_exe().unwrap())
            .args(helper_args("helper_windows_descendant"))
            .spawn()
            .unwrap();
        let unrelated_pid = unrelated.id();
        let _unrelated = ChildGuard::new(unrelated);

        let dir = windows_gate_path("windows_owned_process_tree");
        let writer = recording::Writer::create(&dir).unwrap();
        let state = writer.state.clone();
        let pid_path = windows_gate_path("windows_tree_helper_pids");
        let cleanup = HelperCleanup {
            pids: Vec::new(),
            pid_path: pid_path.clone(),
        };
        let exe = std::env::current_exe().unwrap();
        let config = TransportConfig {
            bin: exe.to_string_lossy().into_owned(),
            args: helper_args("helper_windows_connector"),
            list_args: Vec::new(),
            device_flag: "-s".into(),
            list_format: ListFormat::Lines,
            stdout_error_prefixes: Vec::new(),
            list_ignore_prefixes: Vec::new(),
        };
        std::env::set_var(HELPER_PID_ENV, &pid_path);
        let mut session =
            Session::start_recording(config, Some(exe.to_str().unwrap()), None, "", writer)
                .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !pid_path.exists() && std::time::Instant::now() < deadline {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        std::env::remove_var(HELPER_PID_ENV);
        let text = std::fs::read_to_string(&pid_path).expect("helper did not publish its pids");
        let pids: Vec<u32> = text
            .lines()
            .map(|line| line.parse().expect("helper pid must be numeric"))
            .collect();
        let mut cleanup = cleanup;
        cleanup.pids.clone_from(&pids);
        assert_eq!(
            pids.len(),
            2,
            "helper must publish itself and its descendant"
        );
        let direct_pid = pids[0];
        let descendant_pid = pids[1];

        session.stop();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while (process_exists(direct_pid) || process_exists(descendant_pid))
            && std::time::Instant::now() < deadline
        {
            thread::sleep(std::time::Duration::from_millis(5));
        }
        let direct_running = process_exists(direct_pid);
        let descendant_running = process_exists(descendant_pid);
        assert!(!direct_running, "Stop must reap the direct connector child");
        assert!(
            !descendant_running,
            "Stop must terminate descendants owned by the connector"
        );
        assert!(
            process_is_running(unrelated_pid),
            "Stop must not terminate separately managed processes"
        );
        std::fs::remove_file(&state.path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
