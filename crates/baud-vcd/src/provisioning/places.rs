//! Where new VMs go: VDCs as places, the vApps there that take more VMs, and the catalogs that
//! take uploads.

use baud_core::tuning::VCD_PAGE;
use baud_core::{Choice, Error, ImageStore, NewVm, ObjectKind, ObjectRef, Place, Result};
use serde_json::Value;

use super::{Placement, action_link, list, recompose_link, urn, uuid_of};
use crate::client::Client;
use crate::facet::{text, uint};
use crate::{VcdProvider, convert, ctx};

/// The VDC's default hardware version, else its newest.
pub(crate) fn default_hardware(vdc: &Value) -> Option<String> {
    let versions = list(
        vdc,
        "/capabilities/supportedHardwareVersions/supportedHardwareVersion",
    );
    let name = |v: &Value| text(v, "name").map(str::to_owned);
    versions
        .iter()
        .find(|v| {
            v.get("default").and_then(Value::as_bool) == Some(true)
                || v.get("isDefault").and_then(Value::as_bool) == Some(true)
        })
        .and_then(name)
        .or_else(|| {
            versions
                .iter()
                .filter_map(name)
                .max_by_key(|n| n.trim_start_matches("vmx-").parse::<u32>().unwrap_or(0))
        })
}

/// The most a new VM may have here: the default compute policy's size where it sets one, and
/// the VDC's free memory where it has a limit.
pub(crate) fn caps(vdc: &Value, policy: Option<&Value>) -> (u32, u64) {
    let limits = crate::hardware::LIMITS;
    let mut cpus = limits.max_cpus;
    let mut memory = limits.max_memory_mib;
    if let Some(p) = policy {
        if let Some(n) = uint(p, "cpuCount").filter(|&n| n > 0) {
            cpus = cpus.min(n as u32);
        }
        if let Some(m) = uint(p, "memory").filter(|&m| m > 0) {
            memory = memory.min(m);
        }
    }
    if let Some(mem) = vdc.pointer("/computeCapacity/memory") {
        let (limit, used) = (
            uint(mem, "limit").unwrap_or(0),
            uint(mem, "used").unwrap_or(0),
        );
        if limit > 0 && text(mem, "units").is_none_or(|u| u == "MB") {
            memory = memory.min(limit.saturating_sub(used));
        }
    }
    (cpus, memory)
}

