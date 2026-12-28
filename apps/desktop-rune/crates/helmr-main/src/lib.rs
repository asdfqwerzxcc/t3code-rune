//! HelmR is the built-in runtime for the real T3 Code Rune main app.
//!
//! Normal launch starts `helmr-host` (real OmO engine + thread/session state) and
//! `helmr-t3shim` (a localhost T3-RPC adapter backed by that host), then points the normal T3
//! main app at it through the attached-server path (`T3_URL` / `T3_TOKEN`). The real
//! `t3-store`, `t3-sidebar`, `t3-timeline`, `t3-composer` and T3 chrome render unchanged; only the
//! brand/identity swaps to Helmr and the data/engine comes from our Rust host. There is no bundled
//! T3 Node server to fall back to. Explicit developer overrides remain: `HELMR_HOST_ADDR` attaches
//! to an existing host, `HELMR_MAIN_STATE_DIR` chooses state, `HELMR_CWD` chooses the project folder,
//! and pre-set `T3_URL`/`T3_TOKEN` attach to an already running helmr-t3shim.

use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use rune::QuitCleanup;
use t3_core::App;

mod secure_fs;

fn truthy_value(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on" | "helmr" | "spawn" | "attach" | "fixture"
    )
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| truthy_value(&value))
}

fn nonempty_value(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name).ok().and_then(|value| nonempty_value(&value))
}

/// HelmR is always the main app runtime; there is no bundled T3 Node fallback.
pub fn enabled() -> bool {
    true
}

fn default_state_dir() -> PathBuf {
    if cfg!(debug_assertions) {
        let base = env_nonempty("T3CODE_RUNE_HOME").map(PathBuf::from).unwrap_or_else(|| {
            let program = std::env::current_exe().ok();
            let program = program.as_deref().and_then(Path::file_stem).unwrap_or("app".as_ref());
            std::env::temp_dir().join("t3code-rune-dev").join(program).join("home")
        });
        return base.join("helmr");
    }
    let base = env_nonempty("T3CODE_HOME").map(PathBuf::from).unwrap_or_else(|| {
        std::env::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".t3-code-rune")
    });
    base.join("helmr")
}

fn state_dir() -> PathBuf {
    env_nonempty("HELMR_MAIN_STATE_DIR").map(PathBuf::from).unwrap_or_else(default_state_dir)
}

fn default_cwd() -> PathBuf {
    env_nonempty("HELMR_CWD").map(PathBuf::from).unwrap_or_else(|| {
        std::env::current_dir()
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .or_else(|| std::env::home_dir())
            .unwrap_or_else(|| PathBuf::from("."))
    })
}

fn existing_attach() -> Option<(String, String)> {
    let url = env_nonempty("T3_URL")?;
    let token = env_nonempty("T3_TOKEN")?;
    let rest = url.strip_prefix("http://").or_else(|| url.strip_prefix("https://")).unwrap_or(&url);
    let authority = rest.split('/').next().unwrap_or("");
    let port = authority.rsplit_once(':').and_then(|(_, port)| port.parse::<u16>().ok());
    if port == Some(3773) {
        return None;
    }
    Some((url.trim_end_matches('/').to_owned(), token))
}

struct Managed {
    child: Child,
    stdin: Option<ChildStdin>,
    label: &'static str,
}

fn managed() -> &'static Mutex<Vec<Managed>> {
    static MANAGED: OnceLock<Mutex<Vec<Managed>>> = OnceLock::new();
    MANAGED.get_or_init(|| Mutex::new(Vec::new()))
}

fn choose_binary(explicit: Option<&str>, name: &str, exe: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return PathBuf::from(path);
    }
    if let Some(exe) = exe {
        let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        let sibling = exe.with_file_name(file);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

fn binary(env_name: &str, name: &str) -> PathBuf {
    let explicit = env_nonempty(env_name);
    let exe = std::env::current_exe().ok();
    choose_binary(explicit.as_deref(), name, exe.as_deref())
}

fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
}

fn log_pair(state_dir: &Path, name: &str) -> Result<(std::fs::File, std::fs::File), String> {
    let path = state_dir.join(name);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    let _ = secure_fs::secure_file(&path);
    let err = file
        .try_clone()
        .map_err(|error| format!("cannot clone {} handle: {error}", path.display()))?;
    Ok((file, err))
}

