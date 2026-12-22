//! Network adapters: applying a change. The adapters themselves are a cached facet
//! (`Command::Load` → `AppState::network`).

use std::sync::Arc;

use baud_core::{Error, NicChange, ObjectRef};

use crate::connection::Session;
use crate::load::reread;
use crate::vm::{Facet, Op};
use crate::{Engine, How, Seen, Shared, change, refresh_vm, says};

pub fn no_network() -> Error {
    Error::Unsupported {
        what: "network adapters",
    }
}

impl Engine {
    /// Changes, adds or removes one of `vm`'s adapters and hands the outcome to `done` (on an
    /// engine thread): `Err` carries the user-facing reason. `seen` as for
    /// [`Engine::reconfigure`].
    pub fn change_network(
        &self,
        vm: ObjectRef,
        seen: Seen,
        edit: NicChange,
        done: impl FnOnce(Result<(), String>) + Send + 'static,
    ) {
        let how = How {
            op: Op::Network,
            seen,
            lasting: false,
            needs: |s| s.network().is_none().then(no_network),
            notice: None,
        };
        let send = |s: Session, vm: ObjectRef, _| {
            says(async move { s.network().ok_or_else(no_network)?.apply(&vm, &edit).await })
        };
        let reread = |sh: Arc<Shared>, s: Session, vm: ObjectRef, guard, _| async move {
            refresh_vm(&sh, &s, &vm, guard).await;
            reread(&sh, &s, &vm, Facet::Network, guard).await;
        };
        change(&self.shared, vm, how, |_| {}, send, reread, done);
    }
}
