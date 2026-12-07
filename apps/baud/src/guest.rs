//! The guest's own view at the top of the Details section: a small picture of a running VM's
//! screen (click it for the console) and what its tools or agent report.
//!
//! The status is read when Details opens on a VM, again when its power changes, and every
//! minute while it stays open. The picture refreshes every [`THUMBNAIL_REFRESH`] from `poll`,
//! only while the inspector shows that VM with Details open and the window is visible and
//! focused; the engine keeps one fetch per VM in flight and backs off after failures.

use std::sync::Arc;
use std::time::Instant;

use baud_core::tuning::{THUMBNAIL_FIRST_RETRY, THUMBNAIL_REFRESH};
use baud_core::{
    Action, DenyReason, GuestStatus, ObjectRef, PowerState, Thumbnail, ToolsState, Verdict,
};
use baud_engine::{Cached, Command, Facet, Op, VmRow};
use rune::{Cursor, El, Pixels, SurfaceFit, Tx, col, el, row, text};
use rune_kit::{Button, ButtonVariant, ControlSize, DescriptionList, Kit, Spinner};

use crate::view::{Section, fact, skeleton, with_action};
use crate::{Confirm, Modal, State};

/// The screen's size in pixels before any picture has shown: Cloud Director's 64 × 48.
const FIRST_SCREEN: (u32, u32) = (64, 48);

/// What the window keeps for the thumbnail between frames.
pub struct GuestUi {
    /// The decoded picture the inspector draws.
    pub pixels: Pixels,
    /// Which VM's picture `pixels` holds, and the bytes it came from.
    shown: Option<(ObjectRef, Arc<[u8]>)>,
    /// The last time `poll` asked the engine for a picture, and for which VM.
    asked: Option<(ObjectRef, Instant)>,
    /// Whether the window has keyboard focus. Headless runs never hear otherwise.
    pub focused: bool,
}

impl Default for GuestUi {
    fn default() -> Self {
        Self {
            pixels: Pixels::new(),
            shown: None,
            asked: None,
            focused: true,
        }
    }
}

/// Wired to `App::on_focus`: a window in the background stops refreshing the picture.
pub fn on_focus(s: &mut State, focused: bool, _: &mut Tx) {
    s.ui.guest.focused = focused;
}

/// A running machine's screen over the Details rows, where the platform shows it: at its own
/// shape, at most twice its pixel size (Cloud Director's are 64 × 48, which go soft stretched
/// across the pane), rounded with a hairline. A pulsing placeholder of the same rule while the
/// first answer is on its way, a still frame until a picture arrives; nothing once fetching it
/// has failed with no picture to show.
pub fn thumbnail(r: &VmRow, s: &State, k: &Kit) -> Option<El> {
    let vm = &r.vm.r#ref;
    let support = s.app.platform(vm.conn)?.guest.as_ref()?;
    if !support.thumbnails || r.vm.power != PowerState::On {
        return None;
    }
    let view = s.app.thumbnail(vm);
    let image = view.and_then(|v| v.image.as_ref());
    let loading = s.app.loading(vm, Facet::Thumbnail);
    if image.is_none() && view.is_some_and(|v| v.error.is_some() && !loading) {
        return None;
    }
    let frame = el()
        .key("guest-thumb")
        .w_full()
        .radius(6.0)
        .border(0.5, k.c.border_base);
    // The picture's size, or until it comes, the last one shown: most likely the same
    // platform's, so the frame keeps its size when the picture lands.
    let (w, h) = match (image, s.ui.guest.pixels.size()) {
        (Some(t), _) if showing(s, vm, t) => (t.width, t.height),
        (_, (0, _) | (_, 0)) => FIRST_SCREEN,
        (_, last) => last,
    };
    let frame = frame
        .max_w(w as f32 * 2.0)
        .aspect_ratio(w as f32 / h as f32);
    let mut pic = match image {
        Some(t) if showing(s, vm, t) => frame
            .fill(k.c.black)
            .pixels_fit(&s.ui.guest.pixels, SurfaceFit::Fit),
        // Answered with no picture yet (Cloud Director renders one only when asked), or not
        // asked yet (`poll` asks only while the window is focused): a still frame, where a pulse
        // would run for as long as either lasts.
        None if !loading || view.is_some_and(|v| v.error.is_none()) => frame.fill(k.c.surface_base),
        _ => {
            let bar = rune_kit::Skeleton::new().radius(6.0).build(k).h_full();
            let pulse = skeleton::loading("guest-thumb-loading", col().w_full().child(bar));
            frame.child(pulse)
        }
    };
    if s.app
        .actions(vm)
        .is_some_and(|a| a.allows(Action::OpenConsole))
    {
        let (vm, name) = (vm.clone(), r.vm.name.clone());
        pic = pic
            .cursor(Cursor::Pointer)
            .role("button")
            .label("Open console")
            .help("Open console")
            .on_press(move |s: &mut State| crate::console::open(s, vm.clone(), name.clone()));
    }
    Some(pic)
}