/// Starts the HelmR host + T3-RPC adapter (or attaches to an explicit host) and points the normal
/// T3 main app at the adapter. Call once before the app registers its crates.
pub fn launch() -> Result<(), String> {
    if let Some((url, _token)) = existing_attach() {
        unsafe {
            std::env::set_var("HELMR_ACTIVE", "1");
        }
        scrub_launcher_env();
        eprintln!("helmr: T3 main UI attached to existing shim {url}");
        return Ok(());
    }
    let state_dir = state_dir();
    secure_fs::secure_dir(&state_dir).map_err(|error| {
        format!("cannot create HelmR state dir {}: {error}", state_dir.display())
    })?;
    let host_dir = state_dir.join("host");
    secure_fs::secure_dir(&host_dir)
        .map_err(|error| format!("cannot create HelmR host dir {}: {error}", host_dir.display()))?;

    let host_addr_override = env_nonempty("HELMR_HOST_ADDR");
    let host_token =
        resolve_host_token(host_addr_override.as_deref(), env_nonempty("HELMR_HOST_TOKEN"))?;
    let host_addr = match host_addr_override {
        Some(addr) => addr,
        None => {
            let host_file = host_dir.join("host.json");
            // A previous run's address file must not be read before the new host writes its own.
            let _ = std::fs::remove_file(&host_file);
            spawn_host(&state_dir, &host_dir, &host_token)?;
            wait_for_host_file(&host_file)?
        }
    };

    let shim_addr = env_nonempty("HELMR_SHIM_ADDR")
        .unwrap_or_else(|| format!("127.0.0.1:{}", free_port().unwrap_or(0)));
    let token = match env_nonempty("HELMR_T3_TOKEN") {
        Some(token) => token,
        None => random_token()?,
    };
    spawn_shim(&state_dir, &host_addr, &shim_addr, &token, &host_token)?;
    wait_for_tcp(&shim_addr)?;

    let url = format!("http://{shim_addr}");
    // SAFETY: called on the main thread before any app/worker threads read these variables.
    unsafe {
        std::env::set_var("T3_URL", &url);
        std::env::set_var("T3_TOKEN", &token);
        std::env::set_var("HELMR_ACTIVE", "1");
    }
    scrub_launcher_env();
    eprintln!("helmr: T3 main UI attached to {url} (host {host_addr})");
    Ok(())
}

