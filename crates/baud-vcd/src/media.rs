//! CD/DVD media (API 32.0+ for the drive list, 29.0+ for a body-less eject; built for 39.1).
//!
//! - Drives: `GET /api/vApp/vm-<uuid>`, `VmSpecSection.mediaSection.mediaSettings[]`: one entry
//!   per CD/DVD or floppy device with `deviceId`, `mediaType` (`ISO`/`FLOPPY`), `mediaImage`
//!   (the inserted image's reference, or null), bus and unit.
//! - ISOs: the query service, `GET /api/query?type=media&format=records`: every image in a
//!   catalog the user can read, with `catalogName`, `storageB` and `mediaType`; only
//!   `RESOLVED` ISO images are offered.
//! - Insert / eject: `POST …/media/action/insertMedia` and `…/ejectMedia` with a
//!   `MediaInsertOrEjectParams` naming the image; each answers 202 with a task. The VM offers
//!   the `media:insertMedia` / `media:ejectMedia` links only when the user may use them.
//!   `MediaInsertOrEjectParams` has no device field: VCD always uses the VM's first CD/DVD
//!   drive.
//!
//! **Ejecting from a running VM** whose guest has locked the drive's door (any mounted Linux
//! ISO, most installers) makes vSphere ask "The guest operating system has locked the CD-ROM
//! door … Disconnect anyway and override the lock?" with the choices `button.yes` and
//! `button.no`. Seen live (VCD API 39.1): about 5 s after the eject the VM goes to status 5
//! (waiting for input), the question shows at `GET …/question`, and the task moves to
//! `expectingAction` and stays there (still after two minutes) until someone answers through
//! `POST …/question/action/answer`. Until then the VM can't be powered off or undeployed: VCD
//! refuses with "Unable to perform this action" because of the pending eject.
//!
//! So [`VcdProvider::eject`] watches its own task after sending it, and when that exact
//! question appears it answers "Yes": the user asked for the eject, the question only asks
//! whether to go through with it, and the alternatives are a VM stuck waiting for input or an
//! eject that silently doesn't happen. Any other question is left alone and reported as an
//! error, so the eject never hangs unseen. A question pending before the eject isn't ours, so
//! then the eject isn't sent at all.

use std::time::Duration;

use baud_core::{
    CdDrive, Error, InsertedMedia, IsoImage, Media, ObjectKind, ObjectRef, Result, TaskHandle,
    TaskInfo, Tasks,
};
use futures::StreamExt;
use reqwest::Method;
use serde_json::{Value, json};

use crate::facet::{SPEC_TYPE, has_link, power, section, text, uint};
use crate::model::{PendingQuestion, TaskJson};
use crate::{VcdProvider, convert, ctx, facet};

pub(crate) const INSERT_REL: &str = "media:insertMedia";
pub(crate) const EJECT_REL: &str = "media:ejectMedia";
const PARAMS_TYPE: &str =
    "application/vnd.vmware.vcloud.mediaInsertOrEjectParams+json;version=39.1";
const ANSWER_TYPE: &str = "application/vnd.vmware.vcloud.vmPendingAnswer+json;version=39.1";
const PAGE_SIZE: u32 = 128;
/// How long an eject is watched for the locked-door question before the engine takes over.
const EJECT_WATCH: Duration = Duration::from_secs(90);
pub(crate) const INSERT_OPERATION: &str = "Insert ISO";
pub(crate) const EJECT_OPERATION: &str = "Eject ISO";

/// The bus name for an adapter, which JSON spells `{"name": "IDE", "value": "1"}`, a bare code
/// or a name.
fn bus(d: &Value) -> &str {
    let a = d.get("adapterType");
    let code = a.and_then(|a| a.get("value")).or(a).and_then(|v| match v {
        Value::String(s) => Some(s.as_str()),
        _ => None,
    });
    let name = a.and_then(|a| a.get("name")).and_then(Value::as_str);
    match (code, name) {
        (Some("1"), _) | (_, Some("IDE")) | (Some("IDE"), _) => "IDE",
        (Some("6"), _) | (_, Some("SATA")) | (Some("SATA"), _) => "SATA",
        (Some("2" | "3" | "4" | "5"), _) => "SCSI",
        _ => "IDE",
    }
}