/// One VDC as a place to create VMs, or `None` when the user can't create there.
/// `profiles` are the `orgVdcStorageProfile` query records (for default, enabled and free).
pub(crate) fn place(
    vdc: &Value,
    profiles: &[Value],
    stores: &[ImageStore],
    conn: baud_core::ConnectionId,
) -> Option<Place> {
    if action_link(vdc, "composeVApp").is_none()
        && action_link(vdc, "instantiateVAppTemplate").is_none()
    {
        return None;
    }
    let id = urn(vdc, "vdc", "")?;
    let mut storages: Vec<(bool, Choice)> = list(vdc, "/vdcStorageProfiles/vdcStorageProfile")
        .iter()
        .filter_map(|p| {
            let href = text(p, "href")?;
            let record = profiles.iter().find(|r| text(r, "href") == Some(href));
            if record
                .and_then(|r| r.get("isEnabled"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                return None;
            }
            let default = record
                .and_then(|r| r.get("isDefaultStorageProfile"))
                .and_then(Value::as_bool)
                == Some(true);
            let free = record.and_then(|r| {
                let limit = uint(r, "storageLimitMB").filter(|&l| l > 0)?;
                Some(limit.saturating_sub(uint(r, "storageUsedMB").unwrap_or(0)) << 20)
            });
            let choice = Choice {
                id: urn(p, "vdcstorageProfile", "")?,
                name: text(p, "name")?.to_owned(),
                detail: default.then(|| "Default".to_owned()),
                free_bytes: free,
            };
            Some((default, choice))
        })
        .collect();
    storages.sort_by_cached_key(|(default, c)| (!default, c.name.to_lowercase()));
    let mut networks: Vec<Choice> = list(vdc, "/availableNetworks/network")
        .iter()
        .filter_map(|n| {
            Some(Choice {
                id: urn(n, "network", "")?,
                name: text(n, "name")?.to_owned(),
                detail: Some("Org network".into()),
                free_bytes: None,
            })
        })
        .collect();
    networks.sort_by_cached_key(|c| c.name.to_lowercase());
    let detail = vdc.pointer("/computeCapacity/memory").and_then(|m| {
        let limit = uint(m, "limit").filter(|&l| l > 0)?;
        let free_mib = limit.saturating_sub(uint(m, "used").unwrap_or(0));
        Some(format!("{} memory free", baud_core::gib_label(free_mib)))
    });
    Some(Place {
        r#ref: ObjectRef::new(conn, ObjectKind::Vdc, id),
        name: text(vdc, "name")?.to_owned(),
        detail,
        storages: storages.into_iter().map(|(_, c)| c).collect(),
        networks,
        stores: stores.to_vec(),
        groups: Vec::new(),
    })
}

/// The storage policy `id` names in the VDC (by URN or href); `None` for the VDC's default.
pub(crate) fn storage_href(vdc: &Value, id: Option<&str>) -> Result<Option<String>> {
    let Some(id) = id else { return Ok(None) };
    list(vdc, "/vdcStorageProfiles/vdcStorageProfile")
        .iter()
        .find(|p| {
            text(p, "href") == Some(id) || urn(p, "vdcstorageProfile", "").as_deref() == Some(id)
        })
        .and_then(|p| text(p, "href").map(|h| Some(h.to_owned())))
        .ok_or_else(|| Error::Invalid {
            message: "That storage policy isn't offered in this VDC.".into(),
            ctx: ctx("create vm"),
        })
}

/// The org network `id` names in the VDC: its name and href.
pub(crate) fn network_of(vdc: &Value, id: Option<&str>) -> Result<Option<(String, String)>> {
    let Some(id) = id else { return Ok(None) };
    list(vdc, "/availableNetworks/network")
        .iter()
        .find(|n| {
            text(n, "href") == Some(id)
                || urn(n, "network", "").as_deref() == Some(id)
                || text(n, "name") == Some(id)
        })
        .and_then(|n| {
            Some(Some((
                text(n, "name")?.to_owned(),
                text(n, "href")?.to_owned(),
            )))
        })
        .ok_or_else(|| Error::Invalid {
            message: "That network isn't offered in this VDC.".into(),
            ctx: ctx("create vm"),
        })
}

/// The vApps in the VDC at `vdc` a new VM can join: those whose record carries the `recompose`
/// link, the user's own (`me` is their user name) first, then by name. Query records carry links only
/// when asked (`links=true`), and then the same ones as the vApp itself, so no vApp is read.
/// Others' vApps name their owner where New VM draws it, in the detail.
pub(crate) async fn joinable(client: &Client, vdc: &str, me: &str) -> Result<Vec<Choice>> {
    let mut out = Vec::new();
    for page in 1.. {
        let size = VCD_PAGE;
        let path = format!(
            "api/query?type=vApp&format=records&links=true&pageSize={size}&page={page}&filter=vdc=={vdc}"
        );
        let q: Value = client.get(&path, "get vapp query").await?;
        let records = list(&q, "/record");
        out.extend(records.iter().filter_map(|r| {
            recompose_link(r)?;
            // The record names its owner; it carries no owner href.
            let owner = text(r, "ownerName");
            let theirs = !owner.is_some_and(|o| o.eq_ignore_ascii_case(me));
            let by = theirs.then(|| format!("Owned by {}", owner.unwrap_or("someone else")));
            let vms = (r
                .get("otherAttributes")
                .and_then(|a| uint(a, "numberOfVMs")))
            .map(|n| format!("{n} VM{}", if n == 1 { "" } else { "s" }));
            let choice = Choice {
                id: convert::vapp_urn_of(text(r, "href")?)?,
                name: text(r, "name")?.to_owned(),
                detail: [by, vms]
                    .into_iter()
                    .flatten()
                    .reduce(|a, b| format!("{a} · {b}")),
                free_bytes: None,
            };
            Some((theirs, choice))
        }));
        if !convert::has_next_page(page, size, records.len(), uint(&q, "total")) {
            break;
        }
    }
    out.sort_by_cached_key(|(theirs, c)| (*theirs, c.name.to_lowercase()));
    Ok(out.into_iter().map(|(_, c)| c).collect())
}

/// A catalog the user may upload to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub href: String,
    pub name: String,
    pub upload: String,
}

/// The catalog as an upload target, when its JSON offers the upload link.
pub(crate) fn catalog_of(json: &Value) -> Option<Catalog> {
    let upload = list(json, "/link")
        .iter()
        .filter(|l| text(l, "rel") == Some("add"))
        .filter_map(|l| text(l, "href"))
        .find(|h| h.ends_with("/action/upload"))?;
    Some(Catalog {
        href: text(json, "href")?.to_owned(),
        name: text(json, "name")?.to_owned(),
        upload: upload.to_owned(),
    })
}