fn spawn_host(state_dir: &Path, host_dir: &Path, host_token: &str) -> Result<(), String> {
    let bin = binary("HELMR_HOST_BIN", "helmr-host");
    let (log, log_err) = log_pair(state_dir, "helmr-host.log")?;
    let spawn_addr = env_nonempty("HELMR_SPAWN_ADDR").unwrap_or_else(|| "127.0.0.1:0".into());
    let cwd = default_cwd();
    let mut command = Command::new(&bin);
    command
        .arg("--addr")
        .arg(&spawn_addr)
        .arg("--state-dir")
        .arg(host_dir)
        .arg("--cwd")
        .arg(&cwd)
        .arg("--exit-on-stdin-eof")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    scrub_host_spawn_env(&mut command, host_token);
    if env_truthy("HELMR_FIXTURE") {
        command.arg("--fixture");
    }
    if std::env::var_os("HELMR_NO_SEED_THREAD").is_some() {
        command.arg("--no-seed-thread");
    }
    if let Some(preset) = env_nonempty("HELMR_PERMISSION_PRESET") {
        command.arg("--permission-preset").arg(preset);
    }
    if let Some(omo) = env_nonempty("HELMR_OMO_BIN") {
        command.arg("--omo-bin").arg(omo);
    }
    if let Some(dir) = env_nonempty("HELMR_OMO_AGENT_DIR") {
        command.arg("--omo-agent-dir").arg(dir);
    }
    if let Some(provider) = env_nonempty("HELMR_PROVIDER") {
        command.arg("--provider").arg(provider);
    }
    if let Some(model) = env_nonempty("HELMR_MODEL") {
        command.arg("--model").arg(model);
    }
    if let Some(dir) = env_nonempty("HELMR_DORI_HOME") {
        command.arg("--dori-home").arg(dir);
    }
    if let Some(bin) = env_nonempty("HELMR_DORI_BIN") {
        command.arg("--dori-bin").arg(bin);
    }
    if let Some(target) = env_nonempty("HELMR_DORI_BRIDGE_TARGET") {
        command.arg("--dori-bridge-target").arg(target);
    }
    hide_console(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not spawn helmr-host ({}): {error}", bin.display()))?;
    let stdin = child.stdin.take();
    managed().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(Managed {
        child,
        stdin,
        label: "helmr-host",
    });
    Ok(())
}

fn scrub_launcher_env() {
    unsafe {
        for name in [
            "HELMR_HOST_HUMAN_TOKEN",
            "HELMR_HOST_TOKEN",
            "HELMR_HOST_BOT_TOKENS",
            "HELMR_T3_TOKEN",
        ] {
            std::env::remove_var(name);
        }
    }
}

fn scrub_host_spawn_env(command: &mut Command, host_token: &str) {
    command
        .env("HELMR_HOST_HUMAN_TOKEN", host_token)
        .env_remove("HELMR_HOST_TOKEN")
        .env_remove("HELMR_T3_TOKEN")
        .env_remove("T3_TOKEN")
        .env_remove("T3_URL");
}

fn scrub_shim_spawn_env(command: &mut Command, token: &str, host_token: &str) {
    command
        .env("HELMR_T3_TOKEN", token)
        .env("HELMR_HOST_TOKEN", host_token)
        .env_remove("HELMR_HOST_HUMAN_TOKEN")
        .env_remove("HELMR_HOST_BOT_TOKENS")
        .env_remove("T3_TOKEN")
        .env_remove("T3_URL");
}

fn wait_for_host_file(host_file: &Path) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Ok(bytes) = std::fs::read(host_file) {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(addr) = value.get("addr").and_then(serde_json::Value::as_str) {
                    return Ok(addr.to_string());
                }
            }
        }
        if Instant::now() >= deadline {
            return Err("helmr-host did not report its listening address".into());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn spawn_shim(
    state_dir: &Path,
    host_addr: &str,
    shim_addr: &str,
    token: &str,
    host_token: &str,
) -> Result<(), String> {
    let bin = binary("HELMR_SHIM_BIN", "helmr-t3shim");
    let (log, log_err) = log_pair(state_dir, "helmr-t3shim.log")?;
    let mut command = Command::new(&bin);
    command
        .arg("--host-addr")
        .arg(host_addr)
        .arg("--addr")
        .arg(shim_addr)
        .arg("--exit-on-stdin-eof")
        .stdin(Stdio::piped())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err));
    scrub_shim_spawn_env(&mut command, token, host_token);
    hide_console(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("could not spawn helmr-t3shim ({}): {error}", bin.display()))?;
    let stdin = child.stdin.take();
    managed().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(Managed {
        child,
        stdin,
        label: "helmr-t3shim",
    });
    Ok(())
}

fn wait_for_tcp(addr: &str) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if TcpStream::connect_timeout(
            &addr.parse().map_err(|error| format!("bad address {addr}: {error}"))?,
            Duration::from_millis(250),
        )
        .is_ok()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("helmr-t3shim did not listen on {addr}"));
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn free_port() -> Option<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    listener.local_addr().ok().map(|addr| addr.port())
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn resolve_host_token(attach: Option<&str>, explicit: Option<String>) -> Result<String, String> {
    let explicit = explicit.map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
    if attach.is_some() {
        return explicit.ok_or_else(|| {
            "HELMR_HOST_ADDR attach requires an explicit HELMR_HOST_TOKEN for the existing host"
                .to_string()
        });
    }
    match explicit {
        Some(token) => Ok(token),
        None => random_token(),
    }
}

fn random_token() -> Result<String, String> {
    random_token_from(fill_random)
}

