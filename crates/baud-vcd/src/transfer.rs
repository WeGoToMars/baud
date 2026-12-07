//! Sending local files to Cloud Director's transfer service (`/transfer/<id>/<file>`), the
//! upload links a new media or vApp template lists under `files.file[].link` with
//! `rel: "upload:default"`.
//!
//! Files go up in [`VCD_PUT_CHUNK`]-sized PUTs, each with `Content-Range: bytes a-b/size`, so a
//! dropped connection costs one chunk, not the whole file: a chunk that fails on a network error, a 502–504, a rate limit or
//! an expired session is sent again, up to [`VCD_PUT_TRIES`] times. The service takes a range that
//! starts at or before the bytes it has (so a re-sent chunk is fine) and answers 416 to one
//! that would leave a gap. A file no larger than one chunk goes in a single plain PUT. Bytes
//! stream from disk through [`baud_image::FileBody`], which reports them to the shared
//! [`Meter`]; [`guarded`] ends a PUT at a cancel, or when nothing moves for a while (a stall
//! is sent again like a dropped connection).
//!
//! An upload VCD is still waiting for can't be deleted (500 "Unable to perform this action"),
//! and cancelling its task doesn't end it: [`fill`] sends the rest as zeros so it can be.

use baud_core::tuning::{VCD_FILL_PART, VCD_PUT_RETRY, VCD_PUT_TRIES};
use baud_core::{AuthError, Error, Result};
use baud_image::{FileBody, Meter, Outgoing, guarded};

use crate::client::Client;

/// How much one PUT carries; little in the live tests, so a cancel lands between ranges.
const VCD_PUT_CHUNK: u64 = if cfg!(all(test, feature = "lab")) {
    128 << 10
} else {
    baud_core::tuning::VCD_PUT_CHUNK
};

fn retryable(e: &Error) -> bool {
    e.is_retryable() || matches!(e, Error::Auth(AuthError::SessionExpired))
}

/// The ranges `len` bytes go up in: `None` for one plain PUT, else `(start, len)` per chunk.
pub(crate) fn chunks(len: u64, chunk: u64) -> Vec<Option<(u64, u64)>> {
    if len <= chunk {
        return vec![None];
    }
    (0..len.div_ceil(chunk))
        .map(|i| Some((i * chunk, chunk.min(len - i * chunk))))
        .collect()
}

/// PUTs `src` to the upload link `href` in [`VCD_PUT_CHUNK`]s. The meter counts on from
/// where it stands, and is wound back when a chunk is sent again.
pub(crate) async fn send(
    client: &Client,
    href: &str,
    src: &Outgoing,
    content_type: &str,
    meter: &Meter,
) -> Result<()> {
    let progress = meter.progress().clone();
    let base = meter.done();
    for part in chunks(src.len, VCD_PUT_CHUNK) {
        let (start, len) = part.unwrap_or((0, src.len));
        let mut attempt = 1;
        loop {
            progress.check()?;
            let body = FileBody::open(&src.path, src.offset + start, len, meter.clone()).await?;
            let range = part.map(|_| (start, src.len));
            let put =
                client.put_transfer(href, reqwest::Body::wrap(body), len, content_type, range);
            match guarded(put, meter).await {
                Ok(()) => break,
                Err(e) if attempt < VCD_PUT_TRIES && retryable(&e) => {
                    meter.set(base + start);
                    tokio::time::sleep(VCD_PUT_RETRY * (1 << (attempt - 1))).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Sends zeros from byte `from` to the end of a `total`-byte file, in ranged PUTs, so VCD
/// stops waiting for it. Counts on `meter`.
pub(crate) async fn fill(
    client: &Client,
    href: &str,
    from: u64,
    total: u64,
    meter: &Meter,
) -> Result<()> {
    let mut at = from;
    while at < total {
        let len = VCD_FILL_PART.min(total - at);
        let body = reqwest::Body::from(vec![0u8; len as usize]);
        client
            .put_transfer(
                href,
                body,
                len,
                "application/octet-stream",
                Some((at, total)),
            )
            .await?;
        meter.add(len);
        at += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_transient_failures_are_sent_again() {
        let ctx = baud_core::ErrorCtx::new("upload");
        assert!(retryable(&Error::Network("reset".into())));
        assert!(retryable(&Error::Server {
            status: 503,
            code: None,
            message: String::new(),
            ctx: ctx.clone()
        }));
        assert!(retryable(&AuthError::SessionExpired.into()));
        assert!(!retryable(&Error::Server {
            status: 500,
            code: None,
            message: String::new(),
            ctx: ctx.clone()
        }));
        assert!(!retryable(&Error::Invalid {
            message: String::new(),
            ctx
        }));
        assert!(!retryable(&Error::Cancelled));
    }
}
