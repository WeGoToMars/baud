//! The `multipart/form-data` body of `POST /nodes/{node}/storage/{storage}/upload`, streamed
//! from disk with an exact length (pveproxy refuses an upload without `Content-Length`).
//!
//! pveproxy parses uploads itself (`PVE::APIServer::AnyEvent::file_upload_multipart`), and
//! strictly: the text fields come first, in the order `content`, `checksum-algorithm`,
//! `checksum`; the file part must be named `filename` and start with its
//! `Content-Disposition`. It finds the end of the file by searching for `\r\n--<boundary>--`,
//! so the boundary is long and random.

use std::hash::{BuildHasher, Hasher};
use std::pin::Pin;
use std::task::{Context, Poll};

use baud_image::FileBody;
use hyper::body::{Body, Bytes, Frame, SizeHint};

/// A fresh boundary: 32 hex digits from the standard library's per-process random keys.
pub fn boundary() -> String {
    let word = || {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
        );
        h.finish()
    };
    format!("baud{:016x}{:016x}", word(), word())
}

/// The `Content-Type` header for a body using `boundary`.
pub fn content_type(boundary: &str) -> String {
    format!("multipart/form-data; boundary={boundary}")
}

/// What goes before and after the file's bytes: the text `fields` in order, then the file
/// part's headers; and the closing boundary. `filename` must already be safe to quote
/// (PVE's normalised names are `[A-Za-z0-9_.-]`).
pub fn frame(boundary: &str, fields: &[(&str, &str)], filename: &str) -> (Bytes, Bytes) {
    let mut head = String::new();
    for (name, value) in fields {
        head.push_str(&format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
        ));
    }
    head.push_str(&format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"filename\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    ));
    (
        Bytes::from(head),
        Bytes::from(format!("\r\n--{boundary}--\r\n")),
    )
}

/// `head`, the file, `tail`, as one body of exact size. Progress and cancellation are the
/// file body's.
#[derive(Debug)]
pub struct UploadBody {
    head: Option<Bytes>,
    file: FileBody,
    tail: Option<Bytes>,
}

impl UploadBody {
    pub fn new(head: Bytes, file: FileBody, tail: Bytes) -> Self {
        Self {
            head: Some(head),
            file,
            tail: Some(tail),
        }
    }

    pub fn len(&self) -> u64 {
        let part = |b: &Option<Bytes>| b.as_ref().map_or(0, |b| b.len() as u64);
        part(&self.head) + self.file.len() + part(&self.tail)
    }
}

impl Body for UploadBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let this = &mut *self;
        if let Some(head) = this.head.take() {
            return Poll::Ready(Some(Ok(Frame::data(head))));
        }
        if !this.file.is_empty() {
            return Pin::new(&mut this.file).poll_frame(cx);
        }
        Poll::Ready(this.tail.take().map(|t| Ok(Frame::data(t))))
    }

    fn is_end_stream(&self) -> bool {
        self.head.is_none() && self.file.is_empty() && self.tail.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use baud_core::{Phase, Progress};
    use baud_image::Meter;
    use std::io::Write;

    async fn collect(mut body: UploadBody) -> (Vec<u8>, usize) {
        let mut out = Vec::new();
        let mut frames = 0;
        while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await
        {
            out.extend_from_slice(frame.unwrap().data_ref().unwrap());
            frames += 1;
        }
        assert!(body.is_end_stream());
        (out, frames)
    }

    fn temp_file(data: &[u8]) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("baud-pve-multipart-{}", boundary()));
        std::fs::File::create(&path)
            .unwrap()
            .write_all(data)
            .unwrap();
        path
    }

    #[tokio::test]
    async fn streams_head_file_tail_with_exact_size_and_progress() {
        let data: Vec<u8> = (0..(baud_core::tuning::IO_CHUNK * 2 + 3))
            .map(|i| (i % 251) as u8)
            .collect();
        let path = temp_file(&data);
        let meter = Meter::new(
            Progress::ignore(),
            Phase::Uploading,
            Some(data.len() as u64),
        );
        let file = FileBody::whole(&path, meter.clone()).await.unwrap();
        let (head, tail) = frame("BND", &[("content", "iso")], "a.iso");
        let (hl, tl) = (head.len(), tail.len());
        let body = UploadBody::new(head, file, tail);
        assert_eq!(
            body.size_hint().exact(),
            Some((hl + data.len() + tl) as u64)
        );
        let (out, frames) = collect(body).await;
        std::fs::remove_file(&path).unwrap();
        assert_eq!(out.len(), hl + data.len() + tl);
        assert_eq!(&out[hl..hl + data.len()], &data[..]);
        assert!(out.starts_with(b"--BND\r\n"));
        assert!(out.ends_with(b"\r\n--BND--\r\n"));
        // Head, three file chunks, tail: the file is never read whole.
        assert_eq!(frames, 5);
        assert_eq!(meter.done(), data.len() as u64);
    }
}
