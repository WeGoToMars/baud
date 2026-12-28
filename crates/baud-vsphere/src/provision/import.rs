//! OVF import: `OvfManager.CreateImportSpec` turns a descriptor into an import spec (and says
//! what it can't take), `ResourcePool.ImportVApp` creates the VM and hands out an
//! `HttpNfcLease`, the disks are sent to the lease's device URLs, and `HttpNfcLeaseComplete`
//! finishes it. `HttpNfcLeaseProgress` every few seconds keeps the lease (and the session)
//! alive during long uploads. On failure or cancel the lease is aborted and the VM, if one was
//! left behind, destroyed. When the server doesn't say whether the import finished, both are left
//! alone.

use std::time::Instant;

use baud_core::tuning::{
    IMPORT_LEASE_PROGRESS, TASK_FAILURE_BUDGET, TASK_POLL, VSPHERE_LEASE_READY,
};
use baud_core::{Error, Outage, Phase, Progress, Result};
use baud_image::{Meter, Package};
use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};

use super::spec::{self, Overrides};
use super::transfer::{self, Route, Transfer};
use crate::Inner;
use crate::convert::{self, ctx};
use crate::vim::{self, ImportParams, MoRef, ObjSpec, PropSpec};
use crate::xml::Node;

/// Where the VM goes.
pub struct Placement {
    pub pool: MoRef,
    pub folder: MoRef,
    pub host: Option<MoRef>,
    pub datastore: MoRef,
    pub network: Option<MoRef>,
}

/// One `OvfFileItem` of the import spec.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileItem {
    pub device_id: String,
    pub path: String,
    /// A file the server creates as it is (an ISO, NVRAM) rather than a disk it writes.
    pub create: bool,
}

/// What `CreateImportSpec` answered.
#[derive(Clone, Debug, PartialEq)]
pub struct ImportSpec {
    /// The VM's `VirtualMachineImportSpec`.
    pub spec: Node,
    pub files: Vec<FileItem>,
    pub warnings: Vec<String>,
}

/// The messages of a list of `LocalizedMethodFault`s.
fn fault_messages<'a>(faults: impl Iterator<Item = &'a Node>) -> Vec<String> {
    faults
        .map(|f| {
            let fault = f.child("fault");
            let kind = fault.and_then(Node::xsi_type).unwrap_or("Fault");
            convert::fault_message(
                kind,
                f.text_of("localizedMessage").unwrap_or_default(),
                fault,
            )
        })
        .collect()
}

/// `CreateImportSpecResponse` → the VM's spec and files, or the server's objections.
pub fn import_spec(resp: &Node) -> Result<ImportSpec> {
    let rv = resp
        .child("returnval")
        .ok_or_else(|| Error::Protocol("the import spec reply was empty".into()))?;
    let errors = fault_messages(rv.children("error"));
    if !errors.is_empty() {
        return Err(Error::Invalid {
            message: format!("vSphere can't import this package. {}", errors.join("; ")),
            ctx: ctx("import"),
        });
    }
    let spec = rv
        .child("importSpec")
        .and_then(spec::vm_import_spec)
        .cloned()
        .ok_or_else(|| Error::Invalid {
            message: "the package describes no VM".into(),
            ctx: ctx("import"),
        })?;
    let files = rv
        .children("fileItem")
        .filter_map(|f| {
            Some(FileItem {
                device_id: f.text_of("deviceId")?.to_owned(),
                path: f.text_of("path")?.to_owned(),
                create: f.bool_of("create") == Some(true),
            })
        })
        .collect();
    Ok(ImportSpec {
        spec,
        files,
        warnings: fault_messages(rv.children("warning")),
    })
}

/// What a ready lease says.
#[derive(Clone, Debug)]
pub struct LeaseInfo {
    pub vm: Option<MoRef>,
    /// `(importKey, url)`; the URL holds the lease's ticket.
    pub urls: Vec<(String, SecretString)>,
}

pub fn lease_info(info: &Node) -> LeaseInfo {
    LeaseInfo {
        vm: info.child("entity").and_then(convert::moref),
        urls: info
            .children("deviceUrl")
            .filter_map(|d| Some((d.text_of("importKey")?.to_owned(), d.text_of("url")?.into())))
            .collect(),
    }
}

