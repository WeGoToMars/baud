//! The QEMU guest agent: whether it's enabled and answers, its version, and the hostname and
//! OS it reports. Proxmox has no screen thumbnails.
//!
//! - `GET …/status/current`: `agent` is the config flag, `status` whether the VM runs.
//! - `GET …/agent/info`, `…/agent/get-host-name`, `…/agent/get-osinfo`: each answers
//!   `{"result": …}`, or 500 "QEMU guest agent is not running" when nothing answers. These
//!   log no task.
//! - Containers have no agent: their status is `Unknown`, which the UI leaves out.

use baud_core::{Guest, GuestStatus, GuestToolsKind, ObjectRef, Result, ToolsState};
use serde::Deserialize;

use crate::ProxmoxProvider;
use crate::convert::GuestType;
use crate::node::on_node;

#[derive(Debug, Deserialize)]
pub(crate) struct AgentReply<T> {
    pub result: T,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AgentInfo {
    pub version: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HostName {
    #[serde(rename = "host-name")]
    pub host_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OsInfo {
    #[serde(rename = "pretty-name")]
    pub pretty_name: Option<String>,
    pub name: Option<String>,
    pub version: Option<String>,
}

impl OsInfo {
    fn label(&self) -> Option<String> {
        let nonempty = |s: &Option<String>| s.clone().filter(|s| !s.trim().is_empty());
        nonempty(&self.pretty_name).or_else(|| {
            match (nonempty(&self.name), nonempty(&self.version)) {
                (Some(n), Some(v)) if v.starts_with(&n) => Some(v),
                (Some(n), Some(v)) => Some(format!("{n} {v}")),
                (n, _) => n,
            }
        })
    }
}

/// The status from what each agent call answered (`None`: it failed).
pub(crate) fn status(
    enabled: bool,
    running: bool,
    info: Option<AgentInfo>,
    host: Option<HostName>,
    os: Option<OsInfo>,
) -> GuestStatus {
    let state = match (enabled, running) {
        (false, _) => ToolsState::NotInstalled,
        (true, false) => ToolsState::NotRunning,
        // Any answer means the agent runs; old agents lack some commands.
        (true, true) if info.is_some() || host.is_some() || os.is_some() => ToolsState::Running,
        (true, true) => ToolsState::NotRunning,
    };
    let mut s = GuestStatus::new(GuestToolsKind::QemuAgent, state);
    s.version = info.and_then(|i| i.version).filter(|v| !v.is_empty());
    s.hostname = host.and_then(|h| h.host_name).filter(|h| !h.is_empty());
    s.os = os.as_ref().and_then(OsInfo::label);
    s
}

#[async_trait::async_trait]
impl Guest for ProxmoxProvider {
    fn kind(&self) -> GuestToolsKind {
        GuestToolsKind::QemuAgent
    }

    async fn status(&self, vm: &ObjectRef) -> Result<GuestStatus> {
        let inner = &self.inner;
        on_node(inner, vm, |at| async move {
            if at.t == GuestType::Lxc {
                return Ok(GuestStatus::new(
                    GuestToolsKind::QemuAgent,
                    ToolsState::Unknown,
                ));
            }
            let current = inner.status(&at).await?;
            let running = current.status.as_deref() == Some("running");
            if !current.agent || !running {
                return Ok(status(current.agent, running, None, None, None));
            }
            let path = at.path();
            let client = &inner.client;
            let (info_path, host_path, os_path) = (
                format!("{path}/agent/info"),
                format!("{path}/agent/get-host-name"),
                format!("{path}/agent/get-osinfo"),
            );
            let (info, host, os) = futures::join!(
                client.get::<AgentReply<AgentInfo>>(&info_path, "get guest agent"),
                client.get::<AgentReply<HostName>>(&host_path, "get guest agent"),
                client.get::<AgentReply<OsInfo>>(&os_path, "get guest agent"),
            );
            Ok(status(
                true,
                true,
                info.ok().map(|r| r.result),
                host.ok().map(|r| r.result),
                os.ok().map(|r| r.result),
            ))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<T: serde::de::DeserializeOwned>(json: &str) -> Option<T> {
        Some(serde_json::from_str::<AgentReply<T>>(json).unwrap().result)
    }

    #[test]
    fn agent_answers_make_a_status() {
        // `data` of each reply, as PVE 8 sends them (supported_commands trimmed).
        let info = parse::<AgentInfo>(
            r#"{"result":{"version":"7.2.11","supported_commands":[{"enabled":true,"name":"guest-ping","success-response":true}]}}"#,
        );
        let host = parse::<HostName>(r#"{"result":{"host-name":"web-1"}}"#);
        let os = parse::<OsInfo>(
            r#"{"result":{"id":"debian","kernel-release":"6.1.0-26-amd64","machine":"x86_64","name":"Debian GNU/Linux","pretty-name":"Debian GNU/Linux 12 (bookworm)","version":"12 (bookworm)","version-id":"12"}}"#,
        );
        let s = status(true, true, info, host, os);
        assert_eq!(s.state, ToolsState::Running);
        assert_eq!(s.version.as_deref(), Some("7.2.11"));
        assert_eq!(s.hostname.as_deref(), Some("web-1"));
        assert_eq!(s.os.as_deref(), Some("Debian GNU/Linux 12 (bookworm)"));

        // Windows' agent leaves out pretty-name.
        let os = parse::<OsInfo>(
            r#"{"result":{"id":"mswindows","name":"Microsoft Windows","version":"Microsoft Windows 10"}}"#,
        );
        assert_eq!(
            status(true, true, None, None, os).os.as_deref(),
            Some("Microsoft Windows 10")
        );

        assert_eq!(
            status(true, true, None, None, None).state,
            ToolsState::NotRunning
        );
        assert_eq!(
            status(true, false, None, None, None).state,
            ToolsState::NotRunning
        );
        assert_eq!(
            status(false, true, None, None, None).state,
            ToolsState::NotInstalled
        );
    }
}
