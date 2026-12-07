use std::backtrace::Backtrace;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, mpsc};
use std::thread::{self, ThreadId};

use baud_core::tuning::LOG_FILE_BYTES;
use rune::{MenuItem, Tx};
use tracing_subscriber::filter::{LevelFilter, Targets, filter_fn};
use tracing_subscriber::fmt::format::FmtSpan;
use tracing_subscriber::prelude::*;

static LOG: OnceLock<Writer> = OnceLock::new();

enum Record {
    Line(Vec<u8>),
    Flush(mpsc::Sender<()>),
}

#[derive(Clone)]
pub(crate) struct Writer(mpsc::Sender<Record>);

impl Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .send(Record::Line(bytes.to_vec()))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let (ack, done) = mpsc::channel();
        self.0
            .send(Record::Flush(ack))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        done.recv().map_err(|_| io::ErrorKind::BrokenPipe.into())
    }
}

fn start(dir: PathBuf) -> io::Result<(Writer, ThreadId)> {
    let (send, receive) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("baud-log".into())
        .spawn(move || {
            if let Err(e) = write_log(&dir, receive) {
                let _ = writeln!(io::stderr(), "baud: log writer stopped ({})", e.kind());
            }
        })?;
    Ok((Writer(send), worker.thread().id()))
}

fn write_log(dir: &Path, records: mpsc::Receiver<Record>) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("baud.log"))?;
    for record in records {
        match record {
            Record::Line(line) => {
                let line = if line.len() as u64 <= LOG_FILE_BYTES {
                    &line
                } else {
                    b"WARN baud: oversized log record omitted\n".as_slice()
                };
                // Keep the active file's identity stable so every process locks the same file.
                file.lock()?;
                if file.seek(SeekFrom::End(0))? + line.len() as u64 > LOG_FILE_BYTES {
                    file.rewind()?;
                    io::copy(&mut file, &mut File::create(dir.join("baud.log.1"))?)?;
                    file.set_len(0)?;
                    file.rewind()?;
                }
                file.write_all(line)?;
                file.unlock()?;
            }
            Record::Flush(ack) => {
                let _ = ack.send(());
            }
        }
    }
    Ok(())
}

fn subscriber(writer: Writer, targets: Targets) -> impl tracing::Subscriber {
    let level = targets.default_level().unwrap_or(LevelFilter::INFO);
    tracing_subscriber::registry().with(
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_span_events(FmtSpan::CLOSE)
            .with_writer(move || writer.clone())
            .with_filter(targets.with_default(level))
            // Wire diagnostics from dependencies can include secrets.
            .with_filter(filter_fn(|meta| {
                let target = meta.target();
                target == "baud" || target.starts_with("baud::") || target.starts_with("baud_")
            })),
    )
}

fn install_panic_hook(writer: Writer, worker: ThreadId) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if thread::current().id() != worker {
            let time = baud_core::rfc3339_utc(std::time::SystemTime::now());
            let location = info
                .location()
                .map_or_else(|| "<unknown>".to_owned(), ToString::to_string);
            let trace = Backtrace::force_capture();
            // The payload may contain a formatted error, ticket, URL, or response body.
            let mut writer = writer.clone();
            let record = format!("{time} ERROR baud: panic at {location}\n{trace}\n");
            if writer.write_all(record.as_bytes()).is_ok() {
                let _ = writer.flush();
            }
        }
        previous(info);
    }));
}

/// The OS's log folder for baud (`AppDirs::logs`): macOS `~/Library/Logs/baud`, Windows
/// `%LOCALAPPDATA%\baud\Logs`, elsewhere `$XDG_STATE_HOME/baud/logs`.
fn folder() -> Option<PathBuf> {
    Some(rune::dirs::AppDirs::new("baud")?.logs().to_owned())
}

pub fn init() -> io::Result<()> {
    let dir = folder().ok_or(io::ErrorKind::NotFound)?;
    let (writer, worker) = install(dir)?;
    install_panic_hook(writer, worker);
    // Rune normally exits without dropping locals.
    rune::fast_exit(shutdown);
    tracing::info!("baud started");
    Ok(())
}

/// Logs to `baud.log` in `dir`, filtered by `BAUD_LOG`. The live tests call it with
/// `BAUD_LIVE_LOG`'s folder, to read what a real server's traffic leaves in the log.
pub(crate) fn install(dir: PathBuf) -> io::Result<(Writer, ThreadId)> {
    let (writer, worker) = start(dir)?;
    let targets = std::env::var("BAUD_LOG")
        .unwrap_or_default()
        .parse()
        .unwrap_or_default();
    tracing::subscriber::set_global_default(subscriber(writer.clone(), targets))
        .map_err(io::Error::other)?;
    let _ = LOG.set(writer.clone());
    Ok((writer, worker))
}

/// The menu item that shows the log's folder in the file browser. It stays enabled when the
/// folder isn't there (a failed start): Rune checks the path off the UI thread, so nothing opens
/// and nothing is created.
pub(crate) fn open_folder_item() -> MenuItem<crate::State> {
    MenuItem::new("Open Log Folder", open_folder)
}

fn open_folder(_: &mut crate::State, tx: &mut Tx) {
    if let Some(dir) = folder() {
        let _ = tx.open_path(dir);
    }
}

pub fn shutdown() {
    if let Some(mut writer) = LOG.get().cloned() {
        let _ = writer.flush();
    }
}

#[cfg(test)]
mod tests;