fn media_ref(conn: baud_core::ConnectionId, image: &Value) -> Option<ObjectRef> {
    let id = image
        .get("id")
        .and_then(Value::as_str)
        .filter(|i| i.starts_with("urn:vcloud:media:"));
    let id = id.map(str::to_owned).or_else(|| {
        let href = image.get("href").and_then(Value::as_str)?;
        Some(format!(
            "urn:vcloud:media:{}",
            convert::href_uuid(href, "")?
        ))
    })?;
    Some(ObjectRef::new(conn, ObjectKind::Media, id))
}

/// The CD/DVD drives in a VM's JSON, in bus order. Floppies are left out.
pub(crate) fn drives(vm: &Value, conn: baud_core::ConnectionId) -> Result<Vec<CdDrive>> {
    let spec = section(vm, SPEC_TYPE)
        .ok_or_else(|| Error::Protocol("the VM has no VmSpecSection".into()))?;
    let mut settings: Vec<&Value> = spec
        .pointer("/mediaSection/mediaSettings")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter(|m| m.get("mediaType").and_then(Value::as_str) != Some("FLOPPY"))
                .collect()
        })
        .unwrap_or_default();
    settings.sort_by_key(|d| {
        (
            bus(d).to_owned(),
            uint(d, "busNumber").unwrap_or(0),
            uint(d, "unitNumber").unwrap_or(0),
        )
    });
    Ok(settings
        .into_iter()
        .enumerate()
        .map(|(i, d)| {
            let image = d.get("mediaImage").filter(|m| m.is_object());
            let inserted = image.and_then(|m| {
                let name = text(m, "name")?;
                Some(InsertedMedia {
                    name: name.to_owned(),
                    media: media_ref(conn, m),
                })
            });
            let slot = match (uint(d, "busNumber"), uint(d, "unitNumber")) {
                (Some(b), Some(u)) => Some(format!("{} {b}:{u}", bus(d))),
                _ => None,
            };
            let id = d.get("deviceId").and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            });
            CdDrive {
                id: id.unwrap_or_else(|| format!("cd-{i}")),
                slot,
                inserted,
            }
        })
        .collect())
}

/// One query record as an ISO the user may insert; `None` for floppies and images that aren't
/// ready (uploading, failed).
pub(crate) fn iso(record: &Value, conn: baud_core::ConnectionId) -> Option<IsoImage> {
    let kind = record.get("mediaType").and_then(Value::as_str);
    if kind.is_some_and(|k| !k.eq_ignore_ascii_case("iso")) {
        return None;
    }
    if record
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|s| s != "RESOLVED")
    {
        return None;
    }
    let href = record.get("href").and_then(Value::as_str)?;
    let uuid = convert::href_uuid(href, "")?;
    Some(IsoImage {
        r#ref: ObjectRef::new(conn, ObjectKind::Media, format!("urn:vcloud:media:{uuid}")),
        name: record.get("name").and_then(Value::as_str)?.to_owned(),
        catalog: record
            .get("catalogName")
            .and_then(Value::as_str)
            .map(str::to_owned),
        size_bytes: record.get("storageB").and_then(Value::as_u64),
    })
}

/// `api/media/<uuid>` for `urn:vcloud:media:<uuid>`.
fn media_path(urn: &str) -> Option<String> {
    urn.strip_prefix("urn:vcloud:media:")
        .map(|u| format!("api/media/{u}"))
}

/// The `MediaInsertOrEjectParams` naming `media` (`href` is the site-absolute href).
pub(crate) fn params_body(href: &str, media: &ObjectRef, name: &str) -> Value {
    json!({ "media": { "href": href, "id": media.id.as_str(), "name": name, "type": "application/vnd.vmware.vcloud.media+xml" } })
}

/// Whether `q` is vSphere's "the guest locked the CD-ROM door, disconnect anyway?" and the
/// choice that goes ahead with the eject.
pub(crate) fn eject_anyway(q: &PendingQuestion) -> Option<i64> {
    let text = q.question.to_lowercase();
    let locked = text.contains("locked")
        && (text.contains("cd-rom") || text.contains("cdrom"))
        && text.contains("door");
    if !locked {
        return None;
    }
    // vSphere sends message keys ("button.yes") where a localized client would show "Yes".
    let yes = |t: &str| {
        let t = t.trim();
        t.eq_ignore_ascii_case("yes") || t.eq_ignore_ascii_case("button.yes")
    };
    q.choices.iter().find(|c| yes(&c.text)).map(|c| c.id)
}