enum LeaseState {
    Waiting,
    Ready(LeaseInfo),
    Failed(String),
}

fn lease_state(resp: &Node) -> LeaseState {
    let prop = |name: &str| crate::first_prop(resp, name).flatten();
    match prop("state").map(|s| s.text.trim()) {
        Some("ready") => LeaseState::Ready(prop("info").map(lease_info).unwrap_or(LeaseInfo {
            vm: None,
            urls: Vec::new(),
        })),
        Some("error") => LeaseState::Failed(
            fault_messages(prop("error").into_iter())
                .pop()
                .unwrap_or_else(|| "the server gave up on the import".into()),
        ),
        Some("done") => LeaseState::Failed("the import ended before the upload".into()),
        _ => LeaseState::Waiting,
    }
}

/// The import, start to finish. `CreateImportSpec`'s warnings only reach the user when the
/// import fails: the contract has no channel for them on success.
pub async fn run(
    inner: &Inner,
    name: &str,
    pkg: &Package,
    place: &Placement,
    overrides: &Overrides<'_>,
    progress: &Progress,
) -> Result<MoRef> {
    let om = inner.sc.ovf_manager.as_ref().ok_or(Error::Unsupported {
        what: "importing OVF packages",
    })?;
    let networks: Vec<(String, MoRef)> = match &place.network {
        Some(n) => spec::ovf_networks(&pkg.descriptor)
            .into_iter()
            .map(|name| (name, n.clone()))
            .collect(),
        None => Vec::new(),
    };
    let params = ImportParams {
        entity_name: name,
        host: place.host.as_ref(),
        networks: &networks,
        deployment_option: overrides.size,
        properties: overrides.properties,
    };
    let body = vim::create_import_spec(om, &pkg.descriptor, &place.pool, &place.datastore, &params);
    let mut is = import_spec(&inner.client.call(&body, "import").await?)?;
    // Every file the server wants must be here before anything is made.
    for f in &is.files {
        if !pkg.files.iter().any(|s| s.name == f.path) {
            return Err(Error::Invalid {
                message: format!("the package has no file {}", f.path),
                ctx: ctx("import"),
            });
        }
    }
    spec::apply_overrides(&mut is.spec, overrides);
    let mut xml = String::new();
    crate::xml::write(&is.spec, "spec", &mut xml);
    progress.check()?;
    progress.report(Phase::Creating, 0, None);
    let resp = inner
        .client
        .call(
            &vim::import_vapp(&place.pool, &xml, &place.folder, place.host.as_ref()),
            "import",
        )
        .await?;
    let lease = resp
        .child("returnval")
        .and_then(convert::moref)
        .ok_or_else(|| Error::Protocol("the import reply had no lease".into()))?;

    let mut vm = None;
    let imported = async {
        let v = upload(inner, &lease, &is.files, pkg, progress, &mut vm).await;
        let v = v.map_err(Unfinished::Failed)?;
        complete(inner, &lease, progress).await?;
        Ok(v)
    };
    match imported.await {
        Ok(v) => {
            progress.report(Phase::Importing, 100, Some(100));
            Ok(v)
        }
        Err(Unfinished::Unknown(e)) => {
            let e = Error::InvalidState {
                message: format!(
                    "The VM was uploaded, but the server didn't confirm that the import finished. \
                     Check it in vSphere before you use it. {}",
                    e.user_message()
                ),
                ctx: ctx("finish import"),
            };
            Err(super::with_cleanup(e, Ok(()), name, &is.warnings))
        }
        Err(Unfinished::Failed(e)) => {
            progress.report(Phase::CleaningUp, 0, None);
            inner
                .client
                .cleanup(&vim::simple("HttpNfcLeaseAbort", &lease))
                .await;
            // vcsim (and a lease that failed after creating the VM) leave the VM behind.
            let cleanup = match &vm {
                Some(v) => super::destroy_if_present(inner, v).await,
                None => Ok(()),
            };
            Err(super::with_cleanup(e, cleanup, name, &is.warnings))
        }
    }
}

