//! Live smoke test against a real PVE node: connect, list guests, print what each allows.
//!
//! Configuration comes from the environment and a credentials file, never from argv:
//!
//! - `BAUD_PVE_ENV`: `KEY=VALUE` file (required) with
//!   `PVE_URL`, `PVE_TOKEN_ID` / `PVE_TOKEN_SECRET`, and `PVE_BAUD_USER` (`user@realm`) /
//!   `PVE_BAUD_PASSWORD`.
//! - `BAUD_PVE_URL`: overrides `PVE_URL` (e.g. `https://localhost:18006` through a tunnel).
//! - `BAUD_PVE_AUTH`: `token` (default) or `password`.
//! - `BAUD_PVE_FINGERPRINT`: the node certificate's SHA-256. Without it the certificate is
//!   probed and pinned on first use, and the fingerprint is printed.
//!
//! Optional steps that change things, only on a guest you created yourself (`qemu/<vmid>` or
//! `lxc/<vmid>`), never one of the lab's shared guests:
//!
//! - `BAUD_SMOKE_POWER=<guest>:<op>` (`on`, `off`, `shutdown`, …) — run a power operation and
//!   watch its task.
//! - `BAUD_SMOKE_SNAPSHOT=<guest>` — create, list and delete a `baudsmoke` snapshot.
//! - `BAUD_SMOKE_CONSOLE=<guest>` — open a console endpoint and check the websocket answers
//!   with an RFB greeting.
//! - `BAUD_SMOKE_FEED=30` — print the change feed for that many seconds.
//!
//! Run: `cargo run -p baud-proxmox --example pve-smoke`
//!
//! The boot, delete and provisioning checks are ignored tests in `src/lab.rs`, built with the
//! `lab` feature.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::time::Duration;

use baud_core::{
    Action, ConnectionId, ConsoleEndpoint, ObjectKind, ObjectRef, PowerOp, Provider, SnapshotSpec,
    Trust,
};
use baud_proxmox::{ProxmoxAuth, ProxmoxConfig, ProxmoxProvider};
use futures::{FutureExt, StreamExt};
use secrecy::{ExposeSecret, SecretString};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn env_file() -> Res<HashMap<String, String>> {
    let path = PathBuf::from(
        std::env::var_os("BAUD_PVE_ENV")
            .ok_or("set BAUD_PVE_ENV to the Proxmox credentials file")?,
    );
    let text =
        std::fs::read_to_string(&path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| {
            (
                k.trim().to_owned(),
                v.trim().trim_matches(['"', '\'']).to_owned(),
            )
        })
        .collect())
}

fn guest(conn: ConnectionId, id: &str) -> ObjectRef {
    let kind = if id.starts_with("lxc/") {
        ObjectKind::Container
    } else {
        ObjectKind::Vm
    };
    ObjectRef::new(conn, kind, id)
}

fn op_named(s: &str) -> Option<PowerOp> {
    Some(match s {
        "on" => PowerOp::On,
        "off" => PowerOp::Off,
        "shutdown" => PowerOp::Shutdown,
        "reboot" => PowerOp::Reboot,
        "reset" => PowerOp::Reset,
        "suspend" => PowerOp::Suspend,
        "resume" => PowerOp::Resume,
        _ => return None,
    })
}

/// The task's end time as Unix seconds, or `-`.
fn ended(t: &baud_core::TaskInfo) -> String {
    let at = t
        .finished_at
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    at.map_or("-".into(), |d| d.as_secs().to_string())
}

