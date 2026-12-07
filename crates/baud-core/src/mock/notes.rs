//! The demo provider's notes: agentbox starts with some (Markdown with a link and a picture on
//! the web), the rest with none. A change finishes at once; someone else's VM refuses it. A
//! test changes them as another client would with [`MockProvider::put_notes`].

use crate::actions::Verdict;
use crate::error::Result;
use crate::ids::ObjectRef;
use crate::task::{Change, ChangeHint, TaskHandle};
use crate::vm::VmSummary;

use super::{MockProvider, owned_by_other, refuse};

/// agentbox's notes until they're changed.
pub const DEMO_NOTES: &str = "## Agent lab\n\
    Build box for the **agent** course. See the [runbook](https://example.com/runbook).\n\n\
    ![Lab diagram](https://example.com/lab.png)\n\n\
    - Snapshot before each class\n\
    - Ask *Dana* before resizing";

/// Editing notes: your own VMs, in any power state.
pub(super) fn verdict(vm: &VmSummary) -> Verdict {
    if vm.owned_by_me == Some(false) {
        owned_by_other()
    } else {
        Verdict::Allowed
    }
}

impl MockProvider {
    /// Changes `vm`'s notes as another client would: no task, nothing on the feed.
    pub fn put_notes(&self, vm: &ObjectRef, notes: &str) {
        self.lock().notes.insert(vm.clone(), notes.to_owned());
    }

    /// `vm`'s notes; `None` when it has none.
    pub(super) fn notes(&self, vm: &ObjectRef) -> Option<String> {
        let inner = self.lock();
        let notes = match inner.notes.get(vm) {
            Some(n) => n.clone(),
            None if vm.id.as_str() == "vm-agentbox" => DEMO_NOTES.into(),
            None => String::new(),
        };
        Some(notes).filter(|n| !n.is_empty())
    }

    pub(super) fn write_notes(&self, vm: &ObjectRef, notes: &str) -> Result<TaskHandle> {
        let row = self.find(vm)?;
        refuse(verdict(&row), "edit notes")?;
        let mut inner = self.lock();
        inner.notes.insert(vm.clone(), notes.to_owned());
        let change = Change::Upsert {
            obj: vm.clone(),
            hint: ChangeHint::Summary(Box::new(row.clone())),
        };
        let info = Self::finish(&mut inner, vm, &row.name, "Edit notes", change);
        Ok(TaskHandle { info })
    }
}