/// Whether the decoded pixels are `t` of `vm`.
fn showing(s: &State, vm: &ObjectRef, t: &Thumbnail) -> bool {
    s.ui.guest
        .shown
        .as_ref()
        .is_some_and(|(v, b)| v == vm && Arc::ptr_eq(b, &t.bytes))
}

/// Asks to put the VMware Tools installer in `vm`'s drive, naming the ISO it would replace.
/// From the inspector's Install button and the console's no-mouse hint.
pub fn ask_install_tools(s: &mut State, vm: ObjectRef, name: String) {
    let replaces = s
        .app
        .media(&vm)
        .and_then(Cached::ok)
        .and_then(|drives| drives.first()?.inserted.as_ref())
        .map(|m| m.name.clone());
    let seen = s.app.seen(&vm);
    let confirm = Confirm::InstallTools {
        vm,
        seen,
        name,
        replaces,
    };
    s.ui.open(Modal::Confirm(confirm));
}

/// The Install button beside "Not installed" (or an outdated version), where the platform can
/// mount the installer. A spinner while a change to the drive runs.
fn install_button(r: &VmRow, s: &State, g: &GuestStatus, k: &Kit) -> Option<El> {
    let vm = &r.vm.r#ref;
    let verdict = s.app.actions(vm)?.verdict(Action::InstallGuestTools);
    let wanted =
        g.state == ToolsState::NotInstalled || g.version_status.is_some_and(|v| v.is_outdated());
    if !wanted || matches!(verdict, Verdict::Denied(DenyReason::NotSupported)) {
        return None;
    }
    if s.app.busy(vm, Op::Media) {
        return Some(
            row()
                .h(28.0)
                .center_y()
                .child(Spinner::new().size(12.0).build(k)),
        );
    }
    let label = if g.state == ToolsState::NotInstalled {
        "Install…"
    } else {
        "Upgrade…"
    };
    let mut b = Button::new(label)
        .variant(ButtonVariant::Neutral)
        .control_size(ControlSize::Small)
        .disabled(!verdict.is_enabled());
    if let Verdict::Denied(reason) = &verdict {
        b = b.help(reason.message());
    }
    let (vm, name) = (vm.clone(), r.vm.name.clone());
    Some(
        b.on_press(move |s: &mut State| ask_install_tools(s, vm.clone(), name.clone()))
            .build(k)
            .key("guest-tools-install"),
    )
}

/// "Guest tools: Running · 12.3.0", with the product, its version's standing and what the
/// guest says about itself in the tooltip, and a way to install them where they're missing.
/// Added to `list` where the platform reports them.
pub fn tools(list: DescriptionList, r: &VmRow, s: &State, k: &Kit) -> DescriptionList {
    let vm = &r.vm.r#ref;
    if !s.app.platform(vm.conn).is_some_and(|p| p.guest.is_some()) {
        return list;
    }
    let view = s.app.guest(vm);
    let value = match view.map(|v| &v.result) {
        None => skeleton::loading("guest-tools-loading", skeleton::value(k)),
        Some(Err(why)) => fact("Unknown", k).help(why.clone()),
        // Containers, and VCD VMs it says nothing about.
        Some(Ok(g)) if g.state == ToolsState::Unknown && g.version.is_none() => return list,
        Some(Ok(g)) => {
            let mut line = row()
                .gap(4.0)
                .child(text(summary(g)).font(k.ty.ui).color(k.c.text_base));
            if g.version_status.is_some_and(|v| v.is_outdated()) {
                line = line.child(text("· Outdated").font(k.ty.ui).color(k.c.warning.fg));
            }
            line.help(details(g))
        }
    };
    let install = view
        .and_then(Cached::ok)
        .and_then(|g| install_button(r, s, g, k));
    let value = with_action(value, install);
    list.item_el("Guest tools", value.key("guest-tools"))
}

/// "Running · 12.3.0", "Not running", "Not installed".
pub fn summary(g: &GuestStatus) -> String {
    match (&g.version, g.state) {
        (Some(v), ToolsState::Running | ToolsState::Installed | ToolsState::NotRunning) => {
            format!("{} · {v}", g.state.label())
        }
        _ => g.state.label().to_owned(),
    }
}

