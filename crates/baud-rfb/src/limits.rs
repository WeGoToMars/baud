use crate::RfbError;

// A full 8K UHD desktop fits, with room for wider multi-monitor layouts.
pub(crate) const FRAME_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const DESKTOP_EDGE: usize = 16_384;
pub(crate) const CURSOR_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const TEXT_BYTES: usize = 4 * 1024 * 1024;
// The largest parser step is a full-screen Raw rectangle and its 12-byte header.
pub(crate) const PENDING_BYTES: usize = FRAME_BYTES + 12;

pub(crate) fn check_limit(
    resource: &'static str,
    size: usize,
    limit: usize,
) -> Result<usize, RfbError> {
    if size > limit {
        return Err(RfbError::Limit { resource, limit });
    }
    Ok(size)
}

pub(crate) fn rgba_bytes(
    resource: &'static str,
    w: usize,
    h: usize,
    limit: usize,
) -> Result<usize, RfbError> {
    let size = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or(RfbError::Limit { resource, limit })?;
    check_limit(resource, size, limit)
}

pub(crate) fn desktop_size(w: u16, h: u16) -> Result<(), RfbError> {
    let (w, h) = (usize::from(w), usize::from(h));
    if w == 0 || h == 0 {
        return Err(RfbError::Protocol(format!("invalid desktop size {w}x{h}")));
    }
    check_limit("desktop dimension", w.max(h), DESKTOP_EDGE)?;
    rgba_bytes("decoded framebuffer bytes", w, h, FRAME_BYTES)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_geometry_and_budget() {
        assert!(desktop_size(7680, 4320).is_ok());
        assert!(desktop_size(11_520, 2160).is_ok());
        assert!(desktop_size(8192, 4096).is_ok());
        assert!(matches!(
            desktop_size(8192, 4097),
            Err(RfbError::Limit { .. })
        ));
        assert!(matches!(desktop_size(0, 480), Err(RfbError::Protocol(_))));
    }
}
