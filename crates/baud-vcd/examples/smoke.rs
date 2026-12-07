//! Live smoke test against a real Cloud Director: logs in once, lists the user's own VMs,
//! fetches one, optionally exercises more, and always logs out.
//!
//! ```sh
//! BAUD_VCD_ENDPOINT=https://vcloud.example.edu/ BAUD_VCD_ORG=MyOrg \
//! BAUD_VCD_USER_FILE=/path/to/user BAUD_VCD_PASSWORD_FILE=/path/to/password \
//!   cargo run -p baud-vcd --example smoke
//! ```
//!
//! Credentials come only from files, never argv or the environment itself. Opt-in extras:
//!
//! - `BAUD_VCD_VDC=<uuid>`: list only that VDC.
//! - `BAUD_VCD_FINGERPRINT=<SHA-256>`: pin the site's certificate instead of what the OS trusts.
//! - `BAUD_VCD_FEED=1`: follow the change feed for two polls (about 25 s).
//! - `BAUD_VCD_RENEW=<vApp name>`: renew that vApp's lease (it must be yours) and print the
//!   expiry before and after.
//! - `BAUD_VCD_CONSOLE=<VM name>`: acquire one console ticket (prints its shape, never the
//!   ticket). VCD logs each ticket as a task.
//!
//! The facet checks (boot, hardware, media, network, snapshots, provisioning, re-login) are
//! ignored tests in `src/lab.rs`, built with the `lab` feature.

use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use baud_core::{
    Action, ConnectionId, ConsoleEndpoint, LeaseRenewal, PowerOp, Provider, Result, VmSummary,
};
use baud_vcd::{VcdConfig, VcdProvider};
use futures::{FutureExt, StreamExt};
use secrecy::ExposeSecret;

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn required(name: &str) -> String {
    env(name).unwrap_or_else(|| {
        eprintln!("set {name} (see the example's doc comment)");
        std::process::exit(2)
    })
}

fn when(t: SystemTime) -> String {
    let now = SystemTime::now();
    let hours = |d: Duration| d.as_secs_f64() / 3600.0;
    let utc = baud_core::rfc3339_utc(t);
    match t.duration_since(now) {
        Ok(d) => format!("{utc} (in {:.1} h)", hours(d)),
        Err(e) => format!("{utc} ({:.1} h ago)", hours(e.duration())),
    }
}

fn line(vm: &VmSummary) -> String {
    let lease = vm
        .expiry
        .as_ref()
        .map(|e| when(e.at))
        .unwrap_or_else(|| "no runtime lease".into());
    format!(
        "{:<40} {:<9} vApp {:<22} cpu {:>2} mem {:>6} MiB  lease {lease}",
        vm.name,
        vm.power.label(),
        vm.location.last().map(String::as_str).unwrap_or("?"),
        vm.cpus.map(|c| c.to_string()).unwrap_or_default(),
        vm.memory_mib.map(|m| m.to_string()).unwrap_or_default(),
    )
}

