//! RFB clipboard messages. Keep the incoming bytes intact because servers use
//! different character encodings.

use std::sync::Arc;

use super::{InputPolicy, RfbClient, RfbEvent};
use crate::limits::{TEXT_BYTES, check_limit};
use crate::reader::{Reader, Step};

/// The payload of a ServerCutText message.
#[derive(Clone, PartialEq, Eq)]
pub struct CutText {
    /// A negative length marks an extended clipboard message, which can contain binary data.
    pub length: i32,
    pub bytes: Arc<[u8]>,
}

impl std::fmt::Debug for CutText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CutText")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

/// Reads the signed length and payload after the `ServerCutText` message type.
pub(super) fn server_cut(r: &mut Reader<'_>) -> Step<RfbEvent> {
    r.take(3)?;
    let length = r.i32()?;
    let size = length.unsigned_abs() as usize;
    let size = check_limit("clipboard bytes", size, TEXT_BYTES)?;
    let bytes = Arc::from(r.take(size)?);
    Ok(RfbEvent::Clipboard(CutText { length, bytes }))
}

impl RfbClient {
    /// Queues a UTF-8 `ClientCutText` message. The server doesn't confirm delivery.
    /// Returns `false` if the client isn't ready, input is disabled, or the
    /// text is empty or exceeds [`crate::MAX_CLIPBOARD_BYTES`].
    pub fn set_clipboard(&mut self, text: &str) -> bool {
        let len = text.len();
        if !self.is_ready() || self.cfg.input != InputPolicy::Full || len == 0 {
            return false;
        }
        if check_limit("clipboard bytes", len, TEXT_BYTES).is_err() {
            return false;
        }
        let mut m = vec![6, 0, 0, 0];
        m.extend((len as u32).to_be_bytes());
        m.extend_from_slice(text.as_bytes());
        self.out.push_back(m);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::RfbConfig;
    use crate::{Dialect, RfbError};

    fn ready(input: InputPolicy) -> RfbClient {
        let mut s = b"RFB 003.008\n".to_vec();
        s.extend([1, 1, 0, 0, 0, 0]);
        s.extend(crate::client::tests::server_init(64, 48, "guest"));
        let mut c = RfbClient::new(RfbConfig {
            input,
            ..RfbConfig::new(Dialect::Vmware)
        });
        c.receive(&s).unwrap();
        // Discard handshake messages before checking clipboard events.
        std::iter::from_fn(|| c.poll_transmit()).for_each(drop);
        std::iter::from_fn(|| c.poll_event()).for_each(drop);
        c
    }

    /// Tests can declare a length that differs from the number of bytes sent.
    fn cut(length: i32, bytes: &[u8]) -> Vec<u8> {
        let mut m = vec![3, 0, 0, 0];
        m.extend(length.to_be_bytes());
        m.extend_from_slice(bytes);
        m
    }

    fn text(length: i32, bytes: &[u8]) -> RfbEvent {
        RfbEvent::Clipboard(CutText {
            length,
            bytes: Arc::from(bytes),
        })
    }

    #[test]
    fn server_cut_text_is_reported_as_it_came() {
        let mut c = ready(InputPolicy::ViewOnly);
        c.receive(&cut(6, b"copied")).unwrap();
        assert_eq!(c.poll_event(), Some(text(6, b"copied")));
        // An extended message keeps its negative length across reads.
        c.receive(&cut(-4, b"head")[..10]).unwrap();
        assert_eq!(c.poll_event(), None);
        c.receive(&cut(-4, b"head")[10..]).unwrap();
        assert_eq!(c.poll_event(), Some(text(-4, b"head")));
        // Clearing the clipboard sends an empty message.
        c.receive(&cut(0, b"")).unwrap();
        assert_eq!(c.poll_event(), Some(text(0, b"")));
        assert_eq!(c.poll_event(), None);
    }

    #[test]
    fn oversized_clipboard_messages_close_the_connection() {
        // The absolute value of i32::MIN is too large for a signed 32-bit integer.
        for field in [TEXT_BYTES as i32 + 1, i32::MIN] {
            let mut c = ready(InputPolicy::ViewOnly);
            assert!(matches!(
                c.receive(&cut(field, b"")),
                Err(RfbError::Limit { .. })
            ));
            let again = c.receive(b"");
            assert!(matches!(again, Err(RfbError::Limit { .. })));
        }
    }

    #[test]
    fn clipboard_goes_out_only_with_full_input_and_within_the_limit() {
        let mut c = ready(InputPolicy::Full);
        assert!(c.set_clipboard("pâté"));
        assert_eq!(
            c.poll_transmit(),
            Some(vec![
                6, 0, 0, 0, 0, 0, 0, 6, 0x70, 0xc3, 0xa2, 0x74, 0xc3, 0xa9,
            ]),
            "UTF-8 bytes, and their count"
        );
        assert!(!c.set_clipboard(""));
        assert!(!c.set_clipboard(&"x".repeat(TEXT_BYTES + 1)));
        assert_eq!(c.poll_transmit(), None, "nothing else went out");
        assert!(!ready(InputPolicy::ViewOnly).set_clipboard("paste me"));
        // Clipboard messages would interrupt the handshake.
        let mut fresh = RfbClient::new(RfbConfig {
            input: InputPolicy::Full,
            ..RfbConfig::new(Dialect::Vmware)
        });
        assert!(!fresh.set_clipboard("paste me"));
        assert_eq!(fresh.poll_transmit(), None);
    }
}