/// Waits for the lease and sends every file. `vm` is set as soon as the
/// server names it, so a failure can remove it.
async fn upload(
    inner: &Inner,
    lease: &MoRef,
    items: &[FileItem],
    pkg: &Package,
    progress: &Progress,
    vm: &mut Option<MoRef>,
) -> Result<MoRef> {
    let info = wait_ready(inner, lease, progress).await?;
    *vm = info.vm.clone();
    let entity = info
        .vm
        .clone()
        .ok_or_else(|| Error::Protocol("the lease names no VM".into()))?;

    let endpoint = &inner.endpoint;
    let mut plan = Vec::new();
    for item in items {
        let Some((_, raw)) = info.urls.iter().find(|(key, _)| *key == item.device_id) else {
            continue;
        };
        let url = spec::device_url(raw.expose_secret(), endpoint)
            .ok_or_else(|| Error::Protocol("the lease gave an unusable upload address".into()))?;
        let src = pkg
            .files
            .iter()
            .find(|s| s.name == item.path)
            .ok_or_else(|| Error::Protocol(format!("no file {}", item.path)))?;
        plan.push((url, item.create, src));
    }
    let total: u64 = plan.iter().map(|(_, _, s)| s.len).sum();
    let meter = Meter::new(progress.clone(), Phase::Uploading, Some(total));
    let own = Route {
        http: inner.client.http().clone(),
        cookie: inner.client.cookie(),
    };
    let mut other: Option<Route> = None;

    let send_all = async {
        for (url, create, src) in &plan {
            let same_host = url.host_str() == endpoint.host_str()
                && url.port_or_known_default() == endpoint.port_or_known_default();
            if !same_host && other.is_none() {
                other = Some(Route::other_host(host_fingerprint(inner, &entity).await)?);
            }
            let route = match &other {
                Some(o) if !same_host => o,
                _ => &own,
            };
            // Disks go as stream-optimized VMDK (POST); other files are created as they are.
            let (method, content_type) = if *create {
                (Method::PUT, "application/octet-stream")
            } else {
                (Method::POST, "application/x-vnd.vmware-streamVmdk")
            };
            let t = Transfer {
                url: url.clone(),
                method,
                content_type,
                overwrite: *create,
                file: src,
            };
            transfer::send(route, &t, &meter, "upload").await?;
        }
        Ok::<_, Error>(())
    };
    let keep_alive = async {
        let mut tick = tokio::time::interval(IMPORT_LEASE_PROGRESS);
        tick.tick().await;
        loop {
            tick.tick().await;
            let pct = (meter.done().saturating_mul(100) / total.max(1)).min(99) as u8;
            if inner
                .client
                .call(&vim::lease_progress(lease, pct), "import progress")
                .await
                .is_err()
            {
                tracing::warn!("vSphere import lease keepalive failed");
            }
        }
    };
    tokio::select! {
        r = send_all => r?,
        () = keep_alive => {}
    }
    progress.check()?;
    progress.report(Phase::Importing, 99, Some(100));
    let shown = inner
        .client
        .call(&vim::lease_progress(lease, 100), "import progress")
        .await;
    if shown.is_err() {
        tracing::warn!("vSphere didn't take the import's last progress report");
    }
    Ok(entity)
}

/// Why an import didn't finish.
enum Unfinished {
    /// It failed or was canceled: the VM is removed.
    Failed(Error),
    /// The server can't say. The VM may be whole, so it stays.
    Unknown(Error),
}

/// Completes the lease. If the call fails, the lease's state says whether the import finished.
/// If the lease is still waiting and only the reply was lost, the call is sent again.
async fn complete(inner: &Inner, lease: &MoRef, progress: &Progress) -> Result<(), Unfinished> {
    let spec = vim::filter_spec(
        &[PropSpec {
            kind: "HttpNfcLease",
            paths: &["state"],
        }],
        &[ObjSpec::One(lease)],
    );
    let body = vim::simple("HttpNfcLeaseComplete", lease);
    let started = Instant::now();
    let mut outage = Outage::default();
    loop {
        let Err(refused) = inner.client.call(&body, "finish import").await else {
            return Ok(());
        };
        let resp = loop {
            if progress.is_canceled() {
                return Err(Unfinished::Failed(Error::Canceled));
            }
            match outage.ride_out(inner.retrieve(&spec, None, "finish import").await) {
                Ok(Some(resp)) => break resp,
                Ok(None) => tokio::time::sleep(TASK_POLL).await,
                Err(e) => return Err(Unfinished::Unknown(e)),
            }
        };
        let state = crate::first_prop(&resp, "state").flatten();
        match state.map(|s| s.text.trim()) {
            Some("done") => return Ok(()),
            Some("ready") if !refused.is_retryable() => {
                return Err(Unfinished::Failed(refused));
            }
            Some("ready") if started.elapsed() < TASK_FAILURE_BUDGET => {
                tokio::time::sleep(TASK_POLL).await;
            }
            Some("error") => return Err(Unfinished::Failed(refused)),
            _ => return Err(Unfinished::Unknown(refused)),
        }
    }
}

