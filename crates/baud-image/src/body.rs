//! Streaming a local file as an HTTP request body, and watching the upload it feeds.

use std::io::SeekFrom;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use baud_core::{Error, Phase, Progress, Result};
use bytes::Bytes;
use http_body::{Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncSeekExt, ReadBuf};

/// How much one frame carries.
pub const CHUNK: usize = 1 << 20;
/// An upload that sends nothing (or gets no answer) for this long has failed.
pub const STALL: Duration = Duration::from_secs(5 * 60);
/// How often [`guarded`] looks for cancellation and stalls.
const WATCH: Duration = Duration::from_millis(250);

/// Drives an upload whose bodies count on `meter`, failing it once the meter's progress is
/// cancelled or when nothing moves for [`STALL`]. A [`FileBody`] sees a cancel only when asked
/// for more, which never happens while a stalled server isn't reading.
pub async fn guarded<T>(send: impl Future<Output = Result<T>>, meter: &Meter) -> Result<T> {
    let progress = meter.progress();
    tokio::pin!(send);
    let mut tick = tokio::time::interval(WATCH);
    let (mut seen, mut since) = (meter.done(), tokio::time::Instant::now());
    loop {
        tokio::select! {
            r = &mut send => return match r {
                Err(_) if progress.is_cancelled() => Err(Error::Cancelled),
                r => r,
            },
            _ = tick.tick() => {
                progress.check()?;
                let done = meter.done();
                if done != seen {
                    (seen, since) = (done, tokio::time::Instant::now());
                } else if since.elapsed() > STALL {
                    return Err(Error::Network(format!(
                        "Upload stalled for {} minutes",
                        STALL.as_secs() / 60
                    )));
                }
            }
        }
    }
}

/// Counts bytes for one [`Phase`] across several bodies (an OVF's disks) and reports the total.
/// Clones share the count.
#[derive(Clone, Debug)]
pub struct Meter {
    progress: Progress,
    phase: Phase,
    done: Arc<AtomicU64>,
    total: Option<u64>,
}

impl Meter {
    pub fn new(progress: Progress, phase: Phase, total: Option<u64>) -> Self {
        Self {
            progress,
            phase,
            done: Arc::new(AtomicU64::new(0)),
            total,
        }
    }

    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn add(&self, n: u64) {
        let done = self.done.fetch_add(n, Ordering::AcqRel) + n;
        self.progress.report(self.phase, done, self.total);
    }

    /// Sets the count, e.g. back to where a retried chunk started.
    pub fn set(&self, done: u64) {
        self.done.store(done, Ordering::Release);
        self.progress.report(self.phase, done, self.total);
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Acquire)
    }
}

/// `len` bytes of a file from `offset`, as an `http_body::Body` of exact size. It fails the
/// request (with an error reading "cancelled") once the meter's progress is cancelled.
///
/// ```text
/// let body = FileBody::open(&path, 0, len, meter.clone()).await?;
/// client.put(url).body(reqwest::Body::wrap(body)).send().await
/// ```
#[derive(Debug)]
pub struct FileBody {
    file: tokio::fs::File,
    remaining: u64,
    meter: Meter,
    buf: Vec<u8>,
}

