//! Live checks against a Cloud Director lab: `#[ignore]`d tests, built only with the `lab`
//! feature. Each logs in once with the `smoke` example's variables, waits its turn, and always
//! logs out. A test that changes anything also waits for its own opt-in environment switch:
//!
//! ```sh
//! BAUD_VCD_HARDWARE=1 cargo test -p baud-vcd --features lab -- --ignored lab::hardware
//! ```
//!
//! What they make is named `baud-test-…`, and they delete only that, after checking it still
//! has that name and is the user's.

use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use baud_console::{ConsoleSession, ConsoleStatus, InputPolicy};
use baud_core::lab::{self, fail, on, progress, settle, sh, var, wait, write_iso, write_raw_disk};
use baud_core::vmrc::{self, Link};
use baud_core::{
    Action, BootChange, CdDrive, ConnectionId, ConsoleEndpoint, Error, Firmware, HardwareChange,
    IpMode, IsoImage, Media, NewVm, NicChange, NicSpec, ObjectRef, Phase, PowerOp, PowerState,
    Progress, Provider, Provisioning, Result, SnapshotSpec, TaskHandle, Trust, Upload, VmSource,
};
use futures::{FutureExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;

use crate::{VcdConfig, VcdProvider};

/// Logs in. Credentials come only from the files the variables name.
async fn connect() -> Arc<VcdProvider> {
    let required = |name: &str| var(name).unwrap_or_else(|| panic!("set {name}"));
    let read = |name: &str| {
        baud_core::read_secret_file(Path::new(&required(name)))
            .unwrap_or_else(|e| panic!("can't read the file {name} names: {}", e.kind()))
    };
    let cfg = VcdConfig {
        conn: ConnectionId::new(),
        endpoint: required("BAUD_VCD_ENDPOINT")
            .parse()
            .expect("BAUD_VCD_ENDPOINT isn't a URL"),
        org: required("BAUD_VCD_ORG"),
        user: read("BAUD_VCD_USER_FILE").expose_secret().trim().to_owned(),
        password: read("BAUD_VCD_PASSWORD_FILE"),
        vdc: var("BAUD_VCD_VDC"),
        tls: var("BAUD_VCD_FINGERPRINT")
            .map_or(baud_core::Trust::WebPki, baud_core::Trust::PinSha256),
    };
    crate::connect(cfg)
        .await
        .unwrap_or_else(|e| panic!("login failed: {}", e.user_message()))
}

/// The VDC `BAUD_VCD_VDC` names, else the first one offered.
async fn place(p: &VcdProvider) -> Result<baud_core::Place> {
    let places = p.provisioning().unwrap().options().await?.places;
    let vdc = var("BAUD_VCD_VDC").unwrap_or_default();
    places
        .iter()
        .find(|pl| pl.r#ref.id.as_str().ends_with(&vdc))
        .cloned()
        .ok_or_else(|| fail("nowhere to create VMs"))
}

/// A blank VM named `name` in a vApp of its own (1 CPU, 512 MB, a 1 GB disk, an empty CD drive,
/// no network) for `body`, deleted afterwards whatever happened. Stops if a VM of that name
/// exists already.
async fn scratch(
    p: &VcdProvider,
    name: &str,
    firmware: Option<Firmware>,
    body: impl AsyncFnOnce(&ObjectRef) -> Result<()>,
) -> Result<()> {
    if p.list_vms(false).await?.iter().any(|v| v.name == name) {
        return Err(fail(format!("a VM named {name} exists; not touching it")));
    }
    let spec = NewVm {
        name: name.into(),
        place: place(p).await?.r#ref,
        storage: None,
        network: None,
        cpus: Some(1),
        memory_mib: Some(512),
        // "Other Linux" can't have EFI firmware at hardware version 21.
        guest_os: Some("ubuntu64Guest".into()),
        firmware,
        nested_virtualization: false,
        source: VmSource::Blank {
            disk_gib: 1,
            iso: None,
        },
        power_on: false,
        group: None,
    };
    let prov = p.provisioning().unwrap();
    let vm = prov.create_vm(spec, Progress::ignore()).await?;
    println!("created {name}");
    let outcome = AssertUnwindSafe(body(&vm)).catch_unwind().await;
    settle(outcome, remove(p, &vm, name).await)
}

/// Deletes the scratch VM (and its vApp) once it's off, if it still has `name` and is the
/// user's for sure, and checks it's gone.
async fn remove(p: &VcdProvider, vm: &ObjectRef, name: &str) -> Result<()> {
    let s = match p.get_vm(vm).await {
        Ok(d) => d.summary,
        Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => return Ok(()),
        Err(e) => return Err(e),
    };
    if s.name != name || s.owned_by_me != Some(true) {
        return Err(fail("refusing to delete: not this test's VM"));
    }
    // An eject waiting on the locked-door question blocks powering off.
    if p.answer_eject(vm).await? {
        println!("  answered a pending locked-door question");
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    if p.get_vm(vm).await?.summary.power != PowerState::Off {
        wait(p, p.power(vm, PowerOp::Off).await?, "power off").await?;
    }
    let prov = p.provisioning().unwrap();
    wait(
        p,
        prov.delete_vm(vm, None).await?,
        &format!("delete {name}"),
    )
    .await?;
    match p.get_vm(vm).await {
        Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => Ok(()),
        Ok(_) => Err(fail(format!("{name} is still there"))),
        Err(e) => Err(e),
    }
}

/// Ends the server session behind the client's back; the next list must log in again. Then
/// the same with the change feed running: after its first poll the session ends, and the next
/// poll must sign in again quietly (no `SessionLost`), which the second ending proves: it finds
/// a live token (the control: a dead one is refused).
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn relogin() {
    lab::run(None, connect(), async |p| {
        let before = p.list_vms(true).await?.len();
        p.inner.client.end_server_session().await?;
        let dead = p.inner.client.end_server_session().await?;
        assert!(!dead.is_success(), "a dead token ended a session: {dead}");
        let after = p.list_vms(true).await?.len();
        println!("listed {before} VMs, ended the session, listed {after} (logged in again)");

        let mut feed = p.changes();
        // The first poll is the baseline. Other users' changes aren't printed: the site is shared.
        let _ = tokio::time::timeout(Duration::from_secs(10), feed.next()).await;
        let ended = p.inner.client.end_server_session().await?;
        println!("ended the session under the feed ({ended})");
        // One poll interval and a margin: the feed polls once, and may report others' changes.
        let end =
            tokio::time::Instant::now() + baud_core::tuning::FEED_POLL + Duration::from_secs(10);
        while let Ok(Some(change)) = tokio::time::timeout_at(end, feed.next()).await {
            if matches!(change, baud_core::Change::SessionLost { .. }) {
                return Err(fail(
                    "the feed lost the session instead of signing in again",
                ));
            }
        }
        let now = p.inner.client.end_server_session().await?;
        println!("ended it again: {now}");
        assert!(
            now.is_success(),
            "the feed didn't sign in again: its token was still the dead one"
        );
        Ok(())
    })
    .await;
}

/// Boot options on an EFI scratch VM: off, then on (it has no OS and no network).
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn boot() {
    lab::run(Some("BAUD_VCD_BOOT"), connect(), async |p| {
        scratch(p, "baud-test-boot", Some(Firmware::Efi), async |vm| {
            let boot = p.boot().ok_or_else(|| fail("no boot facet"))?;
            let set = async |change: BootChange, what: &str| {
                wait(p, boot.apply(vm, &change).await?, what).await?;
                let c = boot.get(vm).await?;
                println!("    {c:?}");
                Ok::<_, Error>(c)
            };
            let c = boot.get(vm).await?;
            println!("new: {c:?}");
            assert_eq!(c.firmware, Some(Firmware::Efi), "create_vm didn't set EFI");
            let a = p.allowed_actions(vm).await?;
            println!(
                "edit boot {:?}, boot into setup {:?}",
                a.verdict(Action::EditBoot),
                a.verdict(Action::BootIntoSetup)
            );
            let change = BootChange {
                delay_ms: Some(3000),
                secure_boot: Some(true),
                ..Default::default()
            };
            let c = set(change, "off: delay 3 s and Secure Boot on").await?;
            assert_eq!((c.delay_ms, c.secure_boot), (Some(3000), Some(true)));
            let change = BootChange {
                secure_boot: Some(false),
                ..Default::default()
            };
            assert_eq!(
                set(change, "off: Secure Boot off").await?.secure_boot,
                Some(false)
            );
            let c = set(
                BootChange::enter_setup(),
                "off: enter setup on the next boot",
            )
            .await?;
            assert_eq!(c.enter_setup, Some(true));

            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            println!("just on: {:?}", boot.get(vm).await?);
            tokio::time::sleep(Duration::from_secs(8)).await;
            println!("on +8 s: {:?}", boot.get(vm).await?);
            let a = p.allowed_actions(vm).await?;
            println!(
                "while on: edit boot {:?}, console {:?}",
                a.verdict(Action::EditBoot),
                a.verdict(Action::OpenConsole)
            );
            let change = BootChange {
                delay_ms: Some(5000),
                ..Default::default()
            };
            assert_eq!(set(change, "on: delay 5 s").await?.delay_ms, Some(5000));
            set(
                BootChange::enter_setup(),
                "on: enter setup on the next boot",
            )
            .await?;
            let change = BootChange {
                secure_boot: Some(true),
                ..Default::default()
            };
            match boot.apply(vm, &change).await {
                Err(Error::InvalidState { message, .. }) => {
                    println!("on: Secure Boot refused before sending: {message}")
                }
                other => return Err(fail(format!("Secure Boot while on: {other:?}"))),
            }
            Ok(())
        })
        .await
    })
    .await;
}

/// CPUs, memory and disks through `Hardware::apply`, then video memory alone and with a CPU
/// change: most tenant roles lack the right, and then the CPUs must stay put too.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn hardware() {
    lab::run(Some("BAUD_VCD_HARDWARE"), connect(), async |p| {
        scratch(p, "baud-test-hardware", None, async |vm| {
            let hw = p.hardware().ok_or_else(|| fail("no hardware facet"))?;
            let set = async |change: HardwareChange, what: &str| {
                wait(p, hw.apply(vm, &change).await?, what).await?;
                let c = hw.get(vm).await?;
                println!("    {c:?}");
                Ok::<_, Error>(c)
            };
            let verdict = p.allowed_actions(vm).await?.verdict(Action::Reconfigure);
            println!("edit hardware {verdict:?}; before: {:?}", hw.get(vm).await?);
            let change = HardwareChange {
                cpus: Some(2),
                ..Default::default()
            };
            assert_eq!(set(change, "CPUs 1 → 2").await?.cpus, 2);
            let change = HardwareChange {
                memory_mib: Some(1024),
                ..Default::default()
            };
            let c = set(change, "memory 512 → 1024 MB").await?;
            assert_eq!(c.memory_mib, 1024);
            let disk = c.disks.first().ok_or_else(|| fail("no disk"))?.clone();
            let change = HardwareChange {
                grow_disks: vec![(disk.id.clone(), disk.size_mib * 2)],
                ..Default::default()
            };
            let c = set(change, "disk 1 grows ×2").await?;
            assert_eq!(c.disks.first().map(|d| d.size_mib), Some(disk.size_mib * 2));
            let change = HardwareChange {
                add_disk_mib: Some(1024),
                ..Default::default()
            };
            assert_eq!(set(change, "add a 1 GB disk").await?.disks.len(), 2);
            let shrink = HardwareChange {
                grow_disks: vec![(disk.id.clone(), disk.size_mib)],
                ..Default::default()
            };
            match hw.apply(vm, &shrink).await {
                Err(Error::InvalidState { message, .. }) => {
                    println!("shrinking refused before sending: {message}")
                }
                other => return Err(fail(format!("shrinking wasn't refused: {other:?}"))),
            }
            let s = p.get_vm(vm).await?.summary;
            println!("list row: cpus {:?}, memory {:?} MB", s.cpus, s.memory_mib);

            let video = HardwareChange {
                video_memory_mib: Some(16),
                ..Default::default()
            };
            let both = HardwareChange {
                cpus: Some(1),
                ..video.clone()
            };
            for (change, what) in [(video, "video memory 16 MB"), (both, "and CPUs 2 → 1")] {
                match hw.apply(vm, &change).await {
                    Ok(task) => wait(p, task, what).await?,
                    Err(e) => println!("{what}: refused: {}", e.user_message()),
                }
            }
            let c = hw.get(vm).await?;
            println!(
                "after: {} CPUs, video memory {:?}",
                c.cpus, c.video_memory_mib
            );
            if c.video_memory_mib != Some(16) {
                assert_eq!(c.cpus, 2, "a refused video change still changed the CPUs");
            }
            Ok(())
        })
        .await
    })
    .await;
}

/// Lab test (`BAUD_VCD_GUEST=1`): verifies VDC guest OS options, nested ESXi creation with
/// hardware virtualization, disk controller selection, and hardware edits while powered off.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn guest_type() {
    lab::run(Some("BAUD_VCD_GUEST"), connect(), async |p| {
        let name = "baud-test-guest";
        for taken in p.list_vms(false).await?.iter().map(|v| &v.name) {
            if [name, "baud-test-other"].contains(&taken.as_str()) {
                return Err(fail(format!("a VM named {taken} exists; not touching it")));
            }
        }
        let prov = p.provisioning().unwrap();
        let offered = prov.options().await?.guest_os;
        println!("New VM offers {} guest OS types", offered.len());
        assert!(
            offered.iter().any(|g| g.id == "vmkernel8Guest"),
            "no ESXi 8"
        );
        let place = place(p).await?.r#ref;
        let spec = |guest: &str| NewVm {
            name: name.into(),
            place: place.clone(),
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
        match make(prov, spec("madeUpGuest64"), "unknown type").await {
            Err(e) => println!("an unknown type: {}", e.user_message()),
            Ok(vm) => {
                remove(p, &vm, name).await?;
                return Err(fail("the site took an unknown guest OS type"));
            }
        }
        assert!(
            records(p, "vApp", name).await?.is_empty(),
            "the refused create left its vApp"
        );
        let vm = make(prov, spec("vmkernel8Guest"), "ESXi").await?;
        let body = async || {
            let hw = p.hardware().unwrap();
            let read = async || {
                let c = hw.get(&vm).await?;
                println!(
                    "    {} CPUs, {:?}, nested {:?}",
                    c.cpus, c.guest_os, c.nested_virtualization
                );
                Ok::<_, Error>(c)
            };
            let c = read().await?;
            assert_eq!(c.guest_os.as_deref(), Some("vmkernel8Guest"));
            assert_eq!(c.nested_virtualization, Some(true));
            // ESXi's installer finds a disk only on paravirtual SCSI ("5").
            assert_eq!(disks_as_the_site_says(p, &vm, "vmkernel8Guest").await?, "5");
            println!("    Edit hardware offers {} types", c.limits.guest_os.len());
            let listed = c.limits.guest_os.iter().any(|g| g.id == "vmkernel7Guest");
            assert!(listed, "the picker lacks ESXi 7");

            let refused = HardwareChange {
                guest_os: Some("madeUpGuest64".into()),
                nested_virtualization: Some(false),
                ..Default::default()
            };
            match hw.apply(&vm, &refused).await {
                Err(e) => println!("an unknown type with the switch off: {}", e.user_message()),
                Ok(_) => return Err(fail("the site took an unknown guest OS type")),
            }
            let c = read().await?;
            assert_eq!(c.guest_os.as_deref(), Some("vmkernel8Guest"));
            assert_eq!(
                c.nested_virtualization,
                Some(true),
                "a refused change switched"
            );

            let esxi7 = HardwareChange {
                guest_os: Some("vmkernel7Guest".into()),
                ..Default::default()
            };
            println!("    {:?}", c.describe(&esxi7));
            wait(p, hw.apply(&vm, &esxi7).await?, "ESXi 7").await?;
            let c = read().await?;
            assert_eq!(c.guest_os.as_deref(), Some("vmkernel7Guest"));
            assert_eq!(
                c.nested_virtualization,
                Some(true),
                "a reconfigure switched"
            );

            let off = HardwareChange {
                cpus: Some(1),
                nested_virtualization: Some(false),
                ..Default::default()
            };
            wait(p, hw.apply(&vm, &off).await?, "1 CPU, nested off").await?;
            let c = read().await?;
            assert_eq!((c.cpus, c.nested_virtualization), (1, Some(false)));
            Ok(())
        };
        let outcome = AssertUnwindSafe(body()).catch_unwind().await;
        settle(outcome, remove(p, &vm, name).await)?;

        let other = NewVm {
            name: "baud-test-other".into(),
            nested_virtualization: false,
            ..spec("otherGuest64")
        };
        let vm = make(prov, other, "Other (64-bit)").await?;
        let disks = disks_as_the_site_says(p, &vm, "otherGuest64").await;
        settle(Ok(disks.map(drop)), remove(p, &vm, "baud-test-other").await)
    })
    .await;
}

/// The adapter code of the VM's disks, after checking they all have the one the VM's VDC
/// gives `os` at the VM's hardware version, read straight from the site's reply.
async fn disks_as_the_site_says(p: &VcdProvider, vm: &ObjectRef, os: &str) -> Result<String> {
    use crate::provisioning::{hardware_version, list};
    let made = p.inner.vm_entity(vm, "get vm").await?;
    let adapters: Vec<String> = (list(&made, "/section").iter())
        .flat_map(|s| list(s, "/diskSection/diskSettings"))
        .map(|d| d["adapterType"]["value"].as_str().unwrap_or("?").to_owned())
        .collect();
    let rec = p.inner.record(vm).await?;
    let version = format!("vmx-{}", rec.hardware_version.unwrap_or(0));
    let hwv = hardware_version(&p.inner.client, rec.vdc.as_deref().unwrap_or("?"), &version);
    let hwv = hwv.await?;
    let families = list(&hwv, "/supportedOperatingSystems/operatingSystemFamilyInfo");
    let site = (families.iter())
        .flat_map(|f| list(f, "/operatingSystem"))
        .find(|o| o["internalName"] == os)
        .map(|o| o["defaultHardDiskAdapterType"]["value"].to_string());
    println!("    {os} at {version}: disks on {adapters:?}, the site's default {site:?}");
    let site = site.ok_or_else(|| fail(format!("{version} doesn't list {os}")))?;
    match !adapters.is_empty() && adapters.iter().all(|a| *a == site) {
        true => Ok(site),
        false => Err(fail(format!("{os}'s disks aren't on {site}: {adapters:?}"))),
    }
}

/// Small ISOs from the lab's catalogs; the first one found of each list is used.
const SMALL_ISOS: [&[&str]; 2] = [
    &[
        "alpine-virt-3.24.3-x86_64.iso",
        "alpine-standard-3.24.3-x86_64.iso",
        "xpud-0.9.2.iso",
    ],
    &["mikrotik-7.20.8.iso", "cd140201.iso"],
];

/// The notes (the description) on a scratch VM: they round-trip exactly, a change made
/// meanwhile shows, and empty clears them (`lab::notes`); then the VM is gone from the list.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn notes() {
    lab::run(Some("BAUD_VCD_NOTES"), connect(), async |p| {
        scratch(p, "baud-test-notes", None, async |vm| {
            lab::notes(p, vm).await
        })
        .await?;
        lab::gone(p, "baud-test-notes").await
    })
    .await;
}

/// A `vmrc://` link as Cloud Director's portal makes it, with `BAUD_VCD_VMRC=1`: a console
/// ticket for a blank scratch VM powered on, in the portal's shape (the host's port
/// percent-encoded, `thumbprint=` the console proxy's SHA-1, `path=` empty, `websocket=` encoded
/// only in part). It parses, and its console URL alone, pinned to that SHA-1, connects up to a
/// frame. Nothing of the ticket or the link is printed.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn vmrc_link() {
    lab::run(Some("BAUD_VCD_VMRC"), connect(), async |p| {
        scratch(p, "baud-test-vmrc", None, async |vm| {
            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            let path = format!("{}/screen/action/acquireMksTicket", p.inner.vm_path(vm)?);
            let t: crate::model::MksTicket =
                p.inner.client.post(&path, None, "console ticket").await?;
            let host = t.host.split(':').next().unwrap_or(&t.host);
            let proxy = format!("https://{host}/")
                .parse()
                .map_err(|_| fail("bad host"))?;
            let sha1 = baud_net::probe_sha1(&proxy).await?;
            println!("  the console proxy presents {sha1}");
            let enc = |s: &str| s.replace(':', "%3A").replace('/', "%2F");
            let link = format!(
                "vmrc://{host}%3A443/?thumbprint={}&path=&websocket=wss://{host}%3A443/{};{}",
                enc(&sha1),
                t.port,
                enc(t.ticket.expose_secret())
            );
            let link = SecretString::from(link);
            let Ok(Link::Websocket {
                url,
                host,
                port,
                sha1: named,
            }) = vmrc::parse(link.expose_secret())
            else {
                return Err(fail("the link doesn't parse as a console URL"));
            };
            println!("  parsed: host {host}, port {port:?}, thumbprint {named:?}");
            let sha1 = named.filter(|s| *s == sha1);
            let sha1 = sha1.ok_or_else(|| fail("the link's thumbprint isn't the proxy's"))?;
            let tls = Trust::PinSha1(sha1);
            first_frame(ConsoleEndpoint::VmwareMks { url, tls }).await
        })
        .await?;
        lab::gone(p, "baud-test-vmrc").await
    })
    .await;
}

