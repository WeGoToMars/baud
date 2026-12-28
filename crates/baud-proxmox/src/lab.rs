//! Live checks against a Proxmox VE lab: `#[ignore]`d tests, built only with the `lab` feature.
//! Each logs in once with an API token from the `pve-smoke` example's credentials file, waits
//! its turn, and always logs out. A test that changes anything also waits for its own
//! opt-in environment switch:
//!
//! ```sh
//! BAUD_PVE_DELETE=1 cargo test -p baud-proxmox --features lab -- --ignored lab::delete
//! ```
//!
//! What they make is named `baud-test-…`, and they delete only that, after checking it still
//! has that name.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, OnceLock};

use baud_core::lab::{self, fail, on, progress, settle, sh, var, wait, write_iso, write_raw_disk};
use baud_core::{
    Action, BootChange, ConnectionId, Error, Firmware, HardwareChange, NewVm, ObjectKind,
    ObjectRef, Phase, PowerOp, PowerState, Progress, Provider, Result, Upload, VmSource,
};
use futures::FutureExt;
use reqwest::Method;
use secrecy::SecretString;
use serde_json::Value;

use crate::{ProxmoxAuth, ProxmoxConfig, ProxmoxProvider};

/// Logs in with the token (or, with `BAUD_PVE_AUTH=password`, the `PVE_BAUD_USER` account) in
/// the `KEY=VALUE` file `BAUD_PVE_ENV` names (required). `BAUD_PVE_URL` overrides its
/// `PVE_URL`; the certificate is `BAUD_PVE_FINGERPRINT`, else the one the node shows, pinned for
/// the run.
async fn connect() -> Arc<ProxmoxProvider> {
    let path = PathBuf::from(
        var("BAUD_PVE_ENV").expect("set BAUD_PVE_ENV to the Proxmox credentials file"),
    );
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("can't read the credentials file: {}", e.kind()));
    let file: HashMap<&str, &str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim(), v.trim().trim_matches(['"', '\''])))
        .collect();
    let get = |k: &str| match file.get(k) {
        Some(v) => v.to_string(),
        None => panic!("{k} is missing from the credentials file"),
    };
    let endpoint: url::Url = var("BAUD_PVE_URL")
        .unwrap_or_else(|| get("PVE_URL"))
        .parse()
        .expect("PVE_URL isn't a URL");
    let fingerprint = match var("BAUD_PVE_FINGERPRINT") {
        Some(f) => f,
        None => baud_net::probe_fingerprint(&endpoint).await.expect("probe"),
    };
    let cfg = ProxmoxConfig {
        conn: ConnectionId::new(),
        endpoint,
        auth: match var("BAUD_PVE_AUTH").as_deref() {
            Some("password") => {
                let userid = get("PVE_BAUD_USER");
                let (user, realm) = userid.rsplit_once('@').expect("PVE_BAUD_USER: user@realm");
                ProxmoxAuth::Password {
                    user: user.into(),
                    realm: realm.into(),
                    password: SecretString::from(get("PVE_BAUD_PASSWORD")),
                }
            }
            _ => ProxmoxAuth::ApiToken {
                id: get("PVE_TOKEN_ID"),
                secret: SecretString::from(get("PVE_TOKEN_SECRET")),
            },
        },
        tls: baud_core::Trust::PinSha256(fingerprint),
    };
    crate::connect(cfg)
        .await
        .unwrap_or_else(|e| panic!("login failed: {}", e.user_message()))
}

/// A raw API call, for what the provider doesn't do.
async fn call(
    p: &ProxmoxProvider,
    method: Method,
    path: &str,
    form: &[(&str, &str)],
) -> Result<Value> {
    let form: Vec<(&str, String)> = form.iter().map(|(k, v)| (*k, v.to_string())).collect();
    p.inner.client.call(method, path, &form, "lab").await
}

/// `nodes/<node>/qemu/<vmid>/config`.
async fn config_path(p: &ProxmoxProvider, vm: &ObjectRef) -> Result<String> {
    let at = p.inner.locate(vm).await?;
    Ok(format!(
        "{}/config",
        crate::convert::guest_path(&at.node, at.t, at.vmid)
    ))
}

async fn place(p: &ProxmoxProvider) -> Result<baud_core::Place> {
    let places = p.provisioning().unwrap().options().await?.places;
    places.into_iter().next().ok_or_else(|| fail("no place"))
}

