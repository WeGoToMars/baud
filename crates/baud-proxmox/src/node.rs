//! Where a guest lives. Guest ids leave the node out (guests migrate): node-scoped calls take
//! it from the last `/cluster/resources` read, and read that again when the node it names no
//! longer has the guest.

use baud_core::{Error, ObjectRef, Result};

use crate::Inner;
use crate::convert::{self, GuestType, ctx, guest_path};

/// Where a guest lives right now.
pub(crate) struct Located {
    pub(crate) t: GuestType,
    pub(crate) vmid: u32,
    pub(crate) node: String,
}

impl Located {
    pub(crate) fn path(&self) -> String {
        guest_path(&self.node, self.t, self.vmid)
    }
}

impl Inner {
    /// The guest's type, id and node. A guest the cache doesn't have (a new one) reads the
    /// resource list once.
    pub(crate) async fn locate(&self, vm: &ObjectRef) -> Result<Located> {
        let (t, vmid) = convert::parse_guest_id(vm.id.as_str()).ok_or_else(|| Error::Invalid {
            message: "not a Proxmox guest id".into(),
            ctx: ctx("locate"),
        })?;
        let node = match self.node_of(vm) {
            Some(n) => n,
            None => {
                self.resources().await?;
                self.node_of(vm)
                    .ok_or(Error::NotFound { ctx: ctx("locate") })?
            }
        };
        Ok(Located { t, vmid, node })
    }

    fn node_of(&self, vm: &ObjectRef) -> Option<String> {
        self.cache()
            .get(vm.id.as_str())
            .and_then(|r| r.node.clone())
    }
}

/// Runs `f`, which can't be undone, on `vm`'s node, once: a guest found on another node after
/// a refusal hasn't been checked to be the one the user confirmed.
pub(crate) async fn on_node_once<T, F: Future<Output = Result<T>>>(
    inner: &Inner,
    vm: &ObjectRef,
    f: impl FnOnce(Located) -> F,
) -> Result<T> {
    f(inner.locate(vm).await?).await
}

/// Runs `f` on `vm`'s node. A guest that migrated since the last resource read isn't on the
/// node the cache names, which says the guest doesn't exist. Then the list is read again, and
/// `f` runs once more if it names another node. A network error isn't retried: the request may
/// have arrived.
pub(crate) async fn on_node<T, F: Future<Output = Result<T>>>(
    inner: &Inner,
    vm: &ObjectRef,
    f: impl Fn(Located) -> F,
) -> Result<T> {
    let at = inner.locate(vm).await?;
    let (t, vmid, node) = (at.t, at.vmid, at.node.clone());
    let first = f(at).await;
    if !matches!(first, Err(Error::NotFound { .. })) || inner.resources().await.is_err() {
        return first;
    }
    match inner.node_of(vm) {
        Some(now) if now != node => f(Located { t, vmid, node: now }).await,
        _ => first,
    }
}
