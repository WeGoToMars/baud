use std::collections::HashMap;

use crate::vm::PowerOp;

/// Something a user may do to an object. The UI gates every button on the object's
/// [`ActionSet`], never on which platform the object lives on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Action {
    Power(PowerOp),
    OpenConsole,
    SnapshotCreate,
    SnapshotRevert,
    SnapshotDelete,
    Clone,
    Delete,
    /// Change CPUs, memory or disks (`Provider::hardware`). Allowed means the editor may open;
    /// what a running VM may change is `HardwareConfig::check`'s call.
    Reconfigure,
    RenewLease,
    /// Put an ISO in one of the VM's CD/DVD drives (`Provider::media`).
    InsertMedia,
    /// Empty one of the VM's CD/DVD drives.
    EjectMedia,
    /// Change boot options (`Provider::boot`). What a running VM may change is
    /// `BootConfig::check`'s call.
    EditBoot,
    /// Make the VM stop in its firmware's setup on the next boot ("Power on into firmware setup").
    BootIntoSetup,
    /// Mount the platform's guest-tools installer in the VM's CD/DVD drive (VMware Tools).
    /// Replaces whatever ISO is in the drive.
    InstallGuestTools,
    /// Change the VM's notes (`Provider::set_notes`).
    EditNotes,
    /// A group's: throw away its suspended state (`GroupChange::DiscardSuspended`).
    DiscardSuspended,
    /// A group's: change its name and description.
    Rename,
    /// A group's: change how long its leases run.
    EditLease,
    /// A group's: give it to another user of the org.
    ChangeOwner,
    /// A group's: add a new VM to it (`NewVm::group`).
    AddVm,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DenyReason {
    /// The user lacks the right; `detail` names it when the platform says.
    NoPermission {
        detail: Option<String>,
    },
    /// Not possible in the object's current state.
    WrongState {
        hint: &'static str,
    },
    /// Like `WrongState`, in words made at run time: one naming the machine of a group that
    /// stands in the way.
    Blocked(String),
    NotSupported,
}

impl DenyReason {
    pub fn message(&self) -> String {
        match self {
            Self::NoPermission { detail: Some(d) } => format!("You don't have permission ({d})"),
            Self::NoPermission { detail: None } => "You don't have permission".into(),
            Self::WrongState { hint } => (*hint).into(),
            Self::Blocked(why) => why.clone(),
            Self::NotSupported => "Not supported here".into(),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Verdict {
    Allowed,
    Denied(DenyReason),
    /// Couldn't tell (e.g. the user can't read their own privileges). The UI enables the
    /// action; it may fail.
    Unknown,
}

impl Verdict {
    /// Whether the UI should let the user try.
    pub fn is_enabled(&self) -> bool {
        !matches!(self, Self::Denied(_))
    }
}

/// The state of an object a change that can't be undone was confirmed for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Revision {
    /// The platform never gives an id out again: the id says which object it is.
    #[default]
    NotNeeded,
    /// It does, and which object has the id now couldn't be read.
    Unreadable,
    /// The object's configuration, as a digest: another object's differs, and so does this
    /// one's once it's edited.
    At(u64),
}

/// What the user may do to one object right now.
#[derive(Clone, Debug, Default)]
pub struct ActionSet {
    pub verdicts: HashMap<Action, Verdict>,
    /// Tells the object from another the platform makes later under the same id (Proxmox
    /// hands a deleted VMID out again at once): its creation time. A destructive change
    /// confirmed for one is refused for the other.
    pub identity: Option<u64>,
    /// What a change that can't be undone checks instead: every object has one, where only some
    /// have an `identity` (a Proxmox container has no creation time).
    pub revision: Revision,
    /// The object's name, from the same read as `revision`: the list, read apart, may still
    /// show an earlier object's. `None` where `revision` isn't needed or it has no name.
    pub name: Option<String>,
    /// Cloud Director deletes a vApp with its last VM: the name of the vApp deleting this VM
    /// may take with it.
    pub deletes_group: Option<String>,
}

impl ActionSet {
    pub fn with(mut self, action: Action, verdict: Verdict) -> Self {
        self.verdicts.insert(action, verdict);
        self
    }

    /// Actions the provider didn't mention are not offered for this object.
    pub fn verdict(&self, action: Action) -> Verdict {
        self.verdicts
            .get(&action)
            .cloned()
            .unwrap_or(Verdict::Denied(DenyReason::NotSupported))
    }

    pub fn allows(&self, action: Action) -> bool {
        self.verdict(action).is_enabled()
    }
}
