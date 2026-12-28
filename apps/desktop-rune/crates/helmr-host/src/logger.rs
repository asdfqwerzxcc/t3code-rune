use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const BUFFER_CAPACITY: usize = 64 * 1024;
const FLUSH_INTERVAL: Duration = Duration::from_millis(250);
const QUEUE_LINES: usize = 4096;
const SHUTDOWN_SENTINEL: &str = "\0__helmr_host_logger_shutdown__";

pub fn truthy(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

fn rotated_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "helmr-host.log".into());
    path.with_file_name(format!("{name}.1"))
}

fn open_append(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

pub struct RotatingWriter {
    path: PathBuf,
    max_bytes: u64,
    writer: Option<BufWriter<File>>,
    current_bytes: u64,
}

impl RotatingWriter {
    pub fn new(path: &Path, max_bytes: u64) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = open_append(path)?;
        let current_bytes = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes: max_bytes.max(1),
            writer: Some(BufWriter::with_capacity(BUFFER_CAPACITY, file)),
            current_bytes,
        })
    }

    pub fn write_line(&mut self, line: &str) -> std::io::Result<()> {
        let bytes = line.as_bytes();
        let needs_newline = !bytes.ends_with(b"\n");
        let size = bytes.len() as u64 + u64::from(needs_newline);
        if self.current_bytes > 0 && self.current_bytes.saturating_add(size) > self.max_bytes {
            self.rotate()?;
        }
        let Some(writer) = self.writer.as_mut() else { return Ok(()) };
        writer.write_all(bytes)?;
        if needs_newline {
            writer.write_all(b"\n")?;
        }
        self.current_bytes = self.current_bytes.saturating_add(size);
        Ok(())
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        if let Some(writer) = self.writer.as_mut() {
            writer.flush()?;
        }
        Ok(())
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut writer) = self.writer.take() {
            writer.flush()?;
        }
        let rotated = rotated_path(&self.path);
        let _ = fs::remove_file(&rotated);
        if fs::rename(&self.path, &rotated).is_err() {
            let _ = fs::write(&self.path, b"");
        }
        let file = open_append(&self.path)?;
        self.writer = Some(BufWriter::with_capacity(BUFFER_CAPACITY, file));
        self.current_bytes = 0;
        Ok(())
    }
}

struct LoggerHandle {
    tx: mpsc::SyncSender<String>,
    join: Mutex<Option<JoinHandle<()>>>,
}

static LOGGER: OnceLock<Option<LoggerHandle>> = OnceLock::new();
static EVENTS_ENABLED: OnceLock<bool> = OnceLock::new();
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

fn spawn_logger(writer: RotatingWriter) -> Option<LoggerHandle> {
    let (tx, rx) = mpsc::sync_channel::<String>(QUEUE_LINES);
    let join = std::thread::Builder::new()
        .name("helmr-host-logger".into())
        .spawn(move || {
            let mut writer = writer;
            let mut last_flush = Instant::now();
            'logger: loop {
                match rx.recv_timeout(FLUSH_INTERVAL) {
                    Ok(line) => {
                        if line == SHUTDOWN_SENTINEL {
                            let _ = writer.flush();
                            break;
                        }
                        let _ = writer.write_line(&line);
                        let mut drained = 0usize;
                        while drained < 64 {
                            match rx.try_recv() {
                                Ok(next) => {
                                    if next == SHUTDOWN_SENTINEL {
                                        let _ = writer.flush();
                                        break 'logger;
                                    }
                                    let _ = writer.write_line(&next);
                                    drained += 1;
                                }
                                Err(_) => break,
                            }
                        }
                        if drained >= 64 || last_flush.elapsed() >= FLUSH_INTERVAL {
                            let _ = writer.flush();
                            last_flush = Instant::now();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if last_flush.elapsed() >= FLUSH_INTERVAL {
                            let _ = writer.flush();
                            last_flush = Instant::now();
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        let _ = writer.flush();
                        break;
                    }
                }
            }
        })
        .ok()?;
    Some(LoggerHandle { tx, join: Mutex::new(Some(join)) })
}

fn finish_logger(logger: &LoggerHandle) {
    let _ = logger.tx.send(SHUTDOWN_SENTINEL.to_string());
    let join = logger.join.lock().unwrap_or_else(|p| p.into_inner()).take();
    if let Some(join) = join {
        let _ = join.join();
    }
}

pub fn init(path: &Path, max_bytes: u64) {
    let _ = LOGGER.get_or_init(|| match RotatingWriter::new(path, max_bytes) {
        Ok(writer) => spawn_logger(writer),
        Err(error) => {
            eprintln!("helmr-host: logger init failed at {}: {error}", path.display());
            None
        }
    });
}

pub fn enabled() -> bool {
    LOGGER.get().is_some_and(Option::is_some)
}

pub fn info(message: &str) {
    if SHUTTING_DOWN.load(Ordering::Relaxed) {
        return;
    }
    let Some(Some(logger)) = LOGGER.get() else { return };
    let mut line = String::with_capacity(message.len() + 1);
    line.push_str(message);
    if !line.ends_with('\n') {
        line.push('\n');
    }
    let _ = logger.tx.try_send(line);
}

pub fn shutdown() {
    if SHUTTING_DOWN.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(Some(logger)) = LOGGER.get() else { return };
    finish_logger(logger);
}

pub fn event_line_enabled() -> bool {
    *EVENTS_ENABLED.get_or_init(|| {
        std::env::var("HELMR_DEBUG_EVENTS").map(|value| truthy(&value)).unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_debug_env_values_are_parsed_strictly() {
        for on in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(truthy(on), "{on:?} enables event debug logging");
        }
        for off in ["", "0", "false", "off", "no"] {
            assert!(!truthy(off), "{off:?} keeps event debug logging off");
        }
    }

    #[test]
    fn rotating_logger_buffers_until_flush_and_rotates_bounded_files() {
        let dir = std::env::temp_dir().join(format!(
            "helmr-host-logger-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("helmr-host.log");
        let mut logger = RotatingWriter::new(&path, 160).unwrap();
        logger.write_line("first line").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            0,
            "the writer buffers instead of writing synchronously"
        );
        logger.flush().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "first line\n");
        for index in 0..20 {
            logger.write_line(&format!("line {index:02} payload payload payload")).unwrap();
        }
        logger.flush().unwrap();
        let current = fs::metadata(&path).unwrap().len();
        let rotated = fs::metadata(rotated_path(&path)).unwrap().len();
        assert!(current <= 160, "current log stays bounded: {current}");
        assert!(rotated > 0 && rotated <= 160, "rotated log stays bounded: {rotated}");
        assert!(fs::read_to_string(&path).unwrap().contains("payload"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn logger_shutdown_flushes_queued_lines_and_joins_without_deadlock() {
        let dir = std::env::temp_dir().join(format!(
            "helmr-host-logger-shutdown-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let path = dir.join("helmr-host.log");
        let writer = RotatingWriter::new(&path, DEFAULT_MAX_BYTES).unwrap();
        let logger = spawn_logger(writer).expect("logger thread");
        for index in 0..256 {
            let _ = logger.tx.try_send(format!("queued line {index:03}\n"));
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            finish_logger(&logger);
            let _ = done_tx.send(());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_secs(3)).is_ok(),
            "logger shutdown did not join while lines were queued"
        );
        let body = fs::read_to_string(&path).unwrap_or_default();
        assert!(body.contains("queued line 000"), "first queued line flushed: {body}");
        assert!(body.contains("queued line 255"), "last queued line flushed: {body}");
        let _ = fs::remove_dir_all(&dir);
    }
}
