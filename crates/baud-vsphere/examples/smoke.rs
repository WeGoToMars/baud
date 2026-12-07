//! Live smoke test against vCenter, ESXi or vcsim: connect, list VMs with what each allows,
//! optionally power one off and on while watching its task and the change feed, log out.
//!
//! Configuration comes from the environment and files, never from argv:
//!
//! - `BAUD_VSPHERE_URL`: `https://vcenter.example/` (the path is ignored).
//! - `BAUD_VSPHERE_USER` or `BAUD_VSPHERE_USER_FILE`.
//! - `BAUD_VSPHERE_PASSWORD_FILE` (preferred) or `BAUD_VSPHERE_PASSWORD`.
//! - `BAUD_VSPHERE_FINGERPRINT`: the server certificate's SHA-256. Without it the certificate
//!   is probed and pinned on first use, and the fingerprint is printed.
//!
//! Optional steps that change things, only on a VM you created yourself:
//!
//! - `BAUD_SMOKE_POWER=<vm name or vm-NN>` — power it off and on again (or on and off),
//!   watching each task, with the change feed printing alongside.
//! - `BAUD_SMOKE_SNAPSHOT=<vm name or vm-NN>` — create, list, revert and delete a snapshot.
//!
//! Run: `cargo run -p baud-vsphere --example vsphere-smoke`
//!
//! The re-login and provisioning checks are ignored tests in `src/lab.rs`, built with the
//! `lab` feature.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use baud_core::{
    Action, Change, ConnectionId, ObjectRef, PowerOp, PowerState, Provider, SnapshotSpec,
    TaskHandle, VmSummary,
};
use baud_vsphere::{VsphereConfig, VsphereProvider};
use futures::{FutureExt, StreamExt};
use secrecy::SecretString;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn secret(name: &str) -> Res<SecretString> {
    if let Some(path) = var(&format!("{name}_FILE")) {
        return Ok(baud_core::read_secret_file(path.as_ref())?);
    }
    var(name)
        .map(SecretString::from)
        .ok_or_else(|| format!("set {name}_FILE or {name}").into())
}

fn find<'a>(vms: &'a [VmSummary], key: &str) -> Res<&'a VmSummary> {
    vms.iter()
        .find(|v| v.name == key || v.r#ref.id.as_str() == key)
        .ok_or_else(|| format!("no VM {key:?}").into())
}

