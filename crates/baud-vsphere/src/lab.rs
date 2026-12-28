//! Live checks against vCenter, ESXi or vcsim: `#[ignore]`d tests, built only with the `lab`
//! feature. Each logs in once with the `vsphere-smoke` example's variables, waits its turn,
//! and always logs out. A test that changes anything also waits for its own opt-in switch:
//!
//! ```sh
//! BAUD_VSPHERE_PROVISION=1 cargo test -p baud-vsphere --features lab -- --ignored lab::
//! ```
//!
//! What they make is named `baud-test-…`, and they delete only what they made.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_console::{ConsoleSession, ConsoleStatus, InputPolicy};
use baud_core::lab::{self, fail, on, progress, settle, sh, var, wait, write_iso, write_raw_disk};
use baud_core::vmrc::{self, Link};
use baud_core::{
    ConnectionId, ConsoleEndpoint, Error, NewVm, ObjectRef, Phase, Place, PowerOp, PowerState,
    Progress, Provider, Result, Trust, Upload, VmSource, VmSummary,
};
use futures::{FutureExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};

use crate::vim::{self, ObjSpec, PropSpec};
use crate::{VsphereConfig, VsphereProvider};

/// Logs in. The password comes only from `BAUD_VSPHERE_PASSWORD_FILE`; the certificate is
/// `BAUD_VSPHERE_FINGERPRINT`, else the one the server shows, pinned for the run.
async fn connect() -> Arc<VsphereProvider> {
    connect_to(server()).await
}

fn server() -> url::Url {
    var("BAUD_VSPHERE_URL")
        .expect("set BAUD_VSPHERE_URL")
        .parse()
        .expect("BAUD_VSPHERE_URL isn't a URL")
}

async fn connect_to(endpoint: url::Url) -> Arc<VsphereProvider> {
    let file = |name: &str| {
        let path = var(&format!("{name}_FILE"))?;
        let s = baud_core::read_secret_file(Path::new(&path));
        Some(s.unwrap_or_else(|e| panic!("can't read the file {name}_FILE names: {}", e.kind())))
    };
    let user = match file("BAUD_VSPHERE_USER") {
        Some(u) => u.expose_secret().trim().to_owned(),
        None => var("BAUD_VSPHERE_USER").expect("set BAUD_VSPHERE_USER_FILE or _USER"),
    };
    let password = file("BAUD_VSPHERE_PASSWORD").expect("set BAUD_VSPHERE_PASSWORD_FILE");
    let pinned = match var("BAUD_VSPHERE_FINGERPRINT") {
        Some(f) => f,
        None => baud_net::probe_fingerprint(&endpoint).await.expect("probe"),
    };
    let cfg = VsphereConfig {
        conn: ConnectionId::new(),
        endpoint,
        user,
        password,
        tls: baud_core::Trust::PinSha256(pinned),
    };
    crate::connect(cfg)
        .await
        .unwrap_or_else(|e| panic!("login failed: {}", e.user_message()))
}

/// Every VM and template whose name starts with `prefix`.
async fn vms(p: &VsphereProvider, prefix: &str) -> Result<Vec<VmSummary>> {
    let all = p.inner.all_vms().await?;
    Ok(all
        .into_iter()
        .filter(|v| v.name.starts_with(prefix))
        .collect())
}

/// Read-only conformance checks against a real host (summary completeness, actions, missing VM,
/// and recent task reads).
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn conformance() {
    use baud_core::{ObjectKind, conformance};

    lab::run(None, connect(), async |p| {
        let missing = ObjectRef::new(p.info().conn, ObjectKind::Vm, "vm-999999");
        conformance::read_only(p, &missing).await;
        for vm in p.list_vms(false).await? {
            if let Some(g) = p.guest() {
                let _ = g.status(&vm.r#ref).await?;
            }
            if let Some(m) = p.metrics() {
                let _ = m.current(&vm.r#ref).await?;
            }
            if let Some(n) = p.network() {
                let _ = n.nics(&vm.r#ref).await?;
            }
        }
        let day = std::time::Duration::from_secs(86_400);
        let recent = p.tasks().recent(std::time::SystemTime::now() - day).await?;
        if let Some(done) = recent.iter().find(|t| t.state.is_terminal()) {
            conformance::task_reads(p, &done.r#ref).await;
        }
        Ok(())
    })
    .await;
}

/// Ends the server session behind the client's back; the next list must log in again.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn relogin() {
    lab::run(None, connect(), async |p| {
        let before = vms(p, "").await?.len();
        p.inner.client.end_server_session().await?;
        let after = vms(p, "").await?.len();
        println!("listed {before} VMs, ended the session, listed {after} (logged in again)");
        assert_eq!(before, after);
        Ok(())
    })
    .await;
}

/// A relay to the server that can be cut: while `down`, it drops its connections and refuses
/// new ones.
async fn relay(down: tokio::sync::watch::Receiver<bool>) -> url::Url {
    let mut url = server();
    let host = url.host_str().unwrap().to_owned();
    let port = url.port_or_known_default().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut near, _)) = listener.accept().await {
            let (mut down, host) = (down.clone(), host.clone());
            tokio::spawn(async move {
                if *down.borrow() {
                    return;
                }
                let Ok(mut far) = tokio::net::TcpStream::connect((host, port)).await else {
                    return;
                };
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut near, &mut far) => {}
                    _ = down.wait_for(|down| *down) => {}
                }
            });
        }
    });
    url.set_host(Some("127.0.0.1")).unwrap();
    url.set_port(Some(own)).unwrap();
    url
}

