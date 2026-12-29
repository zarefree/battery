//! Win32 platform services used by the taskbar app and the device layer.

pub mod logging {
    //! Tiny append-only file logger. The app has no console in release builds.
    //!
    //! The log lives next to `Battery.exe` as `Battery.log`; once it exceeds 2 MB it is
    //! rotated to `Battery.log.old`.

    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
    /// After a rotation/reopen failure, keep using the current handle (or drop lines if there is
    /// no handle) and retry later instead of repeating filesystem work on every single log line.
    const RETRY_AFTER: Duration = Duration::from_secs(60);

    struct Logger {
        path: PathBuf,
        file: Option<File>,
        bytes: u64,
        retry_at: Option<Instant>,
    }

    impl Logger {
        fn open(path: PathBuf) -> Self {
            match open_log(&path) {
                Some(file) => {
                    let bytes = file.metadata().map_or(0, |meta| meta.len());
                    Self {
                        path,
                        file: Some(file),
                        bytes,
                        retry_at: None,
                    }
                }
                None => Self {
                    path,
                    file: None,
                    bytes: 0,
                    retry_at: Some(Instant::now() + RETRY_AFTER),
                },
            }
        }

        fn ensure_open(&mut self, now: Instant) -> bool {
            if self.file.is_some() {
                return true;
            }
            if self.retry_at.is_some_and(|retry| now < retry) {
                return false;
            }
            match open_log(&self.path) {
                Some(file) => {
                    self.bytes = file.metadata().map_or(0, |meta| meta.len());
                    self.file = Some(file);
                    self.retry_at = None;
                    true
                }
                None => {
                    self.retry_at = Some(now + RETRY_AFTER);
                    false
                }
            }
        }

        fn write_line(&mut self, line: &str) {
            let now = Instant::now();
            if !self.ensure_open(now) {
                return;
            }
            let write_failed = {
                let Some(file) = self.file.as_mut() else {
                    return;
                };
                if file.write_all(line.as_bytes()).is_err() {
                    true
                } else {
                    let _ = file.flush();
                    self.bytes = self.bytes.saturating_add(line.len() as u64);
                    false
                }
            };
            if write_failed {
                self.file = None;
                self.bytes = 0;
                self.retry_at = Some(now + RETRY_AFTER);
                return;
            }
            if self.bytes > MAX_LOG_BYTES && self.retry_at.is_none_or(|retry| now >= retry) {
                self.rotate(now);
            }
        }