async fn watch(p: &VsphereProvider, h: TaskHandle) -> Res<()> {
    println!(
        "  task {} {} on {:?}: {:?}",
        h.info.r#ref.id, h.info.operation, h.info.target_name, h.info.state
    );
    let mut w = p.tasks().watch(h.info.r#ref.clone());
    while let Some(t) = w.next().await {
        let t = t?;
        println!(
            "    … {:?}{}",
            t.state,
            t.error
                .map(|e| format!(": {}", e.message))
                .unwrap_or_default()
        );
    }
    Ok(())
}

async fn power(p: &VsphereProvider, vm: &ObjectRef, op: PowerOp) -> Res<()> {
    println!("{} →", op.label());
    watch(p, p.power(vm, op).await?).await
}

fn verdicts(set: &baud_core::ActionSet) -> String {
    let mut actions: Vec<Action> = PowerOp::ALL.iter().map(|o| Action::Power(*o)).collect();
    actions.extend([
        Action::OpenConsole,
        Action::SnapshotCreate,
        Action::SnapshotRevert,
        Action::Clone,
    ]);
    actions
        .iter()
        .map(|a| {
            let v = set.verdict(*a);
            let mark = match &v {
                baud_core::Verdict::Allowed => "✓".to_owned(),
                baud_core::Verdict::Unknown => "?".to_owned(),
                baud_core::Verdict::Denied(r) => format!("✗ ({})", r.message()),
            };
            format!("{a:?}={mark}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[tokio::main]
async fn main() -> Res<()> {
    let endpoint: url::Url = var("BAUD_VSPHERE_URL")
        .ok_or("set BAUD_VSPHERE_URL")?
        .parse()?;
    let user = match var("BAUD_VSPHERE_USER_FILE") {
        Some(path) => {
            let s = baud_core::read_secret_file(path.as_ref())?;
            secrecy::ExposeSecret::expose_secret(&s).to_owned()
        }
        None => var("BAUD_VSPHERE_USER").ok_or("set BAUD_VSPHERE_USER")?,
    };
    let fingerprint = match var("BAUD_VSPHERE_FINGERPRINT") {
        Some(f) => f,
        None => {
            let f = baud_net::probe_fingerprint(&endpoint).await?;
            println!(
                "certificate SHA-256 (pinned for this run): {}",
                baud_net::display_fingerprint(&f)
            );
            f
        }
    };
    let cfg = VsphereConfig {
        conn: ConnectionId::new(),
        endpoint,
        user,
        password: secret("BAUD_VSPHERE_PASSWORD")?,
        tls: baud_core::Trust::PinSha256(fingerprint),
    };
    let p: Arc<VsphereProvider> = baud_vsphere::connect(cfg).await?;
    // Logs out after an error or a panic too.
    let outcome = AssertUnwindSafe(run(&p)).catch_unwind().await;
    let logout = p.logout().await;
    println!(
        "logout: {:?}",
        logout.as_ref().map_err(|e| e.user_message())
    );
    match outcome {
        Ok(r) => r?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    logout?;
    match p.list_vms(false).await {
        Ok(_) => println!("WARNING: listing still works after logout"),
        Err(e) => println!(
            "after logout, calls fail as they should: {}",
            e.user_message()
        ),
    }
    Ok(())
}

async fn run(p: &VsphereProvider) -> Res<()> {
    let info = p.info();
    println!(
        "connected: {} — {}",
        info.display_name, info.product_version
    );
    if let Some(vc) = p.managing_vcenter() {
        println!("  this host is managed by vCenter {vc}; add that vCenter instead");
    }
    println!("  principal: {:?}", info.principal);

    println!("VMs:");
    let vms = p.list_vms(false).await?;
    for vm in &vms {
        let actions = p.allowed_actions(&vm.r#ref).await?;
        println!(
            "  {} [{}] {} cpus={:?} mem={:?}MiB ips={:?} at {:?} agent={:?}",
            vm.name,
            vm.r#ref.id,
            vm.power.label(),
            vm.cpus,
            vm.memory_mib,
            vm.ips,
            vm.location,
            vm.agent
        );
        println!("    {}", verdicts(&actions));
    }
    if let Some(first) = vms.first() {
        let d = p.get_vm(&first.r#ref).await?;
        println!(
            "detail of {}: created {:?}, facts {:?}",
            d.summary.name, d.created_at, d.facts
        );
    }

    if let Some(target) = var("BAUD_SMOKE_POWER") {
        let vm = find(&vms, &target)?.clone();
        let mut feed = p.changes();
        let printer = tokio::spawn(async move {
            while let Some(c) = feed.next().await {
                match c {
                    Change::Upsert {
                        obj,
                        hint: baud_core::ChangeHint::Summary(s),
                    } => {
                        println!("  feed: upsert {} {} → {}", obj.id, s.name, s.power.label())
                    }
                    Change::Task(t) => {
                        println!("  feed: task {} {} {:?}", t.r#ref.id, t.operation, t.state)
                    }
                    other => println!("  feed: {other:?}"),
                }
            }
        });
        // Let the feed take its baseline first.
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (first, second) = if vm.power == PowerState::On {
            (PowerOp::Off, PowerOp::On)
        } else {
            (PowerOp::On, PowerOp::Off)
        };
        power(p, &vm.r#ref, first).await?;
        power(p, &vm.r#ref, second).await?;
        let state = p.get_vm(&vm.r#ref).await?.summary.power;
        println!("{} is {} again", vm.name, state.label());
        tokio::time::sleep(Duration::from_secs(2)).await;
        printer.abort();
    }

    if let Some(target) = var("BAUD_SMOKE_SNAPSHOT") {
        let vm = find(&vms, &target)?.clone();
        let snaps = p.snapshots().ok_or("no snapshots facet")?;
        let spec = SnapshotSpec {
            name: "baudsmoke".into(),
            description: Some("smoke test".into()),
            memory: false,
            quiesce: false,
        };
        watch(p, snaps.create(&vm.r#ref, spec).await?).await?;
        let list = snaps.list(&vm.r#ref).await?;
        for s in &list {
            println!(
                "  snapshot {} {:?} current={} memory={:?} parent={:?}",
                s.r#ref.id,
                s.name,
                s.is_current,
                s.includes_memory,
                s.parent.as_ref().map(|p| &p.id)
            );
        }
        let ours = list
            .iter()
            .find(|s| s.name == "baudsmoke")
            .ok_or("snapshot missing")?;
        watch(p, snaps.revert(&ours.r#ref).await?).await?;
        watch(p, snaps.delete(&ours.r#ref, false).await?).await?;
        println!("  {} snapshots left", snaps.list(&vm.r#ref).await?.len());
    }

    if let Some(vm) = vms.iter().find(|v| v.power == PowerState::On) {
        match p.consoles().ok_or("no consoles")?.open(&vm.r#ref).await {
            Ok(_) => println!(
                "console endpoint for {} acquired (URL withheld: it holds the ticket)",
                vm.name
            ),
            Err(e) => println!("console for {}: {}", vm.name, e.user_message()),
        }
    }

    let day = std::time::Duration::from_secs(86_400);
    let recent = p.tasks().recent(std::time::SystemTime::now() - day).await?;
    println!("your tasks of the last day: {}", recent.len());
    Ok(())
}
