//! The network going offline and coming back, as the system reports it (`online.rs`).

use std::sync::Arc;

use baud_core::mock::Call;
use baud_core::{ConnectionId, PlatformKind};
use baud_engine::{ConnStatus, ConnectionView};
use rune::{NetworkKind, NetworkStatus};

use super::shows;
use crate::testing::{Rt, SIZE, demo};

fn offline_shown(rt: &Rt) -> bool {
    rt.find("offline").is_some()
}

fn offered(rt: &Rt) -> bool {
    shows(rt, "Back online")
}

/// Sets what the system says of the network, and draws.
fn network(rt: &mut Rt, status: NetworkStatus) {
    rt.set_network_status(status);
    rt.settle_all();
    rt.frame(1.0 / 60.0);
}

/// Offline and back, over and over: the toolbar says "Offline" while the system says the
/// computer is offline, and each return offers Refresh once. Nothing reads or signs in again
/// until Refresh is clicked, and a provider that can't be reached keeps its error throughout. An
/// unknown status isn't offline.
#[test]
fn network_changes_show_offline_and_offer_a_refresh() {
    let (mut rt, mock) = demo(SIZE);
    rt.pump_until("the demo's machines", |s| !s.app.vms().is_empty());
    // A saved connection that can't be reached, as the engine would show it. The engine's
    // later snapshots are dropped: only its calls are watched from here.
    let mut app = (*rt.state.app).clone();
    app.revision = u64::MAX;
    app.connections.push(ConnectionView {
        id: ConnectionId::new(),
        name: "pve-test".into(),
        kind: PlatformKind::Proxmox,
        user: "baud@pve".into(),
        status: ConnStatus::Failed("Can't reach 192.0.2.50:8006".into()),
    });
    rt.state.set_app(Arc::new(app));
    rt.settle_all();
    rt.frame(1.0 / 60.0);
    let lists = mock.calls(Call::ListVms);
    assert!(shows(&rt, "Couldn't connect"));
    assert!(!offline_shown(&rt) && !offered(&rt), "unknown at launch");

    for round in 0..3 {
        network(&mut rt, NetworkStatus::OFFLINE);
        assert!(offline_shown(&rt), "round {round}: offline");
        assert!(!offered(&rt), "round {round}: nothing to refresh yet");
        assert!(shows(&rt, "Couldn't connect"), "round {round}: offline");

        network(&mut rt, NetworkStatus::online_with(NetworkKind::Wifi));
        assert!(!offline_shown(&rt), "round {round}: online");
        assert!(offered(&rt), "round {round}: Refresh offered");
        // The same status again, or another online one, offers nothing more.
        network(&mut rt, NetworkStatus::online_with(NetworkKind::Wired));
        assert_eq!(
            rt.elements()
                .iter()
                .filter(|e| !e.exiting && e.text.as_deref() == Some("Back online"))
                .count(),
            1,
            "round {round}: one notice"
        );
        assert!(shows(&rt, "Couldn't connect"), "round {round}: online");
    }
    assert_eq!(mock.calls(Call::ListVms), lists, "nothing read by itself");
    assert_eq!(mock.calls(Call::Upload), 0);
    assert_eq!(mock.calls(Call::Logout), 0);

    // Going offline takes the offer down. Unknown counts as online: it isn't shown as
    // offline, and after offline it's a return.
    network(&mut rt, NetworkStatus::OFFLINE);
    assert!(!offered(&rt));
    network(&mut rt, NetworkStatus::UNKNOWN);
    assert!(!offline_shown(&rt));
    assert!(offered(&rt), "back from offline");

    let refresh = rt.elements().into_iter().find(|e| {
        !e.exiting && e.text.as_deref() == Some("Refresh") && e.path.contains("online-back")
    });
    rt.click(&refresh.expect("the notice's Refresh").path);
    rt.pump_until("the refresh", |_| mock.calls(Call::ListVms) > lists);
    assert!(!offered(&rt), "the notice goes with its click");
}