impl FileBody {
    pub async fn open(path: &Path, offset: u64, len: u64, meter: Meter) -> Result<Self> {
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| crate::io(path, e))?;
        let size = file.metadata().await.map_err(|e| crate::io(path, e))?.len();
        if offset.checked_add(len).is_none_or(|end| end > size) {
            return Err(crate::local(format!(
                "{}: {len} bytes at {offset} run past its end ({size} bytes)",
                path.display()
            )));
        }
        file.seek(SeekFrom::Start(offset))
            .await
            .map_err(|e| crate::io(path, e))?;
        Ok(Self {
            file,
            remaining: len,
            meter,
            buf: Vec::new(),
        })
    }

    /// The whole file.
    pub async fn whole(path: &Path, meter: Meter) -> Result<Self> {
        let len = tokio::fs::metadata(path)
            .await
            .map_err(|e| crate::io(path, e))?
            .len();
        Self::open(path, 0, len, meter).await
    }

    pub fn len(&self) -> u64 {
        self.remaining
    }

    pub fn is_empty(&self) -> bool {
        self.remaining == 0
    }
}

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        if this.meter.progress.is_cancelled() {
            return Poll::Ready(Some(Err(std::io::Error::other("cancelled"))));
        }
        let want = this.remaining.min(CHUNK as u64) as usize;
        if this.buf.len() != want {
            this.buf.resize(want, 0);
        }
        let mut read = ReadBuf::new(&mut this.buf);
        match Pin::new(&mut this.file).poll_read(cx, &mut read) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let n = read.filled().len();
                if n == 0 {
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the file got shorter while it was being sent",
                    ))));
                }
                let chunk = Bytes::copy_from_slice(&this.buf[..n]);
                this.remaining -= n as u64;
                this.meter.add(n as u64);
                Poll::Ready(Some(Ok(Frame::data(chunk))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body::Body as _;
    use std::io::Write;
    use std::sync::Mutex;

    async fn collect(mut body: FileBody) -> std::result::Result<Vec<u8>, std::io::Error> {
        let mut out = Vec::new();
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            out.extend_from_slice(frame?.data_ref().unwrap());
        }
        Ok(out)
    }

    #[tokio::test]
    async fn streams_a_range_and_reports_bytes() {
        let mut f = tempfile::NamedTempFile::new().unwrap();
        let data: Vec<u8> = (0..(CHUNK * 2 + 10)).map(|i| i as u8).collect();
        f.write_all(&data).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let meter = Meter::new(
            Progress::new(move |s| log.lock().unwrap().push(s.done)),
            Phase::Uploading,
            Some(data.len() as u64),
        );
        let body = FileBody::open(f.path(), 5, (CHUNK + 7) as u64, meter.clone())
            .await
            .unwrap();
        assert_eq!(
            http_body::Body::size_hint(&body).exact(),
            Some((CHUNK + 7) as u64)
        );
        assert_eq!(collect(body).await.unwrap(), &data[5..CHUNK + 12]);
        assert_eq!(meter.done(), (CHUNK + 7) as u64);
        assert_eq!(*seen.lock().unwrap().last().unwrap(), (CHUNK + 7) as u64);
        assert!(
            FileBody::open(f.path(), 10, data.len() as u64, meter)
                .await
                .is_err()
        );
    }

    /// An upload the server stopped reading ends at a cancel, or after [`STALL`]
    /// without progress, though the body is never asked for another frame.
    #[tokio::test(start_paused = true)]
    async fn a_stalled_upload_ends_at_a_cancel_or_after_the_stall_limit() {
        let progress = Progress::ignore();
        let meter = Meter::new(progress.clone(), Phase::Uploading, None);
        let stuck = std::future::pending::<Result<()>>;
        let cancel = progress.clone();
        let r = guarded(
            async {
                cancel.cancel();
                stuck().await
            },
            &meter,
        )
        .await;
        assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");

        let meter = Meter::new(Progress::ignore(), Phase::Uploading, None);
        let started = tokio::time::Instant::now();
        let moving = async {
            for _ in 0..3 {
                tokio::time::sleep(STALL / 2).await;
                meter.add(1);
            }
            stuck().await
        };
        let r = guarded(moving, &meter).await;
        assert!(
            matches!(&r, Err(Error::Network(m)) if m.contains("stalled")),
            "{r:?}"
        );
        // Progress kept it going; the stall counts from the last byte.
        assert!(started.elapsed() > STALL * 2, "{:?}", started.elapsed());
        assert_eq!(guarded(async { Ok(7) }, &meter).await.unwrap(), 7);
    }
}
