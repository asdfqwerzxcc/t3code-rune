//! Read-only remote machine status from the locally installed `hc` CLI.
//!
//! Only `hc machine ls --json` is run. No mutating command is issued, no target command
//! string is executed or returned, and free-form text is control-character sanitized.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const MAX_MACHINES: usize = 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
const HC_PROGRAM: &str = "hc";

fn hc_program() -> String {
    std::env::var("HELMR_HC_BIN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("HC_BIN").ok().filter(|value| !value.trim().is_empty()))
        .unwrap_or_else(|| HC_PROGRAM.to_string())
}

fn sanitize(value: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if out.chars().count() >= max_chars {
            break;
        }
        out.push(ch);
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn read_stream(mut stream: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let room = MAX_OUTPUT_BYTES.saturating_sub(buf.len());
                    let take = room.min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if n > room {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });
    rx
}

fn run_hc(program: &str) -> Result<String, String> {
    if program.trim().is_empty() || program.chars().any(char::is_control) {
        return Err("cannot run hc: invalid program path".into());
    }
    let mut child = Command::new(program)
        .args(["machine", "ls", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("cannot run hc: {error}"))?;
    let stdout_rx = read_stream(child.stdout.take().ok_or("hc stdout was not piped")?);
    let stderr_rx = read_stream(child.stderr.take().ok_or("hc stderr was not piped")?);
    let deadline = Instant::now() + TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("hc machine ls timed out after 10 seconds".into());
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("hc machine ls could not be waited on: {error}"));
            }
        }
    };
    let stdout = stdout_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    let stderr = stderr_rx.recv_timeout(Duration::from_secs(2)).unwrap_or_default();
    if stdout.len() >= MAX_OUTPUT_BYTES {
        return Err("hc machine ls output exceeded the 2 MiB limit".into());
    }
    if !status.success() {
        let lower = String::from_utf8_lossy(&stderr).to_ascii_lowercase();
        if ["needs login", "not logged in", "unauthorized", "permission denied", "authorization"]
            .iter()
            .any(|marker| lower.contains(marker))
        {
            return Err(format!(
                "hc machine ls reported an authorization failure (exit {:?})",
                status.code()
            ));
        }
        return Err(format!("hc machine ls failed with exit {:?}", status.code()));
    }
    Ok(String::from_utf8_lossy(&stdout).into_owned())
}

pub fn read_remote_status() -> Result<Value, String> {
    let program = hc_program();
    let output = run_hc(&program)?;
    let root: Value = serde_json::from_str(&output)
        .map_err(|_| "invalid hc machine ls output: malformed JSON".to_string())?;
    let mut status = parse_status(root)?;
    status["local"] = local_device().unwrap_or(Value::Null);
    Ok(status)
}

#[cfg(windows)]
mod win {
    use std::mem::size_of;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    pub struct FileTime {
        pub low: u32,
        pub high: u32,
    }

    impl FileTime {
        pub fn ticks(self) -> u64 {
            ((self.high as u64) << 32) | self.low as u64
        }
    }