fn random_token_from(fill: impl FnOnce(&mut [u8]) -> Result<(), String>) -> Result<String, String> {
    let mut bytes = [0u8; 32];
    fill(&mut bytes)?;
    if bytes.iter().all(|byte| *byte == 0) {
        return Err("random source returned all-zero bytes".into());
    }
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(windows)]
fn fill_random(bytes: &mut [u8]) -> Result<(), String> {
    #[link(name = "bcrypt")]
    unsafe extern "system" {
        fn BCryptGenRandom(
            h_algorithm: *mut std::ffi::c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
    const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 2;
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status != 0 {
        return Err(format!("BCryptGenRandom failed with status {status:#x}"));
    }
    Ok(())
}

#[cfg(unix)]
fn fill_random(bytes: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom")
        .map_err(|error| format!("cannot open /dev/urandom: {error}"))?;
    file.read_exact(bytes).map_err(|error| format!("cannot read /dev/urandom: {error}"))
}

fn stop_children() {
    let mut children =
        std::mem::take(&mut *managed().lock().unwrap_or_else(|poisoned| poisoned.into_inner()));
    for child in &mut children {
        child.stdin.take();
    }
    let deadline = Instant::now() + Duration::from_millis(800);
    loop {
        let done = children.iter_mut().all(|child| child.child.try_wait().ok().flatten().is_some());
        if done || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    for child in &mut children {
        if child.child.try_wait().ok().flatten().is_none() {
            let _ = child.child.kill();
            let _ = child.child.wait();
        }
        eprintln!("helmr: stopped {}", child.label);
    }
}

/// Cleanly ends managed host/shim children (called from the app's quit cleanup).
pub fn shutdown(_app: &mut App, cleanup: QuitCleanup, _tx: &mut rune::Tx) {
    stop_children();
    cleanup.finish();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helmr_is_the_default_launcher() {
        assert!(enabled());
    }

    #[test]
    fn truthy_values_match_the_launcher_env_contract() {
        for value in ["1", "true", "TRUE", "yes", "on", "helmr", "spawn", "attach", "fixture"] {
            assert!(truthy_value(value), "{value}");
        }
        for value in ["", "0", "false", "no", "off", "other"] {
            assert!(!truthy_value(value), "{value}");
        }
    }

    #[test]
    fn launcher_env_scrubs_helmr_tokens() {
        unsafe {
            std::env::set_var("HELMR_HOST_HUMAN_TOKEN", "a");
            std::env::set_var("HELMR_HOST_TOKEN", "b");
            std::env::set_var("HELMR_HOST_BOT_TOKENS", "c");
            std::env::set_var("HELMR_T3_TOKEN", "d");
        }
        scrub_launcher_env();
        for name in [
            "HELMR_HOST_HUMAN_TOKEN",
            "HELMR_HOST_TOKEN",
            "HELMR_HOST_BOT_TOKENS",
            "HELMR_T3_TOKEN",
        ] {
            assert!(std::env::var_os(name).is_none(), "{name} must be scrubbed from app env");
        }
    }

    #[test]
    fn spawn_env_scrubs_unrelated_tokens() {
        let mut host = Command::new("unused");
        scrub_host_spawn_env(&mut host, "host-secret");
        let host_envs: Vec<(String, Option<String>)> = host
            .get_envs()
            .map(|(k, v)| {
                (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
            })
            .collect();
        assert!(host_envs.iter().any(|(k, v)| k == "HELMR_HOST_HUMAN_TOKEN" && v.is_some()));
        for name in ["HELMR_HOST_TOKEN", "HELMR_T3_TOKEN", "T3_TOKEN", "T3_URL"] {
            assert!(
                host_envs.iter().any(|(k, v)| k == name && v.is_none()),
                "host spawn must remove {name}: {host_envs:?}"
            );
        }
        let mut shim = Command::new("unused");
        scrub_shim_spawn_env(&mut shim, "adapter-secret", "host-secret");
        let shim_envs: Vec<(String, Option<String>)> = shim
            .get_envs()
            .map(|(k, v)| {
                (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))
            })
            .collect();
        assert!(shim_envs.iter().any(|(k, v)| k == "HELMR_T3_TOKEN" && v.is_some()));
        assert!(shim_envs.iter().any(|(k, v)| k == "HELMR_HOST_TOKEN" && v.is_some()));
        for name in ["HELMR_HOST_HUMAN_TOKEN", "HELMR_HOST_BOT_TOKENS", "T3_TOKEN", "T3_URL"] {
            assert!(
                shim_envs.iter().any(|(k, v)| k == name && v.is_none()),
                "shim spawn must remove {name}: {shim_envs:?}"
            );
        }
    }

    #[test]
    fn attach_requires_an_explicit_host_token() {
        assert!(resolve_host_token(Some("127.0.0.1:1"), None).is_err());
        assert!(resolve_host_token(Some("127.0.0.1:1"), Some("  ".into())).is_err());
        assert_eq!(resolve_host_token(Some("127.0.0.1:1"), Some(" tok ".into())).unwrap(), "tok");
        let spawned = resolve_host_token(None, None).unwrap();
        assert_eq!(spawned.len(), 64);
        assert!(spawned.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn rng_failure_is_an_error_not_a_zero_token() {
        assert!(random_token_from(|_| Err("rng failed".into())).is_err());
        assert!(
            random_token_from(|bytes| {
                bytes.fill(0);
                Ok(())
            })
            .is_err()
        );
    }

    #[test]
    fn nonempty_values_trim_and_reject_blank() {
        assert_eq!(nonempty_value("  state dir  "), Some("state dir".into()));
        assert_eq!(nonempty_value(" \t\n "), None);
        assert_eq!(nonempty_value(""), None);
    }

    #[test]
    fn explicit_binary_wins_and_a_sibling_is_found_next_to_the_exe() {
        let dir = std::env::temp_dir().join(format!("helmr-launcher-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join(if cfg!(windows) { "t3code.exe" } else { "t3code" });
        std::fs::write(&exe, b"test").unwrap();
        let sibling = dir.join(if cfg!(windows) { "helmr-host.exe" } else { "helmr-host" });
        std::fs::write(&sibling, b"test").unwrap();
        assert_eq!(
            choose_binary(Some("/explicit/host"), "helmr-host", Some(&exe)),
            PathBuf::from("/explicit/host")
        );
        assert_eq!(choose_binary(None, "helmr-host", Some(&exe)), sibling);
        assert_eq!(choose_binary(None, "helmr-t3shim", Some(&exe)), PathBuf::from("helmr-t3shim"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn log_pair_creates_separate_stdout_and_stderr_files() {
        let dir = std::env::temp_dir().join(format!("helmr-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (mut out, mut err) = log_pair(&dir, "child.log").unwrap();
        use std::io::Write;
        writeln!(out, "stdout line").unwrap();
        writeln!(err, "stderr line").unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("child.log")).unwrap(),
            "stdout line\nstderr line\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_port_returns_a_local_bindable_port() {
        let port = free_port().expect("a loopback port");
        assert_ne!(port, 0);
        let listener = TcpListener::bind(("127.0.0.1", port));
        assert!(listener.is_ok(), "port {port} should be bindable on localhost");
    }

    #[cfg(windows)]
    fn assert_user_only(path: &Path) {
        let output = std::process::Command::new("icacls").arg(path).output().expect("icacls");
        assert!(output.status.success(), "icacls failed for {}: {output:?}", path.display());
        let stdout = String::from_utf8_lossy(&output.stdout);
        let ace_lines: Vec<&str> =
            stdout.lines().map(str::trim).filter(|line| line.contains(":(")).collect();
        assert_eq!(ace_lines.len(), 1, "expected one user ACE for {}: {stdout}", path.display());
        let line = ace_lines[0];
        assert!(line.contains("(F)"), "current user full access: {stdout}");
        assert!(!line.contains("(I)"), "no inherited ACEs: {stdout}");
        let lower = line.to_ascii_lowercase();
        assert!(
            !lower.contains("everyone")
                && !lower.contains("builtin")
                && !lower.contains("authenticated users")
                && !lower.contains("nt authority"),
            "foreign principal: {stdout}"
        );
    }

    #[cfg(unix)]
    fn assert_user_only(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, if meta.is_dir() { 0o700 } else { 0o600 }, "mode for {}", path.display());
    }

    #[test]
    fn launcher_state_dirs_and_logs_are_user_only() {
        let dir = std::env::temp_dir().join(format!("helmr-secure-main-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        secure_fs::secure_dir(&dir).unwrap();
        std::fs::write(dir.join("child.log"), "old").unwrap();
        let (mut out, mut err) = log_pair(&dir, "child.log").unwrap();
        use std::io::Write;
        writeln!(out, "stdout").unwrap();
        writeln!(err, "stderr").unwrap();
        assert_user_only(&dir);
        assert_user_only(&dir.join("child.log"));
        assert_eq!(std::fs::read_to_string(dir.join("child.log")).unwrap(), "stdout\nstderr\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
