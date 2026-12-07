//! Uploads into catalogs, the waits for their files and import, and removing what a failed
//! call made.

use std::time::{Duration, Instant};

use baud_core::tuning::TASK_POLL;
use baud_core::{
    Error, IsoImage, LocalImage, ObjectKind, ObjectRef, Phase, Progress, Result, TaskState,
};
use baud_image::{Meter, Outgoing, Package, Staging};
use serde_json::Value;

use super::bodies::{media_xml, upload_template_xml};
use super::places::Catalog;
use super::{Job, Made, list};
use crate::facet::{text, uint};
use crate::model::TaskJson;
use crate::transfer;
use crate::{VcdProvider, convert, ctx, task_failed};

const MEDIA_TYPE: &str = "application/vnd.vmware.vcloud.media+xml";
const UPLOAD_TEMPLATE_TYPE: &str = "application/vnd.vmware.vcloud.uploadVAppTemplateParams+xml";
const UPLOAD_REL: &str = "upload:default";
/// What VCD names an OVF's descriptor among a template's files.
const DESCRIPTOR: &str = "descriptor.ovf";
/// How long VCD may take to list a new entity's upload links.
const LINK_WAIT: Duration = Duration::from_secs(3 * 60);
/// How long cleanup gives a cancelled task to end.
pub(super) const CANCEL_SETTLE: Duration = Duration::from_secs(20);
/// How long cleanup waits for an upload it finished off to be taken in.
const CANCEL_WAIT: Duration = Duration::from_secs(5 * 60);
/// The most cleanup sends as zeros to finish an upload VCD is still waiting for (it can't be
/// deleted before); past this the leftover is reported instead.
const FILL_LIMIT: u64 = 256 << 20;