/// The network goes away for 8 s just after the server takes a task (`BAUD_VSPHERE_OUTAGE=1`):
/// the wait goes on and ends with the task's own result. The scratch VM is deleted.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn outage() {
    const NAME: &str = "baud-test-outage";
    const DOWN: Duration = Duration::from_secs(8);
    let (cut, down) = tokio::sync::watch::channel(false);
    let connected = async { connect_to(relay(down).await).await };
    lab::run(Some("BAUD_VSPHERE_OUTAGE"), connected, async |p| {
        if vms(p, NAME).await?.iter().any(|v| v.name == NAME) {
            return Err(fail(format!("a VM named {NAME} exists; not touching it")));
        }
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let place = prov.options().await?.places.into_iter().next();
        let place = place.ok_or_else(|| fail("nowhere to create VMs"))?;
        let spec = NewVm {
            name: NAME.into(),
            place: place.r#ref,
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: Some("otherLinux64Guest".into()),
            firmware: None,
            nested_virtualization: false,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: false,
            group: None,
        };
        let vm = prov.create_vm(spec, Progress::ignore()).await?;
        let checks = AssertUnwindSafe(async {
            let inner = &p.inner;
            let on = vim::simple("PowerOnVM_Task", &crate::vm_moref(&vm)?);
            let reply = inner.client.call(&on, "power on").await?;
            cut.send_replace(true);
            let read = vms(p, NAME).await;
            println!(
                "a read during the outage: {:?}",
                read.as_ref().map(Vec::len)
            );
            assert!(read.is_err(), "the connection is cut");
            let start = Instant::now();
            let ((waited, took), ()) = tokio::join!(
                async {
                    let waited = crate::provision::wait_task(inner, &reply, "power on").await;
                    (waited, start.elapsed())
                },
                async {
                    tokio::time::sleep(DOWN).await;
                    cut.send_replace(false);
                }
            );
            println!("the wait: {:?} after {took:?}", waited.is_ok());
            waited?;
            assert!(took >= DOWN, "it ended while the network was down");
            let now = p.get_vm(&vm).await?.summary.power;
            assert_eq!(now, PowerState::On);
            Ok(())
        });
        let outcome = checks.catch_unwind().await;
        cut.send_replace(false);
        settle(outcome, remove(p, &vm).await)
    })
    .await;
}