pub(super) fn store_of(c: &Catalog, conn: baud_core::ConnectionId) -> Option<ImageStore> {
    let uuid = convert::href_uuid(&c.href, "")?;
    Some(ImageStore {
        r#ref: ObjectRef::new(
            conn,
            ObjectKind::Catalog,
            format!("urn:vcloud:catalog:{uuid}"),
        ),
        name: c.name.clone(),
        isos: true,
        disks: true,
        free_bytes: None,
    })
}

/// The catalogs of the user's org (`org`, when known) that take uploads, by name. One query
/// and a GET per catalog: the query records don't say who may add to a catalog.
pub(crate) async fn upload_catalogs(client: &Client, org: Option<&str>) -> Result<Vec<Catalog>> {
    let q: Value = client
        .get(
            &format!("api/query?type=catalog&format=records&pageSize={VCD_PAGE}"),
            "get catalog query",
        )
        .await?;
    let hrefs: Vec<String> = list(&q, "/record")
        .iter()
        .filter(|r| match (org, text(r, "orgName")) {
            (Some(org), Some(owner)) => org.eq_ignore_ascii_case(owner),
            _ => true,
        })
        .filter_map(|r| text(r, "href").map(str::to_owned))
        .collect();
    // Some listed catalogs answer 403 on GET; they take no uploads either.
    let found =
        futures::future::join_all(hrefs.iter().map(|h| client.get::<Value>(h, "get catalog")))
            .await;
    let mut out: Vec<Catalog> = found
        .into_iter()
        .filter_map(|r| catalog_of(&r.ok()?))
        .collect();
    out.sort_by_cached_key(|c| c.name.to_lowercase());
    Ok(out)
}

impl VcdProvider {
    /// Reads the VDC `spec` names, checks it offers `action` (or, for a VM joining a vApp,
    /// that the vApp takes it), and resolves the storage policy and network there.
    pub(super) async fn placement(&self, spec: &NewVm, action: &str) -> Result<Placement> {
        let op = "create vm";
        let href = convert::vdc_href(&self.client().base, spec.place.id.as_str());
        let href = href.ok_or_else(|| Error::Invalid {
            message: "Not a Cloud Director VDC.".into(),
            ctx: ctx(op),
        })?;
        let vdc: Value = self.client().get(&href, "get vdc").await?;
        let (link, join) = match spec.group.as_deref() {
            Some(group) => {
                let (link, join) = self.joining(group).await?;
                (link, Some(join))
            }
            None => {
                let link = action_link(&vdc, action).ok_or_else(|| Error::Forbidden {
                    detail: Some(format!(
                        "you can't create VMs in {}",
                        text(&vdc, "name").unwrap_or("this VDC")
                    )),
                    ctx: ctx(op),
                })?;
                (link, None)
            }
        };
        Ok(Placement {
            link,
            join,
            storage: storage_href(&vdc, spec.storage.as_deref())?,
            network: network_of(&vdc, spec.network.as_deref())?,
            hardware: default_hardware(&vdc)
                .ok_or_else(|| Error::Protocol("the VDC lists no hardware versions".into()))?,
            vdc: href,
        })
    }

    /// The catalog a store names, checked to take uploads; with none, the first that does.
    pub(super) async fn catalog(
        &self,
        store: Option<&ObjectRef>,
        op: &'static str,
    ) -> Result<Catalog> {
        let Some(store) = store else {
            let org = self.inner.info.principal.realm.as_deref();
            return upload_catalogs(self.client(), org)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| Error::Forbidden {
                    detail: Some("no catalog here takes your uploads".into()),
                    ctx: ctx(op),
                });
        };
        let uuid = uuid_of(store.id.as_str(), "catalog").ok_or_else(|| Error::Invalid {
            message: "Not a Cloud Director catalog.".into(),
            ctx: ctx(op),
        })?;
        let json: Value = self
            .client()
            .get(&format!("api/catalog/{uuid}"), "get catalog")
            .await?;
        catalog_of(&json).ok_or_else(|| Error::Forbidden {
            detail: Some(format!(
                "you can't add to the catalog {}",
                text(&json, "name").unwrap_or_default()
            )),
            ctx: ctx(op),
        })
    }
}
