//! Saving a VM's notes. They're read with its facts (`Command::Load` of `Facet::About`, shown
//! by `AppState::about`). A save reads them again first and stops if they're no longer what
//! the editor started from, so a change someone else made meanwhile isn't overwritten unseen.

use std::sync::Arc;

use baud_core::ObjectRef;

use crate::connection::Session;
use crate::load::reread;
use crate::vm::{Facet, Guard, Op};
use crate::{Engine, How, Seen, Shared, change, says};

/// What [`Engine::set_notes`] fails with when the notes on the server are no longer the ones
/// the editor started from. By then the About facet has been read again and shows theirs.
pub const NOTES_CHANGED: &str = "The notes changed since you started editing.";

impl Engine {
    /// Replaces `vm`'s notes with `notes` if they're still `was` on the server, and hands the
    /// outcome to `done` (on an engine thread): `Err` carries the user-facing reason, or
    /// [`NOTES_CHANGED`]. Either way the About facet is read again before `done` hears.
    /// `seen` as for [`Engine::reconfigure`].
    pub fn set_notes(
        &self,
        vm: ObjectRef,
        seen: Seen,
        was: Option<String>,
        notes: String,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Notes,
            seen,
            lasting: false,
            needs: |_| None,
            notice: None,
        };
        let send = move |s: Session, vm: ObjectRef, _| async move {
            let now = s.get_vm(&vm).await.map_err(|e| e.user_message())?.notes;
            if now != was {
                return Err(NOTES_CHANGED.to_owned());
            }
            says(s.set_notes(&vm, &notes)).await
        };
        let reread = |sh: Arc<Shared>, s: Session, vm: ObjectRef, guard: Guard, _| async move {
            reread(&sh, &s, &vm, Facet::About, guard).await;
        };
        change(&self.shared, vm, how, |_| {}, send, reread, done);
    }
}