/// The tooltip: "VMware Tools 12.3.0", its standing, and the guest's hostname and OS.
pub fn details(g: &GuestStatus) -> String {
    let mut lines = vec![match &g.version {
        Some(v) => format!("{} {v}", g.kind.label()),
        None => format!("{}: {}", g.kind.label(), g.state.label().to_lowercase()),
    }];
    if let Some(v) = g.version_status {
        lines.push(v.label().to_owned());
    }
    if g.state == ToolsState::Installed {
        lines.push("The platform doesn't say whether they're running".into());
    }
    if let Some(h) = &g.hostname {
        lines.push(format!("Hostname: {h}"));
    }
    if let Some(os) = &g.os {
        lines.push(format!("Reported OS: {os}"));
    }
    lines.join("\n")
}

/// The VM whose picture the window shows now, if one should refresh: the inspector shows a
/// running VM with Details open, on a platform with pictures.
fn wanted(s: &State) -> Option<ObjectRef> {
    if !s.ui.inspector.is_open() || !crate::view::is_open(s, Section::Details) {
        return None;
    }
    let r = s.selected()?;
    let support = s.app.platform(r.vm.r#ref.conn)?.guest.as_ref()?;
    (support.thumbnails && r.vm.power == PowerState::On).then(|| r.vm.r#ref.clone())
}

/// Hands a new picture of the shown VM to the pixels, as the engine decoded it: no copy, no
/// decoding here. True when it changed.
pub fn sync(s: &mut State) -> bool {
    let Some(vm) = s.selected().map(|r| r.vm.r#ref.clone()) else {
        return false;
    };
    let Some(t) = s.app.thumbnail(&vm).and_then(|v| v.image.clone()) else {
        return false;
    };
    if showing(s, &vm, &t) {
        return false;
    }
    s.ui.guest
        .pixels
        .set_shared(t.width, t.height, t.bytes.clone());
    s.ui.guest.shown = Some((vm, t.bytes));
    true
}

/// From `AppSpec::poll`: shows new pictures, and asks for the next one when it's due while
/// the picture is on screen. True when the view needs to run again.
pub fn poll(s: &mut State, now: Instant, tx: &mut Tx) -> bool {
    let changed = sync(s);
    let shown = tx.window_visible() && s.ui.guest.focused;
    let Some(vm) = wanted(s).filter(|_| shown) else {
        crate::wake(tx, crate::Wake::Guest, None);
        return changed;
    };
    let has_image = s.app.thumbnail(&vm).is_some_and(|v| v.image.is_some());
    let every = if has_image {
        THUMBNAIL_REFRESH
    } else {
        THUMBNAIL_FIRST_RETRY
    };
    let last =
        s.ui.guest
            .asked
            .as_ref()
            .filter(|(v, _)| v == &vm)
            .map(|(_, at)| *at);
    let after = match last.map(|at| at + every).filter(|due| *due > now) {
        Some(due) => due - now,
        None => {
            s.dispatch(Command::Load(vm.clone(), Facet::Thumbnail));
            s.ui.guest.asked = Some((vm, now));
            every
        }
    };
    crate::wake(tx, crate::Wake::Guest, Some(after));
    changed
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::testing::{SIZE, rt};

    /// Cloud Director answering "no picture yet" leaves a still frame where the picture goes,
    /// and the window comes to rest while it keeps answering that way.
    #[test]
    fn no_picture_yet_comes_to_rest() {
        let mut rt = rt(None, SIZE);
        crate::scenes::fill_details(&mut rt.state);
        let vm = rt.state.selected().unwrap().vm.r#ref.clone();
        let mut app = (*rt.state.app).clone();
        app.vm_mut(&vm).thumbnail.as_mut().unwrap().image = None;
        rt.state.set_app(Arc::new(app));
        rt.invalidate();
        for _ in 0..3 {
            rt.frame(1.0);
        }
        assert!(rt.find("guest-thumb").is_some() && rt.find("guest-thumb-loading").is_none());
        assert!(!rt.frame(1.0 / 60.0), "nothing moves: the window can sleep");
    }

    /// A running VM that shows while the window is in the background isn't asked for its picture
    /// until the window is focused again: a still frame meanwhile, and the window comes to rest.
    #[test]
    fn not_asked_while_unfocused_comes_to_rest() {
        let mut rt = rt(None, SIZE);
        crate::scenes::fill_details(&mut rt.state);
        rt.state.ui.guest.focused = false;
        let vm = rt.state.selected().unwrap().vm.r#ref.clone();
        let mut app = (*rt.state.app).clone();
        app.vm_mut(&vm).thumbnail = None;
        rt.state.set_app(Arc::new(app));
        rt.invalidate();
        for _ in 0..3 {
            rt.frame(1.0);
        }
        assert!(rt.find("guest-thumb").is_some() && rt.find("guest-thumb-loading").is_none());
        assert!(!rt.frame(1.0 / 60.0), "nothing moves: the window can sleep");
    }
}
