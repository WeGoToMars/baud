//! The guest's VMware Tools and a screen thumbnail.
//!
//! - Tools: the query record's `vmToolsStatus` (vSphere's `toolsVersionStatus2` names) and
//!   `detectedGuestOs` (what Tools report), plus the installed version from
//!   `GET …/runtimeInfoSection` (`vmWareTools.version`, VMware's numeric encoding, `null`
//!   without Tools). VCD never says whether Tools *run*, so a running VM's Tools are
//!   "Installed".
//! - Thumbnail: `GET …/screen` (link `screen:thumbnail`, on and off) answers a 64×48 PNG.
//!   It needs `Accept: */*;version=…` (`image/png;version=…` gets an empty 200) and logs no
//!   task. The picture is made after it's asked for: the first ask in a while answers with an
//!   empty body, and one is there 2–3 s later; now and then a later ask is empty again.
//! - Install Tools: `POST …/action/installVMwareTools` with no body answers 202 with a task.
//!   The VM offers the link (rel `installVmwareTools`, href `…/action/installVMwareTools`, no
//!   type) only while it's on and the user may use it. vSphere mounts the Tools installer in
//!   the VM's CD/DVD drive, replacing the ISO that was in it; the user then runs the installer
//!   inside the guest, so the guest OS must be running. VCD doesn't see the swap: the VM's
//!   `mediaSettings` keeps naming the old ISO afterwards (seen live after the portal's install),
//!   and the drive shows that ISO.

use baud_core::{
    Error, Guest, GuestStatus, GuestToolsKind, ObjectRef, PowerState, Result, TaskHandle,
    Thumbnail, ToolsState, ToolsVersionStatus, vmware_tools_version,
};
use serde::Deserialize;

use crate::client::API_VERSION;
use crate::facet::{has_link, power, text};
use crate::model::{TaskJson, VmRecord};
use crate::{VcdProvider, convert, facet};

pub(crate) const INSTALL_TOOLS_REL: &str = "installVmwareTools";

/// Asks for a thumbnail that answers empty this many times, this far apart.
const SCREEN_ATTEMPTS: u32 = 3;
const SCREEN_RETRY: std::time::Duration = std::time::Duration::from_millis(2500);
/// The largest thumbnail side decoded (VCD sends 64×48): the buffer is allocated from the
/// header before any pixel is read, so a short reply could otherwise ask for gigabytes.
const SCREEN_MAX_SIDE: u32 = 4096;

/// `GET /api/vApp/vm-…/runtimeInfoSection`: only the Tools part.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeInfo {
    pub vm_ware_tools: Option<ToolsJson>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ToolsJson {
    pub version: Option<String>,
}

/// The status from the VM's query record and its runtime info.
pub(crate) fn status(rec: &VmRecord, runtime: &RuntimeInfo) -> GuestStatus {
    let raw = rec.vm_tools_status.as_deref();
    let version = runtime
        .vm_ware_tools
        .as_ref()
        .and_then(|t| t.version.as_deref())
        .and_then(vmware_tools_version);
    let on = convert::power_state(rec.status.as_deref(), false) == PowerState::On;
    let state = match (raw, &version) {
        (Some("guestToolsNotInstalled"), None) => ToolsState::NotInstalled,
        (_, None) if raw.and_then(ToolsVersionStatus::from_vim).is_none() => ToolsState::Unknown,
        _ if on => ToolsState::Installed,
        _ => ToolsState::NotRunning,
    };
    let mut s = GuestStatus::new(GuestToolsKind::VmwareTools, state);
    if state != ToolsState::NotInstalled {
        s.version = version;
        s.version_status = raw.and_then(ToolsVersionStatus::from_vim);
    }
    // Tools report the OS they find; the configured one is in the list already.
    s.os = rec.detected_guest_os.clone().filter(|os| !os.is_empty());
    s
}

/// A `/screen` reply: a PNG, decoded here on the engine's runtime, or `None` for the empty
/// body VCD sends while it has none.
pub(crate) fn thumbnail(kind: Option<&str>, body: Vec<u8>) -> Result<Option<Thumbnail>> {
    if body.is_empty() {
        return Ok(None);
    }
    if kind.is_some_and(|k| !k.starts_with("image/png")) {
        return Err(Error::Protocol(format!(
            "screen thumbnail: unexpected {}",
            kind.unwrap_or_default()
        )));
    }
    png_rgba(&body)
        .map(Some)
        .ok_or_else(|| Error::Protocol("screen thumbnail: not a PNG".into()))
}