    #[repr(C)]
    struct MemoryStatusEx {
        length: u32,
        memory_load: u32,
        total_phys: u64,
        avail_phys: u64,
        total_page_file: u64,
        avail_page_file: u64,
        total_virtual: u64,
        avail_virtual: u64,
        avail_extended_virtual: u64,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut FileTime, kernel: *mut FileTime, user: *mut FileTime) -> i32;
        fn GlobalMemoryStatusEx(buffer: *mut MemoryStatusEx) -> i32;
        fn GetDiskFreeSpaceExW(
            directory: *const u16,
            free_available: *mut u64,
            total: *mut u64,
            total_free: *mut u64,
        ) -> i32;
        fn GetTickCount64() -> u64;
    }

    pub struct Memory {
        pub total: u64,
        pub available: u64,
        pub page_total: u64,
        pub page_available: u64,
    }

    pub fn system_times() -> Option<(u64, u64, u64)> {
        let (mut idle, mut kernel, mut user) = Default::default();
        // SAFETY: pointers are valid for the duration of the call.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
        ok.then(|| (idle.ticks(), kernel.ticks(), user.ticks()))
    }

    pub fn memory() -> Option<Memory> {
        let mut status = MemoryStatusEx {
            length: size_of::<MemoryStatusEx>() as u32,
            memory_load: 0,
            total_phys: 0,
            avail_phys: 0,
            total_page_file: 0,
            avail_page_file: 0,
            total_virtual: 0,
            avail_virtual: 0,
            avail_extended_virtual: 0,
        };
        // SAFETY: the struct has the documented length and valid pointers.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) } != 0;
        ok.then_some(Memory {
            total: status.total_phys,
            available: status.avail_phys,
            page_total: status.total_page_file,
            page_available: status.avail_page_file,
        })
    }

    pub fn disk(root: &str) -> Option<(u64, u64)> {
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let (mut free, mut total, mut total_free) = (0u64, 0u64, 0u64);
        // SAFETY: the path is null-terminated and the output pointers are valid.
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) }
                != 0;
        ok.then_some((free, total))
    }

    pub fn uptime_seconds() -> u64 {
        // SAFETY: no arguments and no state to guard.
        unsafe { GetTickCount64() / 1000 }
    }
}

fn system_root() -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let text = cwd.to_string_lossy();
    let prefix = if text.len() >= 2 && text.as_bytes()[1] == b':' { &text[..2] } else { "C:" };
    let mut root = prefix.to_string();
    root.push(std::path::MAIN_SEPARATOR);
    root
}

/// Real local OS telemetry. Windows reads GlobalMemoryStatusEx, GetSystemTimes,
/// GetDiskFreeSpaceExW and GetTickCount64; no sample is invented when an API fails.
#[cfg(windows)]
pub(crate) fn local_device() -> Option<Value> {
    let memory = win::memory()?;
    let cpu_count = std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(0);
    let (idle1, kernel1, user1) = win::system_times()?;
    std::thread::sleep(Duration::from_millis(120));
    let (idle2, kernel2, user2) = win::system_times()?;
    let idle = idle2.saturating_sub(idle1);
    let total = kernel2.saturating_sub(kernel1).saturating_add(user2.saturating_sub(user1));
    let busy = total.saturating_sub(idle);
    let utilization = (total > 0).then(|| (busy as f64 / total as f64).clamp(0.0, 1.0));
    let root = system_root();
    let disk = win::disk(&root);
    let hostname = std::env::var("COMPUTERNAME")
        .ok()
        .map(|value| sanitize(&value, 256))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "This computer".to_string());
    let disks: Vec<Value> = disk
        .into_iter()
        .map(|(free, total)| {
            json!({
                "mount": root,
                "freeBytes": free,
                "totalBytes": total,
                "isT3Storage": true,
            })
        })
        .collect();
    Some(json!({
        "id": "local",
        "name": hostname,
        "host": hostname,
        "osName": "Windows",
        "version": env!("CARGO_PKG_VERSION"),
        "snapshot": {
            "sampledAt": now_ms(),
            "uptimeSeconds": win::uptime_seconds(),
            "cpu": {
                "count": cpu_count,
                "utilization": utilization,
                "utilization1m": null,
            },
            "memory": {
                "totalBytes": memory.total,
                "availableBytes": memory.available,
                "swapTotalBytes": memory.page_total.saturating_sub(memory.total),
                "swapUsedBytes": memory.page_total.saturating_sub(memory.page_available).saturating_sub(memory.total.saturating_sub(memory.available)),
            },
            "disks": disks,
            "topByCpu": [],
            "topByMemory": [],
        }
    }))
}

#[cfg(not(windows))]
pub(crate) fn local_device() -> Option<Value> {
    None
}

