//! The slices of VCD's JSON we read. Field names follow the API (camelCase); everything we
//! don't need is ignored, and everything optional really is optional on the wire.

use secrecy::SecretString;
use serde::Deserialize;

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct VcdError {
    pub message: Option<String>,
    pub minor_error_code: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EntityRef {
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SessionJson {
    pub user: EntityRef,
    pub org: EntityRef,
}

/// A HATEOAS link. Only the relation matters: it says what the user may do.
#[derive(Debug, Deserialize, Clone)]
pub struct Link {
    pub rel: String,
}

/// `GET /api/query?type=vm&format=records`
#[derive(Debug, Deserialize)]
pub struct VmRecords {
    #[serde(default)]
    pub record: Vec<VmRecord>,
    pub total: Option<u64>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct VmRecord {
    pub name: String,
    pub href: String,
    pub status: Option<String>,
    pub container: Option<String>,
    pub container_name: Option<String>,
    /// The VDC's href.
    pub vdc: Option<String>,
    pub vdc_name: Option<String>,
    pub guest_os: Option<String>,
    pub detected_guest_os: Option<String>,
    pub vm_tools_status: Option<String>,
    pub ip_address: Option<String>,
    pub auto_undeploy_date: Option<String>,
    pub auto_delete_date: Option<String>,
    pub is_busy: Option<bool>,
    #[serde(rename = "isVAppTemplate")]
    pub is_vapp_template: Option<bool>,
    /// The API spells it `memoryMB`, unlike `totalStorageAllocatedMb`.
    #[serde(rename = "memoryMB")]
    pub memory_mb: Option<u64>,
    pub number_of_cpus: Option<u32>,
    pub total_storage_allocated_mb: Option<u64>,
    pub owner: Option<String>,
    pub owner_name: Option<String>,
    pub num_of_snapshots: Option<u32>,
    pub hardware_version: Option<u32>,
    pub date_created: Option<String>,
    pub network_name: Option<String>,
}

/// Any entity: we read its links (they say what the user may do to it) and, for VMs and
/// vApps, the numeric `status` (4 = on, 8 = off, 3 = suspended).
#[derive(Debug, Deserialize)]
pub struct Linked {
    #[serde(default)]
    pub link: Vec<Link>,
    pub status: Option<i32>,
    /// Whether a VM or vApp is deployed: one can be powered off and still deployed.
    pub deployed: Option<bool>,
    /// A VM's boot options carry their own `edit` link (`boot.rs`).
    #[serde(default, rename = "bootOptions")]
    pub boot_options: Option<crate::boot::BootLinks>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TaskJson {
    pub href: String,
    pub status: String,
    pub operation_name: Option<String>,
    pub progress: Option<u8>,
    pub start_time: Option<String>,
    pub end_time: Option<String>,
    pub owner: Option<TaskOwner>,
    /// Who started it.
    pub user: Option<TaskOwner>,
    pub error: Option<VcdError>,
    #[serde(default)]
    pub link: Vec<Link>,
}

/// `GET /api/query?type=task&format=records`
#[derive(Debug, Deserialize)]
pub struct TaskRecords {
    #[serde(default)]
    pub record: Vec<TaskRecord>,
    pub total: Option<u64>,
}

/// One task from the query service. `message` holds only the first line of a failure (and
/// `" "` otherwise); the task itself has the rest.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    pub href: String,
    /// The operation code: `vappDeploy`, `vdcUpdateVapp`.
    pub name: Option<String>,
    pub status: String,
    /// The href of the object the task acted on.
    pub object: Option<String>,
    pub object_name: Option<String>,
    /// `vm`, `vapp`, …
    pub object_type: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub progress: Option<u8>,
    pub message: Option<String>,
    /// Who started it (the record's `owner` is their href).
    pub owner_name: Option<String>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct TaskOwner {
    pub name: Option<String>,
    pub href: Option<String>,
}

/// The parts of `LeaseSettingsSection` we read. The PUT sends the full section back as JSON.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct LeaseSection {
    pub deployment_lease_in_seconds: Option<i64>,
    pub storage_lease_in_seconds: Option<i64>,
    pub deployment_lease_expiration: Option<String>,
    pub storage_lease_expiration: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct MksTicket {
    pub host: String,
    pub port: u16,
    pub ticket: SecretString,
}

/// `GET /api/vApp/vm-…/question`: what a VM waiting for input (status 5) asks.
#[derive(Debug, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingQuestion {
    pub question: String,
    pub question_id: String,
    #[serde(default)]
    pub choices: Vec<QuestionChoice>,
}

#[derive(Debug, Deserialize, Clone, PartialEq)]
pub struct QuestionChoice {
    pub id: i64,
    pub text: String,
}