async fn watch(p: &ProxmoxProvider, h: baud_core::TaskHandle) -> Res<()> {
    println!(
        "  task {} ({}) {:?}",
        h.info.operation,
        h.info.target_name.as_deref().unwrap_or("?"),
        h.info.state
    );
    let mut w = p.tasks().watch(h.info.r#ref.clone());
    while let Some(t) = w.next().await {
        let t = t?;
        println!(
            "  … {:?}, ended {}{}",
            t.state,
            ended(&t),
            t.error
                .map(|e| format!(": {}", e.message))
                .unwrap_or_default()
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    let file = env_file()?;
    let get = |k: &str| {
        file.get(k)
            .cloned()
            .ok_or_else(|| format!("{k} missing from the credentials file"))
    };
    let endpoint: url::Url = match std::env::var("BAUD_PVE_URL") {
        Ok(u) => u.parse()?,
        Err(_) => get("PVE_URL")?.parse()?,
    };
    let fingerprint = match std::env::var("BAUD_PVE_FINGERPRINT") {
        Ok(fp) => fp,
        Err(_) => {
            let fp = baud_net::probe_fingerprint(&endpoint).await?;
            println!(
                "certificate (pinned on first use): {}",
                baud_net::display_fingerprint(&fp)
            );
            fp
        }
    };
    let auth = match std::env::var("BAUD_PVE_AUTH").as_deref() {
        Ok("password") => {
            let userid = get("PVE_BAUD_USER")?;
            let (user, realm) = userid
                .rsplit_once('@')
                .ok_or("PVE_BAUD_USER must be user@realm")?;
            ProxmoxAuth::Password {
                user: user.into(),
                realm: realm.into(),
                password: SecretString::from(get("PVE_BAUD_PASSWORD")?),
            }
        }
        _ => ProxmoxAuth::ApiToken {
            id: get("PVE_TOKEN_ID")?,
            secret: SecretString::from(get("PVE_TOKEN_SECRET")?),
        },
    };
    let p = baud_proxmox::connect(ProxmoxConfig {
        conn: ConnectionId::new(),
        endpoint,
        auth,
        tls: Trust::PinSha256(fingerprint.clone()),
    })
    .await?;
    // Logs out after an error or a panic too.
    let outcome = AssertUnwindSafe(run(&p, &fingerprint)).catch_unwind().await;
    let logout = p.logout().await;
    println!(
        "logout: {:?}",
        logout.as_ref().map_err(|e| e.user_message())
    );
    match outcome {
        Ok(r) => r?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
    Ok(logout?)
}

async fn run(p: &ProxmoxProvider, fingerprint: &str) -> Res<()> {
    let conn = p.info().conn;
    let info = p.info();
    println!(
        "connected: {} — Proxmox VE {} as {}{}",
        info.display_name,
        info.product_version,
        info.principal.name,
        info.principal
            .realm
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default()
    );

    let vms = p.list_vms(false).await?;
    println!("\n{} guests:", vms.len());
    for vm in &vms {
        let actions = p.allowed_actions(&vm.r#ref).await?;
        let mut allowed: Vec<String> = PowerOp::ALL
            .iter()
            .filter(|op| actions.allows(Action::Power(**op)))
            .map(|op| op.label().to_owned())
            .collect();
        for (a, label) in [
            (Action::OpenConsole, "Console"),
            (Action::SnapshotCreate, "Snapshot"),
        ] {
            if actions.allows(a) {
                allowed.push(label.into());
            }
        }
        println!(
            "  {:<9} {:<18} {:<9} {} vCPU {:>5} MiB  {:<12}\n            actions: {}",
            vm.r#ref.id.as_str(),
            vm.name,
            vm.power.label(),
            vm.cpus.unwrap_or(0),
            vm.memory_mib.unwrap_or(0),
            vm.location.join("/"),
            allowed.join(", ")
        );
        let d = p.get_vm(&vm.r#ref).await?;
        println!(
            "            detail: {} | agent {:?} | ips {:?} | snapshots {:?} | {}",
            d.summary.guest_os.as_deref().unwrap_or("?"),
            d.summary.agent,
            d.summary.ips,
            d.snapshots_count,
            d.facts
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    if let Ok(spec) = std::env::var("BAUD_SMOKE_POWER") {
        let (id, op) = spec
            .split_once(':')
            .ok_or("BAUD_SMOKE_POWER is <guest>:<op>")?;
        let op = op_named(op).ok_or("unknown power op")?;
        println!("\npower {id} {}:", op.label());
        watch(p, p.power(&guest(conn, id), op).await?).await?;
        let a = p.allowed_actions(&guest(conn, id)).await?;
        println!(
            "  now allows: {:?}",
            PowerOp::ALL
                .iter()
                .filter(|o| a.allows(Action::Power(**o)))
                .collect::<Vec<_>>()
        );
    }

    if let Ok(id) = std::env::var("BAUD_SMOKE_SNAPSHOT") {
        let vm = guest(conn, &id);
        let snaps = p.snapshots().ok_or("no snapshot facet")?;
        println!("\nsnapshots of {id}:");
        let spec = SnapshotSpec {
            name: "baudsmoke".into(),
            description: Some("baud smoke test".into()),
            memory: false,
            quiesce: false,
        };
        watch(p, snaps.create(&vm, spec).await?).await?;
        let list = snaps.list(&vm).await?;
        for s in &list {
            println!(
                "  {} parent={:?} current={} desc={:?}",
                s.name,
                s.parent.as_ref().map(|r| r.id.as_str()),
                s.is_current,
                s.description
            );
        }
        let mine = list
            .iter()
            .find(|s| s.name == "baudsmoke")
            .ok_or("created snapshot not listed")?;
        watch(p, snaps.delete(&mine.r#ref, false).await?).await?;
    }

    if let Ok(id) = std::env::var("BAUD_SMOKE_CONSOLE") {
        println!("\nconsole for {id}:");
        let ep = p
            .consoles()
            .ok_or("no console facet")?
            .open(&guest(conn, &id))
            .await?;
        let ConsoleEndpoint::Vnc {
            url,
            password,
            headers,
            ..
        } = ep
        else {
            return Err("expected a VNC endpoint".into());
        };
        let u = url::Url::parse(url.expose_secret())?;
        println!(
            "  {}://{}{} (query: {}) password: {} headers: {:?}",
            u.scheme(),
            u.host_str().unwrap_or(""),
            u.path(),
            u.query_pairs()
                .map(|(k, _)| k.into_owned())
                .collect::<Vec<_>>()
                .join(","),
            if password.is_some() { "yes" } else { "no" },
            headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>()
        );
        let greeting = rfb_greeting(fingerprint, &u, &headers).await?;
        println!("  websocket answered: {greeting:?}");
    }

    if let Ok(secs) = std::env::var("BAUD_SMOKE_FEED") {
        let secs: u64 = secs.parse()?;
        println!("\nchange feed for {secs}s:");
        let mut feed = p.changes();
        let deadline = tokio::time::sleep(Duration::from_secs(secs));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                c = feed.next() => match c {
                    Some(baud_core::Change::Upsert { obj, hint: baud_core::ChangeHint::Summary(s) }) => println!("  upsert {} {}", obj.id, s.power.label()),
                    Some(baud_core::Change::Task(t)) => println!("  task {} {} ({}) {:?}, ended {}", t.operation, t.target_name.as_deref().unwrap_or("?"), t.target.as_ref().map_or_else(|| "?".into(), |r| r.id.to_string()), t.state, ended(&t)),
                    Some(other) => println!("  {other:?}"),
                    None => break,
                },
            }
        }
    }

    Ok(())
}

/// Opens the console websocket by hand (HTTP/1.1 upgrade) and reads the first frame, which
/// must carry the RFB version string. Proves the URL, auth header and certificate pin work.
async fn rfb_greeting(
    fingerprint: &str,
    u: &url::Url,
    headers: &[(String, SecretString)],
) -> Res<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let cfg = baud_net::rustls_config(&Trust::PinSha256(fingerprint.into()))?;
    let mut https = u.clone();
    https.set_scheme("https").map_err(|_| "scheme")?;
    let http = reqwest::Client::builder()
        .use_preconfigured_tls(cfg)
        .build()?;
    let mut req = http
        .get(https)
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("Sec-WebSocket-Protocol", "binary");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.expose_secret());
    }
    let resp = req.send().await.map_err(|e| e.without_url())?;
    if resp.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        return Err(format!("websocket upgrade refused: {}", resp.status()).into());
    }
    let mut io = resp.upgrade().await.map_err(|e| e.without_url())?;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(10), io.read(&mut buf)).await??;
    // Server frames are unmasked: 2-byte header for short payloads.
    let payload = buf.get(2..n).unwrap_or_default();
    let _ = io.shutdown().await;
    Ok(String::from_utf8_lossy(payload).trim_end().to_owned())
}