/// What runs left on the host, as a listing: VMs named `baud-test-…` or `baud-audit-…`, ISOs of
/// those names on every datastore, and every unfinished upload (`baud-uploads/*.part`), which
/// `isos_at` never lists. Fails if there are any; changes nothing.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn leftovers() {
    lab::run(None, connect(), async |p| {
        let ours = |n: &str| n.starts_with("baud-test-") || n.starts_with("baud-audit-");
        let mut left = Vec::new();
        for prefix in ["baud-test-", "baud-audit-"] {
            left.extend(vms(p, prefix).await?.into_iter().map(|v| v.name));
        }
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        for place in prov.options().await?.places {
            let isos = prov.isos_at(&place.r#ref).await?;
            println!("{}: {} ISOs", place.name, isos.len());
            left.extend(isos.into_iter().map(|i| i.r#ref.id.to_string()));
            for store in place.stores.iter().filter(|s| s.isos) {
                let parts = p.partial_uploads(&store.r#ref).await?;
                println!("{}: unfinished uploads {parts:?}", store.name);
                left.extend(parts);
            }
        }
        left.retain(|n| ours(n.rsplit(['/', ' ']).next().unwrap_or(n)));
        println!("named baud-test-* or baud-audit-*: {left:?}");
        match left.is_empty() {
            true => Ok(()),
            false => Err(fail(format!("left behind: {left:?}"))),
        }
    })
    .await;
}

/// The ISO in each CD/DVD drive of the VMs named `BAUD_VSPHERE_CDROMS…` (`baud-test-…`), as the
/// host reads their devices: what a VM made from an uploaded ISO boots. Fails unless each holds
/// one; changes nothing.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn cdroms() {
    use crate::vim::{ObjSpec, PropSpec, filter_spec};
    lab::run(None, connect(), async |p| {
        let prefix = var("BAUD_VSPHERE_CDROMS").filter(|n| n.starts_with("baud-test-"));
        let prefix = prefix.ok_or_else(|| fail("set BAUD_VSPHERE_CDROMS=baud-test-…"))?;
        let found = vms(p, &prefix).await?;
        if found.is_empty() {
            return Err(fail(format!("no VM is named {prefix}…")));
        }
        for vm in found {
            let moref = crate::vm_moref(&vm.r#ref)?;
            let paths = ["config.hardware.device"];
            let props = PropSpec {
                kind: "VirtualMachine",
                paths: &paths,
            };
            let spec = filter_spec(&[props], &[ObjSpec::One(&moref)]);
            let resp = p.inner.retrieve(&spec, None, "lab").await?;
            let devices = crate::first_prop(&resp, paths[0]).flatten();
            let isos: Vec<_> = (devices.iter().flat_map(|d| &d.children))
                .filter(|d| d.xsi_type() == Some("VirtualCdrom"))
                .filter_map(|d| d.child("backing")?.text_of("fileName"))
                .collect();
            println!("{}: CD/DVD drives hold {isos:?}", vm.name);
            if isos.is_empty() {
                return Err(fail(format!("{} has no ISO in a drive", vm.name)));
            }
        }
        Ok(())
    })
    .await;
}

/// The notes (the annotation) on a scratch VM (blank, 1 GB disk, no network, never started):
/// they round-trip exactly, a change made meanwhile shows, and empty clears them
/// (`lab::notes`). The VM is deleted afterwards and checked gone from the list.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn notes() {
    lab::run(Some("BAUD_VSPHERE_NOTES"), connect(), async |p| {
        const NAME: &str = "baud-test-notes";
        if !vms(p, NAME).await?.is_empty() {
            return Err(fail(format!("a VM named {NAME} exists; not touching it")));
        }
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let o = prov.options().await?;
        let place = o.places.first().ok_or_else(|| fail("no place"))?;
        let spec = NewVm {
            name: NAME.into(),
            place: place.r#ref.clone(),
            storage: place.storages.first().map(|s| s.id.clone()),
            network: None,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: None,
            firmware: None,
            nested_virtualization: false,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: false,
            group: None,
        };
        let vm = prov.create_vm(spec, Progress::ignore()).await?;
        println!("created {NAME}");
        let outcome = AssertUnwindSafe(lab::notes(p, &vm)).catch_unwind().await;
        let cleanup = async {
            wait(p, prov.delete_vm(&vm, None).await?, "delete").await?;
            lab::gone(p, NAME).await
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// Powers `vm` off and deletes it, waiting out a task still running on it.
async fn remove(p: &VsphereProvider, vm: &ObjectRef) -> Result<()> {
    let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
    for _ in 0..12 {
        let attempt = async {
            if p.get_vm(vm).await?.summary.power != PowerState::Off {
                wait(p, p.power(vm, PowerOp::Off).await?, "power off").await?;
            }
            wait(p, prov.delete_vm(vm, None).await?, "delete").await
        };
        match attempt.await {
            Err(e)
                if e.to_string()
                    .contains("Another task is already in progress") =>
            {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            done => return done,
        }
    }
    Err(fail("the VM stayed busy for a minute"))
}

/// A `vmrc://` link as the ESXi Host Client makes it, with `BAUD_VSPHERE_VMRC=1`: a clone ticket
/// for a blank scratch VM (no network) powered on, in the Host Client's shape
/// (`vmrc://clone:<ticket>@<host>/?moid=<id>`, no port). It parses, its `tp-` SHA-1 is the one
/// the host presents, and it opens the VM's console up to a frame through the endpoint's port
/// (a tunnel's), pinned to that SHA-1; used again, it says the link works once. The VM is deleted
/// and a listing shows it gone. Nothing of the ticket or the link is printed.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn vmrc_link() {
    const NAME: &str = "baud-test-vmrc";
    lab::run(Some("BAUD_VSPHERE_VMRC"), connect(), async |p| {
        if !vms(p, NAME).await?.is_empty() {
            return Err(fail(format!("a VM named {NAME} exists; not touching it")));
        }
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let place = prov.options().await?.places.into_iter().next();
        let place = place.ok_or_else(|| fail("nowhere to create VMs"))?;
        let spec = NewVm {
            name: NAME.into(),
            place: place.r#ref,
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: None,
            firmware: None,
            nested_virtualization: false,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: true,
            group: None,
        };
        let vm = prov.create_vm(spec, Progress::ignore()).await?;
        println!("created {NAME}, powered on");
        let checks = AssertUnwindSafe(async {
            let api = &p.inner.endpoint;
            let take = crate::vim::simple("AcquireCloneTicket", &p.inner.sc.session_manager);
            let resp = p.inner.client.call(&take, "clone ticket").await?;
            let ticket = resp
                .text_of("returnval")
                .ok_or_else(|| fail("no clone ticket"))?;
            let at = api.host_str().unwrap_or_default();
            let link = format!("vmrc://clone:{ticket}@{at}/?moid={}", vm.id.as_str());
            let link = SecretString::from(link);
            let Ok(Link::Clone {
                host,
                port,
                ticket,
                sha1,
                moid,
            }) = vmrc::parse(link.expose_secret())
            else {
                return Err(fail("the link doesn't parse as a clone ticket"));
            };
            println!("  parsed: host {host}, port {port:?}, moid {moid}, tp- {sha1:?}");
            let probed = baud_net::probe_sha1(api).await?;
            println!("  the host presents {probed}");
            let sha1 = sha1.filter(|s| *s == probed);
            let sha1 = sha1.ok_or_else(|| fail("the ticket's tp- isn't the host's SHA-1"))?;
            let open = || {
                let pin = Trust::PinSha1(sha1.clone());
                crate::console_from_clone_ticket(&host, api.port(), &ticket, pin, &moid)
            };
            let (console, name) = open().await?;
            if name != NAME {
                return Err(fail("the console isn't the scratch VM's"));
            }
            println!("  console of {NAME}, trusting {:?}", console.tls());
            first_frame(console).await?;
            match open().await {
                Err(e) if e.user_message() == baud_core::vmrc::ONCE => {
                    println!("  the link again: it works once");
                }
                Err(_) => return Err(fail("the link again failed, but not as a used ticket")),
                Ok(_) => return Err(fail("the ticket worked twice")),
            }
            Ok(())
        });
        let outcome = checks.catch_unwind().await;
        let cleanup = async {
            remove(p, &vm).await?;
            lab::gone(p, NAME).await
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

const OVF_ENV: &str = "guestinfo.ovfEnv";

/// A .vmx value with its `|XX` (hex) escapes, which it uses for `"` and the like, undone.
fn vmx_unescape(v: &str) -> String {
    let mut out = String::new();
    let mut rest = v;
    while let Some(i) = rest.find('|') {
        out.push_str(&rest[..i]);
        let byte = rest
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        let (c, skip) = byte.map_or(('|', 1), |b| (char::from(b), 3));
        out.push(c);
        rest = &rest[i + skip..];
    }
    out + rest
}

/// Lab test (`BAUD_VSPHERE_APPLIANCE=1`): deploys the test appliance at its large size with
/// properties and nested virtualization, verifies readback (including `guestinfo.ovfEnv` on
/// standalone ESXi), and deletes it without printing passwords.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn appliance() {
    lab::run(Some("BAUD_VSPHERE_APPLIANCE"), connect(), async |p| {
        let name = format!("baud-test-{}-appliance", std::process::id());
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let place = prov.options().await?.places.into_iter().next();
        let place = place.ok_or_else(|| fail("nowhere to create VMs"))?;
        let network = place.networks.first().map(|n| n.id.clone());
        let dir = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = NewVm {
            name: name.clone(),
            place: place.r#ref,
            storage: None,
            network,
            cpus: None,
            memory_mib: None,
            guest_os: None,
            firmware: None,
            nested_virtualization: true,
            source: VmSource::Appliance {
                image: baud_image::probe(&lab::appliance_ova(&dir, true))?,
                store: None,
                size: Some("large".into()),
                properties: lab::appliance_values(),
            },
            power_on: false,
            group: None,
        };
        let vm = prov.create_vm(spec, progress("appliance", None)).await?;
        let moref = crate::vm_moref(&vm)?;
        let read = async |paths: &[&str]| {
            let kind = "VirtualMachine";
            let spec = vim::filter_spec(&[PropSpec { kind, paths }], &[ObjSpec::One(&moref)]);
            p.inner.retrieve(&spec, None, "read the VM").await
        };
        // ESXi hands guestinfo values back empty over the API, so the document comes from the
        // VM's .vmx file.
        let vmx = async || {
            let resp = read(&["config.files.vmPathName"]).await?;
            let path = crate::first_prop(&resp, "config.files.vmPathName").flatten();
            let path = path.map(|n| n.text.as_str()).unwrap_or_default();
            let at = path.strip_prefix('[').and_then(|s| s.split_once("] "));
            let (ds, file) = at.ok_or_else(|| fail("no .vmx path"))?;
            let mut url = p.inner.endpoint.clone();
            url.set_path("/folder");
            url.set_query(None);
            url.path_segments_mut().unwrap().extend(file.split('/'));
            // A standalone host's one datacenter.
            (url.query_pairs_mut())
                .append_pair("dcPath", "ha-datacenter")
                .append_pair("dsName", ds);
            let mut req = p.inner.client.http().get(url);
            if let Some(c) = p.inner.client.cookie() {
                req = req.header(reqwest::header::COOKIE, c.expose_secret());
            }
            let resp = req.send().await.map_err(|e| fail(e.to_string()))?;
            let resp = resp.error_for_status().map_err(|e| fail(e.to_string()))?;
            let text = resp.text().await.map_err(|e| fail(e.to_string()))?;
            let line = text
                .lines()
                .find_map(|l| l.strip_prefix("guestinfo.ovfEnv = \""));
            Ok::<_, Error>(line.map(|v| vmx_unescape(v.trim_end_matches('"'))))
        };
        let checks = AssertUnwindSafe(async {
            let hw = p.hardware().ok_or_else(|| fail("no hardware facet"))?;
            let c = hw.get(&vm).await?;
            let disks: Vec<u64> = c.disks.iter().map(|d| d.size_mib).collect();
            let got = (c.cpus, c.memory_mib, disks, c.nested_virtualization);
            println!("  cpus, memory MiB, disks MiB, nested: {got:?}");
            assert_eq!(
                got,
                (2, 512, vec![32, 64], Some(true)),
                "the large size, nested"
            );
            let resp = read(&["config.vAppConfig"]).await?;
            let vapp = crate::first_prop(&resp, "config.vAppConfig").flatten();
            let transport: Vec<&str> = (vapp.into_iter())
                .flat_map(|v| v.children("ovfEnvironmentTransport"))
                .map(|t| t.text.as_str())
                .collect();
            println!(
                "  vApp options: {}, transport {transport:?}",
                vapp.is_some()
            );
            for prop in vapp.into_iter().flat_map(|v| v.children("property")) {
                let field = |k| prop.text_of(k).unwrap_or("");
                let secret = field("type").starts_with("password");
                let value = if secret {
                    "(a password)"
                } else {
                    field("value")
                };
                let id = [field("classId"), field("id"), field("instanceId")];
                println!("    property {id:?} = {value:?}");
            }
            if p.inner.sc.about.is_vcenter() {
                return Ok(());
            }
            let Some(doc) = vmx().await? else {
                return Err(fail(format!("no {OVF_ENV} in the .vmx")));
            };
            // None of the lab's values needs escaping.
            let has =
                |(k, v): &(&str, &str)| doc.contains(&format!("oe:key=\"{k}\" oe:value=\"{v}\""));
            let all = lab::APPLIANCE_VALUES.iter().all(has);
            println!(
                "  {OVF_ENV} in the .vmx: {} bytes, every value set: {all}",
                doc.len()
            );
            if !all {
                return Err(fail("the OVF environment misses a value"));
            }
            Ok(())
        });
        let outcome = checks.catch_unwind().await;
        let cleanup = async {
            remove(p, &vm).await?;
            lab::gone(p, &name).await
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// The Activity list, with `BAUD_VSPHERE_TASKS=1`: a blank scratch VM (no network) powered on,
/// then a memory snapshot of it, each read while it runs and canceled if the server allows it,
/// with the change feed running (a standalone host lists only its recent tasks). Every task
/// listed is the session user's. The VM is deleted and a listing shows it gone.
/// `BAUD_VSPHERE_REMOVE=baud-test-tasks` first removes one a failed run left.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn tasks() {
    const NAME: &str = "baud-test-tasks";
    lab::run(Some("BAUD_VSPHERE_TASKS"), connect(), async |p| {
        let user = p.inner.user.clone();
        let mine = |u: &str| u.eq_ignore_ascii_case(&user);
        for v in vms(p, NAME).await?.iter().filter(|v| v.name == NAME) {
            if var("BAUD_VSPHERE_REMOVE").as_deref() != Some(NAME) {
                return Err(fail(format!("a VM named {NAME} exists; not touching it")));
            }
            remove(p, &v.r#ref).await?;
            println!("removed the {NAME} a failed run left");
        }
        let feed = tokio::spawn(p.changes().collect::<Vec<_>>());
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let place = prov.options().await?.places.into_iter().next();
        let place = place.ok_or_else(|| fail("nowhere to create VMs"))?;
        let spec = NewVm {
            name: NAME.into(),
            place: place.r#ref,
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(1024),
            guest_os: Some("otherLinux64Guest".into()),
            firmware: None,
            nested_virtualization: false,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: false,
            group: None,
        };
        let vm = prov.create_vm(spec, Progress::ignore()).await?;
        println!("created {NAME}");
        let checks = AssertUnwindSafe(async {
            let on = p.power(&vm, PowerOp::On).await?;
            lab::cancel_if_allowed(p, on, mine, "power on").await?;
            let snaps = p.snapshots().ok_or_else(|| fail("no snapshots facet"))?;
            let spec = baud_core::SnapshotSpec {
                name: NAME.into(),
                description: None,
                memory: true,
                quiesce: false,
            };
            let snap = snaps.create(&vm, spec).await?;
            let canceled = lab::cancel_if_allowed(p, snap, mine, "memory snapshot").await?;
            println!("  the snapshot canceled: {canceled}");
            Ok(())
        });
        let outcome = checks.catch_unwind().await;
        let cleanup = async {
            remove(p, &vm).await?;
            feed.abort();
            let left = vms(p, NAME).await?.len();
            println!("  VMs named {NAME} left: {left}");
            match left {
                0 => Ok(()),
                _ => Err(fail("the scratch VM is left")),
            }
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// Lab test (`BAUD_VSPHERE_GUEST=1`): verifies guest OS validation, nested ESXi creation with
/// hardware virtualization, and `Hardware::apply` while off vs running. Set
/// `BAUD_VSPHERE_REMOVE=baud-test-guest` to clean up an existing test VM first.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn guest_type() {
    const NAME: &str = "baud-test-guest";
    lab::run(Some("BAUD_VSPHERE_GUEST"), connect(), async |p| {
        for v in vms(p, NAME).await?.iter().filter(|v| v.name == NAME) {
            if var("BAUD_VSPHERE_REMOVE").as_deref() != Some(NAME) {
                return Err(fail(format!("a VM named {NAME} exists; not touching it")));
            }
            remove(p, &v.r#ref).await?;
            println!("removed the {NAME} a failed run left");
        }
        let prov = p.provisioning().ok_or_else(|| fail("no provisioning"))?;
        let place = prov.options().await?.places.into_iter().next();
        let place = place.ok_or_else(|| fail("nowhere to create VMs"))?;
        let spec = |guest: &str| NewVm {
            name: NAME.into(),
            place: place.r#ref.clone(),
            storage: None,
            network: None,
            cpus: Some(2),
            memory_mib: Some(1024),
            guest_os: Some(guest.into()),
            firmware: None,
            nested_virtualization: true,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: false,
            group: None,
        };
        match prov
            .create_vm(spec("madeUpGuest64"), Progress::ignore())
            .await
        {
            Err(e) => println!("an unknown type: {}", e.user_message()),
            Ok(vm) => {
                remove(p, &vm).await?;
                return Err(fail("the host took an unknown guest OS type"));
            }
        }
        assert!(
            vms(p, NAME).await?.is_empty(),
            "the refused create left a VM"
        );
        let vm = prov
            .create_vm(spec("vmkernel8Guest"), Progress::ignore())
            .await?;
        println!("created {NAME}");
        let checks = AssertUnwindSafe(async {
            let hw = p.hardware().ok_or_else(|| fail("no hardware facet"))?;
            let c = hw.get(&vm).await?;
            println!(
                "    made: {:?}, nested {:?}",
                c.guest_os, c.nested_virtualization
            );
            assert_eq!(c.guest_os.as_deref(), Some("vmkernel8Guest"));
            assert_eq!(c.nested_virtualization, Some(true));
            let esxi: Vec<_> = (c.limits.guest_os.iter())
                .filter(|g| g.id.starts_with("vmkernel"))
                .map(|g| format!("{} ({})", g.id, g.label))
                .collect();
            println!(
                "    the host lists {} types; ESXi: {esxi:?}",
                c.limits.guest_os.len()
            );
            let moref = crate::vm_moref(&vm)?;
            // ESXi's installer finds a disk only on paravirtual SCSI.
            let props = crate::vim::PropSpec {
                kind: "VirtualMachine",
                paths: &["config.hardware"],
            };
            let spec = crate::vim::filter_spec(&[props], &[crate::vim::ObjSpec::One(&moref)]);
            let resp = p.inner.retrieve(&spec, None, "lab").await?;
            let (objs, _) = crate::convert::retrieve_result(&resp);
            let hardware = (objs.first().into_iter().flat_map(|o| &o.props))
                .find_map(|(_, v)| *v)
                .ok_or_else(|| fail("no hardware"))?;
            let devices: Vec<_> = hardware.children("device").collect();
            let controllers: Vec<_> = (devices.iter())
                .filter(|d| d.xsi_type() == Some("VirtualDisk"))
                .filter_map(|d| {
                    let key = d.parse_of::<i32>("controllerKey");
                    let c = devices.iter().find(|c| c.parse_of::<i32>("key") == key)?;
                    c.xsi_type()
                })
                .collect();
            println!("    disk controllers: {controllers:?}");
            assert_eq!(controllers, ["ParaVirtualSCSIController"]);
            assert!(
                esxi.iter().any(|g| g.starts_with("vmkernel7Guest ")),
                "no ESXi 7"
            );
            let change = baud_core::HardwareChange {
                guest_os: Some("vmkernel7Guest".into()),
                nested_virtualization: Some(false),
                ..Default::default()
            };
            println!("    {:?}", c.describe(&change));
            wait(p, hw.apply(&vm, &change).await?, "ESXi 7, nested off").await?;
            let c = hw.get(&vm).await?;
            println!(
                "    now: {:?}, nested {:?}",
                c.guest_os, c.nested_virtualization
            );
            assert_eq!(c.guest_os.as_deref(), Some("vmkernel7Guest"));
            assert_eq!(c.nested_virtualization, Some(false));
            println!(
                "    list row guest OS: {:?}",
                p.get_vm(&vm).await?.summary.guest_os
            );

            wait(p, p.power(&vm, PowerOp::On).await?, "power on").await?;
            let back = baud_core::HardwareChange {
                guest_os: Some("vmkernel8Guest".into()),
                ..Default::default()
            };
            match hw.apply(&vm, &back).await {
                Err(e) => println!("baud while on: {}", e.user_message()),
                Ok(_) => return Err(fail("baud sent a guest OS change while on")),
            }
            Ok(())
        });
        let outcome = checks.catch_unwind().await;
        let cleanup = async {
            remove(p, &vm).await?;
            let left = vms(p, NAME).await?.len();
            println!("  VMs named {NAME} left: {left}");
            match left {
                0 => Ok(()),
                _ => Err(fail("the scratch VM is left")),
            }
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// An OVA whose disk is the raw image `raw` in `dir` as qcow2 (with `qemu-img`), declared as
/// one, so the import has to convert it first.
fn write_ova(dir: &Path, name: &str, raw: &str) -> PathBuf {
    let capacity = std::fs::metadata(dir.join(raw)).unwrap().len();
    let qcow2 = format!("{name}.qcow2");
    sh(Command::new("qemu-img")
        .args(["convert", "-q", "-f", "raw", "-O", "qcow2"])
        .arg(dir.join(raw))
        .arg(dir.join(&qcow2)));
    let descriptor = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
        vm_name: name,
        cpus: 1,
        memory_mib: 256,
        os_type: "otherLinux64Guest",
        firmware: baud_core::Firmware::Bios,
        disk_href: &qcow2,
        disk_file_bytes: std::fs::metadata(dir.join(&qcow2)).unwrap().len(),
        capacity_bytes: capacity,
        network: Some("appliance-net"),
    })
    .replace(
        baud_image::ovf::STREAM_OPTIMIZED_FORMAT,
        "http://www.gnome.org/~markmc/qcow-image-format.html",
    );
    let ovf = format!("{name}.ovf");
    std::fs::write(dir.join(&ovf), descriptor).unwrap();
    let ova = dir.join(format!("{name}.ova"));
    lab::ova(dir, &ova, &[&ovf, &qcow2]);
    ova
}

/// The `*.part` files of this run (named `tag…`) under `baud-uploads/` on `store`.
async fn partial(p: &VsphereProvider, store: &ObjectRef, tag: &str) -> Result<Vec<String>> {
    let all = p.partial_uploads(store).await?;
    Ok(all.into_iter().filter(|f| f.contains(tag)).collect())
}

/// Opens a view-only console on the running VM `vm` and waits up to 30 s for it to connect and
/// draw a frame.
async fn console_frame(p: &VsphereProvider, vm: &ObjectRef) -> Result<()> {
    let consoles = p.consoles().ok_or_else(|| fail("no consoles"))?;
    first_frame(consoles.open(vm).await?).await
}

/// Opens `endpoint` view-only and waits up to 30 s for it to connect and draw a frame.
async fn first_frame(endpoint: ConsoleEndpoint) -> Result<()> {
    let rt = tokio::runtime::Handle::current();
    let session = ConsoleSession::connect_on(&rt, endpoint, InputPolicy::ViewOnly);
    let deadline = Instant::now() + Duration::from_secs(30);
    while session.frames() == 0 && Instant::now() < deadline {
        // The server's words stay unprinted: they could echo a link's ticket.
        if let ConsoleStatus::Disconnected(_) = session.status() {
            return Err(fail("the console ended before a frame"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let status = session.status();
    session.close();
    match (&status, session.frames()) {
        (ConsoleStatus::Connected { width, height, .. }, n) if n > 0 => {
            println!("    console {width}x{height}, {n} frame(s)");
            Ok(())
        }
        _ => Err(fail("no console frame in time")),
    }
}

/// `Provisioning`, all named `baud-test-<pid>-…`: an ISO upload, listed by `isos_at` (and one
/// named `….ISO`, to see the search ignore case); a second upload under the same name and a
/// canceled one, both refused without leaving a `.part` file; a blank VM with that ISO
/// (`BAUD_VSPHERE_POWER=1` powers it on, without a network, and opens its console view-only
/// until a frame arrives); VMs from a disk image and from an OVA with a qcow2 disk (converted
/// on the way); and a canceled import that leaves no VM. `BAUD_VSPHERE_PLACE` and
/// `BAUD_VSPHERE_NETWORK` (`none` for no NIC) pick by name (default: the first),
/// `BAUD_VSPHERE_DISK` and `BAUD_VSPHERE_OVA` name images to import too. At the end it deletes
/// the VMs and ISOs it made and checks nothing of the run is left.
#[tokio::test]
#[ignore = "needs vCenter, ESXi or vcsim"]
async fn provisioning() {
    lab::run(Some("BAUD_VSPHERE_PROVISION"), connect(), async |p| {
        let prov = p
            .provisioning()
            .ok_or_else(|| fail("no provisioning (read-only host?)"))?;
        let o = prov.options().await?;
        let place = match var("BAUD_VSPHERE_PLACE") {
            Some(n) => o.places.iter().find(|p| p.name == n),
            None => o.places.first(),
        };
        let place: Place = place.ok_or_else(|| fail("no such place"))?.clone();
        let store = place
            .stores
            .first()
            .ok_or_else(|| fail("no datastore"))?
            .r#ref
            .clone();
        let network = match var("BAUD_VSPHERE_NETWORK").as_deref() {
            Some("none") => None,
            Some(n) => Some(
                place
                    .networks
                    .iter()
                    .find(|x| x.name == n)
                    .ok_or_else(|| fail("no such network"))?,
            ),
            None => place.networks.first(),
        };
        let network = network.map(|n| n.id.clone());
        println!(
            "using {} / {:?} / network {network:?}",
            place.name, store.id
        );
        // What this run names starts with `ours`; a pid alone also starts longer pids.
        let tag = format!("baud-test-{}", std::process::id());
        let ours = format!("{tag}-");
        let dir = std::env::temp_dir().join(&tag);
        std::fs::create_dir_all(&dir).unwrap();
        let spec = |name: &str, network: Option<String>, source| NewVm {
            name: format!("{ours}{name}"),
            place: place.r#ref.clone(),
            storage: place.storages.first().map(|s| s.id.clone()),
            network,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: None,
            firmware: None,
            nested_virtualization: false,
            source,
            power_on: false,
            group: None,
        };
        let (mut isos, mut made) = (Vec::new(), Vec::new());
        let mut steps = async || {
            let mut create = async |spec: NewVm, label: &str| {
                let vm = prov.create_vm(spec, progress(label, None)).await?;
                made.push(vm.clone());
                let s = p.get_vm(&vm).await?.summary;
                println!(
                    "    {} {} cpus {:?} mem {:?} MiB {:?}",
                    s.name,
                    s.power.label(),
                    s.cpus,
                    s.memory_mib,
                    s.guest_os
                );
                println!("    nics {:?}", p.network().unwrap().nics(&vm).await?.nics);
                Ok::<_, Error>(vm)
            };
            let iso_path = dir.join("install.iso");
            write_iso(&iso_path, 24 << 20);
            let up = Upload {
                image: baud_image::probe(&iso_path)?,
                store: store.clone(),
                name: format!("{ours}install.iso"),
            };
            let iso = prov.upload_iso(up.clone(), progress("iso", None)).await?;
            println!("uploaded {iso:?}");
            isos.push(iso.clone());
            match prov.upload_iso(up.clone(), Progress::ignore()).await {
                Err(e @ Error::InvalidState { .. }) => {
                    println!("same name again: {}", e.user_message())
                }
                other => return Err(fail(format!("a duplicate upload: {other:?}"))),
            }
            assert_eq!(
                partial(p, &store, &ours).await?,
                Vec::<String>::new(),
                "after the duplicate"
            );
            // The search ignores case, so an upper-case extension is listed too.
            let upper = Upload {
                name: format!("{ours}UPPER.ISO"),
                ..up.clone()
            };
            isos.push(prov.upload_iso(upper, Progress::ignore()).await?);
            let canceled = Upload {
                name: format!("{ours}canceled.iso"),
                ..up
            };
            let cancel_at = Some((Phase::Uploading, 4 << 20));
            let r = prov
                .upload_iso(canceled, progress("canceled", cancel_at))
                .await;
            if let Ok(i) = &r {
                isos.push(i.clone());
            }
            assert!(
                matches!(r, Err(Error::Canceled)),
                "the canceled upload: {r:?}"
            );
            assert_eq!(
                partial(p, &store, &ours).await?,
                Vec::<String>::new(),
                "after the cancel"
            );

            let started = Instant::now();
            let listed = prov.isos_at(&place.r#ref).await?;
            println!("isos_at: {} ISOs in {:?}", listed.len(), started.elapsed());
            let upper = listed.iter().find(|i| i.name == format!("{ours}UPPER.ISO"));
            assert!(
                upper.is_some(),
                "the upper-case .ISO isn't listed: {listed:?}"
            );
            let found = listed.iter().find(|i| i.r#ref == iso.r#ref);
            let found = found.ok_or_else(|| fail("the ISO isn't in the place's list"))?;
            assert_eq!((&found.name, found.size_bytes), (&iso.name, iso.size_bytes));
            let names: Vec<String> = listed.iter().map(|i| i.name.to_lowercase()).collect();
            assert!(names.is_sorted(), "not sorted by name: {names:?}");

            println!("blank VM with the listed ISO:");
            let blank = VmSource::Blank {
                disk_gib: 2,
                iso: Some(found.clone()),
            };
            // Powered on only without a network, so it reaches nothing.
            let power = on("BAUD_VSPHERE_POWER");
            let blank = NewVm {
                power_on: power,
                ..spec("blank", network.clone().filter(|_| !power), blank)
            };
            let blank = create(blank, "blank").await?;
            if power {
                println!("console of the powered-on VM, view only:");
                console_frame(p, &blank).await?;
            }

            println!("VM from a disk image:");
            let disk = var("BAUD_VSPHERE_DISK")
                .map(PathBuf::from)
                .unwrap_or_else(|| {
                    let raw = dir.join("disk.img");
                    write_raw_disk(&raw, 64 << 20, 8 << 20);
                    raw
                });
            let image = baud_image::probe(&disk)?;
            let source = VmSource::Disk {
                image: image.clone(),
                grow_to_gib: Some(1),
                store: None,
            };
            create(spec("disk", network.clone(), source), "disk").await?;

            println!("canceled import from a disk image:");
            let source = VmSource::Disk {
                image: image.clone(),
                grow_to_gib: None,
                store: None,
            };
            let canceled = spec("disk-canceled", None, source);
            let cancel_at = Some((Phase::Uploading, 1));
            match prov
                .create_vm(canceled, progress("canceled disk", cancel_at))
                .await
            {
                Err(Error::Canceled) => {}
                Ok(vm) => {
                    made.push(vm);
                    return Err(fail("the canceled import finished anyway"));
                }
                Err(e) => return Err(fail(format!("the canceled import: {e:?}"))),
            }
            let left = vms(p, &format!("{ours}disk-canceled")).await?;
            assert!(left.is_empty(), "the canceled import left {left:?}");

            println!("VM from an OVA with a qcow2 disk:");
            write_raw_disk(&dir.join("appliance.img"), 32 << 20, 2 << 20);
            let source = VmSource::Appliance {
                image: baud_image::probe(&write_ova(&dir, &format!("{ours}ova"), "appliance.img"))?,
                store: None,
                size: None,
                properties: Default::default(),
            };
            let ova = NewVm {
                cpus: Some(2),
                memory_mib: None,
                ..spec("ova", network.clone(), source)
            };
            create(ova, "ova").await?;

            if let Some(path) = var("BAUD_VSPHERE_OVA") {
                println!("VM from {path}:");
                let source = VmSource::Appliance {
                    image: baud_image::probe(Path::new(&path))?,
                    store: None,
                    size: None,
                    properties: Default::default(),
                };
                let ova = NewVm {
                    cpus: None,
                    memory_mib: None,
                    ..spec("ova2", network.clone(), source)
                };
                create(ova, "ova2").await?;
            }

            println!("VM whose disk can't be grown:");
            // More than the 62 TB a virtual disk can be.
            let source = VmSource::Disk {
                image,
                grow_to_gib: Some(100_000),
                store: None,
            };
            let refused = prov
                .create_vm(spec("ungrown", None, source), Progress::ignore())
                .await;
            let kept = vms(p, &format!("{ours}ungrown")).await?;
            made.extend(kept.iter().map(|v| v.r#ref.clone()));
            let e = refused.err().ok_or_else(|| fail("the disk grew"))?;
            println!("    {}", e.user_message());
            assert!(e.user_message().contains("its disk couldn't be grown"));
            assert_eq!(kept.len(), 1, "the VM stays");
            Ok(())
        };
        let outcome = AssertUnwindSafe(steps()).catch_unwind().await;

        println!("cleanup:");
        let cleanup = async {
            for vm in &made {
                let s = p.get_vm(vm).await?.summary;
                if s.power != PowerState::Off {
                    wait(p, p.power(vm, PowerOp::Off).await?, "power off").await?;
                }
                let what = format!("delete {}", s.name);
                wait(p, prov.delete_vm(vm, None).await?, &what).await?;
            }
            for iso in &isos {
                prov.delete_iso(iso).await?;
                println!("  deleted {}", iso.name);
            }
            let left = vms(p, &ours).await?;
            let listed = prov.isos_at(&place.r#ref).await?;
            let files: Vec<_> = listed
                .iter()
                .filter(|i| i.name.starts_with(&ours))
                .collect();
            let parts = partial(p, &store, &ours).await?;
            match left.is_empty() && files.is_empty() && parts.is_empty() {
                true => Ok(()),
                false => Err(fail(format!("left behind: {left:?} {files:?} {parts:?}"))),
            }
        };
        let cleanup = cleanup.await;
        let _ = std::fs::remove_dir_all(&dir);
        settle(outcome, cleanup)
    })
    .await;
}