/// A PNG of any colour type as RGBA.
fn png_rgba(bytes: &[u8]) -> Option<Thumbnail> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info().ok()?;
    let (w, h) = reader.info().size();
    if w > SCREEN_MAX_SIDE || h > SCREEN_MAX_SIDE {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf
            .chunks(3)
            .flat_map(|p| [p[0], p[1], p[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => buf
            .chunks(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None,
    };
    Thumbnail::rgba(info.width, info.height, rgba)
}

#[async_trait::async_trait]
impl Guest for VcdProvider {
    fn kind(&self) -> GuestToolsKind {
        GuestToolsKind::VmwareTools
    }

    fn has_thumbnails(&self) -> bool {
        true
    }

    async fn status(&self, vm: &ObjectRef) -> Result<GuestStatus> {
        let inner = &self.inner;
        let path = inner.vm_path(vm)?;
        let runtime_path = format!("{path}/runtimeInfoSection");
        let (rec, runtime) = futures::join!(
            inner.record_of(vm),
            inner
                .client
                .get::<RuntimeInfo>(&runtime_path, "get guest tools")
        );
        let rec = rec?;
        // Some versions leave the section out; the record still says whether Tools are there.
        let runtime = match runtime {
            Ok(r) => r,
            Err(Error::NotFound { .. }) => RuntimeInfo::default(),
            Err(e) => return Err(e),
        };
        Ok(status(&rec, &runtime))
    }

    /// VCD renders the picture after it's asked for: a VM nobody looked at lately answers
    /// empty at first, then has one a few seconds later. So an empty answer is asked again
    /// twice before giving up for this round.
    async fn thumbnail(&self, vm: &ObjectRef) -> Result<Option<Thumbnail>> {
        let path = format!("{}/screen", self.inner.vm_path(vm)?);
        let accept = format!("*/*;version={API_VERSION}");
        for attempt in 0..SCREEN_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(SCREEN_RETRY).await;
            }
            let (kind, body) = self
                .inner
                .client
                .get_bytes(&path, &accept, "get screen thumbnail")
                .await?;
            if let Some(t) = thumbnail(kind.as_deref(), body)? {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    /// Reads the VM first and refuses before sending when it lacks the link.
    async fn install_tools(&self, vm: &ObjectRef) -> Result<TaskHandle> {
        let op = "install vmware tools";
        let json = self.inner.vm_entity(vm, "get vm").await?;
        let what = "install VMware Tools on this VM";
        facet::require(
            has_link(&json, INSTALL_TOOLS_REL),
            power(&json),
            true,
            op,
            what,
        )?;
        let href = format!("{}/action/installVMwareTools", self.inner.vm_path(vm)?);
        let task: TaskJson = self.inner.client.post(&href, None, op).await?;
        Ok(self
            .inner
            .handle(&task, vm, text(&json, "name"), "Install VMware Tools"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thumbnail from the lab (a blank console), as `GET /screen` sent it.
    const LAB_PNG: &str = "89504e470d0a1a0a0000000d49484452000000400000003008020000002e29eb480000001f494441546881edc101010000008220ffaf6e48400100000000000000002f06243000018eebc0670000000049454e44ae426082";

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn thumbnails_are_pngs_or_nothing_yet() {
        let t = thumbnail(Some("image/png;version=39.1"), hex(LAB_PNG))
            .unwrap()
            .expect("a picture");
        // Decoded before it leaves the client: the UI only draws it.
        assert_eq!((t.width, t.height, t.bytes.len()), (64, 48, 64 * 48 * 4));
        assert_eq!(
            &t.bytes[..4],
            [0, 0, 0, 255],
            "the lab's black screen, opaque"
        );
        assert_eq!(
            thumbnail(Some("image/png;version=39.1"), Vec::new()).unwrap(),
            None
        );
        assert!(thumbnail(Some("application/json"), b"{}".to_vec()).is_err());
        assert!(thumbnail(None, b"not a png".to_vec()).is_err());
    }

    #[test]
    fn every_colour_type_comes_out_rgba() {
        use png::ColorType::{Grayscale, GrayscaleAlpha, Rgb, Rgba};
        let rgba = |color, pixel: &[u8]| {
            let mut png = Vec::new();
            let mut e = png::Encoder::new(&mut png, 1, 1);
            e.set_color(color);
            e.write_header().unwrap().write_image_data(pixel).unwrap();
            png_rgba(&png).map(|t| t.bytes.to_vec())
        };
        assert_eq!(rgba(Grayscale, &[7]), Some(vec![7, 7, 7, 255]));
        assert_eq!(rgba(GrayscaleAlpha, &[7, 9]), Some(vec![7, 7, 7, 9]));
        assert_eq!(rgba(Rgb, &[1, 2, 3]), Some(vec![1, 2, 3, 255]));
        assert_eq!(rgba(Rgba, &[1, 2, 3, 4]), Some(vec![1, 2, 3, 4]));
    }
}
