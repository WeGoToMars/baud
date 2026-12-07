//! `vm_media`: put an ISO in a machine's CD/DVD drive, empty one, or mount the guest-tools
//! installer, as the Media section's buttons do.

use std::sync::Arc;

use baud_core::{CdDrive, IsoImage, Provider};
use baud_engine::{AppState, Cached, Facet, Op as Busy, no_media};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::{apply, fresh, listed, nothing, possible, with};
use crate::mcp::bridge::Bridge;
use crate::mcp::details::{self, PART_WAIT};
use crate::mcp::machines::cut;
use crate::mcp::permit::Need;
use crate::mcp::policy::Key;
use crate::mcp::{Handler, ToolError, input, json};

#[tool_router(router = media_tools, vis = "pub(in crate::mcp)")]
impl Handler {
    /// Inserts an ISO, ejects one, or mounts the guest-tools installer.
    #[tool(
        description = "Changes what's in a VM's CD/DVD drive: `insert` an ISO from iso_list (with this vm), replacing what's there; `eject`; or `install_tools`, the VMware Tools installer, for a running VM. Returns the drives.",
        input_schema = input::<MediaParams>(),
        annotations(destructive_hint = true, open_world_hint = false)
    )]
    async fn vm_media(
        &self,
        cx: RequestContext<RoleServer>,
        Parameters(p): Parameters<MediaParams>,
    ) -> Result<String, ToolError> {
        vm_media(&self.bridge(&cx).await?, p).await.map(json)
    }
}

/// `vm_media`'s parameters.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MediaParams {
    /// Machine id from vm_list, or exact name.
    pub vm: String,
    pub action: MediaAction,
    /// For insert and eject: the drive's id from vm_get's media part. For eject, the first
    /// drive holding an ISO unless given; for insert, the first drive.
    pub drive: Option<String>,
    /// For insert: the ISO's id or exact name from iso_list with this vm.
    pub iso: Option<String>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MediaAction {
    Insert,
    Eject,
    InstallTools,
}

/// What `vm_media` sends.
enum Media {
    Insert(String, IsoImage),
    Eject(String),
    Tools,
}

/// Changes the drive once the owner's settings allow it, and answers with the drives after.
pub async fn vm_media(b: &Bridge, p: MediaParams) -> Result<Value, ToolError> {
    let key = match p.action {
        MediaAction::Insert => Key::InsertMedia,
        MediaAction::Eject => Key::EjectMedia,
        MediaAction::InstallTools => Key::InstallGuestTools,
    };
    if p.iso.is_some() && p.action != MediaAction::Insert {
        return Err(ToolError(
            "iso is for insert only; leave it out to eject or install tools.".into(),
        ));
    }
    if p.drive.is_some() && p.action == MediaAction::InstallTools {
        return Err(ToolError(
            "install_tools always uses the first drive; leave drive out.".into(),
        ));
    }
    let (vm, name) = listed(b, &p.vm)?;
    possible(b, key, &vm, &name).await?;
    let (what, doing) = match p.action {
        MediaAction::InstallTools => (Media::Tools, format!("Install VMware Tools on {name}")),
        action => {
            let drives = format!("{name}'s CD/DVD drives");
            let drives = fresh(b, &vm, Facet::Media, AppState::media, &drives).await?;
            let held = |d: &&CdDrive| d.inserted.is_some();
            let found = match (&p.drive, action) {
                (Some(id), _) => drives.iter().find(|d| &d.id == id),
                (None, MediaAction::Eject) => drives.iter().find(held),
                (None, _) => drives.first(),
            };
            let drive = match (found, &p.drive) {
                (Some(d), _) => d.clone(),
                (None, Some(id)) => {
                    return Err(ToolError(format!(
                        "{name} has no drive \"{}\"; vm_get with include \"media\" lists them.",
                        cut(id)
                    )));
                }
                (None, None) if action == MediaAction::Eject => {
                    return Err(nothing(&name, "no drive holds an ISO"));
                }
                (None, None) => return Err(nothing(&name, "it has no CD/DVD drive")),
            };
            let inside = drive.inserted.as_ref();
            if action == MediaAction::Eject {
                let Some(m) = inside else {
                    return Err(nothing(&name, &format!("drive {} is empty", drive.id)));
                };
                (
                    Media::Eject(drive.id),
                    format!("Eject {} from {name}", m.name),
                )
            } else {
                let iso = iso(b, &vm, &name, p.iso.as_deref()).await?;
                if inside.and_then(|m| m.media.as_ref()) == Some(&iso.r#ref) {
                    return Err(nothing(
                        &name,
                        &format!("{} is in that drive already", iso.name),
                    ));
                }
                let doing = format!("Insert {} into {name}", iso.name);
                (Media::Insert(drive.id, iso), doing)
            }
        }
    };
    let need = Need {
        also: Some(format!("{doing}.")),
        ..Need::vm(key, vm.clone())
    };
    let answer = apply(
        b,
        need,
        Busy::Media,
        &doing,
        |e, vm, seen, done| match what {
            Media::Insert(drive, iso) => e.insert_media(vm, seen, drive, iso, done),
            Media::Eject(drive) => e.eject_media(vm, seen, drive, done),
            Media::Tools => e.install_guest_tools(vm, seen, done),
        },
    );
    Ok(with(b, answer.await?, |app| {
        let drives = app.media(&vm).and_then(Cached::ok)?;
        Some(("media", details::media(drives, false)))
    }))
}

/// The ISO `given` names among those the Insert ISO dialog lists for `vm`: by id, else by a
/// name only one has.
async fn iso(
    b: &Bridge,
    vm: &baud_core::ObjectRef,
    name: &str,
    given: Option<&str>,
) -> Result<IsoImage, ToolError> {
    let Some(given) = given else {
        return Err(ToolError(
            "Pass iso: an id or exact name from iso_list with this vm.".into(),
        ));
    };
    let v = vm.clone();
    let read =
        |pr: Arc<dyn Provider>| async move { pr.media().ok_or_else(no_media)?.isos(&v).await };
    let isos = (b.fetch(vm.conn, PART_WAIT, read).await).map_err(|e| {
        ToolError(format!(
            "Couldn't list the ISOs for {name}: {}.",
            e.0.trim_end_matches('.')
        ))
    })?;
    if let Some(i) = isos.iter().find(|i| i.r#ref.id.as_str() == given) {
        return Ok(i.clone());
    }
    let named: Vec<&IsoImage> = isos.iter().filter(|i| i.name == given).collect();
    let given = cut(given);
    match named.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(ToolError(format!(
            "No ISO \"{given}\" for {name}; iso_list with this vm lists them."
        ))),
        _ => Err(ToolError(format!(
            "{} ISOs are named \"{given}\"; pass one's id from iso_list.",
            named.len()
        ))),
    }
}
