use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::process::Command;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

use crate::settings::{Paths, Settings};
use crate::update::{BUILD_COMMIT, BUILD_TAG, VERSION};

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BUNDLE_LOG: usize = 2 * 1024 * 1024;
const MAX_DISK_IMAGES: usize = 256;
const MAX_DISK_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone)]
struct Tee {
    file: Arc<Mutex<Option<fs::File>>>,
}

struct TeeWriter {
    file: Arc<Mutex<Option<fs::File>>>,
}

impl Write for TeeWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let mut stdout = io::stdout().lock();
        if let Err(e) = stdout.write_all(bytes) {
            eprintln!("log output failed: {e}");
        }
        if let Err(e) = stdout.flush() {
            eprintln!("log output flush failed: {e}");
        }
        if let Some(file) = self.file.lock().as_mut()
            && let Err(e) = file.write_all(bytes)
        {
            eprintln!("log file write failed: {e}");
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.lock().as_mut() {
            file.flush()?;
        }
        io::stdout().flush()
    }
}

impl<'a> MakeWriter<'a> for Tee {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.clone(),
        }
    }
}

fn timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    info.payload()
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| info.payload().downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

pub fn init_logging(paths: &Paths) -> PathBuf {
    let dir = paths.logs();
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("cannot create log directory {}: {e}", dir.display());
    }
    let path = dir.join("nimbus.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let old = dir.join("nimbus.log.1");
        if let Err(e) = fs::rename(&path, &old) {
            eprintln!("cannot rotate log {}: {e}", path.display());
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| eprintln!("cannot open log {}: {e}", path.display()))
        .ok();
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("info,wgpu_core=warn,wgpu_hal=warn,naga=warn,str0m=warn,is=warn")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(Tee {
            file: Arc::new(Mutex::new(file)),
        })
        .init();
    path
}

pub fn panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

pub fn install_panic_hook(paths: &Paths) {
    let dir = paths.logs();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_message(info);
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".into());
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_owned();
        let report = format!(
            "Nimbus panic\nthread: {thread}\nlocation: {location}\nmessage: {message}\n\n{}",
            std::backtrace::Backtrace::force_capture()
        );
        eprintln!("{report}");
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("cannot create crash log directory {}: {e}", dir.display());
            return;
        }
        let path = dir.join(format!("panic-{}.log", timestamp()));
        if let Err(e) = fs::write(&path, report) {
            eprintln!("cannot write crash log {}: {e}", path.display());
        } else {
            eprintln!("crash log: {}", path.display());
        }
    }));
}

pub fn report_fatal(error: &str, paths: &Paths) {
    let dir = paths.logs();
    let report = format!(
        "Nimbus fatal error\nversion: {VERSION}\nbuild: {BUILD_TAG}\ncommit: {BUILD_COMMIT}\nplatform: {} {}\n\n{error}",
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    eprintln!("{report}");
    let path = dir.join(format!("fatal-{}.log", timestamp()));
    if let Err(e) = fs::create_dir_all(&dir).and_then(|_| fs::write(&path, &report)) {
        eprintln!("cannot write fatal log {}: {e}", path.display());
    }
    show_dialog(
        "Nimbus stopped",
        &format!(
            "Nimbus encountered an unexpected error.\n\n{error}\n\nLogs: {}",
            dir.display()
        ),
    );
}

pub fn export_bundle(
    paths: &Paths,
    settings: &Settings,
    renderer: &str,
    gamepads: &[(u8, String)],
) -> io::Result<PathBuf> {
    let dir = paths.diagnostics();
    fs::create_dir_all(&dir)?;
    let path = dir.join(format!("nimbus-diagnostics-{}.txt", timestamp()));
    let log = fs::read(paths.logs().join("nimbus.log")).unwrap_or_default();
    let log_start = log.len().saturating_sub(MAX_BUNDLE_LOG);
    let log = String::from_utf8_lossy(&log[log_start..]);
    let settings = serde_json::to_string_pretty(settings).unwrap_or_else(|_| "unavailable".into());
    let pads = gamepads
        .iter()
        .map(|(slot, name)| format!("P{} {name}", slot + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let bundle = format!(
        "Nimbus diagnostics\nversion: {VERSION}\nbuild: {BUILD_TAG}\ncommit: {BUILD_COMMIT}\nplatform: {} {}\nrenderer: {renderer}\ncontrollers: {}\n\nsettings.json\n{settings}\n\nlog\n{log}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        if pads.is_empty() { "none".into() } else { pads }
    );
    fs::write(&path, bundle)?;
    Ok(path)
}

pub fn prune_image_cache(dir: &std::path::Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(PathBuf, u64, SystemTime)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                entry.path(),
                meta.len(),
                meta.modified().unwrap_or(UNIX_EPOCH),
            ))
        })
        .collect();
    let total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    if files.len() <= MAX_DISK_IMAGES && total <= MAX_DISK_BYTES {
        return;
    }
    files.sort_by_key(|(_, _, modified)| *modified);
    let mut bytes = total;
    while files.len() > MAX_DISK_IMAGES.saturating_sub(32) || bytes > MAX_DISK_BYTES / 2 {
        let Some((path, len, _)) = files.first().cloned() else {
            break;
        };
        if let Err(e) = fs::remove_file(&path) {
            eprintln!("cannot prune image cache {}: {e}", path.display());
            break;
        }
        bytes = bytes.saturating_sub(len);
        files.remove(0);
    }
}

pub fn show_dialog(title: &str, message: &str) {
    #[cfg(target_os = "linux")]
    {
        for program in ["zenity", "kdialog"] {
            let mut command = Command::new(program);
            if program == "zenity" {
                command.args(["--error", "--title", title, "--text", message]);
            } else {
                command.args(["--title", title, "--error", message]);
            }
            if let Ok(mut child) = command.spawn() {
                if let Err(e) = child.wait() {
                    eprintln!("error dialog failed: {e}");
                }
                return;
            }
        }
        if let Ok(mut child) = Command::new("notify-send").args([title, message]).spawn()
            && let Err(e) = child.wait()
        {
            eprintln!("error notification failed: {e}");
        }
    }
    #[cfg(target_os = "macos")]
    {
        let script = format!(
            "display dialog \"Nimbus encountered an unexpected error. See the log for details.\" with title \"{title}\" buttons {{\"Quit\"}} default button 1 with icon stop"
        );
        if let Ok(mut child) = Command::new("osascript").args(["-e", &script]).spawn()
            && let Err(e) = child.wait()
        {
            eprintln!("error dialog failed: {e}");
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (title, message);
    }
}