async fn wait_ready(inner: &Inner, lease: &MoRef, progress: &Progress) -> Result<LeaseInfo> {
    let spec = vim::filter_spec(
        &[PropSpec {
            kind: "HttpNfcLease",
            paths: &["state", "info", "error"],
        }],
        &[ObjSpec::One(lease)],
    );
    let started = Instant::now();
    let mut outage = Outage::default();
    loop {
        progress.check()?;
        let read = inner.retrieve(&spec, None, "import").await;
        let Some(resp) = outage.ride_out(read)? else {
            tokio::time::sleep(baud_core::tuning::TASK_POLL).await;
            continue;
        };
        match lease_state(&resp) {
            LeaseState::Ready(info) => return Ok(info),
            LeaseState::Failed(message) => {
                return Err(Error::InvalidState {
                    message,
                    ctx: ctx("import"),
                });
            }
            LeaseState::Waiting if started.elapsed() > VSPHERE_LEASE_READY => {
                return Err(Error::Server {
                    status: 504,
                    code: None,
                    message: "the server took too long to prepare the import".into(),
                    ctx: ctx("import"),
                });
            }
            LeaseState::Waiting => tokio::time::sleep(baud_core::tuning::TASK_POLL).await,
        }
    }
}

/// The SHA-256 fingerprint of the certificate of the host running `vm`, as vCenter knows it.
async fn host_fingerprint(inner: &Inner, vm: &MoRef) -> Option<String> {
    let spec = vim::filter_spec(
        &[PropSpec {
            kind: "VirtualMachine",
            paths: &["runtime.host"],
        }],
        &[ObjSpec::One(vm)],
    );
    let resp = inner.retrieve(&spec, None, "read host").await.ok()?;
    let host = crate::first_prop(&resp, "runtime.host")
        .flatten()
        .and_then(convert::moref)?;
    let spec = vim::filter_spec(
        &[PropSpec {
            kind: "HostSystem",
            paths: &["config.certificate"],
        }],
        &[ObjSpec::One(&host)],
    );
    let resp = inner.retrieve(&spec, None, "read host").await.ok()?;
    transfer::cert_fingerprint(crate::first_prop(&resp, "config.certificate").flatten()?)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use baud_net::testing::Resp;

    use super::*;
    use crate::session_tests::{soap, vcenter};
    use crate::xml::response;

    /// hostd takes OvfCreateImportSpecParams only in schema order: the size before the name,
    /// the property values after the networks and before the disks' provisioning.
    #[test]
    fn asks_for_a_size_and_property_values_in_schema_order() {
        let mo = |kind, value| MoRef::new(kind, value);
        let networks = [("VM Network".to_owned(), mo("Network", "network-1"))];
        let body = vim::create_import_spec(
            &mo("OvfManager", "OvfManager"),
            "<Envelope/>",
            &mo("ResourcePool", "pool-1"),
            &mo("Datastore", "ds-1"),
            &vim::ImportParams {
                entity_name: "web",
                host: None,
                networks: &networks,
                deployment_option: Some("large"),
                properties: &[("vami.hostname.web", "a&b"), ("workers", "8")],
            },
        );
        let at = |part: &str| {
            body.find(part)
                .unwrap_or_else(|| panic!("{part} in {body}"))
        };
        let order = [
            at("<deploymentOption>large</deploymentOption>"),
            at("<entityName>web</entityName>"),
            at("<networkMapping>"),
            at(
                "<propertyMapping><key>vami.hostname.web</key><value>a&amp;b</value></propertyMapping>",
            ),
            at("<propertyMapping><key>workers</key><value>8</value></propertyMapping>"),
            at("<diskProvisioning>"),
        ];
        assert!(order.is_sorted(), "{body}");
    }

    #[test]
    fn reads_the_import_spec_and_its_files() {
        let is = import_spec(&response(include_str!("../../fixtures/vc_import_spec.xml"))).unwrap();
        assert_eq!(is.spec.xsi_type(), Some("VirtualMachineImportSpec"));
        assert_eq!(
            is.files,
            [FileItem {
                device_id: "/baud-test-fixture/disk:0".into(),
                path: "baud-test-disk1.vmdk".into(),
                create: false
            }]
        );
        assert!(is.warnings.is_empty());
        // The distributed port group mapping reached the NIC's backing.
        assert!(
            crate::xml::to_xml(&is.spec).contains("<portgroupKey>dvportgroup-12</portgroupKey>")
        );
    }

    /// Shaped after the vim25 schema: `CreateImportSpec` reports problems in the result, not
    /// as a fault.
    #[test]
    fn import_spec_errors_and_warnings() {
        let xml = r#"<?xml version="1.0"?><soapenv:Envelope xmlns:soapenv="http://schemas.xmlsoap.org/soap/envelope/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><soapenv:Body><CreateImportSpecResponse xmlns="urn:vim25"><returnval>
<error><fault xsi:type="OvfUnsupportedDeviceBackingInfo"><lineNumber>40</lineNumber></fault><localizedMessage>Line 40: Unsupported hardware family 'virtualbox-2.2'.</localizedMessage></error>
<warning><fault xsi:type="OvfHostValueNotParsed"/><localizedMessage>The OVF package's checksum is not checked.</localizedMessage></warning>
</returnval></CreateImportSpecResponse></soapenv:Body></soapenv:Envelope>"#;
        match import_spec(&response(xml)) {
            Err(Error::Invalid { message, .. }) => assert!(
                message.contains("Unsupported hardware family 'virtualbox-2.2'"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        let ok = xml.replace(
            r#"<error><fault xsi:type="OvfUnsupportedDeviceBackingInfo"><lineNumber>40</lineNumber></fault><localizedMessage>Line 40: Unsupported hardware family 'virtualbox-2.2'.</localizedMessage></error>"#,
            r#"<importSpec xsi:type="VirtualMachineImportSpec"><configSpec><name>a</name></configSpec></importSpec>"#,
        );
        let is = import_spec(&response(&ok)).unwrap();
        assert_eq!(is.warnings, ["The OVF package's checksum is not checked."]);
    }

    /// Imports a package without files where the reply to `HttpNfcLeaseComplete` is `reply`
    /// and the lease then reads as `state` (`None`: it can't be read). Returns the calls that
    /// complete the import or undo it.
    async fn finish(
        reply: fn(usize) -> Resp,
        state: Option<&'static str>,
    ) -> (Result<MoRef>, Vec<String>) {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let vc = vcenter(move |method, req| {
            let mut seen = seen.lock().unwrap();
            let count = |m: &str| seen.iter().filter(|c| *c == m).count();
            let completes = count("HttpNfcLeaseComplete");
            match method {
                "CreateImportSpec" => Some(soap(
                    200,
                    r#"<CreateImportSpecResponse xmlns="urn:vim25"><returnval><importSpec xsi:type="VirtualMachineImportSpec"><configSpec><name>web</name></configSpec></importSpec></returnval></CreateImportSpecResponse>"#,
                )),
                "RetrievePropertiesEx" if req.body.contains("HttpNfcLease") => {
                    let ready = include_str!("../../fixtures/vc_lease_ready.xml");
                    Some(match state {
                        _ if completes == 0 => Resp::new(200, ready),
                        Some(now) => {
                            Resp::new(200, ready.replace(">ready</val>", &format!(">{now}</val>")))
                        }
                        None => soap(500, &fault("ManagedObjectNotFound")),
                    })
                }
                // The last progress report never matters.
                "HttpNfcLeaseProgress" => Some(soap(500, &fault("SystemError"))),
                "HttpNfcLeaseComplete" | "HttpNfcLeaseAbort" | "Destroy_Task" => {
                    seen.push(method.to_owned());
                    match method {
                        "HttpNfcLeaseComplete" => Some(reply(completes)),
                        "HttpNfcLeaseAbort" => None,
                        _ => Some(soap(500, &fault("ManagedObjectNotFound"))),
                    }
                }
                _ => None,
            }
        })
        .await;
        let mo = |kind, value| MoRef::new(kind, value);
        let place = Placement {
            pool: mo("ResourcePool", "pool-1"),
            folder: mo("Folder", "folder-1"),
            host: None,
            datastore: mo("Datastore", "ds-1"),
            network: None,
        };
        let pkg = Package {
            descriptor: "<Envelope/>".into(),
            files: Vec::new(),
        };
        let progress = Progress::ignore();
        let overrides = Overrides::default();
        let made = run(&vc.p.inner, "web", &pkg, &place, &overrides, &progress).await;
        let calls = calls.lock().unwrap().clone();
        (made, calls)
    }

    fn fault(kind: &str) -> String {
        format!(
            "<soapenv:Fault><faultcode>ServerFaultCode</faultcode><faultstring>no</faultstring>\
             <detail><{kind}Fault xmlns=\"urn:vim25\" xsi:type=\"{kind}\"/></detail></soapenv:Fault>"
        )
    }

    const COMPLETE: &str = "HttpNfcLeaseComplete";

    fn lost(_: usize) -> Resp {
        soap(200, "").cut_short()
    }

    fn refused(_: usize) -> Resp {
        soap(500, &fault("SystemError"))
    }

    /// When the reply to the last call of an import is lost, the lease says whether the import
    /// finished. If the lease is still waiting, the call is sent again.
    #[tokio::test]
    async fn an_import_whose_last_reply_is_lost_is_finished() {
        let vm = MoRef::new("VirtualMachine", "vm-76");
        let (made, calls) = finish(lost, Some("done")).await;
        assert_eq!(made.unwrap(), vm);
        assert_eq!(calls, [COMPLETE]);
        let (made, calls) = finish(
            |nth| match nth {
                0 => lost(nth),
                _ => soap(200, "<HttpNfcLeaseCompleteResponse xmlns=\"urn:vim25\"/>"),
            },
            Some("ready"),
        )
        .await;
        assert_eq!(made.unwrap(), vm);
        assert_eq!(calls, [COMPLETE, COMPLETE]);
    }

    /// When nothing says whether the import finished, the VM stays. When the server refused to
    /// finish it, the VM is removed.
    #[tokio::test]
    async fn an_import_is_undone_only_when_it_surely_failed() {
        let (made, calls) = finish(lost, None).await;
        let e = made.unwrap_err().user_message();
        assert!(e.contains("didn't confirm that the import finished"), "{e}");
        assert_eq!(calls, [COMPLETE]);
        let (made, calls) = finish(refused, Some("ready")).await;
        made.unwrap_err();
        assert_eq!(calls, [COMPLETE, "HttpNfcLeaseAbort", "Destroy_Task"]);
    }

    #[test]
    fn a_ready_lease_names_the_vm_and_device_urls() {
        match lease_state(&response(include_str!("../../fixtures/vc_lease_ready.xml"))) {
            LeaseState::Ready(info) => {
                assert_eq!(info.vm, Some(MoRef::new("VirtualMachine", "vm-76")));
                assert_eq!(info.urls.len(), 1);
                assert_eq!(info.urls[0].0, "/baud-test-fixture/disk:0");
                assert!(info.urls[0].1.expose_secret().starts_with("https://*/nfc/"));
                // The URLs hold the lease's ticket, so `Debug` must not show them.
                assert!(!format!("{info:?}").contains("/nfc/"));
            }
            _ => panic!("expected a ready lease"),
        }
        let failed = include_str!("../../fixtures/vc_lease_ready.xml").replace(
            ">ready</val>",
            ">error</val></propSet><propSet><name>error</name><val><fault/><localizedMessage>Disk upload timed out</localizedMessage></val>",
        );
        assert!(
            matches!(lease_state(&response(&failed)), LeaseState::Failed(m) if m == "Disk upload timed out")
        );
    }
}
