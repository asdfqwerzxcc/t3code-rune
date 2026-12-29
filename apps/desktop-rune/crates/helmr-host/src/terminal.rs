//! Real terminal sessions owned by helmr-host.
//!
//! On Windows this starts each shell under a ConPTY pseudo console (CreatePseudoConsole),
//! streams its output from the pseudo console pipe, accepts input/resize/close requests, and
//! assigns the shell to a kill-on-close Job Object so the whole process tree is cleaned up when
//! the terminal closes or the host exits. Nothing here synthesizes terminal output.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const HISTORY_CAP: usize = 512 * 1024;
const DEFAULT_SHELL_COMMAND: &str = "\"powershell.exe\" -NoLogo";

fn shell_command() -> String {
    std::env::var("HELMR_TERMINAL_SHELL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_SHELL_COMMAND.to_string())
}

fn shell_label(command: &str) -> String {
    let exe = command.split_whitespace().next().unwrap_or("").trim_matches('"');
    let stem = std::path::Path::new(exe)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match stem.as_str() {
        "powershell" | "pwsh" => "PowerShell".into(),
        "cmd" => "Command Prompt".into(),
        "" => "Shell".into(),
        other => other.to_string(),
    }
}

pub type Broadcast = Arc<dyn Fn(Value) + Send + Sync>;

type Key = (String, String);

fn key(thread_id: &str, terminal_id: &str) -> Key {
    (thread_id.to_string(), terminal_id.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub struct TerminalManager {
    sessions: HashMap<Key, Arc<Mutex<SessionState>>>,
    broadcast: Broadcast,
}

struct SessionState {
    thread_id: String,
    terminal_id: String,
    generation: String,
    seq: u64,
    history: String,
    chunks: Vec<(u64, String)>,
    label: String,
    cols: u16,
    rows: u16,
    running: bool,
    error: Option<String>,
    cwd: String,
    #[cfg(windows)]
    pty: Option<winpty::WinPty>,
}

impl SessionState {
    fn meta(&self) -> Value {
        json!({
            "terminalId": self.terminal_id,
            "threadId": self.thread_id,
            "label": self.label,
            "hasRunningSubprocess": self.running,
            "cwd": self.cwd,
        })
    }

    fn snapshot_event(
        &self,
        resume: bool,
        after_sequence: Option<u64>,
        expected_generation: Option<&str>,
        max_history_bytes: Option<usize>,
    ) -> Value {
        let cap =
            max_history_bytes.map(|bytes| bytes.clamp(1024, HISTORY_CAP)).unwrap_or(HISTORY_CAP);
        let continuing = resume
            && expected_generation == Some(self.generation.as_str())
            && after_sequence.is_some_and(|after| {
                after < self.seq
                    && self.chunks.first().is_some_and(|(seq, _)| after.saturating_add(1) >= *seq)
                    || after == self.seq
            });
        let history = if continuing {
            let after = after_sequence.unwrap_or(0);
            self.chunks
                .iter()
                .filter(|(seq, _)| *seq > after)
                .map(|(_, text)| text.as_str())
                .collect::<String>()
        } else {
            let mut history = self.history.clone();
            if history.len() > cap {
                let mut cut = history.len() - cap;
                while cut < history.len() && !history.is_char_boundary(cut) {
                    cut += 1;
                }
                history.drain(..cut);
            }
            history
        };
        let mut snapshot = json!({
            "status": if self.running { "running" } else { "exited" },
            "history": history,
            "sequence": self.seq,
            "sessionGeneration": self.generation,
            "cols": self.cols,
            "rows": self.rows,
            "historySequenceState": 0,
            "error": self.error,
        });
        if continuing {
            snapshot["incremental"] = json!(true);
        }
        json!({ "type": "snapshot", "snapshot": snapshot })
    }

    fn push_output(&mut self, text: &str) -> Option<Value> {
        if text.is_empty() {
            return None;
        }
        self.seq += 1;
        self.chunks.push((self.seq, text.to_string()));
        let mut total: usize = self.chunks.iter().map(|(_, chunk)| chunk.len()).sum();
        while total > HISTORY_CAP && self.chunks.len() > 1 {
            let (_, dropped) = self.chunks.remove(0);
            total -= dropped.len();
        }
        self.history = self.chunks.iter().map(|(_, chunk)| chunk.as_str()).collect();
        if self.history.len() > HISTORY_CAP {
            let mut cut = self.history.len() - HISTORY_CAP;
            while cut < self.history.len() && !self.history.is_char_boundary(cut) {
                cut += 1;
            }
            self.history.drain(..cut);
        }
        Some(json!({
            "type": "output",
            "data": text,
            "sequence": self.seq,
        }))
    }
}

impl TerminalManager {
    pub fn new(broadcast: Broadcast) -> Self {
        Self { sessions: HashMap::new(), broadcast }
    }

    fn emit(&self, value: Value) {
        (self.broadcast)(value);
    }

    fn emit_meta(&self, state: &SessionState, action: &str) {
        self.emit(json!({
            "type": "terminal_meta",
            "action": action,
            "terminal": state.meta(),
            "terminalId": state.terminal_id,
            "threadId": state.thread_id,
        }));
    }

    /// Attach to a terminal, starting a real shell if there is none (or restarting an exited one
    /// when the client asks for it). Returns the T3 snapshot event for the attach stream.
    pub fn attach(
        &mut self,
        thread_id: &str,
        terminal_id: &str,
        cols: u16,
        rows: u16,
        cwd: &std::path::Path,
        restart_if_not_running: bool,
        resume: bool,
        after_sequence: Option<u64>,
        expected_generation: Option<&str>,
        max_history_bytes: Option<usize>,
    ) -> Result<Value, String> {
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(1, 500);
        let k = key(thread_id, terminal_id);
        if let Some(existing) = self.sessions.get(&k).cloned() {
            let running = existing.lock().unwrap_or_else(PoisonError::into_inner).running;
            if running || !restart_if_not_running {
                let state = existing.lock().unwrap_or_else(PoisonError::into_inner);
                return Ok(state.snapshot_event(
                    resume,
                    after_sequence,
                    expected_generation,
                    max_history_bytes,
                ));
            }
            // An exited terminal is replaced by a fresh shell on attach (restartIfNotRunning).
            let _ = self.close(thread_id, terminal_id);
        }
        let cwd_text = cwd.display().to_string();
        let command_text = shell_command();
        let label = shell_label(&command_text);
        let state = Arc::new(Mutex::new(SessionState {
            thread_id: thread_id.to_string(),
            terminal_id: terminal_id.to_string(),
            generation: format!("{}-{}", std::process::id(), now_ms()),
            seq: 0,
            history: String::new(),
            chunks: Vec::new(),
            label,
            cols,
            rows,
            running: true,
            error: None,
            cwd: cwd_text.clone(),
            #[cfg(windows)]
            pty: None,
        }));
        #[cfg(windows)]
        {
            let weak = Arc::downgrade(&state);
            let pty = winpty::spawn(
                cwd,
                cols,
                rows,
                &command_text,
                weak,
                Arc::clone(&self.broadcast),
                thread_id.to_string(),
                terminal_id.to_string(),
            )?;
            state.lock().unwrap_or_else(PoisonError::into_inner).pty = Some(pty);
        }
        #[cfg(not(windows))]
        {
            let _ = (cwd, cols, rows);
            return Err("helmr-host PTY is implemented on Windows ConPTY only".into());
        }
        self.sessions.insert(k, Arc::clone(&state));
        let guard = state.lock().unwrap_or_else(PoisonError::into_inner);
        self.emit_meta(&guard, "upsert");
        Ok(guard.snapshot_event(false, None, None, max_history_bytes))
    }

    pub fn write(&self, thread_id: &str, terminal_id: &str, data: &str) -> Result<(), String> {
        let state = self
            .sessions
            .get(&key(thread_id, terminal_id))
            .cloned()
            .ok_or_else(|| "terminal is not running".to_string())?;
        let state = state.lock().unwrap_or_else(PoisonError::into_inner);
        #[cfg(windows)]
        {
            let pty = state.pty.as_ref().ok_or_else(|| "terminal is not running".to_string())?;
            return pty.write(data.as_bytes());
        }
        #[cfg(not(windows))]
        {
            let _ = &mut state;
            Err("helmr-host PTY is implemented on Windows ConPTY only".into())
        }
    }

    pub fn resize(
        &self,
        thread_id: &str,
        terminal_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), String> {
        let cols = cols.clamp(2, 1000);
        let rows = rows.clamp(1, 500);
        let state = self
            .sessions
            .get(&key(thread_id, terminal_id))
            .cloned()
            .ok_or_else(|| "terminal is not running".to_string())?;
        let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
        state.cols = cols;
        state.rows = rows;
        #[cfg(windows)]
        if let Some(pty) = state.pty.as_ref() {
            pty.resize(cols, rows)?;
        }
        let event = json!({
            "type": "terminal_event",
            "threadId": thread_id,
            "terminalId": terminal_id,
            "event": { "type": "activity", "cols": cols, "rows": rows },
        });
        self.emit(event);
        Ok(())
    }

    pub fn close(&mut self, thread_id: &str, terminal_id: &str) -> Result<(), String> {
        let k = key(thread_id, terminal_id);
        let Some(session) = self.sessions.remove(&k) else {
            return Ok(());
        };
        let mut state = session.lock().unwrap_or_else(PoisonError::into_inner);
        state.running = false;
        #[cfg(windows)]
        if let Some(pty) = state.pty.take() {
            pty.close();
        }
        let meta = state.meta();
        drop(state);
        self.emit(json!({
            "type": "terminal_meta",
            "action": "remove",
            "terminal": meta,
            "terminalId": terminal_id,
            "threadId": thread_id,
        }));
        Ok(())
    }

    pub fn close_all(&mut self) {
        let keys: Vec<Key> = self.sessions.keys().cloned().collect();
        for (thread_id, terminal_id) in keys {
            let _ = self.close(&thread_id, &terminal_id);
        }
    }

    pub fn list(&self) -> Vec<Value> {
        self.sessions
            .values()
            .map(|session| session.lock().unwrap_or_else(PoisonError::into_inner).meta())
            .collect()
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(windows)]
mod winpty {
    use std::ffi::c_void;
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use std::sync::{Arc, Mutex, PoisonError, Weak};

    use serde_json::{Value, json};

    use super::{Broadcast, SessionState};

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE: usize = 0x0002_0016;
    const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;
    const CREATE_UNICODE_ENVIRONMENT: Dword = 0x0000_0400;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
    const JOB_OBJECT_EXTENDED_LIMIT_INFO: u32 = 9;
    const STILL_ACTIVE: Dword = 259;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Coord {
        x: i16,
        y: i16,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: Dword,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: Dword,
        dw_y: Dword,
        dw_x_size: Dword,
        dw_y_size: Dword,
        dw_x_count_chars: Dword,
        dw_y_count_chars: Dword,
        dw_fill_attribute: Dword,
        dw_flags: Dword,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }

    #[repr(C)]
    struct StartupInfoExW {
        startup_info: StartupInfoW,
        lp_attribute_list: *mut c_void,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: Dword,
        dw_thread_id: Dword,
    }

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: Dword,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: Dword,
        affinity: usize,
        priority_class: Dword,
        scheduling_class: Dword,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic: BasicLimitInformation,
        io: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct SecurityAttributes {
        length: Dword,
        descriptor: *mut c_void,
        inherit_handle: Bool,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreatePipe(
            read_pipe: *mut Handle,
            write_pipe: *mut Handle,
            attrs: *const SecurityAttributes,
            size: Dword,
        ) -> Bool;
        fn CreatePseudoConsole(
            size: Coord,
            input: Handle,
            output: Handle,
            flags: Dword,
            console: *mut Handle,
        ) -> i32;
        fn ResizePseudoConsole(console: Handle, size: Coord) -> i32;
        fn ClosePseudoConsole(console: Handle);
        fn InitializeProcThreadAttributeList(
            list: *mut c_void,
            count: Dword,
            flags: Dword,
            size: *mut usize,
        ) -> Bool;
        fn UpdateProcThreadAttribute(
            list: *mut c_void,
            flags: Dword,
            attribute: usize,
            value: *const c_void,
            size: usize,
            previous: *mut c_void,
            return_size: *mut usize,
        ) -> Bool;
        fn DeleteProcThreadAttributeList(list: *mut c_void);
        fn CreateProcessW(
            application: *const u16,
            command_line: *mut u16,
            process_attrs: *const SecurityAttributes,
            thread_attrs: *const SecurityAttributes,
            inherit_handles: Bool,
            creation_flags: Dword,
            environment: *const c_void,
            current_directory: *const u16,
            startup_info: *const StartupInfoW,
            process_info: *mut ProcessInformation,
        ) -> Bool;
        fn CloseHandle(handle: Handle) -> Bool;
        fn ReadFile(
            file: Handle,
            buffer: *mut c_void,
            to_read: Dword,
            read: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn WriteFile(
            file: Handle,
            buffer: *const c_void,
            to_write: Dword,
            written: *mut Dword,
            overlapped: *mut c_void,
        ) -> Bool;
        fn GetExitCodeProcess(process: Handle, code: *mut Dword) -> Bool;
        fn TerminateProcess(process: Handle, code: u32) -> Bool;
        fn CreateJobObjectW(attrs: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(
            job: Handle,
            class: u32,
            info: *const c_void,
            length: Dword,
        ) -> Bool;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> Bool;
        fn TerminateJobObject(job: Handle, code: u32) -> Bool;
        fn WaitForSingleObject(handle: Handle, millis: Dword) -> Dword;
    }

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct WinPty {
        console: Handle,
        input_write: Handle,
        job: Handle,
        process: Handle,
        closed: bool,
    }

    unsafe impl Send for WinPty {}

    impl WinPty {
        pub fn write(&self, bytes: &[u8]) -> Result<(), String> {
            if self.closed {
                return Err("terminal is closed".into());
            }
            let mut offset = 0usize;
            while offset < bytes.len() {
                let mut written: Dword = 0;
                let ok = unsafe {
                    WriteFile(
                        self.input_write,
                        bytes[offset..].as_ptr() as *const c_void,
                        (bytes.len() - offset) as Dword,
                        &mut written,
                        null_mut(),
                    )
                };
                if ok == 0 || written == 0 {
                    return Err("could not write to the terminal".into());
                }
                offset += written as usize;
            }
            Ok(())
        }

        pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
            if self.closed {
                return Err("terminal is closed".into());
            }
            let hr = unsafe {
                ResizePseudoConsole(self.console, Coord { x: cols as i16, y: rows as i16 })
            };
            if hr < 0 {
                return Err(format!("ResizePseudoConsole failed: 0x{:08x}", hr as u32));
            }
            Ok(())
        }

        pub fn close(mut self) {
            unsafe {
                if self.job != null_mut() {
                    let _ = TerminateJobObject(self.job, 1);
                }
                if self.process != null_mut() {
                    let mut code: Dword = 0;
                    let _ = GetExitCodeProcess(self.process, &mut code);
                    if code == STILL_ACTIVE {
                        let _ = TerminateProcess(self.process, 1);
                    }
                    let _ = WaitForSingleObject(self.process, 1500);
                }
                if self.console != null_mut() {
                    ClosePseudoConsole(self.console);
                    self.console = null_mut();
                }
                if self.input_write != null_mut() {
                    let _ = CloseHandle(self.input_write);
                    self.input_write = null_mut();
                }
                if self.process != null_mut() {
                    let _ = CloseHandle(self.process);
                    self.process = null_mut();
                }
                if self.job != null_mut() {
                    let _ = CloseHandle(self.job);
                    self.job = null_mut();
                }
            }
            self.closed = true;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    pub fn spawn(
        cwd: &Path,
        cols: u16,
        rows: u16,
        shell_command: &str,
        state: Weak<Mutex<SessionState>>,
        broadcast: Broadcast,
        thread_id: String,
        terminal_id: String,
    ) -> Result<WinPty, String> {
        unsafe {
            let mut input_read: Handle = null_mut();
            let mut input_write: Handle = null_mut();
            let mut output_read: Handle = null_mut();
            let mut output_write: Handle = null_mut();
            if CreatePipe(&mut input_read, &mut input_write, null(), 0) == 0 {
                return Err("cannot create terminal input pipe".into());
            }
            if CreatePipe(&mut output_read, &mut output_write, null(), 0) == 0 {
                let _ = CloseHandle(input_read);
                let _ = CloseHandle(input_write);
                return Err("cannot create terminal output pipe".into());
            }
            let mut console: Handle = null_mut();
            let hr = CreatePseudoConsole(
                Coord { x: cols as i16, y: rows as i16 },
                input_read,
                output_write,
                0,
                &mut console,
            );
            let _ = CloseHandle(input_read);
            let _ = CloseHandle(output_write);
            if hr < 0 {
                let _ = CloseHandle(input_write);
                let _ = CloseHandle(output_read);
                return Err(format!("CreatePseudoConsole failed: 0x{:08x}", hr as u32));
            }

            let mut attr_size = 0usize;
            let _ = InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut attr_size);
            let words = attr_size.div_ceil(std::mem::size_of::<usize>()).max(1);
            let mut attr_buf = vec![0usize; words];
            let attr = attr_buf.as_mut_ptr() as *mut c_void;
            if InitializeProcThreadAttributeList(attr, 1, 0, &mut attr_size) == 0 {
                let _ = CloseHandle(input_write);
                let _ = CloseHandle(output_read);
                ClosePseudoConsole(console);
                return Err("cannot initialize terminal process attributes".into());
            }
            if UpdateProcThreadAttribute(
                attr,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
                console,
                std::mem::size_of::<Handle>(),
                null_mut(),
                null_mut(),
            ) == 0
            {
                DeleteProcThreadAttributeList(attr);
                let _ = CloseHandle(input_write);
                let _ = CloseHandle(output_read);
                ClosePseudoConsole(console);
                return Err("cannot attach the pseudo console to the process".into());
            }

            let mut startup: StartupInfoExW = std::mem::zeroed();
            startup.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as Dword;
            // ConPTY only replaces console handles. When helmr-host itself has redirected
            // standard handles (it is spawned with piped stdio), an unset STARTF_USESTDHANDLES
            // would make the shell inherit those pipes instead of the pseudo console. Null
            // handles here make ConPTY supply its own console handles.
            const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
            startup.startup_info.dw_flags = STARTF_USESTDHANDLES;
            startup.startup_info.h_std_input = null_mut();
            startup.startup_info.h_std_output = null_mut();
            startup.startup_info.h_std_error = null_mut();
            startup.lp_attribute_list = attr;
            let mut pi: ProcessInformation = std::mem::zeroed();

            let command_text = shell_command.to_string();
            let mut command = wide(&command_text);
            let cwd_wide = wide(&cwd.display().to_string());
            let ok = CreateProcessW(
                null(),
                command.as_mut_ptr(),
                null(),
                null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                null(),
                cwd_wide.as_ptr(),
                &startup.startup_info,
                &mut pi,
            );
            DeleteProcThreadAttributeList(attr);
            if ok == 0 {
                let error = std::io::Error::last_os_error();
                let _ = CloseHandle(input_write);
                let _ = CloseHandle(output_read);
                ClosePseudoConsole(console);
                return Err(format!("cannot start terminal shell ({command_text}): {error}"));
            }
            let _ = CloseHandle(pi.h_thread);
            let pid = pi.dw_process_id;

            let job = CreateJobObjectW(null_mut(), null());
            if job != null_mut() {
                let mut limits: ExtendedLimitInformation = std::mem::zeroed();
                limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let _ = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFO,
                    &limits as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as Dword,
                );
                let _ = AssignProcessToJobObject(job, pi.h_process);
            }

            let pty = WinPty { console, input_write, job, process: pi.h_process, closed: false };

            let out_handle = output_read as usize;
            let broadcast_for_thread = Arc::clone(&broadcast);
            std::thread::Builder::new()
                .name(format!("helmr-pty-{pid}"))
                .spawn(move || {
                    let out = out_handle as Handle;
                    let mut pending: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        let mut read: Dword = 0;
                        let ok = ReadFile(
                            out,
                            chunk.as_mut_ptr() as *mut c_void,
                            chunk.len() as Dword,
                            &mut read,
                            null_mut(),
                        );
                        if ok == 0 || read == 0 {
                            break;
                        }
                        pending.extend_from_slice(&chunk[..read as usize]);
                        let text = take_valid_utf8(&mut pending);
                        if !text.is_empty() {
                            if let Some(session) = state.upgrade() {
                                let event = {
                                    let mut session =
                                        session.lock().unwrap_or_else(PoisonError::into_inner);
                                    session.push_output(&text)
                                };
                                if let Some(event) = event {
                                    broadcast_for_thread(json!({
                                        "type": "terminal_event",
                                        "threadId": thread_id,
                                        "terminalId": terminal_id,
                                        "event": event,
                                    }));
                                }
                            }
                        }
                    }
                    let _ = CloseHandle(out);
                    if let Some(session) = state.upgrade() {
                        let (event, meta, running) = {
                            let mut session =
                                session.lock().unwrap_or_else(PoisonError::into_inner);
                            session.running = false;
                            (
                                json!({ "type": "exited", "exitCode": Value::Null }),
                                session.meta(),
                                false,
                            )
                        };
                        let _ = running;
                        broadcast_for_thread(json!({
                            "type": "terminal_event",
                            "threadId": thread_id,
                            "terminalId": terminal_id,
                            "event": event,
                        }));
                        broadcast_for_thread(json!({
                            "type": "terminal_meta",
                            "action": "upsert",
                            "terminal": meta,
                            "terminalId": terminal_id,
                            "threadId": thread_id,
                        }));
                    }
                })
                .map_err(|error| format!("cannot start terminal reader thread: {error}"))?;

            Ok(pty)
        }
    }

    /// Keep complete UTF-8 sequences; a split multi-byte character waits for the next read.
    pub(super) fn take_valid_utf8(pending: &mut Vec<u8>) -> String {
        if pending.is_empty() {
            return String::new();
        }
        let mut text = String::new();
        loop {
            match std::str::from_utf8(pending) {
                Ok(valid) => {
                    text.push_str(valid);
                    pending.clear();
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    if valid > 0 {
                        text.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                    }
                    match error.error_len() {
                        Some(len) => {
                            // Invalid bytes are replaced rather than dropping the stream.
                            text.push('\u{fffd}');
                            pending.drain(..valid + len);
                        }
                        None => {
                            pending.drain(..valid);
                            break;
                        }
                    }
                }
            }
        }
        text
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn reconnect_snapshot_is_incremental_only_for_the_same_live_generation() {
        let mut state = super::SessionState {
            thread_id: "t".into(),
            terminal_id: "term".into(),
            generation: "gen-1".into(),
            seq: 0,
            history: String::new(),
            chunks: Vec::new(),
            label: "PowerShell".into(),
            cols: 80,
            rows: 24,
            running: true,
            error: None,
            cwd: ".".into(),
            #[cfg(windows)]
            pty: None,
        };
        state.push_output("one ");
        state.push_output("two");
        let full = state.snapshot_event(false, None, None, None);
        assert_eq!(full["snapshot"]["history"], "one two");
        assert!(full["snapshot"].get("incremental").is_none());
        let incremental = state.snapshot_event(true, Some(1), Some("gen-1"), None);
        assert_eq!(incremental["snapshot"]["incremental"], true);
        assert_eq!(incremental["snapshot"]["history"], "two");
        assert_eq!(incremental["snapshot"]["sequence"], 2);
        let current = state.snapshot_event(true, Some(2), Some("gen-1"), None);
        assert_eq!(current["snapshot"]["incremental"], true);
        assert_eq!(current["snapshot"]["history"], "");
        let new_generation = state.snapshot_event(true, Some(1), Some("gen-old"), None);
        assert!(new_generation["snapshot"].get("incremental").is_none());
        assert_eq!(new_generation["snapshot"]["history"], "one two");
    }

    #[test]
    fn configured_shell_label_is_real_not_fixed_powershell() {
        assert_eq!(super::shell_label("\"powershell.exe\" -NoLogo"), "PowerShell");
        assert_eq!(super::shell_label("pwsh -NoLogo"), "PowerShell");
        assert_eq!(super::shell_label("cmd.exe /K"), "Command Prompt");
        assert_eq!(super::shell_label("\"C:\\Tools\\nu.exe\" --login"), "nu");
    }

    #[cfg(windows)]
    #[test]
    fn utf8_split_between_reads_is_preserved() {
        use super::winpty::take_valid_utf8;
        let mut pending = vec![0xE2, 0x82];
        assert_eq!(take_valid_utf8(&mut pending), "");
        pending.push(0xAC);
        pending.extend_from_slice(b" ok");
        assert_eq!(take_valid_utf8(&mut pending), "€ ok");
        assert!(pending.is_empty());
    }
}