/// A blank VM named `name` (1 CPU, 256 MB, a 1 GB disk, no ISO, a NIC only on `bridge`) for
/// `body`, deleted afterwards whatever happened. Stops if a guest of that name exists.
async fn scratch(
    p: &ProxmoxProvider,
    name: &str,
    bridge: Option<String>,
    body: impl AsyncFnOnce(&ObjectRef) -> Result<()>,
) -> Result<()> {
    if p.inner.guests().await?.iter().any(|g| g.name == name) {
        return Err(fail(format!(
            "a guest named {name} exists; not touching it"
        )));
    }
    let spec = NewVm {
        name: name.into(),
        place: place(p).await?.r#ref,
        storage: None,
        network: bridge,
        cpus: Some(1),
        memory_mib: Some(256),
        guest_os: Some("l26".into()),
        firmware: None,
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
    println!("created {} ({name})", vm.id);
    let outcome = AssertUnwindSafe(body(&vm)).catch_unwind().await;
    settle(outcome, remove(p, &vm, name).await)
}

/// Stops and deletes `vm` (unprotected first) if it's still named `name`, and checks it's gone.
async fn remove(p: &ProxmoxProvider, vm: &ObjectRef, name: &str) -> Result<()> {
    let s = match p.get_vm(vm).await {
        Ok(d) => d.summary,
        Err(Error::NotFound { .. }) => return Ok(()),
        Err(e) => return Err(e),
    };
    // The name from the config: `get_vm` reads `cluster/resources`, which lags a new guest by
    // up to 10 s on Proxmox VE.
    let config = config_path(p, vm).await?;
    if call(p, Method::GET, &config, &[]).await?["name"].as_str() != Some(name) {
        return Err(fail(format!(
            "refusing to delete {}: not named {name}",
            vm.id
        )));
    }
    call(p, Method::PUT, &config, &[("delete", "protection")]).await?;
    if s.power != PowerState::Off {
        wait(p, p.power(vm, PowerOp::Off).await?, "stop").await?;
    }
    let prov = p.provisioning().unwrap();
    wait(
        p,
        prov.delete_vm(vm, None).await?,
        &format!("delete {}", vm.id),
    )
    .await?;
    match p.get_vm(vm).await {
        Err(Error::NotFound { .. }) => Ok(()),
        Ok(_) => Err(fail(format!("{} is still there", vm.id))),
        Err(e) => Err(e),
    }
}

/// Every QEMU guest's boot options (read-only). With `BAUD_PVE_BOOT=1`, also a scratch VM with
/// a NIC (never started), whose boot order is reversed through `Boot` and read back.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn boot() {
    lab::run(None, connect(), async |p| {
        let boot = p.boot().ok_or_else(|| fail("no boot facet"))?;
        for g in p.inner.guests().await? {
            if !g.r#ref.id.as_str().starts_with("qemu/") {
                continue;
            }
            let verdict = p.allowed_actions(&g.r#ref).await?.verdict(Action::EditBoot);
            match boot.get(&g.r#ref).await {
                Ok(c) => println!("  {} {:?}, edit {verdict:?}", g.r#ref.id, c.order),
                Err(e) => println!("  {} {}", g.r#ref.id, e.user_message()),
            }
        }
        if !on("BAUD_PVE_BOOT") {
            println!("set BAUD_PVE_BOOT=1 to reorder a scratch VM's boot devices");
            return Ok(());
        }
        let bridge = place(p).await?.networks.first().map(|n| n.id.clone());
        scratch(p, "baud-test-boot", bridge, async |vm| {
            let order = async || {
                let c = boot.get(vm).await?;
                let ids = c.order.unwrap_or_default().into_iter().map(|d| d.id);
                Ok::<Vec<String>, Error>(ids.collect())
            };
            let before = order().await?;
            assert!(before.len() > 1, "nothing to reorder: {before:?}");
            let reversed: Vec<String> = before.iter().rev().cloned().collect();
            let change = BootChange {
                order: Some(reversed.clone()),
                ..Default::default()
            };
            wait(p, boot.apply(vm, &change).await?, "reverse the boot order").await?;
            let after = order().await?;
            println!("order {before:?} → {after:?}");
            assert_eq!(after, reversed);
            let raw = call(p, Method::GET, &config_path(p, vm).await?, &[]).await?;
            println!("raw boot: {}", raw["boot"]);
            Ok(())
        })
        .await
    })
    .await;
}

/// Lab test (`BAUD_PVE_HARDWARE=1`): verifies `Hardware` edits, guest OS validation, disk
/// growth, nested virtualization refusal, and rejecting OS edits while running.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn hardware() {
    lab::run(Some("BAUD_PVE_HARDWARE"), connect(), async |p| {
        let name = "baud-test-hardware";
        let unknown = NewVm {
            name: name.into(),
            place: place(p).await?.r#ref,
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: Some("madeUpGuest64".into()),
            firmware: None,
            nested_virtualization: false,
            source: VmSource::Blank {
                disk_gib: 1,
                iso: None,
            },
            power_on: false,
            group: None,
        };
        let prov = p.provisioning().unwrap();
        match prov.create_vm(unknown, Progress::ignore()).await {
            Err(e) => println!("an unknown type: {}", e.user_message()),
            Ok(vm) => {
                remove(p, &vm, name).await?;
                return Err(fail("Proxmox VE took an unknown guest OS type"));
            }
        }
        let left = p
            .inner
            .guests()
            .await?
            .into_iter()
            .filter(|g| g.name == name);
        assert_eq!(left.count(), 0, "the refused create left a guest");
        let outcome = scratch(p, name, None, async |vm| {
            let hw = p.hardware().ok_or_else(|| fail("no hardware facet"))?;
            let verdict = p.allowed_actions(vm).await?.verdict(Action::Reconfigure);
            let c = hw.get(vm).await?;
            println!("edit hardware {verdict:?}; before: {c:?}");
            assert_eq!(c.nested_virtualization, None);
            let disk = c.disks.first().ok_or_else(|| fail("no disk"))?.clone();
            let change = HardwareChange {
                cpus: Some(2),
                memory_mib: Some(512),
                guest_os: Some("win11".into()),
                grow_disks: vec![(disk.id.clone(), disk.size_mib * 2)],
                ..Default::default()
            };
            println!("    {:?}", c.describe(&change));
            wait(
                p,
                hw.apply(vm, &change).await?,
                "CPUs, memory, OS type, disk",
            )
            .await?;
            let c = hw.get(vm).await?;
            println!("    after: {c:?}");
            assert_eq!((c.cpus, c.memory_mib), (2, 512));
            assert_eq!(c.guest_os.as_deref(), Some("win11"));
            assert_eq!(c.disks.first().map(|d| d.size_mib), Some(disk.size_mib * 2));
            let nested = HardwareChange {
                nested_virtualization: Some(true),
                ..Default::default()
            };
            match hw.apply(vm, &nested).await {
                Err(e) => println!("hardware virtualization: {}", e.user_message()),
                Ok(_) => return Err(fail("hardware virtualization wasn't refused")),
            }

            wait(p, p.power(vm, PowerOp::On).await?, "start").await?;
            let back = HardwareChange {
                guest_os: Some("l26".into()),
                ..Default::default()
            };
            match hw.apply(vm, &back).await {
                Err(e) => println!("baud while running: {}", e.user_message()),
                Ok(_) => return Err(fail("baud sent an OS type change while running")),
            }
            Ok(())
        })
        .await;
        let left: Vec<String> = (p.inner.guests().await?.into_iter())
            .filter(|g| g.name.starts_with("baud-test-"))
            .map(|g| format!("{} {}", g.r#ref.id, g.name))
            .collect();
        println!("guests named baud-test-* now: {left:?}");
        outcome
    })
    .await;
}

/// `delete_vm` on a scratch VM (no ISO, no NIC): refused while it runs and while it's
/// protected; then its task runs and `get_vm` says not found.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn delete() {
    lab::run(Some("BAUD_PVE_DELETE"), connect(), async |p| {
        scratch(p, "baud-test-delete", None, async |vm| {
            let prov = p.provisioning().unwrap();
            let verdict = async || {
                let a = p.allowed_actions(vm).await?;
                Ok::<_, Error>(a.verdict(Action::Delete))
            };
            println!("verdict while off: {:?}", verdict().await?);
            wait(p, p.power(vm, PowerOp::On).await?, "power on").await?;
            println!("verdict while on: {:?}", verdict().await?);
            let r = prov.delete_vm(vm, None).await.map(drop);
            assert!(
                matches!(r, Err(Error::InvalidState { .. })),
                "delete while on: {r:?}"
            );
            wait(p, p.power(vm, PowerOp::Off).await?, "power off").await?;

            // The server refuses at once ("protection mode enabled"), not in the task.
            let config = config_path(p, vm).await?;
            call(p, Method::PUT, &config, &[("protection", "1")]).await?;
            let r = prov.delete_vm(vm, None).await.map(drop);
            call(p, Method::PUT, &config, &[("delete", "protection")]).await?;
            assert!(
                matches!(r, Err(Error::InvalidState { .. })),
                "delete while protected: {r:?}"
            );

            wait(p, prov.delete_vm(vm, None).await?, "delete").await?;
            match p.get_vm(vm).await {
                Err(Error::NotFound { .. }) => Ok(()),
                other => Err(fail(format!(
                    "after delete: {:?}",
                    other.map(|d| d.summary)
                ))),
            }
        })
        .await
    })
    .await;
}

/// The notes (the description) on a scratch VM: they round-trip exactly, a change made
/// meanwhile shows, and empty clears them (`lab::notes`); then the VM is gone from the list.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn notes() {
    lab::run(Some("BAUD_PVE_NOTES"), connect(), async |p| {
        scratch(p, "baud-test-notes", None, async |vm| {
            lab::notes(p, vm).await
        })
        .await?;
        lab::gone(p, "baud-test-notes").await
    })
    .await;
}

/// The Activity list on a scratch VM, with `BAUD_PVE_TASKS=1`: started, then asked to shut
/// down, which a guest with no OS ignores, so that task runs until its timeout. Every task
/// listed is the login's user's (under any of their tokens); the running shutdown may be
/// stopped, the finished power-on not; Cancel stops the shutdown and the list shows it ended.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn tasks() {
    lab::run(Some("BAUD_PVE_TASKS"), connect(), async |p| {
        let user = p.inner.me.split('!').next().unwrap_or_default().to_owned();
        let mine = |u: &str| u == user || u.starts_with(&format!("{user}!"));
        scratch(p, "baud-test-tasks", None, async |vm| {
            let on = p.power(vm, PowerOp::On).await?;
            let on_ref = on.info.r#ref.clone();
            wait(p, on, "power on").await?;
            let down = p.power(vm, PowerOp::Shutdown).await?.info.r#ref;
            let listed = lab::own_tasks(p, mine).await?;
            let find = |r: &baud_core::TaskRef| listed.iter().find(|t| t.r#ref == *r);
            let shutdown = find(&down).ok_or_else(|| fail("the shutdown isn't listed"))?;
            assert!(
                !shutdown.state.is_terminal() && shutdown.cancellable,
                "{shutdown:?}"
            );
            let started = find(&on_ref).ok_or_else(|| fail("the power-on isn't listed"))?;
            assert!(
                started.state.is_terminal() && !started.cancellable,
                "{started:?}"
            );
            let ended = lab::cancel_listed(p, &down).await?;
            assert!(!ended.cancellable);
            Ok(())
        })
        .await?;
        let guests = p.inner.guests().await?;
        let left: Vec<_> = guests
            .iter()
            .filter(|g| g.name == "baud-test-tasks")
            .collect();
        println!("guests named baud-test-tasks left: {}", left.len());
        assert!(left.is_empty(), "{left:?}");
        Ok(())
    })
    .await;
}

/// The test images in `dir`, with `qemu-img` and `tar`: `<prefix>.iso`, `<prefix>-cancel.iso`
/// (96 MiB, to stop part way), `<prefix>-disk.raw` and `.qcow2` (32 MiB, or `BAUD_PVE_DISK_MIB`
/// of noise, so an import lasts long enough to show progress; the OVA keeps 32 MiB), and
/// `<prefix>.ova` (a stream-optimized VMDK; 2 CPUs and 384 MiB, which no default gives),
/// `<prefix>-sparse.vmdk` and `-cancel.vmdk` (96 MiB, to stop its upload).
fn make_images(dir: &Path, prefix: &str) {
    write_iso(&dir.join(format!("{prefix}.iso")), 1 << 20);
    write_iso(&dir.join(format!("{prefix}-cancel.iso")), 96 << 20);
    let raw = dir.join(format!("{prefix}-disk.raw"));
    let mib = var("BAUD_PVE_DISK_MIB").and_then(|v| v.parse().ok());
    write_raw_disk(
        &raw,
        mib.unwrap_or(32) << 20,
        mib.map_or(1, |m| m - 1) << 20,
    );
    let qcow2 = dir.join(format!("{prefix}-disk.qcow2"));
    sh(Command::new("qemu-img")
        .args(["convert", "-q", "-f", "raw", "-O", "qcow2"])
        .arg(&raw)
        .arg(qcow2));
    let to_vmdk = |from: &Path, subformat: &str, to: &Path| {
        let subformat = format!("subformat={subformat}");
        let args = ["convert", "-q", "-f", "raw", "-O", "vmdk", "-o", &subformat];
        sh(Command::new("qemu-img").args(args).arg(from).arg(to));
    };
    let vmdk = format!("{prefix}-ova-disk1.vmdk");
    to_vmdk(&raw, "streamOptimized", &dir.join(&vmdk));
    // With the OVA's own disk, those PVE reads as they are: baud uploads them without converting.
    to_vmdk(
        &raw,
        "monolithicSparse",
        &dir.join(format!("{prefix}-sparse.vmdk")),
    );
    // Noise, to cancel its upload part way.
    let big = dir.join(format!("{prefix}-cancel.raw"));
    write_raw_disk(&big, 96 << 20, 95 << 20);
    to_vmdk(
        &big,
        "streamOptimized",
        &dir.join(format!("{prefix}-cancel.vmdk")),
    );
    let ovf = format!("{prefix}-ova.ovf");
    let descriptor = baud_image::ovf::single_disk(&baud_image::ovf::SingleDisk {
        vm_name: &format!("{prefix}-ova"),
        cpus: 2,
        memory_mib: 384,
        os_type: "otherLinux64Guest",
        firmware: Firmware::Bios,
        disk_href: &vmdk,
        disk_file_bytes: std::fs::metadata(dir.join(&vmdk)).unwrap().len(),
        capacity_bytes: 32 << 20,
        network: Some("VM Network"),
    });
    std::fs::write(dir.join(&ovf), descriptor).unwrap();
    lab::ova(dir, &dir.join(format!("{prefix}.ova")), &[&ovf, &vmdk]);
}

/// Guests and storage files whose names start with `prefix`.
async fn leftovers(p: &ProxmoxProvider, node: &str, prefix: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let list = |v: Value| v.as_array().cloned().unwrap_or_default();
    for r in list(call(p, Method::GET, "cluster/resources?type=vm", &[]).await?) {
        if r["name"].as_str().is_some_and(|n| n.starts_with(prefix)) {
            out.push(format!("guest {} {}", r["id"], r["name"]));
        }
    }
    let storages = call(
        p,
        Method::GET,
        &format!("nodes/{node}/storage?enabled=1"),
        &[],
    )
    .await?;
    for s in list(storages) {
        let path = format!(
            "nodes/{node}/storage/{}/content",
            s["storage"].as_str().unwrap_or_default()
        );
        for c in list(call(p, Method::GET, &path, &[]).await?) {
            if c["volid"].as_str().is_some_and(|v| v.contains(prefix)) {
                out.push(format!("file {}", c["volid"]));
            }
        }
    }
    Ok(out)
}

/// `Provisioning` on the lab node, all named `baud-test-<unix time>…`: an ISO upload (and a
/// refused second one of the same name), a canceled upload, blank VMs with the ISO and with
/// EFI, and VMs from a raw disk, a qcow2 disk, a sparse and a stream-optimized VMDK and an OVA.
/// Those need PVE 8.4+ with an import store: from 8.4 the test wants one and checks the VMs, and
/// creates canceled while their disk is copied in and while it is uploaded; below, it wants
/// none and every one of those creates refused for that. The OVA also needs a file storage
/// with `images` content to unpack it on; without one it wants the OVA refused for that.
/// `BAUD_PVE_POWER=1` also starts the raw-disk VM (it has no NIC). At the end it deletes all of
/// it and checks no guest or storage file of the run is left.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn provisioning() {
    lab::run(Some("BAUD_PVE_PROVISION"), connect(), async |p| {
        let prov = p.provisioning().unwrap();
        let o = prov.options().await?;
        println!("max {} CPUs / {} MiB", o.max_cpus, o.max_memory_mib);
        let place = o.places.first().ok_or_else(|| fail("no place"))?.clone();
        println!("place {place:?}");
        let store = place
            .stores
            .iter()
            .find(|s| s.isos)
            .ok_or_else(|| fail("no ISO store"))?;
        // From the server's version, not from what the provider offers.
        let version = &p.info().product_version;
        let mut n = version.split(['.', '-']).map(|n| n.parse().unwrap_or(0));
        let takes_images = (n.next().unwrap_or(0u32), n.next().unwrap_or(0)) >= (8, 4);
        let staging = place.stores.iter().find(|s| s.disks);
        match (takes_images, staging) {
            (false, Some(s)) => return Err(fail(format!("an import store on {version}: {s:?}"))),
            (true, None) => return Err(fail(format!("{version} has no import storage to test"))),
            _ => {}
        }
        let storages = format!("nodes/{}/storage?enabled=1", place.name);
        let storages = call(p, Method::GET, &storages, &[]).await?;
        let unpacks = storages.as_array().into_iter().flatten().any(|s| {
            let file = ["dir", "nfs", "cifs", "cephfs", "glusterfs", "btrfs"];
            let content = s["content"].as_str().unwrap_or_default();
            file.contains(&s["type"].as_str().unwrap_or_default())
                && content.split(',').any(|c| c == "images")
        });

        let stamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_secs();
        let prefix = format!("baud-test-{stamp}");
        let dir = std::env::temp_dir().join(&prefix);
        std::fs::create_dir(&dir).unwrap();
        make_images(&dir, &prefix);
        let image = |name: &str| baud_image::probe(&dir.join(name)).unwrap();
        let spec = |name: &str, source| NewVm {
            name: format!("{prefix}-{name}"),
            place: place.r#ref.clone(),
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(512),
            guest_os: Some("l26".into()),
            firmware: None,
            nested_virtualization: false,
            source,
            power_on: false,
            group: None,
        };
        let (mut vms, mut isos) = (Vec::new(), Vec::new());
        let mut steps = async || {
            let upload = Upload {
                image: image(&format!("{prefix}.iso")),
                store: store.r#ref.clone(),
                name: format!("{prefix}.iso"),
            };
            let up = prov
                .upload_iso(upload.clone(), progress("iso", None))
                .await?;
            println!("uploaded {up:?}");
            isos.push(up.clone());
            let again = prov.upload_iso(upload, Progress::ignore()).await;
            let e = again
                .err()
                .ok_or_else(|| fail("uploaded over the same name"))?;
            println!("the same name again: {}", e.user_message());
            let big = Upload {
                image: image(&format!("{prefix}-cancel.iso")),
                store: store.r#ref.clone(),
                name: format!("{prefix}-cancel.iso"),
            };
            let cancel_at = Some((Phase::Uploading, 24 << 20));
            let r = prov.upload_iso(big, progress("cancel", cancel_at)).await;
            if let Ok(i) = &r {
                isos.push(i.clone());
            }
            assert!(matches!(r, Err(Error::Canceled)), "canceled upload: {r:?}");

            let converting = Arc::new(AtomicBool::new(false));
            let mut create = async |label: &str, spec: NewVm| {
                let name = spec.name.clone();
                let (print, seen) = (progress(label, None), converting.clone());
                seen.store(false, SeqCst);
                let notes = Progress::new(move |s| {
                    seen.fetch_or(s.phase == Phase::Converting, SeqCst);
                    print.report(s.phase, s.done, s.total);
                });
                let vm = prov.create_vm(spec, notes.clone()).await?;
                for note in notes.take_notes() {
                    println!("    [{label}] note: {note}");
                }
                vms.push((vm.clone(), name));
                let config = call(p, Method::GET, &config_path(p, &vm).await?, &[]).await?;
                println!("{label}: {} {config}", vm.id);
                Ok::<_, Error>(vm)
            };
            let blank = NewVm {
                network: place.networks.first().map(|n| n.id.clone()),
                ..spec(
                    "blank",
                    VmSource::Blank {
                        disk_gib: 1,
                        iso: Some(up),
                    },
                )
            };
            create("blank with the ISO", blank).await?;
            let efi = NewVm {
                firmware: Some(Firmware::Efi),
                ..spec(
                    "efi",
                    VmSource::Blank {
                        disk_gib: 1,
                        iso: None,
                    },
                )
            };
            create("blank EFI", efi).await?;
            let raw = image(&format!("{prefix}-disk.raw"));
            let from_raw = VmSource::Disk {
                image: raw.clone(),
                grow_to_gib: Some(1),
                store: staging.map(|s| s.r#ref.clone()),
            };
            let qcow2 = VmSource::Disk {
                image: image(&format!("{prefix}-disk.qcow2")),
                grow_to_gib: None,
                store: None,
            };
            let vmdk = |name: &str| VmSource::Disk {
                image: image(&format!("{prefix}-{name}.vmdk")),
                grow_to_gib: None,
                store: None,
            };
            let ova = VmSource::Appliance {
                image: image(&format!("{prefix}.ova")),
                store: None,
                size: None,
                properties: Default::default(),
            };
            // Each with at least that much disk, and the OVA with its package's CPUs and memory.
            let imports = [
                (
                    "from a raw disk",
                    NewVm {
                        power_on: on("BAUD_PVE_POWER"),
                        ..spec("raw", from_raw)
                    },
                    1u64 << 30,
                    None,
                ),
                ("from a qcow2 disk", spec("qcow2", qcow2), 32 << 20, None),
                (
                    "from a sparse VMDK",
                    spec("sparse", vmdk("sparse")),
                    32 << 20,
                    None,
                ),
                (
                    "from a stream VMDK",
                    spec("stream", vmdk("ova-disk1")),
                    32 << 20,
                    None,
                ),
                (
                    "from an OVA",
                    NewVm {
                        cpus: None,
                        memory_mib: None,
                        guest_os: None,
                        ..spec("ova", ova)
                    },
                    32 << 20,
                    Some((2, 384)),
                ),
            ];
            for (label, spec, disk, package) in imports {
                match create(label, spec).await {
                    Ok(vm) if takes_images => {
                        // `status/current` works these out from the config now; `get_vm`
                        // lags a new guest.
                        let path = config_path(p, &vm)
                            .await?
                            .replace("/config", "/status/current");
                        let s = call(p, Method::GET, &path, &[]).await?;
                        let mib = s["maxmem"].as_u64().map(|b| b >> 20);
                        let got = (s["maxdisk"].as_u64().unwrap_or(0), s["cpus"].as_u64(), mib);
                        println!("  disk {} bytes, {:?} CPUs, {:?} MiB", got.0, got.1, got.2);
                        assert!(got.0 >= disk, "{label}: disk {}", got.0);
                        let (own, was) = (label.ends_with("VMDK"), converting.load(SeqCst));
                        assert!(!own || !was, "{label}: converted first");
                        if let Some((cpus, mib)) = package {
                            assert_eq!((got.1, got.2), (Some(cpus), Some(mib)), "{label}");
                        }
                    }
                    Err(Error::Invalid { message, .. })
                        if (!takes_images && message.contains("8.4+ with an import storage"))
                            || (!unpacks && message.contains("Add 'Disk image' content")) =>
                    {
                        println!("{label}: refused, {message}");
                    }
                    other => return Err(fail(format!("{label}: {:?}", other.map(|v| v.id)))),
                }
            }
            if !takes_images {
                return Ok(());
            }

            // The first `Importing` is the copy of the upload into the import storage.
            for (what, source, at) in [
                (
                    "cancel create",
                    VmSource::Disk {
                        image: raw,
                        grow_to_gib: None,
                        store: None,
                    },
                    (Phase::Importing, 0),
                ),
                (
                    "cancel upload",
                    vmdk("cancel"),
                    (Phase::Uploading, 24 << 20),
                ),
            ] {
                let new = spec(&what.replace(' ', "-"), source);
                let (name, canceling) = (new.name.clone(), progress(what, Some(at)));
                match prov.create_vm(new, canceling).await {
                    Err(Error::Canceled) => {}
                    Err(e) => return Err(e),
                    Ok(vm) => {
                        vms.push((vm, name));
                        return Err(fail(format!("{what}: it finished anyway")));
                    }
                }
            }
            Ok(())
        };
        let outcome = AssertUnwindSafe(steps()).catch_unwind().await;
        // The ISOs go once no VM holds them.
        let mut cleanup = Ok(());
        for (vm, name) in &vms {
            cleanup = cleanup.and(remove(p, vm, name).await);
        }
        for iso in &isos {
            cleanup = cleanup.and(prov.delete_iso(iso).await);
        }
        let _ = std::fs::remove_dir_all(&dir);
        let left = leftovers(p, &place.name, &prefix).await;
        cleanup = cleanup.and(left.and_then(|left| match left.is_empty() {
            true => Ok(()),
            false => Err(fail(format!("left behind: {left:?}"))),
        }));
        settle(outcome, cleanup)
    })
    .await;
}

/// What `create_vm` leaves when it fails after the VM exists. With more CPUs than the node
/// has it doesn't start, and stays; so does one whose disk can't be grown. Canceled once it's
/// made, it's removed, known by its UUID.
#[tokio::test]
#[ignore = "needs a Proxmox VE lab"]
async fn failed_creates() {
    lab::run(Some("BAUD_PVE_PROVISION"), connect(), async |p| {
        let prov = p.provisioning().unwrap();
        let o = prov.options().await?;
        let place = o.places.first().ok_or_else(|| fail("no place"))?;
        let stamp = std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_secs();
        let prefix = format!("baud-test-{stamp}");
        let spec = |name: &str, source| NewVm {
            name: format!("{prefix}-{name}"),
            place: place.r#ref.clone(),
            storage: None,
            network: None,
            cpus: Some(1),
            memory_mib: Some(256),
            guest_os: Some("l26".into()),
            firmware: None,
            nested_virtualization: false,
            source,
            power_on: false,
            group: None,
        };
        let dir = baud_image::scratch_dir("baud-pve-lab-").unwrap();
        let raw = dir.path().join("disk.raw");
        write_raw_disk(&raw, 32 << 20, 1 << 20);

        let blank = VmSource::Blank {
            disk_gib: 1,
            iso: None,
        };
        let stuck = NewVm {
            cpus: Some(o.max_cpus + 1),
            power_on: true,
            ..spec("stuck", blank)
        };
        let disk = |grow_to_gib| VmSource::Disk {
            image: baud_image::probe(&raw).unwrap(),
            grow_to_gib,
            store: None,
        };
        // `Creating` comes twice: before the VM is made, and once it is, removing the upload.
        let me: Arc<OnceLock<Progress>> = Arc::default();
        let (handle, creating) = (me.clone(), AtomicUsize::new(0));
        let cancel = Progress::new(move |s| {
            if s.phase == Phase::Creating && creating.fetch_add(1, SeqCst) == 1 {
                handle.get().unwrap().cancel();
            }
        });
        let _ = me.set(cancel.clone());
        let mut outcome = Ok(());
        for (new, progress, kept, says) in [
            (
                stuck,
                Progress::ignore(),
                true,
                "was created but didn't power on",
            ),
            (
                // 7 EiB: more than any storage takes.
                spec("ungrown", disk(Some(7 << 30))),
                Progress::ignore(),
                true,
                "was created, but its disk couldn't be grown",
            ),
            (spec("canceled", disk(None)), cancel, false, "ancel"),
        ] {
            let name = new.name.clone();
            let made = prov.create_vm(new, progress).await;
            // The node's own list: `cluster/resources` lags a new guest.
            let list = format!("nodes/{}/qemu", place.name);
            let guests = call(p, Method::GET, &list, &[]).await?;
            let found = guests
                .as_array()
                .into_iter()
                .flatten()
                .find(|g| g["name"].as_str() == Some(&name))
                .and_then(|g| g["vmid"].as_u64())
                .map(|id| ObjectRef::new(p.info().conn, ObjectKind::Vm, format!("qemu/{id}")));
            println!(
                "{name}: {:?}; there: {found:?}",
                made.as_ref().map_err(Error::user_message)
            );
            let ok =
                made.is_err_and(|e| e.user_message().contains(says)) && found.is_some() == kept;
            if !ok {
                outcome = Err(fail(format!("{name}: see above")));
            }
            if let Some(vm) = found {
                remove(p, &vm, &name).await?;
            }
        }
        let left = leftovers(p, &place.name, &prefix).await?;
        if !left.is_empty() {
            return Err(fail(format!("left behind: {left:?}")));
        }
        outcome
    })
    .await;
}