        fn rotate(&mut self, now: Instant) {
            let old = self.path.with_extension("log.old");
            match std::fs::remove_file(&old) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    // The old file may be held open by another program. Keep the active log open
                    // and try again later rather than closing/reopening on every line.
                    self.retry_at = Some(now + RETRY_AFTER);
                    return;
                }
            }
            // Windows can only rename the log after our handle is closed.
            self.file = None;
            self.bytes = 0;
            if std::fs::rename(&self.path, &old).is_err() {
                self.file = open_log(&self.path);
                self.bytes = self
                    .file
                    .as_ref()
                    .and_then(|file| file.metadata().ok())
                    .map_or(0, |meta| meta.len());
                self.retry_at = Some(now + RETRY_AFTER);
                return;
            }
            match open_log(&self.path) {
                Some(file) => {
                    self.file = Some(file);
                    self.bytes = 0;
                    self.retry_at = None;
                }
                None => {
                    self.retry_at = Some(now + RETRY_AFTER);
                }
            }
        }
    }

    static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

    fn open_log(path: &Path) -> Option<File> {
        OpenOptions::new().create(true).append(true).open(path).ok()
    }

    pub fn init() {
        let path = log_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }

        rotate_if_needed(&path);

        let _ = LOGGER.set(Mutex::new(Logger::open(path.clone())));

        std::panic::set_hook(Box::new(|info| {
            let location = info
                .location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_else(|| "unknown location".to_owned());
            let thread = std::thread::current();
            let thread = thread.name().unwrap_or("unnamed");
            error(&format!("panic in thread '{thread}' at {location}: {info}"));
        }));

        info(&format!("logger initialized: {}", path.display()));
    }

    fn log_path() -> PathBuf {
        // Keep the log next to the executable so the portable folder is self-contained.
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Battery.log")
    }

    pub fn info(message: &str) {
        write("INFO", message);
    }

    pub fn warn(message: &str) {
        write("WARN", message);
    }

    pub fn error(message: &str) {
        write("ERROR", message);
    }

    fn write(level: &str, message: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let line = format!(
            "[{}.{:03}] [{level}] {message}\n",
            now.as_secs(),
            now.subsec_millis()
        );

        #[cfg(debug_assertions)]
        eprint!("{line}");

        let Some(lock) = LOGGER.get() else {
            return;
        };
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.write_line(&line);
    }

    fn rotate_if_needed(path: &Path) {
        let too_big = std::fs::metadata(path)
            .map(|m| m.len() > MAX_LOG_BYTES)
            .unwrap_or(false);
        if !too_big {
            return;
        }

        let old = path.with_extension("log.old");
        match std::fs::remove_file(&old) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return,
        }
        let _ = std::fs::rename(path, old);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn log_file_sits_next_to_the_executable() {
            let exe = std::env::current_exe().expect("current exe path");
            let expected = exe.parent().expect("exe parent").join("Battery.log");
            assert_eq!(log_path(), expected);
        }

        #[test]
        fn oversized_log_rotates_and_continues_in_a_fresh_file() {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            let dir = std::env::temp_dir()
                .join(format!("battery-log-test-{}-{nonce:x}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("create log test dir");
            let path = dir.join("Battery.log");
            let old = path.with_extension("log.old");
            std::fs::write(&path, vec![b'x'; (MAX_LOG_BYTES + 1) as usize])
                .expect("write oversized log");

            let mut logger = Logger::open(path.clone());
            logger.write_line("first\n");
            assert!(old.is_file());
            assert_eq!(std::fs::read(&path).expect("fresh log"), b"");
            assert!(std::fs::metadata(&old).expect("rotated log metadata").len() > MAX_LOG_BYTES);

            logger.write_line("second\n");
            assert_eq!(
                std::fs::read_to_string(&path).expect("fresh log text"),
                "second\n"
            );
            drop(logger);
            assert!(
                std::fs::read(&old)
                    .expect("rotated log contents")
                    .ends_with(b"first\n")
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

pub mod util {
    //! Small helpers shared by the Razer driver and the UI.
    use std::time::Duration;

    pub fn from_wide(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    pub fn hex4(v: u16) -> String {
        format!("{v:04X}")
    }

    pub fn clamp100(v: i32) -> i32 {
        v.clamp(0, 100)
    }

    pub fn sleep_ms(ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
}

pub mod autostart {
    //! Optional per-user autostart. Autostart is off by default. Enabling it from the card while
    //! elevated registers a highest-privilege Task Scheduler task, so later sign-ins start the app
    //! without a UAC prompt. No Run-key fallback is used.
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::io::{Read, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, LookupAccountSidW, PSID, SID_NAME_USE, TOKEN_ELEVATION, TOKEN_QUERY,
        TOKEN_USER, TokenElevation, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PWSTR;

    use crate::logging;

    const TASK_NAME: &str = "Battery";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// Upper bound for one `schtasks.exe` call. The UI worker watchdog is longer, so a hung
    /// helper is killed and reported from the worker instead of lingering as an orphan process.
    const TOOL_TIMEOUT: Duration = Duration::from_secs(15);

    /// The three states the card can safely act on. `On` means the task is present *and* usable:
    /// enabled and pointing at the current executable. `Off` covers both a missing task and a
    /// disabled or stale one, because either way clicking the switch should create a fresh task.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum AutostartState {
        On,
        Off,
        /// The task service could not be queried reliably. Do not infer the current state.
        Unknown,
    }

    static TASK_CACHE: OnceLock<Mutex<Option<AutostartState>>> = OnceLock::new();

    fn task_cache() -> &'static Mutex<Option<AutostartState>> {
        TASK_CACHE.get_or_init(|| Mutex::new(None))
    }

    /// Records a result that is known to belong to the current task state. Background queries must
    /// not call this directly: the UI discards a stale query result first.
    pub fn remember_task(state: AutostartState) {
        let mut cache = task_cache().lock().unwrap_or_else(|e| e.into_inner());
        *cache = Some(state);
    }

    /// Last known task state, or `None` until the first background query finishes.
    pub fn cached_task() -> Option<AutostartState> {
        let cache = task_cache().lock().unwrap_or_else(|e| e.into_inner());
        *cache
    }

    /// Whether the current process already has an elevated token.
    pub fn is_elevated() -> bool {
        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elevation = TOKEN_ELEVATION::default();
            let mut returned = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elevation.TokenIsElevated != 0
        }
    }

    /// Absolute path to a Windows system tool. Never let `Command` search the executable's own
    /// directory (or the current directory) for a tool that runs with the app's elevated token.
    fn system_tool(name: &str) -> PathBuf {
        let mut buf = vec![0u16; 260];
        loop {
            let n = unsafe { GetSystemDirectoryW(Some(buf.as_mut_slice())) } as usize;
            if n == 0 {
                // Should not happen, but never fall back to a bare filename.
                let root = std::env::var_os("SystemRoot")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
                return root.join("System32").join(name);
            }
            if n < buf.len() {
                let dir = String::from_utf16_lossy(&buf[..n]);
                return Path::new(&dir).join(name);
            }
            buf.resize(n + 1, 0);
        }
    }

    fn drain_pipe(
        mut pipe: impl Read + Send + 'static,
    ) -> Option<std::thread::JoinHandle<Vec<u8>>> {
        std::thread::Builder::new()
            .name("battery-schtasks-pipe".to_owned())
            .spawn(move || {
                let mut buf = Vec::new();
                let _ = pipe.read_to_end(&mut buf);
                buf
            })
            .ok()
    }

    /// Runs `schtasks.exe` with piped output and a hard timeout. Pipes are drained on dedicated
    /// threads so a large output cannot deadlock the child, and a timeout kills and reaps it.
    fn run_schtasks(args: &[&str], timeout: Duration) -> Result<Output, String> {
        let tool = system_tool("schtasks.exe");
        let mut child = Command::new(&tool)
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("failed to start {}: {error}", tool.display()))?;
        let stdout = child.stdout.take().map(drain_pipe);
        let stderr = child.stderr.take().map(drain_pipe);
        if stdout.as_ref().is_some_and(Option::is_none)
            || stderr.as_ref().is_some_and(Option::is_none)
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err("failed to start schtasks output drain thread".to_owned());
        }
        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("schtasks timed out after {}s", timeout.as_secs()));
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("failed to wait for schtasks: {error}"));
                }
            }
        };
        let stdout = stdout
            .flatten()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        let stderr = stderr
            .flatten()
            .and_then(|handle| handle.join().ok())
            .unwrap_or_default();
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    fn run_task_tool(args: &[&str]) -> bool {
        let command_line = args.join(" ");
        match run_schtasks(args, TOOL_TIMEOUT) {
            Ok(output) => {
                let ok = output.status.success();
                if ok {
                    logging::info(&format!("schtasks {command_line} -> success"));
                } else {
                    logging::warn(&format!(
                        "schtasks {command_line} -> failed (status={}, code={:?}): {}",
                        output.status,
                        output.status.code(),
                        String::from_utf8_lossy(&output.stderr).trim()
                    ));
                }
                ok
            }
            Err(error) => {
                logging::error(&format!("failed to run schtasks {command_line}: {error}"));
                false
            }
        }
    }

    /// Queries the scheduled task. This starts an external process and must be called from a worker
    /// thread, never while rendering the card. XML is used so a task that exists but is disabled or
    /// points at an old executable is not shown as working autostart.
    pub fn query_task(exe: &Path) -> AutostartState {
        let output = match run_schtasks(&["/Query", "/TN", TASK_NAME, "/XML"], TOOL_TIMEOUT) {
            Ok(output) => output,
            Err(error) => {
                logging::error(&format!("failed to query schtasks: {error}"));
                return AutostartState::Unknown;
            }
        };
        let state = if !output.status.success() {
            logging::warn(&format!(
                "schtasks query for task {TASK_NAME} failed (status={}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
            query_failure_state()
        } else {
            let xml = decode_task_output(&output.stdout);
            state_from_task_xml(&xml, exe)
        };
        logging::info(&format!("autostart state for {}: {state:?}", exe.display()));
        state
    }

    fn query_failure_state() -> AutostartState {
        // `schtasks` uses the same failure exit code for "task not found" and for task-service
        // errors. The task file lets us distinguish a genuinely absent task from a failed query.
        let file_exists = task_file_exists();
        match file_exists {
            Some(false) => AutostartState::Off,
            Some(true) | None => {
                logging::warn(&format!(
                    "schtasks query failed and task absence is not confirmed (task_file_exists={file_exists:?}); autostart state unknown"
                ));
                AutostartState::Unknown
            }
        }
    }

    fn task_file_exists() -> Option<bool> {
        let root = std::env::var_os("SystemRoot")?;
        let path = Path::new(&root)
            .join("System32")
            .join("Tasks")
            .join(TASK_NAME);
        match std::fs::metadata(path) {
            Ok(_) => Some(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
            Err(_) => None,
        }
    }

    fn decode_task_output(bytes: &[u8]) -> String {
        // `schtasks /XML` normally writes UTF-8 bytes even though its declaration says UTF-16.
        // Accept UTF-16 input as well so a different Windows build cannot turn every query into an
        // "unknown" result.
        if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            return String::from_utf16_lossy(&units);
        }
        if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes(*pair))
                .collect();
            return String::from_utf16_lossy(&units);
        }
        let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn element_text<'a>(xml: &'a str, open: &str, close: &str) -> Option<&'a str> {
        let start = xml.find(open)? + open.len();
        let end = xml[start..].find(close)? + start;
        Some(&xml[start..end])
    }

    fn xml_unescape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(pos) = rest.find('&') {
            out.push_str(&rest[..pos]);
            rest = &rest[pos..];
            let mut replaced = false;
            for (entity, literal) in [
                ("&amp;", '&'),
                ("&lt;", '<'),
                ("&gt;", '>'),
                ("&quot;", '"'),
                ("&apos;", '\''),
            ] {
                if let Some(tail) = rest.strip_prefix(entity) {
                    out.push(literal);
                    rest = tail;
                    replaced = true;
                    break;
                }
            }
            if !replaced {
                out.push('&');
                rest = &rest[1..];
            }
        }
        out.push_str(rest);
        out.trim().to_string()
    }

    fn same_exe_path(actual: &str, expected: &str) -> bool {
        let normalize = |value: &str| value.trim().trim_matches('"').replace('/', "\\");
        normalize(actual).eq_ignore_ascii_case(&normalize(expected))
    }

    fn state_from_task_xml(xml: &str, exe: &Path) -> AutostartState {
        if !xml.contains("<Task") || !xml.contains("</Task>") {
            return AutostartState::Unknown;
        }
        let lower = xml.to_ascii_lowercase();
        let Some(command) = element_text(xml, "<Command>", "</Command>") else {
            return AutostartState::Unknown;
        };
        // A task with this name pointing at our exe is only usable autostart if it still has a
        // logon trigger. `schtasks /Query /XML` omits `<Enabled>true</Enabled>` and keeps only a
        // disabled flag, so presence of the trigger plus absence of any disabled marker is the
        // reliable check for the exported XML.
        if !lower.contains("<logontrigger>") {
            return AutostartState::Off;
        }
        if !same_exe_path(&xml_unescape(command), &exe.to_string_lossy()) {
            return AutostartState::Off;
        }
        if lower.contains("<enabled>false</enabled>") {
            return AutostartState::Off;
        }
        AutostartState::On
    }

    /// Account name of the user that owns the current process token. This is the account the
    /// elevated process actually runs as, which can differ from `USERNAME`/`USERDOMAIN` when UAC
    /// was satisfied with another administrator's credentials or the environment was customized.
    fn token_account() -> Option<String> {
        unsafe {
            let mut token = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                let _ = CloseHandle(token);
                return None;
            }
            // u64 backing keeps the TOKEN_USER/SID buffer pointer-aligned.
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            let got = GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                needed,
                &mut needed,
            );
            let _ = CloseHandle(token);
            got.ok()?;
            let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
            let sid: PSID = token_user.User.Sid;
            if sid.is_invalid() {
                return None;
            }

            let mut name_len = 0u32;
            let mut domain_len = 0u32;
            let mut use_kind = SID_NAME_USE::default();
            let _ = LookupAccountSidW(
                None,
                sid,
                None,
                &mut name_len,
                None,
                &mut domain_len,
                &mut use_kind,
            );
            if name_len == 0 {
                return None;
            }
            let mut name = vec![0u16; name_len as usize];
            let mut domain = vec![0u16; domain_len as usize];
            LookupAccountSidW(
                None,
                sid,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                (!domain.is_empty()).then_some(PWSTR(domain.as_mut_ptr())),
                &mut domain_len,
                &mut use_kind,
            )
            .ok()?;
            let user = super::util::from_wide(&name);
            if user.is_empty() {
                return None;
            }
            let domain = super::util::from_wide(&domain);
            Some(if domain.is_empty() {
                user
            } else {
                format!("{domain}\\{user}")
            })
        }
    }

    fn task_account() -> Option<String> {
        if let Some(account) = token_account() {
            return Some(account);
        }
        logging::warn(
            "could not read the account from the process token; falling back to USERNAME/USERDOMAIN",
        );
        let user = std::env::var("USERNAME").ok().filter(|s| !s.is_empty())?;
        let domain = std::env::var("USERDOMAIN").unwrap_or_default();
        Some(if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        })
    }

    fn xml_escape(value: &str) -> String {
        let mut out = String::with_capacity(value.len());
        for ch in value.chars() {
            match ch {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                '"' => out.push_str("&quot;"),
                '\'' => out.push_str("&apos;"),
                _ => out.push(ch),
            }
        }
        out
    }

    fn task_xml(exe: &Path, user: &str) -> String {
        let command = xml_escape(&exe.display().to_string());
        let working_dir = xml_escape(
            &exe.parent()
                .unwrap_or_else(|| Path::new("."))
                .display()
                .to_string(),
        );
        let user = xml_escape(user);
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Battery 开机自启动</Description>
    <URI>\Battery</URI>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
      <UserId>{user}</UserId>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <WorkingDirectory>{working_dir}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"#
        )
    }

    struct TempTaskXml {
        path: PathBuf,
        /// Read-only handle kept open while `schtasks` consumes the file. Its share mode allows
        /// readers but denies writers and deletion, closing the post-write tampering window.
        file: Option<File>,
    }

    impl TempTaskXml {
        fn create(bytes: &[u8]) -> Option<Self> {
            let dir = std::env::temp_dir();
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos());
            for attempt in 0..16 {
                let path = dir.join(format!(
                    "battery-task-{}-{nonce:x}-{attempt}.xml",
                    std::process::id()
                ));
                // CREATE_NEW prevents following a pre-created link or overwriting an existing
                // file. Exclusive sharing while writing keeps other processes out until the
                // bytes are complete, and the reopen/verify below catches a swap in between.
                let mut writer = match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .open(&path)
                {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return None,
                };
                let wrote = writer.write_all(bytes).and_then(|()| writer.flush());
                drop(writer);
                if wrote.is_err() {
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                let mut file = match OpenOptions::new()
                    .read(true)
                    .share_mode(FILE_SHARE_READ.0)
                    .open(&path)
                {
                    Ok(file) => file,
                    Err(_) => {
                        let _ = std::fs::remove_file(&path);
                        return None;
                    }
                };
                let mut written = Vec::with_capacity(bytes.len() + 1);
                if file.read_to_end(&mut written).is_err() || written != bytes {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                return Some(Self {
                    path,
                    file: Some(file),
                });
            }
            None
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempTaskXml {
        fn drop(&mut self) {
            // Close the read-only handle first so Windows allows the delete.
            self.file.take();
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn create_task(exe: &Path) -> bool {
        let Some(user) = task_account() else {
            logging::error(
                "cannot create autostart task: unable to determine current user account",
            );
            return false;
        };
        let xml = task_xml(exe, &user);

        // Task Scheduler expects a Unicode XML file. A UTF-16LE BOM avoids any dependency on the
        // user's system code page.
        let mut bytes = Vec::with_capacity(xml.len() * 2 + 2);
        bytes.extend_from_slice(&[0xFF, 0xFE]);
        for unit in xml.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let Some(xml_file) = TempTaskXml::create(&bytes) else {
            logging::error("cannot create autostart task: failed to write temporary task XML");
            return false;
        };
        let xml_arg = xml_file.path().to_string_lossy().into_owned();
        let ok = run_task_tool(&["/Create", "/TN", TASK_NAME, "/XML", xml_arg.as_str(), "/F"]);
        // `xml_file` closes the handle and removes the file on drop, including on unwind.
        ok
    }

    fn delete_task() -> bool {
        run_task_tool(&["/Delete", "/F", "/TN", TASK_NAME])
    }

    /// Cached autostart state for drawing. Unknown and off both render as off.
    pub fn autostart_enabled() -> bool {
        cached_task() == Some(AutostartState::On)
    }

    /// Adds or removes autostart. Enabling requires elevation because the task must run with the
    /// highest available token. Disabling only removes the task. This function intentionally does not
    /// update the shared cache: the UI applies the result only if its request is still current.
    pub fn set_autostart(exe: &Path, on: bool) -> bool {
        logging::info(&format!("set autostart: on={on} exe={}", exe.display()));
        if on {
            if !is_elevated() {
                logging::error("cannot enable autostart: process is not elevated");
                return false;
            }
            if !create_task(exe) {
                logging::error("failed to create autostart task");
                return false;
            }
            logging::info("autostart task created");
            true
        } else if delete_task() {
            // A successful delete is authoritative. Only a failed delete needs a query to tell a
            // missing task apart from a real task-service error.
            logging::info("autostart task deleted");
            true
        } else {
            let state = query_task(exe);
            // A failed delete followed by an Off query only means "already absent" when the task
            // file is actually gone. A disabled or stale task still exists on disk and must not be
            // reported as successfully disabled.
            let task_exists = task_file_exists();
            let ok = state == AutostartState::Off && task_exists == Some(false);
            if ok {
                logging::info("autostart task is already absent");
            } else {
                logging::warn(&format!(
                    "failed to delete autostart task (query state={state:?}, task_file_exists={task_exists:?})"
                ));
            }
            ok
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{AutostartState, TempTaskXml, state_from_task_xml, system_tool, token_account};
        use std::path::Path;

        const EXE: &str = r"C:\Apps\Battery.exe";

        fn task_xml(command: &str, settings: &str) -> String {
            format!(
                r#"<Task version="1.2"><Triggers><LogonTrigger><Enabled>true</Enabled></LogonTrigger></Triggers><Settings>{settings}</Settings><Actions><Exec><Command>{command}</Command></Exec></Actions></Task>"#
            )
        }

        #[test]
        fn enabled_task_with_the_current_exe_is_on() {
            assert_eq!(
                state_from_task_xml(&task_xml(EXE, ""), Path::new(EXE)),
                AutostartState::On
            );
        }

        #[test]
        fn disabled_task_is_off() {
            assert_eq!(
                state_from_task_xml(&task_xml(EXE, "<Enabled>false</Enabled>"), Path::new(EXE)),
                AutostartState::Off
            );
        }

        #[test]
        fn task_without_a_logon_trigger_is_off() {
            let xml = format!(
                r#"<Task version="1.2"><Actions><Exec><Command>{EXE}</Command></Exec></Actions></Task>"#
            );
            assert_eq!(
                state_from_task_xml(&xml, Path::new(EXE)),
                AutostartState::Off
            );
        }

        #[test]
        fn stale_or_malformed_task_is_not_on() {
            assert_eq!(
                state_from_task_xml(&task_xml(r"C:\Old\Battery.exe", ""), Path::new(EXE)),
                AutostartState::Off
            );
            assert_eq!(
                state_from_task_xml("<Task></Task>", Path::new(EXE)),
                AutostartState::Unknown
            );
            assert_eq!(
                state_from_task_xml("not task xml", Path::new(EXE)),
                AutostartState::Unknown
            );
        }

        #[test]
        fn task_xml_path_is_unescaped_and_compared_case_insensitively() {
            assert_eq!(
                state_from_task_xml(
                    &task_xml(r"c:\A&amp;B\BATTERY.EXE", ""),
                    Path::new(r"C:\A&B\Battery.exe")
                ),
                AutostartState::On
            );
        }

        #[test]
        fn task_xml_temp_files_are_created_fresh_and_removed() {
            let first = TempTaskXml::create(b"first").expect("first temp XML");
            let second = TempTaskXml::create(b"second").expect("second temp XML");
            assert_ne!(first.path(), second.path());
            assert!(first.path().is_file());
            assert!(second.path().is_file());
            assert_eq!(
                std::fs::read(first.path()).expect("read temp XML"),
                b"first"
            );
            let first_path = first.path().to_path_buf();
            let second_path = second.path().to_path_buf();
            drop(first);
            assert!(!first_path.exists());
            drop(second);
            assert!(!second_path.exists());
        }

        #[test]
        fn schtasks_is_resolved_to_the_system_directory() {
            let tool = system_tool("schtasks.exe");
            assert!(tool.is_absolute());
            assert!(tool.is_file());
        }

        #[test]
        fn token_account_can_be_read_from_the_process_token() {
            let account = token_account().expect("current token account");
            assert!(!account.is_empty());
            assert!(!account.contains('\0'));
        }
    }
}

pub mod ui {
    //! Small Win32 helpers: colours, background polling and autostart.
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub use super::autostart::AutostartState;
    use windows::Win32::Foundation::{COLORREF, HWND};

    pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
        COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
    }

    pub fn split(c: COLORREF) -> (u8, u8, u8) {
        (c.0 as u8, (c.0 >> 8) as u8, (c.0 >> 16) as u8)
    }

    // ---- background polling ------------------------------------------------------------------------

    /// A hung HID stack can leave an old worker blocked in kernel I/O after the UI watchdog has
    /// released its poll generation. Cap the number of simultaneous poll workers so repeated
    /// timeouts cannot keep allocating threads and device handles without bound; the UI retry
    /// backoff keeps checking until a slot is free again.
    const MAX_ACTIVE_POLL_WORKERS: usize = 4;
    static ACTIVE_POLL_WORKERS: AtomicUsize = AtomicUsize::new(0);

    struct ActivePollGuard;

    impl Drop for ActivePollGuard {
        fn drop(&mut self) {
            ACTIVE_POLL_WORKERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn try_acquire_poll_slot() -> bool {
        ACTIVE_POLL_WORKERS
            .try_update(Ordering::AcqRel, Ordering::Acquire, |active| {
                (active < MAX_ACTIVE_POLL_WORKERS).then_some(active + 1)
            })
            .is_ok()
    }

    /// Runs a device poll on a worker thread and posts a result ticket.
    ///
    /// The payload is `(generation, Some(devices))`, or `(generation, None)` when the driver panicked.
    /// Returning false means the worker could not be started (thread creation failed or too many
    /// earlier workers are still blocked); the caller must clear its busy flag. Generation matching
    /// in the UI also lets a watchdog ignore a worker that never returns.
    pub fn poll_async(hwnd: HWND, msg: u32, rescan: bool, generation: u64) -> bool {
        if !try_acquire_poll_slot() {
            crate::logging::warn(&format!(
                "device poll worker limit reached ({MAX_ACTIVE_POLL_WORKERS}); previous workers are still blocked"
            ));
            return false;
        }
        let started = super::window_results::spawn(hwnd, msg, move || {
            let _guard = ActivePollGuard;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                crate::device::poll_devices(rescan)
            }));
            if result.is_err() {
                crate::logging::error(&format!(
                    "device poll worker panicked (generation={generation}, rescan={rescan})"
                ));
            }
            (generation, result.ok())
        });
        if !started {
            // The closure never ran, so return the reserved slot here.
            ACTIVE_POLL_WORKERS.fetch_sub(1, Ordering::AcqRel);
        }
        started
    }

    // ---- autostart ---------------------------------------------------------------------------------

    pub fn exe_path() -> String {
        if let Ok(exe) = std::env::current_exe() {
            return exe.to_string_lossy().into_owned();
        }
        // Fallback if the process image path cannot be queried: grow the buffer instead of
        // silently truncating at 1024 UTF-16 units.
        let mut buf = vec![0u16; 1024];
        loop {
            let n = unsafe {
                windows::Win32::System::LibraryLoader::GetModuleFileNameW(None, &mut buf)
            } as usize;
            if n == 0 {
                return String::new();
            }
            if n < buf.len() {
                return super::util::from_wide(&buf[..n]);
            }
            buf.resize(buf.len().saturating_mul(2), 0);
        }
    }

    /// Cached state for drawing the switch; never starts the Task Scheduler query.
    pub fn autostart_enabled() -> bool {
        super::autostart::autostart_enabled()
    }

    /// Cached state for deciding what the switch click should do, or `None` while the first query runs.
    pub fn autostart_known() -> Option<AutostartState> {
        super::autostart::cached_task()
    }

    /// Runs the blocking query. The caller must use this only from a background thread.
    pub fn query_autostart() -> AutostartState {
        super::autostart::query_task(Path::new(&exe_path()))
    }

    /// Accepts the result of the newest query (stale results must be filtered by the caller).
    pub fn remember_autostart(state: AutostartState) {
        super::autostart::remember_task(state);
    }

    /// Runs the blocking Task Scheduler create/delete. The caller must use this only from a worker
    /// and apply the returned result to the cached state only if its request is still current.
    pub fn set_autostart(on: bool) -> bool {
        super::autostart::set_autostart(std::path::Path::new(&exe_path()), on)
    }
}

pub mod window_results {
    //! Process-local results for Win32 window notifications. The message carries only a ticket.
    use std::any::Any;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

    use crate::logging;

    #[derive(Clone, Copy)]
    struct WindowTarget {
        hwnd: usize,
        generation: usize,
    }

    type Payload = Box<dyn Any + Send>;

    struct Inbox {
        generation: usize,
        pending: BTreeMap<usize, (u32, Payload)>,
    }

    struct Inboxes {
        windows: BTreeMap<usize, Inbox>,
        next_id: usize,
    }

    impl Inboxes {
        const fn new() -> Self {
            Self {
                windows: BTreeMap::new(),
                next_id: 0,
            }
        }

        fn next_id(&mut self) -> usize {
            self.next_id = self
                .next_id
                .checked_add(1)
                .expect("window notification IDs exhausted");
            self.next_id
        }

        fn open(&mut self, hwnd: usize) {
            if self.windows.contains_key(&hwnd) {
                return;
            }
            let generation = self.next_id();
            self.windows.insert(
                hwnd,
                Inbox {
                    generation,
                    pending: BTreeMap::new(),
                },
            );
        }

        fn close(&mut self, hwnd: usize) -> Option<Inbox> {
            self.windows.remove(&hwnd)
        }

        fn target(&self, hwnd: usize) -> Option<WindowTarget> {
            self.windows.get(&hwnd).map(|inbox| WindowTarget {
                hwnd,
                generation: inbox.generation,
            })
        }

        fn enqueue(
            &mut self,
            target: WindowTarget,
            msg: u32,
            value: Payload,
        ) -> Result<usize, Payload> {
            if self
                .windows
                .get(&target.hwnd)
                .is_none_or(|inbox| inbox.generation != target.generation)
            {
                return Err(value);
            }
            let ticket = self.next_id();
            self.windows
                .get_mut(&target.hwnd)
                .unwrap()
                .pending
                .insert(ticket, (msg, value));
            Ok(ticket)
        }

        fn take<T: Send + 'static>(&mut self, hwnd: usize, msg: u32, ticket: usize) -> Option<T> {
            let pending = &mut self.windows.get_mut(&hwnd)?.pending;
            let (expected_msg, value) = pending.get(&ticket)?;
            if *expected_msg != msg || !value.is::<T>() {
                return None;
            }
            let (_, value) = pending.remove(&ticket)?;
            value.downcast::<T>().ok().map(|value| *value)
        }

        fn pending(&self, target: WindowTarget, ticket: usize) -> bool {
            self.windows.get(&target.hwnd).is_some_and(|inbox| {
                inbox.generation == target.generation && inbox.pending.contains_key(&ticket)
            })
        }
    }

    static INBOXES: Mutex<Inboxes> = Mutex::new(Inboxes::new());
    /// How long a worker waits before retrying a completion message that Windows refused to post
    /// (normally because the destination thread's message queue is full).
    const POST_RETRY_DELAY: Duration = Duration::from_millis(2);

    fn lock_inboxes() -> std::sync::MutexGuard<'static, Inboxes> {
        lock_inboxes_of(&INBOXES)
    }

    fn lock_inboxes_of(inboxes: &Mutex<Inboxes>) -> std::sync::MutexGuard<'_, Inboxes> {
        inboxes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a window before any background work starts.
    pub fn open(hwnd: HWND) {
        lock_inboxes().open(hwnd.0 as usize);
    }

    /// Drops undelivered results and invalidates targets captured by existing workers.
    pub fn close(hwnd: HWND) {
        let inbox = lock_inboxes().close(hwnd.0 as usize);
        drop(inbox);
    }

    /// Posts a worker result, retrying while the destination queue is full instead of dropping
    /// the ticket. The inbox stays locked across the presence check and each post attempt so
    /// `close()` cannot race a successful post; the lock is released while waiting between
    /// retries so shutdown and the UI thread are never blocked. A closed window removes the
    /// pending ticket under the same lock, which ends the retry loop with the payload already
    /// discarded.
    /// Returns true once the ticket was posted, or false when the destination window closed
    /// before or during the retry loop (the pending payload is removed with the inbox).
    fn post_to<T: Send + 'static>(
        target_inboxes: &Mutex<Inboxes>,
        target: WindowTarget,
        msg: u32,
        value: T,
        mut post: impl FnMut(HWND, u32, usize) -> bool,
        mut wait: impl FnMut(),
    ) -> bool {
        let mut inboxes = lock_inboxes_of(target_inboxes);
        let ticket = match inboxes.enqueue(target, msg, Box::new(value)) {
            Ok(ticket) => ticket,
            Err(value) => {
                drop(inboxes);
                drop(value);
                return false;
            }
        };
        let hwnd = HWND(target.hwnd as *mut _);
        loop {
            if !inboxes.pending(target, ticket) {
                // The window closed while we were waiting; the payload is already gone.
                return false;
            }
            if post(hwnd, msg, ticket) {
                return true;
            }
            drop(inboxes);
            wait();
            inboxes = lock_inboxes_of(target_inboxes);
        }
    }

    impl WindowTarget {
        fn post<T: Send + 'static>(self, msg: u32, value: T) {
            let rejected = Cell::new(0usize);
            let posted = post_to(
                &INBOXES,
                self,
                msg,
                value,
                |hwnd, msg, ticket| {
                    if unsafe { PostMessageW(Some(hwnd), msg, WPARAM(ticket), LPARAM(0)) }.is_ok() {
                        true
                    } else {
                        rejected.set(rejected.get() + 1);
                        if rejected.get() == 1 {
                            logging::warn(&format!(
                                "window result post rejected (msg=0x{msg:X}, hwnd=0x{:X}); retrying until the queue accepts it",
                                self.hwnd
                            ));
                        }
                        false
                    }
                },
                || std::thread::sleep(POST_RETRY_DELAY),
            );
            if rejected.get() > 0 {
                if posted {
                    logging::info(&format!(
                        "window result post succeeded after {} rejection(s) (msg=0x{msg:X}, hwnd=0x{:X})",
                        rejected.get(),
                        self.hwnd
                    ));
                } else {
                    logging::info(&format!(
                        "window result post abandoned after {} rejection(s) (msg=0x{msg:X}, hwnd=0x{:X}); destination closed",
                        rejected.get(),
                        self.hwnd
                    ));
                }
            }
        }
    }

    /// Starts a worker and posts its result. Returns false when the window is gone or the worker
    /// could not be created, so the caller can release any busy state instead of waiting forever.
    pub fn spawn<T: Send + 'static>(
        hwnd: HWND,
        msg: u32,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> bool {
        let Some(target) = lock_inboxes().target(hwnd.0 as usize) else {
            return false;
        };
        let thread_name = format!("battery-worker-{msg:#x}");
        let result = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || target.post(msg, work()));
        if let Err(error) = &result {
            logging::error(&format!(
                "failed to spawn worker thread for message 0x{msg:X}: {error}"
            ));
        }
        result.is_ok()
    }

    /// Takes a ticket once, only from its destination window and message handler.
    pub fn take<T: Send + 'static>(hwnd: HWND, msg: u32, ticket: WPARAM) -> Option<T> {
        lock_inboxes().take(hwnd.0 as usize, msg, ticket.0)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const WINDOW: usize = 1;
        const DONE: u32 = 2;

        #[test]
        fn tickets_deliver_their_value_once_to_the_matching_handler() {
            let mut state = Inboxes::new();
            state.open(WINDOW);
            state.open(WINDOW + 1);
            let target = state.target(WINDOW).unwrap();
            assert_eq!(state.take::<u32>(WINDOW, DONE, 0), None);
            let first = state.enqueue(target, DONE, Box::new(17_u32)).ok().unwrap();
            let second = state.enqueue(target, DONE, Box::new(9_u32)).ok().unwrap();
            assert_eq!(state.take::<u32>(WINDOW + 1, DONE, first), None);
            assert_eq!(state.take::<u32>(WINDOW, DONE + 1, first), None);
            assert_eq!(state.take::<String>(WINDOW, DONE, first), None);
            assert_eq!(state.take::<u32>(WINDOW, DONE, first), Some(17));
            assert_eq!(state.take::<u32>(WINDOW, DONE, first), None);
            assert_eq!(state.take::<u32>(WINDOW, DONE, second), Some(9));
        }

        #[test]
        fn a_closed_window_discards_pending_and_late_results() {
            let mut state = Inboxes::new();
            state.open(WINDOW);
            let old_target = state.target(WINDOW).unwrap();
            let old_ticket = state
                .enqueue(old_target, DONE, Box::new(17_u32))
                .ok()
                .unwrap();
            state.close(WINDOW);
            assert!(state.enqueue(old_target, DONE, Box::new(18_u32)).is_err());
            assert_eq!(state.take::<u32>(WINDOW, DONE, old_ticket), None);

            state.open(WINDOW);
            let new_target = state.target(WINDOW).unwrap();
            let new_ticket = state
                .enqueue(new_target, DONE, Box::new(19_u32))
                .ok()
                .unwrap();
            assert!(state.enqueue(old_target, DONE, Box::new(20_u32)).is_err());
            assert_eq!(state.take::<u32>(WINDOW, DONE, old_ticket), None);
            assert_eq!(state.take::<u32>(WINDOW, DONE, new_ticket), Some(19));
        }

        #[test]
        fn failed_posts_retry_until_the_window_queue_accepts_the_ticket() {
            let mut initial = Inboxes::new();
            initial.open(WINDOW);
            let target = initial.target(WINDOW).unwrap();
            let inboxes = Mutex::new(initial);
            let attempts = Cell::new(0);
            let waits = Cell::new(0);
            let ticket = Cell::new(0);

            assert!(post_to(
                &inboxes,
                target,
                DONE,
                17_u32,
                |_hwnd, msg, posted_ticket| {
                    assert_eq!(msg, DONE);
                    attempts.set(attempts.get() + 1);
                    ticket.set(posted_ticket);
                    attempts.get() >= 3
                },
                || waits.set(waits.get() + 1),
            ));

            assert_eq!(attempts.get(), 3);
            assert_eq!(waits.get(), 2);
            let mut state = inboxes.into_inner().unwrap();
            assert_eq!(state.take::<u32>(WINDOW, DONE, ticket.get()), Some(17));
            assert_eq!(state.take::<u32>(WINDOW, DONE, ticket.get()), None);
        }

        #[test]
        fn closing_the_window_during_a_retry_stops_delivery_and_discards_the_payload() {
            let mut initial = Inboxes::new();
            initial.open(WINDOW);
            let target = initial.target(WINDOW).unwrap();
            let inboxes = Mutex::new(initial);
            let attempts = Cell::new(0);
            let waits = Cell::new(0);

            assert!(!post_to(
                &inboxes,
                target,
                DONE,
                17_u32,
                |_hwnd, _msg, _ticket| {
                    attempts.set(attempts.get() + 1);
                    false
                },
                || {
                    waits.set(waits.get() + 1);
                    let _ = lock_inboxes_of(&inboxes).close(WINDOW);
                },
            ));

            assert_eq!(attempts.get(), 1);
            assert_eq!(waits.get(), 1);
            let state = inboxes.into_inner().unwrap();
            assert!(state.windows.is_empty());
        }
    }
}