/// The href of what a catalog `action/upload` made: the catalog item's entity.
pub(crate) fn entity_href(reply: &Value) -> Option<String> {
    reply
        .pointer("/entity/href")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A file an upload still expects: its name in the package, upload link and size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Expected {
    pub name: String,
    pub link: String,
    pub size: Option<u64>,
    pub sent: u64,
}

/// The files of a media or template that carry an upload link.
pub(crate) fn expected_files(entity: &Value) -> Vec<Expected> {
    list(entity, "/files/file")
        .iter()
        .filter_map(|f| {
            let link = list(f, "/link")
                .iter()
                .find(|l| text(l, "rel") == Some(UPLOAD_REL))
                .and_then(|l| text(l, "href"))?;
            Some(Expected {
                name: text(f, "name")?.to_owned(),
                link: link.to_owned(),
                size: f
                    .get("size")
                    .and_then(Value::as_i64)
                    .and_then(|s| u64::try_from(s).ok()),
                sent: uint(f, "bytesTransferred").unwrap_or(0),
            })
        })
        .collect()
}

/// The tasks an entity reports running or ended.
pub(crate) fn tasks(entity: &Value) -> Vec<TaskJson> {
    list(entity, "/tasks/task")
        .iter()
        .filter_map(|t| serde_json::from_value(t.clone()).ok())
        .collect()
}

pub(super) fn running(t: &TaskJson) -> bool {
    !convert::task_state(&t.status).is_terminal()
}

pub(super) fn failed(t: &TaskJson) -> bool {
    matches!(
        convert::task_state(&t.status),
        TaskState::Failed | TaskState::Cancelled
    )
}

/// A `-1` status is VCD's "failed creation".
pub(super) fn creation_failed(entity: &Value) -> bool {
    entity.get("status").and_then(Value::as_i64) == Some(-1)
}

impl VcdProvider {
    /// Polls an entity until `ready` picks what it needs from its files, failing when its own
    /// task fails first.
    async fn wait_files<T>(
        &self,
        href: &str,
        progress: &Progress,
        ready: impl Fn(&[Expected]) -> Option<T>,
    ) -> Result<T> {
        let started = Instant::now();
        loop {
            progress.check()?;
            let entity: Value = self.client().get(href, "get upload").await?;
            if let Some(t) = ready(&expected_files(&entity)) {
                return Ok(t);
            }
            if let Some(t) = tasks(&entity).iter().find(|t| failed(t)) {
                return Err(task_failed(self.inner.reading(t)));
            }
            if creation_failed(&entity) || started.elapsed() > LINK_WAIT {
                return Err(Error::InvalidState {
                    message: "Cloud Director didn't get ready for the upload.".into(),
                    ctx: ctx("upload"),
                });
            }
            tokio::time::sleep(TASK_POLL).await;
        }
    }

    /// Waits until an uploaded media or template has no running task, reporting the import.
    async fn wait_imported(&self, href: &str, progress: &Progress) -> Result<()> {
        loop {
            let entity: Value = self.client().get(href, "get upload").await?;
            let all = tasks(&entity);
            if let Some(t) = all.iter().find(|t| failed(t)) {
                return Err(task_failed(self.inner.reading(t)));
            }
            if creation_failed(&entity) {
                return Err(Error::InvalidState {
                    message: "Cloud Director couldn't import the upload.".into(),
                    ctx: ctx("import"),
                });
            }
            match all.iter().find(|t| running(t)) {
                Some(t) => self.wait(t, Phase::Importing, progress).await?,
                None => return Ok(()),
            }
        }
    }

    /// The entity, or `None` once it is gone (VCD answers 403 for gone as well).
    async fn leftover(&self, href: &str) -> Result<Option<Value>> {
        match self.client().get(href, "get leftover").await {
            Ok(e) => Ok(Some(e)),
            Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The entity once its running task has ended, or `limit` has passed; `None` once it's gone.
    async fn settle(&self, href: &str, limit: Duration) -> Result<Option<Value>> {
        let Some(entity) = self.leftover(href).await? else {
            return Ok(None);
        };
        let Some(t) = tasks(&entity).into_iter().find(running) else {
            return Ok(Some(entity));
        };
        // However it ended, the entity says what's left.
        let _ = self.inner.wait(self.inner.reading(&t), limit, None).await;
        self.leftover(href).await
    }

    /// Removes an entity this call made, which may still be uploading. Its tasks are
    /// cancelled, but an upload VCD still waits for bytes keeps waiting (live, past
    /// [`CANCEL_SETTLE`]) and can't be deleted, so the rest is sent as zeros (up to
    /// [`FILL_LIMIT`]); VCD then drops the cancelled entity. What's left is deleted. Gone, at
    /// any point, counts as done.
    pub(super) async fn remove(&self, href: &str, progress: &Progress) -> Result<()> {
        let Some(entity) = self.leftover(href).await? else {
            return Ok(());
        };
        for t in tasks(&entity).iter().filter(|t| running(t)) {
            let path = format!("{}/action/cancel", t.href);
            let cancelled = self.client().post_empty(&path, "cancel task").await;
            baud_net::warn_cleanup(cancelled, "cancel Cloud Director upload");
        }
        let Some(entity) = self.settle(href, CANCEL_SETTLE).await? else {
            return Ok(());
        };
        let pending: Vec<Expected> = expected_files(&entity)
            .into_iter()
            .filter(|f| f.size.is_some_and(|s| f.sent < s))
            .collect();
        if tasks(&entity).iter().any(running) && !pending.is_empty() {
            let rest: u64 = pending.iter().map(|f| f.size.unwrap_or(0) - f.sent).sum();
            if rest > FILL_LIMIT {
                let name = text(&entity, "name").unwrap_or("upload");
                return Err(Error::InvalidState {
                    message: format!(
                        "Can't delete {name} until Cloud Director drops the unfinished upload"
                    ),
                    ctx: ctx("clean up"),
                });
            }
            let meter = Meter::new(progress.clone(), Phase::CleaningUp, Some(rest));
            for f in &pending {
                if let Err(e) =
                    transfer::fill(self.client(), &f.link, f.sent, f.size.unwrap_or(0), &meter)
                        .await
                {
                    return self.leftover(href).await?.map_or(Ok(()), |_| Err(e));
                }
            }
            if self.settle(href, CANCEL_WAIT).await?.is_none() {
                return Ok(());
            }
        }
        match self
            .client()
            .delete::<TaskJson>(href, "delete leftover")
            .await
        {
            Ok(task) => self.inner.finish(&task).await,
            Err(_) if self.leftover(href).await?.is_none() => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Removes what `made` lists and returns `err`, or says what is left when that fails too.
    pub(super) async fn clean_up(&self, made: Made, err: Error, progress: &Progress) -> Error {
        let all = [
            ("vApp", made.vapp),
            ("template", made.template),
            ("ISO", made.media),
        ];
        if made.joined.is_none() && all.iter().all(|(_, h)| h.is_none()) {
            return err;
        }
        progress.report(Phase::CleaningUp, 0, None);
        let mut left = Vec::new();
        // First, so the recompose the template feeds has ended before the template goes.
        if let Some(joined) = made.joined
            && let Err(e) = self.unjoin(joined, progress).await
        {
            left.push(format!("the new VM ({})", e.user_message()));
        }
        for (what, href) in all {
            if let Some(href) = href
                && let Err(e) = self.remove(&href, progress).await
            {
                left.push(format!("the {what} ({})", e.user_message()));
            }
        }
        if left.is_empty() {
            return err;
        }
        let first = if matches!(err, Error::Cancelled) {
            "Cancelled.".to_owned()
        } else {
            format!("{}.", err.user_message().trim_end_matches('.'))
        };
        Error::InvalidState {
            message: format!(
                "{first} Couldn't clean up {}. Delete it in Cloud Director.",
                left.join(" and ")
            ),
            ctx: ctx("clean up"),
        }
    }

    /// Uploads a package into a catalog as a vApp template (the descriptor written to `staging`
    /// so it streams and retries like the files); returns the template's href, ready.
    pub(super) async fn upload_template(
        &self,
        catalog: &Catalog,
        name: &str,
        package: &Package,
        staging: &Staging,
        job: &mut Job<'_>,
    ) -> Result<String> {
        let (descriptor, files, progress) = (&package.descriptor, &package.files, job.progress);
        progress.check()?;
        let descriptor_path = staging.path().join(DESCRIPTOR);
        std::fs::write(&descriptor_path, descriptor)
            .map_err(|e| Error::Local(format!("can't write the descriptor: {e}")))?;
        let body = upload_template_xml(
            name,
            "Staging copy made by baud; removed once the VM exists",
        );
        let reply: Value = self
            .client()
            .post(
                &catalog.upload,
                Some((UPLOAD_TEMPLATE_TYPE, body)),
                "upload template",
            )
            .await?;
        let href = entity_href(&reply)
            .ok_or_else(|| Error::Protocol("the upload reply names no template".into()))?;
        job.made.template = Some(href.clone());

        let total = descriptor.len() as u64 + files.iter().map(|f| f.len).sum::<u64>();
        let meter = Meter::new(progress.clone(), Phase::Uploading, Some(total));
        let link = self
            .wait_files(&href, progress, |f| {
                f.iter()
                    .find(|e| e.name == DESCRIPTOR)
                    .map(|e| e.link.clone())
            })
            .await?;
        let src = Outgoing {
            name: DESCRIPTOR.into(),
            path: descriptor_path,
            offset: 0,
            len: descriptor.len() as u64,
        };
        transfer::send(self.client(), &link, &src, "text/xml", &meter).await?;

        // VCD reads the descriptor, then lists the files it names, each with its own link.
        let links = self
            .wait_files(&href, progress, |listed| {
                files
                    .iter()
                    .map(|f| {
                        listed
                            .iter()
                            .find(|e| e.name == f.name)
                            .map(|e| e.link.clone())
                    })
                    .collect::<Option<Vec<_>>>()
            })
            .await?;
        for (f, link) in files.iter().zip(links) {
            transfer::send(self.client(), &link, f, "application/octet-stream", &meter).await?;
        }
        self.wait_imported(&href, progress).await?;
        Ok(href)
    }

    pub(super) async fn send_iso(
        &self,
        catalog: &Catalog,
        name: &str,
        image: &LocalImage,
        job: &mut Job<'_>,
    ) -> Result<IsoImage> {
        let progress = job.progress;
        let size = std::fs::metadata(&image.path)
            .map_err(|e| Error::local_file(&image.path, e))?
            .len();
        progress.check()?;
        let reply: Value = self
            .client()
            .post(
                &catalog.upload,
                Some((MEDIA_TYPE, media_xml(name, size))),
                "upload ISO",
            )
            .await?;
        let href = entity_href(&reply)
            .ok_or_else(|| Error::Protocol("the upload reply names no media".into()))?;
        job.made.media = Some(href.clone());
        let link = self
            .wait_files(&href, progress, |f| f.first().map(|e| e.link.clone()))
            .await?;
        let meter = Meter::new(progress.clone(), Phase::Uploading, Some(size));
        let src = Outgoing {
            name: name.into(),
            path: image.path.clone(),
            offset: 0,
            len: size,
        };
        transfer::send(
            self.client(),
            &link,
            &src,
            "application/octet-stream",
            &meter,
        )
        .await?;
        self.wait_imported(&href, progress).await?;
        job.made.media = None;
        let uuid = convert::href_uuid(&href, "")
            .ok_or_else(|| Error::Protocol("not a media href".into()))?
            .to_owned();
        Ok(self.iso_record(&uuid).await.unwrap_or_else(|| IsoImage {
            r#ref: ObjectRef::new(
                self.inner.info.conn,
                ObjectKind::Media,
                format!("urn:vcloud:media:{uuid}"),
            ),
            name: name.to_owned(),
            catalog: Some(catalog.name.clone()),
            size_bytes: Some(size),
        }))
    }

    /// The media's query record, as [`baud_core::Media::isos`] reads it.
    async fn iso_record(&self, uuid: &str) -> Option<IsoImage> {
        let path =
            format!("api/query?type=media&format=records&filter=id==urn:vcloud:media:{uuid}");
        let q: Value = self.client().get(&path, "get media query").await.ok()?;
        list(&q, "/record")
            .iter()
            .filter_map(|r| crate::media::iso(r, self.inner.info.conn))
            .find(|i| i.r#ref.id.as_str().ends_with(uuid))
    }
}