async fn run(p: &Arc<VcdProvider>) -> Result<()> {
    let info = p.info();
    println!("connected: {}", info.display_name);

    let vms = p.list_vms(true).await?;
    println!("\n{} VMs owned by me:", vms.len());
    for vm in &vms {
        assert_eq!(
            vm.owned_by_me,
            Some(true),
            "owner filter leaked {}",
            vm.name
        );
        println!("  {}", line(vm));
        let actions = p.allowed_actions(&vm.r#ref).await?;
        let mut allowed: BTreeSet<String> = BTreeSet::new();
        for op in PowerOp::ALL {
            if actions.allows(Action::Power(op)) {
                allowed.insert(op.label().into());
            }
        }
        for (a, label) in [
            (Action::OpenConsole, "Console"),
            (Action::RenewLease, "Renew lease"),
            (Action::SnapshotCreate, "Snapshot"),
        ] {
            if actions.allows(a) {
                allowed.insert(label.into());
            }
        }
        println!(
            "      may: {}",
            allowed.into_iter().collect::<Vec<_>>().join(", ")
        );
    }

    if let Some(first) = vms.first() {
        let d = p.get_vm(&first.r#ref).await?;
        println!(
            "\nget_vm({}): {} · created {:?} · snapshots {:?}",
            d.summary.name,
            d.summary.power.label(),
            d.created_at.map(when),
            d.snapshots_count
        );
        for (k, v) in &d.facts {
            println!("  {k}: {v}");
        }
        assert_eq!(d.summary.r#ref, first.r#ref);
    }

    if env("BAUD_VCD_FEED").as_deref() == Some("1") {
        println!("\nfollowing the change feed for two polls…");
        let mut feed = p.changes();
        let deadline = tokio::time::sleep(Duration::from_secs(25));
        tokio::pin!(deadline);
        let mut n = 0;
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                change = feed.next() => match change {
                    Some(c) => { n += 1; println!("  change: {c:?}"); }
                    None => break,
                },
            }
        }
        println!("  {n} changes (0 is expected when nothing changed)");
    }

    if let Some(vapp) = env("BAUD_VCD_RENEW") {
        let vm = vms
            .iter()
            .find(|v| v.location.last().is_some_and(|l| *l == vapp))
            .unwrap_or_else(|| panic!("none of my VMs is in a vApp named {vapp:?}"));
        let leases = p.leases().expect("VCD has leases");
        let before = leases.get(&vm.r#ref).await?;
        println!(
            "\nlease of {vapp} before: runtime {:?} expires {:?}",
            before.runtime_lease,
            before.runtime_expires_at.map(when)
        );
        let handle = leases
            .renew(
                &vm.r#ref,
                LeaseRenewal {
                    runtime_lease: None,
                    storage_lease: None,
                },
            )
            .await?;
        println!(
            "  renew task: {:?} {}",
            handle.info.state, handle.info.operation
        );
        if !handle.info.state.is_terminal() {
            let mut watch = p.tasks().watch(handle.info.r#ref.clone());
            while let Some(t) = watch.next().await {
                let t = t?;
                println!(
                    "  task: {:?}{}",
                    t.state,
                    t.error
                        .map(|e| format!(" ({})", e.message))
                        .unwrap_or_default()
                );
            }
        }
        let after = leases.get(&vm.r#ref).await?;
        println!(
            "lease of {vapp} after:  runtime {:?} expires {:?}",
            after.runtime_lease,
            after.runtime_expires_at.map(when)
        );
        let listed = p
            .get_vm(&vm.r#ref)
            .await?
            .summary
            .expiry
            .map(|e| when(e.at));
        println!("  autoUndeployDate in the query record now: {listed:?}");
    }

    if let Some(name) = env("BAUD_VCD_CONSOLE") {
        let vm = vms
            .iter()
            .find(|v| v.name == name)
            .unwrap_or_else(|| panic!("no VM of mine named {name:?}"));
        let consoles = p.consoles().expect("VCD has consoles");
        println!("\nconsole for {name}:");
        match consoles.open(&vm.r#ref).await? {
            ConsoleEndpoint::VmwareMks { url, .. } => {
                let url = url.expose_secret();
                let (head, ticket) = url.split_once(';').unwrap_or((url, ""));
                println!("  MKS endpoint {head};<ticket: {} chars>", ticket.len());
            }
            other => println!(
                "  unexpected endpoint kind: {}",
                std::any::type_name_of_val(&other)
            ),
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() {
    let endpoint = required("BAUD_VCD_ENDPOINT")
        .parse()
        .expect("BAUD_VCD_ENDPOINT is not a URL");
    let read = |var: &str| {
        let path = PathBuf::from(required(var));
        baud_core::read_secret_file(&path).unwrap_or_else(|e| {
            eprintln!("can't read the file named by {var}: {e}");
            std::process::exit(2)
        })
    };
    let user = read("BAUD_VCD_USER_FILE").expose_secret().trim().to_owned();
    let cfg = VcdConfig {
        conn: ConnectionId::new(),
        endpoint,
        org: required("BAUD_VCD_ORG"),
        user,
        password: read("BAUD_VCD_PASSWORD_FILE"),
        vdc: env("BAUD_VCD_VDC"),
        tls: env("BAUD_VCD_FINGERPRINT")
            .map_or(baud_core::Trust::WebPki, baud_core::Trust::PinSha256),
    };
    let p = match baud_vcd::connect(cfg).await {
        Ok(p) => p,
        Err(e) => {
            eprintln!("login failed: {}", e.user_message());
            std::process::exit(1)
        }
    };
    // Logs out after an error or a panic too.
    let result = AssertUnwindSafe(run(&p)).catch_unwind().await;
    let logout = p.logout().await;
    println!(
        "\nlogout: {}",
        if logout.is_ok() {
            "ok".to_string()
        } else {
            format!("{logout:?}")
        }
    );
    match result.map(|r| r.and(logout)) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            eprintln!("smoke failed: {}", e.user_message());
            std::process::exit(1);
        }
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