fn parse_status(root: Value) -> Result<Value, String> {
    let entries = root
        .get("machines")
        .and_then(Value::as_array)
        .ok_or_else(|| "invalid hc machine ls output: missing machines array".to_string())?;
    if entries.len() > MAX_MACHINES {
        return Err("hc machine ls listed more than 1024 machines".into());
    }
    let mut machines = Vec::with_capacity(entries.len());
    for entry in entries {
        let raw_name = entry
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "invalid hc machine ls output: machine without name".to_string())?;
        let name = sanitize(raw_name, 256);
        if name.is_empty() {
            return Err("invalid hc machine ls output: empty machine name".into());
        }
        let raw_state = entry.get("state").and_then(Value::as_str).unwrap_or("unknown");
        let state = sanitize(raw_state, 64);
        let state = if state.is_empty() { "unknown".to_string() } else { state };
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| entry.get("host").and_then(Value::as_str))
            .map(|value| sanitize(value, 128))
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| name.clone());
        let host = entry
            .get("host")
            .and_then(Value::as_str)
            .map(|value| sanitize(value, 256))
            .filter(|value| !value.is_empty());
        let version = entry
            .get("version")
            .and_then(Value::as_str)
            .map(|value| sanitize(value, 64))
            .filter(|value| !value.is_empty());
        let since_ms = entry.get("since_ms").and_then(Value::as_u64);
        let target = entry.get("target").and_then(Value::as_str).filter(|value| !value.is_empty());
        let why = entry
            .get("why")
            .and_then(Value::as_str)
            .map(|value| {
                // `why` can echo the full target command, including pairing tokens.
                let redacted = match target {
                    Some(target) => value.replace(target, "<target redacted>"),
                    None => value.to_string(),
                };
                sanitize(&redacted, 2000)
            })
            .filter(|value| !value.is_empty());
        // Deliberately omit `target`: it can contain local paths and pairing tokens.
        machines.push(json!({
            "id": id,
            "name": name,
            "host": host,
            "state": state,
            "version": version,
            "sinceMs": since_ms,
            "why": why,
        }));
    }
    Ok(json!({
        "type": "remote_status",
        "source": "hc machine ls --json",
        "checkedAt": now_ms(),
        "machines": machines,
    }))
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_status_redacts_target_from_reason() {
        let raw = json!({
            "machines": [{
                "id": "m1",
                "name": "test-box",
                "host": "test-host",
                "state": "unreachable",
                "version": "0.1.23",
                "since_ms": 1234,
                "target": "doriface-host connect --token SECRET_TOKEN_123",
                "why": "cannot reach doriface-host connect --token SECRET_TOKEN_123: offline"
            }]
        });
        let status = parse_status(raw).unwrap();
        let text = status.to_string();
        assert!(!text.contains("SECRET_TOKEN_123"), "target token leaked: {text}");
        assert_eq!(status["machines"][0]["why"], "cannot reach <target redacted>: offline");
        assert_eq!(status["machines"][0]["state"], "unreachable");
        assert_eq!(status["machines"][0]["version"], "0.1.23");
        assert!(status["machines"][0].get("target").is_none());
    }

    #[test]
    fn remote_status_rejects_malformed_machine_list() {
        assert!(parse_status(json!({})).is_err());
        assert!(parse_status(json!({"machines": [{"state": "online"}]})).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn local_device_reports_real_os_memory_cpu_and_disk() {
        let local = local_device().expect("real local telemetry");
        let snapshot = &local["snapshot"];
        let total = snapshot["memory"]["totalBytes"].as_u64().unwrap();
        let available = snapshot["memory"]["availableBytes"].as_u64().unwrap();
        assert!(total > 0 && available <= total, "memory {available}/{total}");
        assert!(snapshot["cpu"]["count"].as_u64().unwrap() > 0);
        let utilization = snapshot["cpu"]["utilization"].as_f64().unwrap();
        assert!((0.0..=1.0).contains(&utilization), "cpu {utilization}");
        let disk = &snapshot["disks"][0];
        let disk_total = disk["totalBytes"].as_u64().unwrap();
        let disk_free = disk["freeBytes"].as_u64().unwrap();
        assert!(disk_total > 0 && disk_free <= disk_total, "disk {disk_free}/{disk_total}");
        assert_eq!(disk["isT3Storage"], true);
    }
}