/// Opens `endpoint` view-only and waits up to 30 s for it to connect and draw a frame.
async fn first_frame(endpoint: ConsoleEndpoint) -> Result<()> {
    let rt = tokio::runtime::Handle::current();
    let session = ConsoleSession::connect_on(&rt, endpoint, InputPolicy::ViewOnly);
    let deadline = Instant::now() + Duration::from_secs(30);
    while session.frames() == 0 && Instant::now() < deadline {
        if let ConsoleStatus::Disconnected(why) = session.status() {
            return Err(fail(format!("the console ended: {why:?}")));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (status, frames) = (session.status(), session.frames());
    session.close();
    match status {
        ConsoleStatus::Connected { width, height, .. } if frames > 0 => {
            println!("  console {width}x{height}, {frames} frame(s)");
            Ok(())
        }
        status => Err(fail(format!("no console frame in time: {status:?}"))),
    }
}

/// The VM's first drive, checked to hold `want`.
async fn drive(media: &dyn Media, vm: &ObjectRef, want: Option<&str>) -> Result<CdDrive> {
    let d = media.drives(vm).await?.into_iter().next();
    let d = d.ok_or_else(|| fail("the VM has no CD/DVD drive"))?;
    let got = d.inserted.as_ref().map(|m| m.name.as_str());
    println!("    drive {} holds {got:?}", d.id);
    if got != want {
        return Err(fail(format!(
            "expected {want:?} in the drive, found {got:?}"
        )));
    }
    Ok(d)
}

/// Insert, eject, swap through `Media`, with catalog ISOs only read. With
/// `BAUD_VCD_MEDIA_RUNNING=1` the VM then boots the ISO (whose kernel locks the drive's door)
/// and the eject must still leave an empty drive and no question pending.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn media() {
    lab::run(Some("BAUD_VCD_MEDIA"), connect(), async |p| {
        let media = p.media().ok_or_else(|| fail("no media facet"))?;
        let isos = p
            .provisioning()
            .unwrap()
            .isos_at(&place(p).await?.r#ref)
            .await?;
        let pick = |names: &[&str]| {
            let found = names
                .iter()
                .find_map(|n| isos.iter().find(|i| i.name == *n));
            found
                .cloned()
                .ok_or_else(|| fail(format!("none of {names:?} is listed")))
        };
        let (first, second) = (pick(SMALL_ISOS[0])?, pick(SMALL_ISOS[1])?);
        scratch(p, "baud-test-media", None, async |vm| {
            let a = p.allowed_actions(vm).await?;
            println!(
                "insert {:?}, eject {:?}",
                a.verdict(Action::InsertMedia),
                a.verdict(Action::EjectMedia)
            );
            let d = drive(media, vm, None).await?;
            wait(p, media.insert(vm, &d.id, &first).await?, "insert").await?;
            drive(media, vm, Some(&first.name)).await?;
            wait(p, media.eject(vm, &d.id).await?, "eject").await?;
            drive(media, vm, None).await?;
            match media.eject(vm, &d.id).await {
                Err(Error::InvalidState { message, .. }) => {
                    println!("second eject refused before sending: {message}")
                }
                other => return Err(fail(format!("ejecting an empty drive: {other:?}"))),
            }
            wait(p, media.insert(vm, &d.id, &second).await?, "insert").await?;
            drive(media, vm, Some(&second.name)).await?;
            wait(p, media.insert(vm, &d.id, &first).await?, "swap").await?;
            drive(media, vm, Some(&first.name)).await?;
            if !on("BAUD_VCD_MEDIA_RUNNING") {
                return Ok(());
            }
            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            println!("waiting 90 s for the guest to boot the ISO and lock the drive");
            tokio::time::sleep(Duration::from_secs(90)).await;
            let verdict = p.allowed_actions(vm).await?.verdict(Action::EjectMedia);
            println!("eject while on: {verdict:?}");
            wait(p, media.eject(vm, &d.id).await?, "eject while on").await?;
            if p.answer_eject(vm).await? {
                return Err(fail("the eject left the locked-door question pending"));
            }
            drive(media, vm, None).await.map(drop)
        })
        .await
    })
    .await;
}

fn nic(network: Option<&str>, connected: bool, ip: Option<&str>, primary: bool) -> NicSpec {
    NicSpec {
        network: network.map(Into::into),
        connected,
        ip_mode: match (network, ip) {
            (None, _) => IpMode::None,
            (Some(_), None) => IpMode::Dhcp,
            (Some(_), Some(_)) => IpMode::Manual,
        },
        ip: ip.map(Into::into),
        adapter: None,
        primary,
    }
}

/// A vApp network of its own, isolated, with an address range and DNS.
const ISOLATED: &str = r#"<NetworkConfigSection xmlns="http://www.vmware.com/vcloud/v1.5" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" ovf:required="false"><ovf:Info>networks</ovf:Info><NetworkConfig networkName="baud-test-isolated"><Description>isolated</Description><Configuration><IpScopes><IpScope><IsInherited>false</IsInherited><Gateway>192.168.77.1</Gateway><Netmask>255.255.255.0</Netmask><Dns1>192.168.77.2</Dns1><DnsSuffix>baud.test</DnsSuffix><IsEnabled>true</IsEnabled><IpRanges><IpRange><StartAddress>192.168.77.10</StartAddress><EndAddress>192.168.77.20</EndAddress></IpRange></IpRanges></IpScope></IpScopes><FenceMode>isolated</FenceMode><RetainNetInfoAcrossDeployments>false</RetainNetInfoAcrossDeployments></Configuration><IsDeployed>false</IsDeployed></NetworkConfig></NetworkConfigSection>"#;
/// What of [`ISOLATED`] the server must still show after a join.
const ISOLATED_PARTS: [&str; 6] = [
    "baud-test-isolated",
    "192.168.77.1<",
    "192.168.77.2<",
    "baud.test",
    "192.168.77.10<",
    "192.168.77.20<",
];

/// The adapter editor on a scratch VM: an unplugged adapter on the org network
/// `BAUD_VCD_NETWORK` (joined to the vApp first), edits refused or made while off, and, with
/// every adapter on no network so nothing reaches the lab, a hot add while on.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn network() {
    let Some(org_net) = &var("BAUD_VCD_NETWORK") else {
        println!("skipped: set BAUD_VCD_NETWORK=<org network>");
        return;
    };
    lab::run(None, connect(), async |p| {
        scratch(p, "baud-test-network", None, async |vm| {
            let net = p.network().ok_or_else(|| fail("no network facet"))?;
            let apply = async |change: NicChange, what: &str| {
                wait(p, net.apply(vm, &change).await?, what).await?;
                let c = net.nics(vm).await?;
                println!("    {:?}", c.nics);
                Ok::<_, Error>(c)
            };
            let refused = async |change: NicChange, what: &str| match net.apply(vm, &change).await {
                Err(Error::InvalidState { message, .. }) => {
                    println!("{what} refused before sending: {message}");
                    Ok(())
                }
                other => Err(fail(format!("{what} wasn't refused: {other:?}"))),
            };
            let verdict = p.allowed_actions(vm).await?.verdict(Action::Reconfigure);
            println!("edit {verdict:?}; rules {:?}", net.nics(vm).await?.rules);
            let offered = net.networks(vm).await?;
            println!(
                "{org_net} offered: {}",
                offered.iter().any(|c| c.name == *org_net)
            );

            // The vApp gets a network of its own with an address range first, written as XML;
            // baud reads and writes the section as JSON, so joining must keep all of it.
            let vapp = p.inner.vapp_path_for(vm).await?;
            let config = format!("{}/networkConfigSection/", vapp.trim_end_matches('/'));
            let task: crate::model::TaskJson = p
                .inner
                .client
                .put(
                    &config,
                    (
                        "application/vnd.vmware.vcloud.networkConfigSection+xml",
                        ISOLATED.into(),
                    ),
                    "lab",
                )
                .await?;
            p.inner.finish(&task).await?;
            let xml = async || -> Result<String> {
                let accept = format!("application/*+xml;version={}", crate::client::API_VERSION);
                let (_, body) = p.inner.client.get_bytes(&config, &accept, "lab").await?;
                Ok(String::from_utf8_lossy(&body).into_owned())
            };
            let alone = xml().await?;
            for part in ISOLATED_PARTS {
                assert!(alone.contains(part), "the setup didn't keep {part}");
            }

            let add = nic(Some(org_net), false, None, false);
            let c = apply(NicChange::Add(add), "add an unplugged adapter").await?;
            let joined = net.networks(vm).await?;
            assert!(joined.iter().any(|c| c.name == *org_net && c.attached));
            let both = xml().await?;
            println!("vApp networks after the join: {both}");
            for part in ISOLATED_PARTS {
                assert!(both.contains(part), "joining {org_net} dropped {part}");
            }
            assert!(
                both.contains(org_net.as_str()),
                "{org_net} isn't in the vApp"
            );
            let first = c.nics.first().ok_or_else(|| fail("no adapter"))?.id.clone();
            let model = NicSpec {
                adapter: Some("E1000E".into()),
                ..nic(Some(org_net), false, None, true)
            };
            let update = |spec| NicChange::Update {
                nic: first.clone(),
                spec,
            };
            refused(update(model), "a model change").await?;
            let manual = nic(Some(org_net), false, Some("192.168.1.250"), true);
            apply(update(manual), "manual address").await?;
            let bad = nic(Some(org_net), false, Some("192.168.1"), true);
            refused(update(bad), "a bad address").await?;
            let none = nic(None, false, None, true);
            apply(
                NicChange::Add(none),
                "add an adapter on no network, primary",
            )
            .await?;
            let c = apply(NicChange::Remove { nic: first }, "remove the first").await?;

            if c.nics.iter().any(|n| n.network.is_some()) {
                return Err(fail("an adapter is still on a network; not powering on"));
            }
            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            let hot = NicSpec {
                adapter: Some("VMXNET3".into()),
                ..nic(None, false, None, false)
            };
            let added =
                async { wait(p, net.apply(vm, &NicChange::Add(hot)).await?, "hot add").await };
            if let Err(e) = added.await {
                println!("hot add refused or failed: {}", e.user_message());
                return Ok(());
            }
            if let Some(last) = net.nics(vm).await?.nics.iter().find(|n| !n.primary) {
                let remove = NicChange::Remove {
                    nic: last.id.clone(),
                };
                match net.apply(vm, &remove).await {
                    Ok(h) => println!("hot remove allowed: {:?}", wait(p, h, "hot remove").await),
                    Err(e) => println!("hot remove refused: {}", e.user_message()),
                }
            }
            Ok(())
        })
        .await
    })
    .await;
}

/// Prints the snapshots and their verdicts.
async fn snapshots_now(p: &VcdProvider, vm: &ObjectRef, label: &str) -> Result<()> {
    let list = p.snapshots().unwrap().list(vm).await?;
    println!("{label}: {list:?}");
    let a = p.allowed_actions(vm).await?;
    println!(
        "    create {:?} | revert {:?} | delete {:?}",
        a.verdict(Action::SnapshotCreate),
        a.verdict(Action::SnapshotRevert),
        a.verdict(Action::SnapshotDelete)
    );
    Ok(())
}

/// Two snapshots while off, a revert and a delete; then on: a memory snapshot, a quiesced one
/// (no guest tools, so the server's answer is printed), a revert, and deleting them all.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn snapshots() {
    lab::run(Some("BAUD_VCD_SNAPSHOTS"), connect(), async |p| {
        scratch(p, "baud-test-snapshots", None, async |vm| {
            let snaps = p.snapshots().ok_or_else(|| fail("no snapshot facet"))?;
            let tried = async |r: Result<TaskHandle>, what: &str| {
                match r {
                    Ok(t) => {
                        let done = wait(p, t, what).await;
                        done.unwrap_or_else(|e| println!("  {what} failed: {}", e.user_message()))
                    }
                    Err(e) => println!("  {what} refused: {}", e.user_message()),
                }
                snapshots_now(p, vm, what).await
            };
            let spec = |name: &str, memory: bool, quiesce: bool| SnapshotSpec {
                name: name.into(),
                description: None,
                memory,
                quiesce,
            };
            println!("features: {:?}", snaps.features());
            snapshots_now(p, vm, "fresh").await?;
            let off_1 = snaps.create(vm, spec("off-1", false, false)).await?;
            wait(p, off_1, "snapshot off-1").await?;
            tried(snaps.create(vm, spec("off-2", false, false)).await, "off-2").await?;
            let list = snaps.list(vm).await?;
            if let Some(s) = list.iter().find(|s| s.name == "off-1") {
                tried(snaps.revert(&s.r#ref).await, "revert to off-1").await?;
            }
            let list = snaps.list(vm).await?;
            if let Some(s) = list.iter().find(|s| s.name == "off-2").or(list.first()) {
                tried(snaps.delete(&s.r#ref, false).await, "delete one").await?;
            }
            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            tried(
                snaps.create(vm, spec("on-mem", true, false)).await,
                "on-mem",
            )
            .await?;
            tried(
                snaps.create(vm, spec("on-q", false, true)).await,
                "on-quiesce",
            )
            .await?;
            let list = snaps.list(vm).await?;
            if let Some(s) = list.iter().find(|s| s.name == "on-mem") {
                tried(snaps.revert(&s.r#ref).await, "revert to on-mem").await?;
            }
            for s in snaps.list(vm).await? {
                tried(
                    snaps.delete(&s.r#ref, false).await,
                    &format!("delete {}", s.name),
                )
                .await?;
            }
            Ok(())
        })
        .await
    })
    .await;
}

/// The query records of `kind` named `pattern` (wildcards allowed).
async fn records(p: &VcdProvider, kind: &str, pattern: &str) -> Result<Vec<Value>> {
    let path = format!("api/query?type={kind}&format=records&pageSize=128&filter=name=={pattern}");
    let q: Value = p.inner.client.get(&path, "lab query").await?;
    Ok(q["record"].as_array().cloned().unwrap_or_default())
}

/// Deletes every vApp, template and media named `prefix…` that is the user's (`iso` through
/// `delete_iso`, once no VM holds it), the way a failed call removes what it made, then checks
/// by query that nothing of that name is left.
async fn clean_up(p: &VcdProvider, prefix: &str, iso: Option<&IsoImage>) -> Result<()> {
    let me = p.info().principal.name.clone();
    let pattern = format!("{prefix}*");
    for kind in ["vApp", "vAppTemplate", "media"] {
        if kind == "media"
            && let Some(iso) = iso
        {
            p.provisioning().unwrap().delete_iso(iso).await?;
            println!("  deleted ISO {} (delete_iso)", iso.name);
        }
        for rec in records(p, kind, &pattern).await? {
            let (Some(name), Some(href)) = (rec["name"].as_str(), rec["href"].as_str()) else {
                continue;
            };
            if !name.starts_with(prefix) || rec["ownerName"].as_str() != Some(me.as_str()) {
                println!("  not touching {kind} {name:?}");
            } else if rec["isDeployed"].as_bool() == Some(true) {
                return Err(fail(format!("{name} is deployed; it never should be")));
            } else {
                p.remove_leftover(href).await?;
                println!("  deleted {kind} {name}");
            }
        }
    }
    for kind in ["vApp", "vAppTemplate", "media"] {
        let left = records(p, kind, &pattern).await?.len();
        if left > 0 {
            return Err(fail(format!("{left} {kind} named {pattern} left")));
        }
    }
    Ok(())
}

/// Creates the VM and prints the notes the call ended with (what New VM shows after success).
async fn make(prov: &dyn Provisioning, spec: NewVm, label: &str) -> Result<ObjectRef> {
    let progress = progress(label, None);
    let vm = prov.create_vm(spec, progress.clone()).await?;
    for note in progress.take_notes() {
        println!("    note: {note}");
    }
    Ok(vm)
}

/// The new VM as the facets see it.
async fn created(p: &VcdProvider, vm: &ObjectRef) -> Result<baud_core::HardwareConfig> {
    let hw = p.hardware().unwrap().get(vm).await?;
    println!("    {hw:?}");
    println!("    drives {:?}", p.media().unwrap().drives(vm).await?);
    println!("    {:?}", p.boot().unwrap().get(vm).await?);
    println!("    nics {:?}", p.network().unwrap().nics(vm).await?.nics);
    Ok(hw)
}

/// The VM's property values as Cloud Director keeps them in its product sections, by
/// `class.key.instance`; a password's only as whether it's set.
async fn properties(p: &VcdProvider, vm: &ObjectRef) -> Result<Vec<(String, String)>> {
    let href = crate::convert::object_href(&p.inner.client.base, vm);
    let href = format!(
        "{}/productSections/",
        href.ok_or_else(|| fail("no VM href"))?
    );
    let accept = "application/*+xml;version=39.1";
    let (_, xml) = p
        .inner
        .client
        .get_bytes(&href, accept, "lab properties")
        .await?;
    let doc = baud_image::xml::parse(&String::from_utf8_lossy(&xml), 32).map_err(fail)?;
    let mut out = Vec::new();
    for section in doc.descendants().filter(|n| n.name == "ProductSection") {
        let at = |a| section.attr(a);
        for prop in section.children("Property") {
            let key = prop.attr("key").unwrap_or_default();
            let id = baud_core::property_id(at("class"), key, at("instance"));
            let set = prop.child("Value").and_then(|v| v.attr("value"));
            let value = set.or(prop.attr("value")).unwrap_or_default();
            let value = match prop.attr("password") {
                Some("true") => format!("(a password, set: {})", !value.is_empty()),
                _ => value.to_owned(),
            };
            out.push((id, value));
        }
    }
    println!("    properties {out:?}");
    Ok(out)
}

/// `Provisioning` with throwaway objects named `baud-test-<timestamp>…`, the steps
/// `BAUD_VCD_PROVISION` lists: `iso` (uploaded in 128 KiB ranges and listed), `cancel` (an
/// upload canceled after its first range leaves nothing), `blank` (EFI, with that ISO),
/// `space` (a blank VM named `<prefix> with space`: the name New VM promises against what the
/// site made), `disk` (a 64 MB raw disk grown to 1 GB), `disk-cancel`, `ova` (a stream-optimized
/// VMDK, sent unconverted), `ova-qcow2` (a qcow2 disk, converted on the way), `stuck` (an
/// upload that never got a byte, removed the way a failed call cleans up), `add-vm` (a
/// vApp of one blank VM that New VM offers to join, then a blank VM, with that ISO, one from a
/// disk image and one from an OVA added to it; deleting them one by one leaves the vApp until
/// its last VM) and `appliance` (the test appliance at its large size with
/// `lab::APPLIANCE_VALUES` and hardware virtualization exposed, read back).
/// Creates print the notes they ended with. Nothing is powered on.
/// `BAUD_VCD_PROVISION_NETWORK` names an org network for the VMs' adapters. At the end
/// everything of this run that is the user's goes.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn provisioning() {
    let Some(steps) = var("BAUD_VCD_PROVISION") else {
        println!("skipped: set BAUD_VCD_PROVISION=<steps>");
        return;
    };
    lab::run(None, connect(), async |p| {
        let prov = p.provisioning().unwrap();
        let o = prov.options().await?;
        println!("{} place(s)", o.places.len());
        let place = place(p).await?;
        let store = place
            .stores
            .first()
            .ok_or_else(|| fail("no catalog takes uploads"))?;
        let network = var("BAUD_VCD_PROVISION_NETWORK")
            .and_then(|n| place.networks.iter().find(|c| c.name == n))
            .map(|c| c.id.clone());
        let stamp = baud_core::rfc3339_utc(std::time::SystemTime::now());
        let prefix = format!("baud-test-{}", stamp.replace(['-', ':', 'T', 'Z'], ""));
        println!("run {prefix} at {}, upload to {}", place.name, store.name);
        let work = std::env::temp_dir().join(&prefix);
        std::fs::create_dir_all(&work).unwrap();
        let spec = |what: &str, source| NewVm {
            name: format!("{prefix}-{what}"),
            place: place.r#ref.clone(),
            storage: None,
            network: network.clone(),
            cpus: Some(1),
            memory_mib: Some(512),
            guest_os: Some("otherLinux64Guest".into()),
            firmware: None,
            nested_virtualization: false,
            source,
            power_on: false,
            group: None,
        };
        let upload = |name: String| {
            let path = work.join(&name);
            write_iso(&path, 384 << 10);
            Upload {
                image: baud_image::probe(&path).unwrap(),
                store: store.r#ref.clone(),
                name,
            }
        };
        // A one-disk OVA in `work/<name>`: a stream-optimized VMDK, as real OVAs carry, sent as
        // it is (baud can't convert hosted sparse ones: imago doesn't read them); or a qcow2
        // disk, converted on the way.
        let appliance = |name: &str, qcow2: bool| -> Result<VmSource> {
            let dir = work.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let raw = dir.join("disk.raw");
            write_raw_disk(&raw, 64 << 20, 0);
            let stream = baud_image::ovf::STREAM_OPTIMIZED_FORMAT;
            let (disk, to, format) = match qcow2 {
                false => ("tiny.vmdk", "vmdk -o subformat=streamOptimized", stream),
                true => (
                    "tiny.qcow2",
                    "qcow2",
                    "http://www.gnome.org/~markmc/qcow-image-format.html",
                ),
            };
            let mut convert = Command::new("qemu-img");
            convert.args(["convert", "-q", "-O"]).args(to.split(' '));
            sh(convert.arg(&raw).arg(dir.join(disk)));
            let ovf = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
                vm_name: "tiny",
                cpus: 1,
                memory_mib: 256,
                os_type: "otherLinux64Guest",
                firmware: Firmware::Bios,
                disk_href: disk,
                disk_file_bytes: std::fs::metadata(dir.join(disk)).unwrap().len(),
                capacity_bytes: 64 << 20,
                network: Some("VM Network"),
            });
            std::fs::write(dir.join("tiny.ovf"), ovf.replace(stream, format)).unwrap();
            let ova = work.join(format!("{name}.ova"));
            lab::ova(&dir, &ova, &["tiny.ovf", disk]);
            Ok(VmSource::Appliance {
                image: baud_image::probe(&ova)?,
                store: None,
                size: None,
                properties: Default::default(),
            })
        };
        let mut iso = None;
        let mut steps_run = async || {
            for step in steps.split(',') {
                println!("{step}:");
                match step {
                    "iso" => {
                        let up = upload(format!("{prefix}.iso"));
                        let i = prov.upload_iso(up, progress("iso", None)).await?;
                        iso = Some(i.clone());
                        let listed = prov.isos_at(&place.r#ref).await?;
                        assert!(listed.iter().any(|l| l.r#ref == i.r#ref), "not listed");
                    }
                    "cancel" => {
                        let up = upload(format!("{prefix}-cancel.iso"));
                        let cancel_at = Some((Phase::Uploading, 128 << 10));
                        let r = prov.upload_iso(up, progress("cancel", cancel_at)).await;
                        assert!(matches!(r, Err(Error::Canceled)), "{r:?}");
                        let left = records(p, "media", &format!("{prefix}-cancel*")).await?;
                        assert!(left.is_empty(), "the canceled upload left its media");
                    }
                    "blank" => {
                        let source = VmSource::Blank {
                            disk_gib: 1,
                            iso: iso.clone(),
                        };
                        let blank = NewVm {
                            guest_os: Some("ubuntu64Guest".into()),
                            firmware: Some(Firmware::Efi),
                            ..spec("blank", source)
                        };
                        let vm = make(prov, blank, "blank").await?;
                        created(p, &vm).await?;
                        // What New VM's delete dialog names: the vApp this VM would take along.
                        let group = p.allowed_actions(&vm).await?.deletes_group;
                        assert_eq!(group.as_deref(), Some(format!("{prefix}-blank").as_str()));
                        let fw = p.boot().unwrap().get(&vm).await?.firmware;
                        assert_eq!(fw, Some(Firmware::Efi));
                        let d = p.media().unwrap().drives(&vm).await?;
                        let held = d.first().and_then(|d| d.inserted.as_ref());
                        assert_eq!(held.map(|i| &i.name), iso.as_ref().map(|i| &i.name));
                    }
                    "space" => {
                        let source = VmSource::Blank {
                            disk_gib: 1,
                            iso: None,
                        };
                        let asked = format!("{prefix} with space");
                        let new = NewVm {
                            name: asked.clone(),
                            ..spec("space", source)
                        };
                        let rule = prov.options().await?.vm_name;
                        println!(
                            "    asked {asked:?}; New VM's rule: {:?}",
                            rule.map(|r| r(&asked))
                        );
                        let vm = make(prov, new, "space").await?;
                        let made = p.get_vm(&vm).await?.summary;
                        println!(
                            "    the VM: name {:?}, location {:?}",
                            made.name, made.location
                        );
                        for kind in ["vApp", "vm"] {
                            for rec in records(p, kind, &format!("{prefix}*")).await? {
                                println!("    {kind} record named {}", rec["name"]);
                            }
                        }
                        assert_eq!(made.name, asked, "the site named the VM differently");
                    }
                    "disk" | "disk-cancel" => {
                        let raw = work.join("disk.raw");
                        write_raw_disk(&raw, 64 << 20, 0);
                        let source = VmSource::Disk {
                            image: baud_image::probe(&raw)?,
                            grow_to_gib: Some(1),
                            store: None,
                        };
                        if step == "disk" {
                            let vm = make(prov, spec(step, source), step).await?;
                            let hw = created(p, &vm).await?;
                            assert!(hw.disks.first().is_some_and(|d| d.size_mib >= 1024));
                            continue;
                        }
                        let r = prov
                            .create_vm(
                                spec(step, source),
                                progress(step, Some((Phase::Uploading, 1))),
                            )
                            .await;
                        assert!(matches!(r, Err(Error::Canceled)), "{:?}", r.map(drop));
                        let pattern = format!("{prefix}-disk-cancel*");
                        for kind in ["vAppTemplate", "vApp"] {
                            let left = records(p, kind, &pattern).await?;
                            assert!(left.is_empty(), "the canceled create left a {kind}");
                        }
                    }
                    "ova" | "ova-qcow2" => {
                        // 2 vCPU over the package's 1; its 256 MB kept.
                        let ova = NewVm {
                            cpus: Some(2),
                            memory_mib: None,
                            ..spec(step, appliance(step, step == "ova-qcow2")?)
                        };
                        let vm = make(prov, ova, step).await?;
                        let hw = created(p, &vm).await?;
                        assert_eq!((hw.cpus, hw.memory_mib), (2, 256));
                    }
                    "stuck" => stuck(p, store, &format!("{prefix}-stuck.iso")).await?,
                    "add-vm" => {
                        // The vApp has no network: the first VM added on one joins it to the
                        // vApp, the second finds it there.
                        let blank = |iso| VmSource::Blank { disk_gib: 1, iso };
                        let alone = NewVm {
                            network: None,
                            ..spec("add", blank(None))
                        };
                        let first = make(prov, alone, "add").await?;
                        let vapp = format!("{prefix}-add");
                        let id = records(p, "vApp", &vapp)
                            .await?
                            .first()
                            .and_then(|r| crate::convert::vapp_urn_of(r["href"].as_str()?));
                        let id = id.ok_or_else(|| fail("the vApp isn't listed"))?;
                        let offered = self::place(p).await?.groups;
                        let offered = offered.iter().any(|g| g.id == id && g.name == vapp);
                        assert!(offered, "New VM doesn't offer {vapp}");
                        let join = |what: &str, source| NewVm {
                            group: Some(id.clone()),
                            ..spec(what, source)
                        };
                        let second = make(prov, join("add-blank", blank(iso.clone())), "add-blank");
                        let second = second.await?;
                        created(p, &second).await?;
                        let raw = work.join("add.raw");
                        write_raw_disk(&raw, 64 << 20, 0);
                        let disk = VmSource::Disk {
                            image: baud_image::probe(&raw)?,
                            grow_to_gib: None,
                            store: None,
                        };
                        let third = make(prov, join("add-disk", disk), "add-disk").await?;
                        created(p, &third).await?;
                        let ova = join("add-ova", appliance("add-ova", false)?);
                        let fourth = make(prov, ova, "add-ova").await?;
                        created(p, &fourth).await?;
                        let members = async || -> Result<Vec<String>> {
                            let vms = records(p, "vm", &format!("{vapp}*")).await?;
                            let mut names: Vec<String> = (vms.iter())
                                .filter(|r| r["containerName"].as_str() == Some(vapp.as_str()))
                                .filter_map(|r| r["name"].as_str().map(str::to_owned))
                                .collect();
                            names.sort();
                            println!("    the vApp holds {names:?}");
                            Ok(names)
                        };
                        let all = ["add", "add-blank", "add-disk", "add-ova"]
                            .map(|n| format!("{prefix}-{n}"));
                        assert_eq!(members().await?, all);
                        for (vm, left) in [(&second, 3), (&third, 2), (&fourth, 1), (&first, 0)] {
                            wait(p, prov.delete_vm(vm, None).await?, "delete").await?;
                            let vapps = records(p, "vApp", &vapp).await?.len();
                            assert_eq!(
                                (vapps, members().await?.len()),
                                (usize::from(left > 0), left)
                            );
                        }
                    }
                    "appliance" => {
                        let source = VmSource::Appliance {
                            image: baud_image::probe(&lab::appliance_ova(&work, false))?,
                            store: None,
                            size: Some("large".into()),
                            properties: lab::appliance_values(),
                        };
                        let new = NewVm {
                            cpus: None,
                            memory_mib: None,
                            nested_virtualization: true,
                            ..spec(step, source)
                        };
                        let vm = make(prov, new, step).await?;
                        let hw = created(p, &vm).await?;
                        let disks: Vec<u64> = hw.disks.iter().map(|d| d.size_mib).collect();
                        let got = (hw.cpus, hw.memory_mib, disks, hw.nested_virtualization);
                        assert_eq!(got, (2, 512, vec![32, 64], Some(true)));
                        let kept = properties(p, &vm).await?;
                        for (id, want) in lab::APPLIANCE_VALUES {
                            let got = kept.iter().find(|(k, _)| k == id).map(|(_, v)| v);
                            let ok = match id {
                                "root.password" => got.is_some_and(|v| v.ends_with("set: true)")),
                                _ => got.is_some_and(|v| v == want),
                            };
                            assert!(ok, "{id} isn't as set");
                        }
                    }
                    other => return Err(fail(format!("unknown step {other}"))),
                }
            }
            Ok(())
        };
        let outcome = AssertUnwindSafe(steps_run()).catch_unwind().await;
        println!("cleaning up {prefix}");
        let cleanup = clean_up(p, &prefix, iso.as_ref()).await;
        let _ = std::fs::remove_dir_all(&work);
        settle(outcome, cleanup)
    })
    .await;
}

/// Starts an ISO upload named `name` into `store` and sends nothing: its task waits for the
/// bytes. Returns the media's href.
async fn unfed_upload(
    p: &VcdProvider,
    store: &baud_core::ImageStore,
    name: &str,
) -> Result<String> {
    let uuid = store
        .r#ref
        .id
        .as_str()
        .rsplit(':')
        .next()
        .unwrap_or_default();
    let catalog: Value = p
        .inner
        .client
        .get(&format!("api/catalog/{uuid}"), "lab")
        .await?;
    let links = catalog["link"].as_array().into_iter().flatten();
    let upload = links
        .filter_map(|l| l["href"].as_str())
        .find(|h| h.ends_with("/action/upload"));
    let upload = upload.ok_or_else(|| fail("no upload link"))?;
    let body = format!(
        r#"<Media xmlns="http://www.vmware.com/vcloud/v1.5" name="{name}" size="4096" imageType="iso"><Description>stuck</Description></Media>"#
    );
    let media = Some(("application/vnd.vmware.vcloud.media+xml", body));
    let item: Value = p.inner.client.post(upload, media, "lab").await?;
    let href = item.pointer("/entity/href").and_then(Value::as_str);
    let href = href.ok_or_else(|| fail("no entity"))?;
    println!("  {name} made, nothing sent");
    Ok(href.to_owned())
}

/// An upload that never got a byte: VCD keeps waiting even with its task canceled and refuses
/// to delete it, so cleanup finishes it with zeros first.
async fn stuck(p: &VcdProvider, store: &baud_core::ImageStore, name: &str) -> Result<()> {
    let href = &unfed_upload(p, store, name).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let plain = p.inner.client.delete::<Value>(href, "lab").await;
    println!(
        "  a plain delete: {:?}",
        plain.map(drop).map_err(|e| e.user_message())
    );
    p.remove_leftover(href).await?;
    let left = records(p, "media", name).await?.len();
    println!("  removed by cleanup; left: {left}");
    assert_eq!(left, 0);
    Ok(())
}

/// The Activity list, with `BAUD_VCD_TASKS=1`: an ISO upload that is never fed, so its task
/// waits, listed as the user's and cancellable, and its cancel accepted (the server keeps such a
/// task waiting anyway); then a scratch VM's power-on and a memory snapshot, each read while it
/// runs and canceled if the server allows it. Every task listed is the user's. The upload and
/// the VM are removed, and a query shows neither left.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn tasks() {
    const ISO: &str = "baud-test-tasks.iso";
    lab::run(Some("BAUD_VCD_TASKS"), connect(), async |p| {
        let me = p.info().principal.name.clone();
        let mine = |u: &str| u == me;
        let place = place(p).await?;
        let store = place.stores.first();
        let store = store.ok_or_else(|| fail("no catalog takes uploads"))?;
        if !records(p, "media", ISO).await?.is_empty() {
            return Err(fail(format!("a media named {ISO} exists; not touching it")));
        }
        let href = unfed_upload(p, store, ISO).await?;
        let checks = AssertUnwindSafe(async {
            let listed = lab::own_tasks(p, mine).await?;
            let waiting = |t: &&baud_core::TaskInfo| {
                t.target_name.as_deref() == Some(ISO) && !t.state.is_terminal()
            };
            let upload = listed.iter().find(waiting);
            let upload = upload.ok_or_else(|| fail("the upload's task isn't listed"))?;
            assert!(upload.cancellable, "{upload:?}");
            p.tasks().cancel(&upload.r#ref).await?;
            println!("  the upload's cancel was accepted");
            scratch(p, "baud-test-tasks", None, async |vm| {
                let on = p.power(vm, PowerOp::On).await?;
                if lab::cancel_if_allowed(p, on, mine, "power on").await? {
                    return Ok(());
                }
                let snaps = p.snapshots().ok_or_else(|| fail("no snapshots facet"))?;
                let spec = SnapshotSpec {
                    name: "baud-test-tasks".into(),
                    description: None,
                    memory: true,
                    quiesce: false,
                };
                let snap = snaps.create(vm, spec).await?;
                let canceled = lab::cancel_if_allowed(p, snap, mine, "memory snapshot").await?;
                println!("  the snapshot canceled: {canceled}");
                Ok(())
            })
            .await
        });
        let outcome = checks.catch_unwind().await;
        let cleanup = async {
            p.remove_leftover(&href).await?;
            let left = records(p, "media", ISO).await?.len();
            let vms = p.list_vms(false).await?;
            let vms = vms.iter().filter(|v| v.name == "baud-test-tasks").count();
            println!("  left: {left} media, {vms} VMs named baud-test-tasks");
            match left + vms {
                0 => Ok(()),
                _ => Err(fail("something of this test is left")),
            }
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// Read-only unless asked to clean up: `BAUD_VCD_SWEEP=baud-test-<14 digits>` names an
/// earlier provisioning run, `BAUD_VCD_REMOVE=baud-test-<test>` a scratch VM a killed test left
/// (maybe running, as `media` leaves it). Then fails if the user has any vApp, template or
/// media named `baud-test-…` or `baud-audit-…`.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn leftovers() {
    lab::run(None, connect(), async |p| {
        if let Some(prefix) = var("BAUD_VCD_SWEEP") {
            let stamp = prefix.strip_prefix("baud-test-").unwrap_or_default();
            if stamp.len() != 14 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
                return Err(fail("BAUD_VCD_SWEEP names one run: baud-test-<14 digits>"));
            }
            clean_up(p, &prefix, None).await?;
        }
        if let Some(name) = var("BAUD_VCD_REMOVE") {
            let test = name.strip_prefix("baud-test-").unwrap_or_default();
            if test.is_empty() || !test.bytes().all(|b| b.is_ascii_lowercase()) {
                return Err(fail("BAUD_VCD_REMOVE names a scratch VM: baud-test-<test>"));
            }
            // The vApp a killed `groups` run left, its VMs with it.
            if name == "baud-test-vapp" {
                let me = p.info().principal.name.clone();
                for r in records(p, "vApp", "baud-test-vapp*").await? {
                    let urn = r["href"].as_str().and_then(crate::convert::vapp_urn_of);
                    if let Some(urn) = urn
                        && r["ownerName"].as_str() == Some(me.as_str())
                    {
                        let kind = baud_core::ObjectKind::VmGroup;
                        drop_vapp(p, &ObjectRef::new(p.info().conn, kind, urn), &name).await?;
                        println!("removed the vApp {}", r["name"]);
                    }
                }
            }
            for vm in p.list_vms(true).await?.iter().filter(|v| v.name == name) {
                remove(p, &vm.r#ref, &name).await?;
                println!("removed {name}");
            }
        }
        let me = p.info().principal.name.clone();
        let mut mine = Vec::new();
        for kind in ["vApp", "vAppTemplate", "media"] {
            for pattern in ["baud-test-*", "baud-audit-*"] {
                for r in records(p, kind, pattern).await? {
                    if r["ownerName"].as_str() == Some(me.as_str()) {
                        // The status shows an unfinished upload (UNRESOLVED media).
                        mine.push(format!("{kind} {} ({})", r["name"], r["status"]));
                    }
                }
            }
        }
        println!("yours named baud-test-*/baud-audit-*: {mine:?}");
        match mine.is_empty() {
            true => Ok(()),
            false => Err(fail(format!("left behind: {mine:?}"))),
        }
    })
    .await;
}

/// The vApp controls, with `BAUD_VCD_GROUPS=1`: a vApp of two blank VMs (`baud-test-vapp-a`
/// made as New VM makes one, `-b` added to it as New VM adds one) through every control of the
/// `Groups` facet, each read back with `get`, and the controls its state rules out refused
/// before anything is sent; then deleted through it, and gone from the listing. While it runs,
/// a third VM joins it (on the org network `BAUD_VCD_NETWORK` names, if any) and is deleted
/// alone, and a fourth is canceled once added, which removes only that VM. Power off runs once
/// with one VM on and the other suspended. New VM's vApp choices are only counted, since
/// others' are among them. The owner change gives the vApp to the user themselves: never to
/// anyone else.
#[tokio::test]
#[ignore = "needs a Cloud Director lab"]
async fn groups() {
    const PREFIX: &str = "baud-test-vapp";
    lab::run(Some("BAUD_VCD_GROUPS"), connect(), async |p| {
        let named = format!("{PREFIX}*");
        if !records(p, "vApp", &named).await?.is_empty() {
            return Err(fail(format!(
                "a vApp named {named} exists; not touching it"
            )));
        }
        let spec = blank_vm(format!("{PREFIX}-a"), place(p).await?.r#ref, None);
        let vm = p
            .provisioning()
            .unwrap()
            .create_vm(spec, Progress::ignore())
            .await?;
        let record = p.inner.record_of(&vm).await.ok();
        let container = record.and_then(|r| r.container);
        let Some(urn) = container.as_deref().and_then(crate::convert::vapp_urn_of) else {
            remove(p, &vm, &format!("{PREFIX}-a")).await?;
            return Err(fail("the new VM has no vApp"));
        };
        let group = ObjectRef::new(p.info().conn, baud_core::ObjectKind::VmGroup, urn);
        println!("created {PREFIX}-a in its own vApp");
        let outcome = AssertUnwindSafe(vapp_controls(p, &group, PREFIX))
            .catch_unwind()
            .await;
        let cleanup = async {
            drop_vapp(p, &group, PREFIX).await?;
            let (vapps, vms) = (
                records(p, "vApp", &named).await?,
                records(p, "vm", &named).await?,
            );
            println!(
                "listing: {} vApps and {} VMs named {named}",
                vapps.len(),
                vms.len()
            );
            match vapps.len() + vms.len() {
                0 => Ok(()),
                _ => Err(fail("something of this test is left")),
            }
        };
        settle(outcome, cleanup.await)
    })
    .await;
}

/// A blank VM named `name` (1 CPU, 512 MB, a 1 GB disk, no network) at `place`, in the vApp
/// `group` when given.
fn blank_vm(name: String, place: ObjectRef, group: Option<String>) -> NewVm {
    NewVm {
        name,
        place,
        storage: None,
        network: None,
        cpus: Some(1),
        memory_mib: Some(512),
        guest_os: Some("ubuntu64Guest".into()),
        firmware: None,
        nested_virtualization: false,
        source: VmSource::Blank {
            disk_gib: 1,
            iso: None,
        },
        power_on: false,
        group,
    }
}

/// The verdicts of `d` that matter here, as one line.
fn verdicts_line(d: &baud_core::GroupDetail) -> String {
    let actions = [
        ("on", Action::Power(PowerOp::On)),
        ("off", Action::Power(PowerOp::Off)),
        ("shutdown", Action::Power(PowerOp::Shutdown)),
        ("reboot", Action::Power(PowerOp::Reboot)),
        ("reset", Action::Power(PowerOp::Reset)),
        ("suspend", Action::Power(PowerOp::Suspend)),
        ("discard", Action::DiscardSuspended),
        ("rename", Action::Rename),
        ("lease", Action::EditLease),
        ("owner", Action::ChangeOwner),
        ("addvm", Action::AddVm),
        ("snap+", Action::SnapshotCreate),
        ("revert", Action::SnapshotRevert),
        ("snap-", Action::SnapshotDelete),
        ("delete", Action::Delete),
    ];
    let one = |(name, a): (&str, Action)| match d.actions.verdict(a) {
        baud_core::Verdict::Allowed => name.to_owned(),
        baud_core::Verdict::Denied(r) => format!("!{name}({})", r.message()),
        baud_core::Verdict::Unknown => format!("?{name}"),
    };
    actions.map(one).join(" ")
}

async fn vapp_controls(p: &VcdProvider, group: &ObjectRef, prefix: &str) -> Result<()> {
    use baud_core::{GroupChange as C, LeaseRenewal, Verdict};
    let g = p.groups().unwrap();
    // The vApp's lease, as the app reads it: through the Leases facet.
    let leases = async || p.leases().unwrap().get(group).await;
    let show = async |what: &str| {
        let d = g.get(group).await?;
        let lease = leases().await?;
        println!(
            "{what}: {:?} {} VMs, snapshot {:?}, runtime {:?} storage {:?} ends {}\n  {}",
            d.name,
            d.machines.len(),
            d.snapshot.as_ref().map(|s| &s.name),
            lease.runtime_lease,
            lease.storage_lease,
            if lease.runtime_expires_at.is_some() {
                "set"
            } else {
                "none"
            },
            verdicts_line(&d)
        );
        Ok::<_, Error>(d)
    };
    let run = async |change: C| wait(p, g.apply(group, &change, None).await?, change.label()).await;
    let refused = async |change: C| match g.apply(group, &change, None).await {
        Err(e) => {
            println!("  {} refused: {}", change.label(), e.user_message());
            Ok(())
        }
        Ok(_) => Err(fail(format!("{} wasn't refused", change.label()))),
    };

    // A second VM, added as New VM adds one.
    let vapp = crate::convert::vapp_path(group.id.as_str()).unwrap();
    let (prov, place) = (p.provisioning().unwrap(), place(p).await?);
    let urn = group.id.as_str().to_owned();
    let join = |name: &str| {
        blank_vm(
            format!("{prefix}-{name}"),
            place.r#ref.clone(),
            Some(urn.clone()),
        )
    };
    prov.create_vm(join("b"), progress("add -b", None)).await?;
    let d = show("two VMs").await?;
    // New VM's choices: the user's own first, others' naming their owner. Only counted.
    let offered = &place.groups;
    let others = |c: &baud_core::Choice| {
        c.detail
            .as_deref()
            .is_some_and(|d| d.starts_with("Owned by "))
    };
    let own = offered.iter().take_while(|c| !others(c)).count();
    let named = offered[own..].iter().all(others);
    println!(
        "New VM offers {} vApps here: {own} the user's first, then {} others' naming their owner: {named}",
        offered.len(),
        offered.len() - own,
    );
    let ours = offered[..own].iter().find(|c| c.id == urn);
    if !named || ours.is_none_or(|c| c.detail.as_deref() != Some("1 VM")) {
        return Err(fail("New VM's vApp choices aren't as expected"));
    }
    let me = &p.info().principal.name;
    if d.machines.len() != 2
        || !d
            .owner
            .as_ref()
            .is_some_and(|o| o.name.eq_ignore_ascii_case(me))
    {
        return Err(fail("expected two VMs of the user's own"));
    }
    let original = leases().await?;

    // Owner: to the user themselves.
    let users = g.users(group).await?;
    let raw: Value = (p.inner.client)
        .get(
            "api/query?type=user&format=records&sortAsc=name&pageSize=128",
            "lab users",
        )
        .await?;
    let enabled = |v: Value| {
        raw["record"]
            .as_array()
            .map_or(0, |r| r.iter().filter(|u| u["isEnabled"] == v).count())
    };
    println!(
        "users: {} listed of {} (first page isEnabled: {} true, {} false, {} null)",
        users.len(),
        raw["total"],
        enabled(Value::Bool(true)),
        enabled(Value::Bool(false)),
        enabled(Value::Null)
    );
    let mine = users.iter().find(|u| u.name.eq_ignore_ascii_case(me));
    let mine = mine.ok_or_else(|| fail("the user isn't among the org's users"))?;
    let owner = g.apply(group, &C::Owner(mine.id.clone()), None).await?;
    println!("  owner change: {:?}", owner.info.state);
    let limits = g.lease_limits(group).await?;
    println!(
        "lease limits: runtime {:?} storage {:?}",
        limits.runtime, limits.storage
    );

    // Rename and description.
    let description = "line one\nZeile «ünï» ✓ & <b>";
    let name = format!("{prefix}-vapp");
    run(C::Edit {
        name: name.clone(),
        description: description.into(),
    })
    .await?;
    let d = show("renamed").await?;
    if d.name != name || d.description.as_deref() != Some(description) {
        return Err(fail("the name or description didn't stick"));
    }
    refused(C::Edit {
        name: name.clone(),
        description: "x".repeat(257),
    })
    .await?;

    // Leases.
    let day = Duration::from_secs(86_400);
    let lengths = |runtime, storage| {
        C::Leases(LeaseRenewal {
            runtime_lease: runtime,
            storage_lease: storage,
        })
    };
    run(lengths(None, None)).await?;
    run(lengths(Some(day * 7), Some(day * 30))).await?;
    show("lengths 7 d / 30 d").await?;
    let l = leases().await?;
    if (l.runtime_lease, l.storage_lease) != (Some(day * 7), Some(day * 30)) {
        return Err(fail("the lengths didn't stick"));
    }
    if let Some(max) = limits.runtime {
        refused(lengths(Some(max + day), None)).await?;
    }
    let back = lengths(
        original.runtime_lease,
        Some(original.storage_lease.unwrap_or_default()),
    );
    run(back).await?;
    show("lengths back").await?;

    // The vApp's snapshot.
    let spec = baud_core::SnapshotSpec {
        name: "lab-snap".into(),
        description: None,
        memory: false,
        quiesce: false,
    };
    run(C::TakeSnapshot(spec.clone())).await?;
    let d = show("snapshot taken").await?;
    if d.snapshot.is_none() || d.actions.allows(Action::SnapshotCreate) {
        return Err(fail("the snapshot didn't show, or Take is still offered"));
    }
    refused(C::TakeSnapshot(spec)).await?;
    let snapshot = d.snapshot.expect("just checked").r#ref;
    run(C::RevertSnapshot(snapshot.clone())).await?;
    run(C::RemoveSnapshot(snapshot)).await?;
    show("snapshot removed").await?;

    // Power.
    let on = g.apply(group, &C::Power(PowerOp::On), None).await?;
    let raw: Value = p.inner.client.get(&vapp, "lab vapp").await?;
    let running = crate::provisioning::list(&raw, "/tasks/task").len();
    println!(
        "  while powering on: {running} tasks on the vApp, {} links",
        crate::provisioning::list(&raw, "/link").len()
    );
    let d = show("powering on").await?;
    // Another control while that task runs is refused, not sent; harmless if it has ended.
    let same = C::Edit {
        name: d.name.clone(),
        description: d.description.clone().unwrap_or_default(),
    };
    match g.apply(group, &same, None).await {
        Err(e) => println!(
            "  {} while busy refused: {}",
            same.label(),
            e.user_message()
        ),
        Ok(t) => wait(p, t, "the power-on had ended; Rename").await?,
    }
    wait(p, on, "Power on").await?;
    show("on").await?;

    // Add VM while the vApp runs: it stays on, its lease as it was.
    let network = var("BAUD_VCD_NETWORK")
        .and_then(|n| place.networks.iter().find(|c| c.name == n))
        .map(|c| c.id.clone());
    let lease = async || {
        let l = leases().await?;
        Ok::<_, Error>(((l.runtime_lease, l.storage_lease), l.runtime_expires_at))
    };
    let before = lease().await?;
    // Whether the vApp is still deployed with `-a` and `-b` on.
    let running = async || -> Result<bool> {
        let raw: Value = p.inner.client.get(&vapp, "lab vapp").await?;
        let kids = crate::provisioning::list(&raw, "/children/vm");
        let on = |n: &str| {
            let name = format!("{prefix}-{n}");
            kids.iter()
                .any(|v| v["name"] == name.as_str() && v["status"] == 4)
        };
        Ok(raw["deployed"] == true && on("a") && on("b"))
    };
    let c = NewVm {
        network: network.clone(),
        ..join("c")
    };
    let c = prov.create_vm(c, progress("add -c", None)).await?;
    let raw: Value = p.inner.client.get(&p.inner.vm_path(&c)?, "lab vm").await?;
    println!(
        "  -c added while on: status {}, deployed {}, nics {:?}",
        raw["status"],
        raw["deployed"],
        p.network()
            .unwrap()
            .nics(&c)
            .await?
            .nics
            .iter()
            .map(|n| &n.network)
            .collect::<Vec<_>>()
    );
    let three = show("three VMs").await?;
    let after = lease().await?;
    println!(
        "  lease lengths kept: {}, runtime end kept: {}",
        after.0 == before.0,
        after.1 == before.1
    );
    if three.machines.len() != 3 || !running().await? || after.0 != before.0 {
        return Err(fail("adding -c changed the vApp"));
    }
    // A create canceled once its VM is in removes that VM alone.
    let cancel = progress("add -d", Some((Phase::Creating, 100)));
    let r = prov.create_vm(join("d"), cancel).await;
    if !matches!(r, Err(Error::Canceled)) {
        return Err(fail(format!("the canceled add ended {:?}", r.map(drop))));
    }
    let left = records(p, "vm", &format!("{prefix}-d")).await?.len();
    let d = show("after the canceled add").await?;
    if left > 0 || d.machines.len() != 3 || !running().await? {
        return Err(fail("the canceled add left its VM or changed the vApp"));
    }
    // Deleting one VM of a grown vApp deletes only that VM.
    wait(p, prov.delete_vm(&c, None).await?, "delete -c").await?;
    let d = show("-c deleted").await?;
    if d.machines.len() != 2 {
        return Err(fail("deleting -c took more than -c"));
    }
    refused(C::Delete).await?;
    for op in [PowerOp::Shutdown, PowerOp::Reboot] {
        match d.actions.verdict(Action::Power(op)) {
            Verdict::Allowed => run(C::Power(op)).await?,
            _ => refused(C::Power(op)).await?,
        }
    }
    // Where Tools let Shut down run, it may have left the vApp off.
    if !show("after shut down and reboot")
        .await?
        .actions
        .allows(Action::Power(PowerOp::Reset))
    {
        run(C::Power(PowerOp::On)).await?;
    }
    run(C::Power(PowerOp::Reset)).await?;
    run(C::Power(PowerOp::Suspend)).await?;
    show("suspended").await?;
    refused(C::Power(PowerOp::Off)).await?;
    run(C::DiscardSuspended).await?;
    show("discarded").await?;
    run(C::Power(PowerOp::On)).await?;
    // One VM on, the other suspended: Power off stops the first and the runtime lease, and
    // leaves the second suspended.
    let (a, b) = (&d.machines[0], &d.machines[1]);
    wait(p, p.power(b, PowerOp::Suspend).await?, "suspend -b").await?;
    show("one on, one suspended").await?;
    run(C::Power(PowerOp::Off)).await?;
    show("powered off").await?;
    let (a, b) = (p.get_vm(a).await?.summary, p.get_vm(b).await?.summary);
    println!("  {}: {:?}, {}: {:?}", a.name, a.power, b.name, b.power);
    if leases().await?.runtime_expires_at.is_some()
        || (a.power, b.power) != (PowerState::Off, PowerState::Suspended)
    {
        return Err(fail(
            "the runtime lease still runs, or a VM isn't as it should be",
        ));
    }
    Ok(())
}

/// Deletes the test's vApp through the facet, if it's still the user's and named `prefix…`:
/// out of suspended or powered off first, as its verdicts ask.
async fn drop_vapp(p: &VcdProvider, group: &ObjectRef, prefix: &str) -> Result<()> {
    use baud_core::GroupChange as C;
    let g = p.groups().unwrap();
    for _ in 0..4 {
        let d = match g.get(group).await {
            Ok(d) => d,
            Err(Error::NotFound { .. } | Error::NotFoundOrForbidden { .. }) => return Ok(()),
            Err(e) => return Err(e),
        };
        let me = &p.info().principal.name;
        if !d.name.starts_with(prefix)
            || !d
                .owner
                .as_ref()
                .is_some_and(|o| o.name.eq_ignore_ascii_case(me))
        {
            return Err(fail("refusing to delete: not this test's vApp"));
        }
        let change = [C::Delete, C::DiscardSuspended, C::Power(PowerOp::Off)]
            .into_iter()
            .find(|c| d.actions.allows(c.action()))
            .ok_or_else(|| fail("the vApp can't be deleted now"))?;
        wait(p, g.apply(group, &change, None).await?, change.label()).await?;
    }
    Err(fail("the vApp is still there"))
}