/// Refuses before sending when the VM's JSON lacks the link for `rel`.
fn require(vm: &Value, rel: &str, op: &'static str) -> Result<()> {
    let what = "change this VM's media";
    facet::require(has_link(vm, rel), power(vm), false, op, what)
}

/// The drive VCD will act on: the first. Asking for another one is refused, not redirected.
fn first_drive<'a>(drives: &'a [CdDrive], drive: &str, op: &'static str) -> Result<&'a CdDrive> {
    match drives.first() {
        None => Err(Error::InvalidState {
            message: "This VM has no CD/DVD drive".into(),
            ctx: ctx(op),
        }),
        Some(d) if d.id == drive => Ok(d),
        Some(_) if drives.iter().any(|d| d.id == drive) => Err(Error::Invalid {
            message: "Cloud Director only changes a VM's first CD/DVD drive".into(),
            ctx: ctx(op),
        }),
        Some(_) => Err(Error::NotFound { ctx: ctx(op) }),
    }
}

impl VcdProvider {
    async fn question(&self, vm: &ObjectRef) -> Option<PendingQuestion> {
        let path = format!("{}/question", self.inner.vm_path(vm).ok()?);
        self.inner.client.get(&path, "get vm question").await.ok()
    }

    /// Sends the eject for what `d` holds and watches the task until it ends or
    /// [`EJECT_WATCH`] passes, answering the locked-door question for it (see the module docs).
    /// Returns its last reading.
    async fn send_eject(&self, vm: &ObjectRef, d: &CdDrive) -> Result<TaskInfo> {
        let op = "eject media";
        if let Some(q) = self.question(vm).await {
            return Err(Error::InvalidState {
                message: format!(
                    "The VM is waiting for an answer in Cloud Director. {}",
                    q.question
                ),
                ctx: ctx(op),
            });
        }
        let path = self.inner.vm_path(vm)?;
        let body = match d
            .inserted
            .as_ref()
            .and_then(|m| Some((m.media.as_ref()?, m.name.as_str())))
        {
            Some((media, name)) => {
                let href = media_path(media.id.as_str())
                    .and_then(|p| self.inner.client.base.join(&p).ok())
                    .map(String::from);
                href.map(|h| params_body(&h, media, name))
            }
            None => None,
        };
        // API 29.0+ ejects whatever is in without naming it.
        let body = body.unwrap_or_else(|| json!({}));
        let task: TaskJson = self
            .inner
            .client
            .post(
                &format!("{path}/media/action/ejectMedia"),
                Some((PARAMS_TYPE, body.to_string())),
                op,
            )
            .await?;
        let mut last = self.inner.reading(&task);
        let mut readings = self.watch(last.r#ref.clone());
        let deadline = tokio::time::Instant::now() + EJECT_WATCH;
        let mut answered: Option<String> = None;
        while !last.state.is_terminal() {
            let Ok(Some(next)) = tokio::time::timeout_at(deadline, readings.next()).await else {
                break;
            };
            last = next?;
            if last.state.is_terminal() {
                break;
            }
            let Some(q) = self.question(vm).await else {
                continue;
            };
            match eject_anyway(&q) {
                // The answer is on its way.
                Some(_) if answered.as_ref() == Some(&q.question_id) => {}
                Some(choice) if answered.is_none() => {
                    let body =
                        json!({ "choiceId": choice, "questionId": q.question_id }).to_string();
                    self.inner
                        .client
                        .send_ignoring_reply(
                            Method::POST,
                            &format!("{path}/question/action/answer"),
                            (ANSWER_TYPE, body),
                            "answer vm question",
                        )
                        .await?;
                    answered = Some(q.question_id);
                }
                // Answered once and asked again: leave it to someone who can see the guest.
                Some(_) => {
                    return Err(Error::InvalidState {
                        message: baud_core::DOOR_LOCKED.into(),
                        ctx: ctx(op),
                    });
                }
                None => {
                    return Err(Error::InvalidState {
                        message: format!(
                            "The VM is waiting for an answer in Cloud Director. {}",
                            q.question
                        ),
                        ctx: ctx(op),
                    });
                }
            }
        }
        Ok(last)
    }
}

#[async_trait::async_trait]
impl Media for VcdProvider {
    async fn drives(&self, vm: &ObjectRef) -> Result<Vec<CdDrive>> {
        drives(
            &self.inner.vm_entity(vm, "get vm media").await?,
            self.inner.info.conn,
        )
    }

    async fn isos(&self, _vm: &ObjectRef) -> Result<Vec<IsoImage>> {
        let conn = self.inner.info.conn;
        let mut out = Vec::new();
        let mut page = 1;
        loop {
            let path =
                format!("api/query?type=media&format=records&pageSize={PAGE_SIZE}&page={page}");
            let q: Value = self.inner.client.get(&path, "get media query").await?;
            let records = q
                .get("record")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            out.extend(records.iter().filter_map(|r| iso(r, conn)));
            let total = q.get("total").and_then(Value::as_u64);
            if !convert::has_next_page(page, PAGE_SIZE, records.len(), total) {
                break;
            }
            page += 1;
        }
        out.sort_by_cached_key(|i| (i.name.to_lowercase(), i.catalog.clone()));
        Ok(out)
    }

    /// Ejects what's in first (a swap is two tasks; the first is waited for here), then inserts.
    async fn insert(&self, vm: &ObjectRef, drive: &str, iso: &IsoImage) -> Result<TaskHandle> {
        let op = "insert media";
        let json = self.inner.vm_entity(vm, "get vm media").await?;
        require(&json, INSERT_REL, op)?;
        let drives = drives(&json, self.inner.info.conn)?;
        let d = first_drive(&drives, drive, op)?;
        // An id that makes no path, or a path that makes no URL: either way not an ISO here.
        let not_iso = || Error::Invalid {
            message: "This isn't a Cloud Director ISO".into(),
            ctx: ctx(op),
        };
        let path = media_path(iso.r#ref.id.as_str()).ok_or_else(not_iso)?;
        let href = String::from(self.inner.client.base.join(&path).map_err(|_| not_iso())?);
        if d.inserted.is_some() {
            require(&json, EJECT_REL, op)?;
            let ejected = self.send_eject(vm, d).await?;
            self.inner.wait(ejected, EJECT_WATCH, None).await?;
        }
        let body = params_body(&href, &iso.r#ref, &iso.name).to_string();
        let vm_path = self.inner.vm_path(vm)?;
        let task: TaskJson = self
            .inner
            .client
            .post(
                &format!("{vm_path}/media/action/insertMedia"),
                Some((PARAMS_TYPE, body)),
                op,
            )
            .await?;
        Ok(self
            .inner
            .handle(&task, vm, text(&json, "name"), INSERT_OPERATION))
    }

    async fn eject(&self, vm: &ObjectRef, drive: &str) -> Result<TaskHandle> {
        let op = "eject media";
        let json = self.inner.vm_entity(vm, "get vm media").await?;
        require(&json, EJECT_REL, op)?;
        let drives = drives(&json, self.inner.info.conn)?;
        let d = first_drive(&drives, drive, op)?;
        if d.inserted.is_none() {
            return Err(Error::InvalidState {
                message: "The drive is already empty".into(),
                ctx: ctx(op),
            });
        }
        // Its owner, the VM, names the target.
        let mut info = self.send_eject(vm, d).await?;
        info.operation = EJECT_OPERATION.into();
        Ok(TaskHandle { info })
    }
}

/// For the live tests, which clean up after an eject that didn't finish.
#[cfg(all(test, feature = "lab"))]
impl VcdProvider {
    /// Answers a pending locked-door question on `vm` with "Yes"; whether there was one.
    pub(crate) async fn answer_eject(&self, vm: &ObjectRef) -> Result<bool> {
        let Some(q) = self.question(vm).await else {
            return Ok(false);
        };
        let Some(choice) = eject_anyway(&q) else {
            return Ok(false);
        };
        let path = format!("{}/question/action/answer", self.inner.vm_path(vm)?);
        let body = json!({ "choiceId": choice, "questionId": q.question_id }).to_string();
        self.inner
            .client
            .send_ignoring_reply(
                Method::POST,
                &path,
                (ANSWER_TYPE, body),
                "answer vm question",
            )
            .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::QuestionChoice;
    use baud_core::ConnectionId;

    /// The media parts of a VM's JSON, shaped like a real `GET /api/vApp/vm-…` (39.1).
    fn vm() -> Value {
        json!({
            "name": "windowsbox",
            "status": 4,
            "link": [{"rel": "media:insertMedia"}, {"rel": "media:ejectMedia"}],
            "section": [{
                "_type": "VmSpecSectionType",
                "mediaSection": {"mediaSettings": [
                    {"deviceId": "8000", "mediaImage": null, "mediaType": "FLOPPY", "mediaState": "DISCONNECTED", "unitNumber": 0, "busNumber": 0, "adapterType": null},
                    {"deviceId": "3002", "mediaImage": {"href": "https://vcd.example/api/media/aaaaaaaa-0000-4000-8000-000000000007", "id": "urn:vcloud:media:aaaaaaaa-0000-4000-8000-000000000007", "type": "application/vnd.vmware.vcloud.media+xml", "name": "Win_Server_2022.ISO"},
                     "mediaType": "ISO", "mediaState": "CONNECTED", "unitNumber": 0, "busNumber": 1, "adapterType": {"name": "IDE", "value": "1"}},
                    {"deviceId": "16000", "mediaImage": null, "mediaType": "ISO", "mediaState": "DISCONNECTED", "unitNumber": 0, "busNumber": 0, "adapterType": "6"}
                ]}
            }]
        })
    }

    #[test]
    fn reads_cd_drives_without_floppies_in_bus_order() {
        let conn = ConnectionId::new();
        let d = drives(&vm(), conn).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!(
            (d[0].id.as_str(), d[0].slot.as_deref()),
            ("3002", Some("IDE 1:0"))
        );
        let m = d[0].inserted.as_ref().unwrap();
        assert_eq!(m.name, "Win_Server_2022.ISO");
        assert_eq!(
            m.media.as_ref().map(|r| r.id.as_str()),
            Some("urn:vcloud:media:aaaaaaaa-0000-4000-8000-000000000007")
        );
        assert_eq!(
            (
                d[1].id.as_str(),
                d[1].slot.as_deref(),
                d[1].inserted.is_none()
            ),
            ("16000", Some("SATA 0:0"), true)
        );
        // A VM without a media section has no drives.
        let bare = json!({"section": [{"_type": "VmSpecSectionType"}]});
        assert!(drives(&bare, conn).unwrap().is_empty());
    }

    #[test]
    fn only_the_locked_door_question_is_answered_and_only_with_yes() {
        let q = |text: &str| PendingQuestion {
            question: text.into(),
            question_id: "52".into(),
            choices: vec![
                QuestionChoice {
                    id: 0,
                    text: "Yes".into(),
                },
                QuestionChoice {
                    id: 1,
                    text: "No".into(),
                },
            ],
        };
        // Recorded from vSphere 8 through VCD 10.6 (API 39.1), choices and all.
        let locked = "The guest operating system has locked the CD-ROM door and is probably using the CD-ROM, which can prevent the guest from recognizing media changes. If possible, eject the CD-ROM from inside the guest before disconnecting. Disconnect anyway and override the lock? ";
        assert_eq!(eject_anyway(&q(locked)), Some(0));
        let mut keys = q(locked);
        keys.choices = vec![
            QuestionChoice {
                id: 0,
                text: "button.yes".into(),
            },
            QuestionChoice {
                id: 1,
                text: "button.no".into(),
            },
        ];
        assert_eq!(eject_anyway(&keys), Some(0));
        assert_eq!(
            eject_anyway(&q(
                "This virtual machine might have been moved or copied. I Moved It / I Copied It"
            )),
            None
        );
        let mut no_yes = q(locked);
        no_yes.choices.retain(|c| c.text != "Yes");
        assert_eq!(eject_anyway(&no_yes), None);
    }
}
