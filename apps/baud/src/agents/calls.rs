//! Calls: every agent call since launch, newest first, under the asks waiting for the
//! owner. A selected call shows how it was permitted and how long it took, with Stop while it
//! runs. It also shows the screenshot it returned, and for `console_act` the one before.
//! Details holds its parameters, with typed text masked, and what the agent got back. Allow from now on ▾ and Block ▾
//! write rules for the call's own keys, where they'd change what it gets.

use std::sync::Arc;
use std::time::{Duration, Instant};

use rune::{Align, Cursor, El, Pixels, ScrollSpec, SurfaceFit, col, el, row, text};
use rune_kit::shell::{RowStatus, SidebarRow};
use rune_kit::{
    Button, ButtonVariant, Collapsible, ImageZoom, Kit, Link, Menu, MenuItem, Preview, TextInput,
};

use crate::State;
use crate::mcp::asks::AskState;
use crate::mcp::calls::{Call, Png, Status};
use crate::mcp::permit::key_label;
use crate::mcp::policy::{self, Decision, Key, Scope, Source, Value, decide};

pub fn tab(s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let asks = s.mcp.asks.list();
    let cards: Vec<El> = (asks.iter())
        .map(|(ask, state)| super::ask::card(s, ask, state, k, layer))
        .collect();
    let calls = s.mcp.calls.list();
    let running = calls.iter().any(|c| c.took.is_none());
    let search = TextInput::new(&s.mcp.window.search)
        .label("Search calls")
        .placeholder("Action, machine, client or status")
        .on_edit(|s: &mut State| &mut s.mcp.window.search)
        .build(k)
        .key("calls-search");
    let stop_all = Button::new("Stop all")
        .variant(ButtonVariant::Ghost)
        .disabled(!running)
        .on_press(|s: &mut State| s.mcp.calls.stop_all(true));
    let clear = Button::new("Clear")
        .variant(ButtonVariant::Ghost)
        .on_press(|s: &mut State| s.mcp.calls.clear());
    let toolbar = row()
        .key("calls-toolbar")
        .w_full()
        .gap(8.0)
        .center_y()
        .child(el().grow(1.0).child(search))
        .child(stop_all.build(k).key("calls-stop-all"))
        .child(clear.build(k).key("calls-clear"));
    let query = s.mcp.window.search.text.to_lowercase();
    let shown: Vec<&Call> = calls.iter().rev().filter(|c| matches(c, &query)).collect();
    let selected = s.mcp.window.selected;
    let muted = |line: &str| text(line.to_owned()).font(k.ty.small).color(k.c.text_muted);
    let no_match = shown
        .is_empty()
        .then(|| muted("No calls match.").padding(8.0));
    let list = col()
        .key("calls-list")
        .role("list")
        .label("Calls")
        .w(300.0)
        .h_full()
        .gap(2.0)
        .scroll(ScrollSpec::default())
        .children(shown.iter().map(|c| list_row(c, selected == Some(c.id), k)))
        .children(no_match);
    let detail = shown.iter().find(|c| Some(c.id) == selected);
    let detail = detail.map_or_else(
        || {
            let pick = muted("Select a call to see what it did.").wrap();
            col().grow(1.0).pt(8.0).child(pick)
        },
        |c| details(s, c, k, layer),
    );
    let body = match calls.is_empty() {
        true => none_yet(s, k),
        false => row()
            .key("calls-body")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .gap(12.0)
            .child(list)
            .child(detail),
    };
    col()
        .key("calls")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(12.0)
        .pb(12.0)
        .gap(10.0)
        .child(toolbar)
        .children(cards)
        .child(body)
}

/// Calls before the first: what it takes for one to show, and a link to Setup.
fn none_yet(s: &State, k: &Kit) -> El {
    let line = match s.mcp.port() {
        Some(_) => "When an agent calls baud, its calls show here.",
        None => "Turn the agent server on, then connect an agent.",
    };
    let setup = Link::new("Set up an agent")
        .on_press(|s: &mut State| s.mcp.window.tab = super::Tab::Setup)
        .build(k)
        .key("calls-setup");
    col()
        .key("calls-none")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .center()
        .gap(6.0)
        .child(
            text("No calls yet")
                .font(k.ty.ui_medium)
                .color(k.c.text_base),
        )
        .child(
            text(line)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap()
                .max_w(420.0)
                .align(Align::Center),
        )
        .child(el().pt(8.0).child(setup))
}

/// Whether `c` matches the search: what it did and to which machine, its client or status.
fn matches(c: &Call, query: &str) -> bool {
    let fields = [&*c.action, &c.client, c.status.label()];
    query.is_empty() || fields.into_iter().any(|f| f.to_lowercase().contains(query))
}

fn list_row(c: &Call, selected: bool, k: &Kit) -> El {
    let id = c.id;
    let how = c.permitted.as_deref().unwrap_or("");
    let mut r = SidebarRow::new(&c.action)
        .height(45.0)
        .subtitle(format!("{} · {} · {how}", c.status.label(), c.client))
        .detail(took(c))
        .selected(selected)
        .on_select(move |s: &mut State, _| {
            s.mcp.window.selected = Some(id);
            s.mcp.window.call_menu = None;
        });
    r = match c.status {
        Status::Running if c.took.is_none() => r.status(RowStatus::Busy),
        Status::Waiting => r.status(RowStatus::Attention),
        Status::Failed | Status::Blocked | Status::Denied => r.subtitle_color(k.c.danger.fg),
        _ => r,
    };
    r.build(k).key(format!("call/{id}"))
}

fn took(c: &Call) -> String {
    let local = crate::format::local(c.at);
    match c.took {
        Some(d) if d < Duration::from_secs(1) => format!("{} ms", d.as_millis()),
        Some(d) => format!("{:.1} s", d.as_secs_f64()),
        None => format!("{:02}:{:02}:{:02}", local.hour, local.minute, local.second),
    }
}

/// A selected call: what it was and how it went. Its parameters and what the agent got are
/// tucked under Details, since they matter only when looking into what an agent did.
fn details(s: &State, c: &Call, k: &Kit, layer: &mut Vec<El>) -> El {
    let id = c.id;
    let local = crate::format::local(c.at);
    let facts = [
        ("Status", c.status.label().to_owned()),
        ("Client", c.client.clone()),
        ("Permission", c.permitted.clone().unwrap_or_default()),
        (
            "Started",
            format!("{:02}:{:02}:{:02}", local.hour, local.minute, local.second),
        ),
        ("Took", c.took.map_or("still running".into(), |_| took(c))),
    ];
    let fact = |(name, value): (&str, String)| {
        row()
            .gap(8.0)
            .child(text(name).font(k.ty.small).color(k.c.text_muted).w(80.0))
            .child(text(value).font(k.ty.small).wrap().selectable(true))
    };
    let block = |title: &str, body: &str| {
        col()
            .gap(4.0)
            .child(text(title.to_owned()).font(k.ty.ui_medium))
            .child(
                text(body.to_owned())
                    .font(k.ty.mono)
                    .wrap()
                    .selectable(true),
            )
    };
    let mut d = col()
        .key("call-details")
        .grow(1.0)
        .h_full()
        .gap(12.0)
        .scroll(ScrollSpec::default())
        .child(text(c.action.clone()).font(k.ty.body_medium))
        .children(facts.into_iter().map(fact));
    if c.took.is_none() {
        let stop = Button::new("Stop")
            .variant(ButtonVariant::Danger)
            .on_press(move |s: &mut State| s.mcp.calls.stop(id));
        d = d.child(stop.build(k).key("call-stop"));
    }
    if let Some(menus) = rule_menus(s, c, k, layer) {
        d = d.child(menus);
    }
    let titles = ["Screenshot before", "Screenshot returned"];
    d = d.children((0..2).filter_map(|i| picture(s, i, titles[i], k)));
    let mut more = Collapsible::new("Details", s.mcp.window.details)
        .arrow_always()
        .on_toggle(|s: &mut State| s.mcp.window.details ^= true)
        .child(block("Parameters", &c.params).pt(4.0));
    if let Some(result) = &c.result {
        more = more.child(block("Result", result).pt(12.0));
    }
    d.child(more.build(k).key("call-more"))
}

/// The selected call's screenshots, decoded to draw: the one before, then the one returned.
#[derive(Default)]
pub struct Shots {
    pictures: [Picture; 2],
    /// The one shown full size over the window.
    full: Option<usize>,
    zoom: ImageZoom,
}

#[derive(Default)]
struct Picture {
    pixels: Pixels,
    /// The screenshot `pixels` holds.
    png: Option<Png>,
}

impl Picture {
    /// Holds `png`, decoded, unless it holds it already. True when that changed.
    fn show(&mut self, png: Option<Png>) -> bool {
        let same = match (&self.png, &png) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if same {
            return false;
        }
        self.pixels = match &png {
            // An image that doesn't decode shows as an empty frame, once.
            Some(png) => {
                let (w, h, rgba) = rgba(png).unwrap_or((1, 1, vec![0; 4]));
                Pixels::from_rgba(w, h, rgba)
            }
            None => Pixels::default(),
        };
        self.png = png;
        true
    }
}

/// A screenshot as `console::png` writes it, 8-bit RGBA, decoded.
fn rgba(png: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(png))
        .read_info()
        .ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut rgba).ok()?;
    rgba.truncate(frame.buffer_size());
    (frame.color_type == png::ColorType::Rgba).then_some((frame.width, frame.height, rgba))
}

/// The window's poll: holds the screenshots of the call whose details show, and steps the
/// full-size view's zoom. True when the view needs to run again.
pub fn poll(s: &mut State, now: f64, tx: &mut rune::Tx) -> bool {
    let w = &s.mcp.window;
    let selected = w.selected.filter(|_| w.tab == super::Tab::Calls);
    let pngs = selected.map(|id| s.mcp.calls.shots(id)).unwrap_or_default();
    let shots = &mut s.mcp.window.shots;
    let mut changed = false;
    for (picture, png) in shots.pictures.iter_mut().zip(pngs) {
        changed |= picture.show(png);
    }
    if changed {
        shots.full = None;
    }
    changed | shots.zoom.poll(now, tx)
}

/// Screenshot `i` of the selected call, within the panel's width and never upscaled; a click
/// shows it full size.
fn picture(s: &State, i: usize, title: &str, k: &Kit) -> Option<El> {
    let p = &s.mcp.window.shots.pictures[i];
    p.png.as_ref()?;
    let (w, h) = p.pixels.size();
    let image = el()
        .key(format!("call-shot/{i}"))
        .w_full()
        .max_w(w as f32)
        .aspect_ratio(w as f32 / h.max(1) as f32)
        .radius(6.0)
        .border(0.5, k.c.border_base)
        .pixels_fit(&p.pixels, SurfaceFit::Fit)
        .cursor(Cursor::Pointer)
        .role("button")
        .label(format!("{title} at full size"))
        .help("Show at full size")
        .on_press(move |s: &mut State| {
            let shots = &mut s.mcp.window.shots;
            shots.zoom.reset();
            shots.full = Some(i);
        });
    let title = text(title.to_owned()).font(k.ty.ui_medium);
    Some(col().gap(4.0).child(title).child(image))
}

/// The screenshot the owner clicked, over the window at full size, as rune-kit previews an
/// image: it zooms and pans, and Escape or a click beside it closes it.
pub fn full_size(s: &State, k: &Kit, reduced_motion: bool) -> Option<El> {
    let shots = &s.mcp.window.shots;
    let p = &shots.pictures[shots.full?];
    p.png.as_ref()?;
    let (w, h) = p.pixels.size();
    let image = el().key("call-shot-full").pixels(&p.pixels);
    let natural = [w as f32, h as f32];
    let preview = Preview::new(|s: &mut State| &mut s.mcp.window.shots.zoom, natural, image)
        .focus_return(format!("call-shot/{}", shots.full?))
        .on_close(|s: &mut State, _| s.mcp.window.shots.full = None);
    Some(preview.build_auto(&shots.zoom, k, reduced_motion))
}

/// Allow from now on ▾, while the call would be blocked or asked about now, and Block ▾, while
/// it wouldn't be blocked. A call that waits for the owner is answered on its card instead.
fn rule_menus(s: &State, c: &Call, k: &Kit, layer: &mut Vec<El>) -> Option<El> {
    let on = c.on.as_ref()?;
    let pending = |id: &String| {
        let asks = s.mcp.asks.list();
        asks.iter()
            .any(|(a, state)| a.id == *id && *state == AskState::Pending)
    };
    if c.status == Status::Waiting && (c.took.is_none() || c.ask.as_ref().is_some_and(pending)) {
        return None;
    }
    // What the same call would get now, without the answers it had.
    let call = policy::Call {
        approved: Vec::new(),
        ..on.clone()
    };
    let now = decide(&call, &mut s.mcp.settings.policy.clone(), Instant::now());
    let mut menus = row().key("call-rules").gap(8.0);
    for value in [Value::Allow, Value::Deny] {
        if now.value() != value {
            menus = menus.child(rule_menu(s, &call, &now, value, k, layer));
        }
    }
    Some(menus)
}

/// The menu that sets the call's keys to `value` (Allow or Deny) on its machine, its
/// connection or everywhere. Allow covers the keys that didn't allow it; Deny covers its own
/// key alone, which blocks it whatever `others` gets. An item that wouldn't change what the
/// call gets, as a closer rule decides, is disabled and names that rule.
fn rule_menu(
    s: &State,
    call: &policy::Call,
    now: &Decision,
    value: Value,
    k: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let keys: Vec<Key> = match value {
        Value::Allow => (now.checks.iter())
            .filter(|c| c.value != Value::Allow)
            .map(|c| c.key)
            .collect(),
        _ => vec![call.key],
    };
    let (name, label, verb) = match value {
        Value::Allow => ("call-allow", "Allow from now on ▾", "Allows"),
        _ => ("call-block", "Block ▾", "Blocks"),
    };
    let named: Vec<String> = keys
        .iter()
        .map(|&k| format!("\"{}\"", key_label(k)))
        .collect();
    let does = format!("{verb} {} from now on", named.join(" and "));
    let open = s.mcp.window.call_menu == Some(value);
    let trigger = Button::new(label)
        .variant(match value {
            Value::Allow => ButtonVariant::Neutral,
            _ => ButtonVariant::Ghost,
        })
        .on_press(move |s: &mut State| {
            let open = s.mcp.window.call_menu == Some(value);
            s.mcp.window.call_menu = (!open).then_some(value);
        })
        .build(k);
    let conn = s.app.connection(call.conn).map_or("", |c| c.name.as_str());
    let mut reaches = Vec::new();
    if let Some(m) = &call.machine
        && let Some(scope) = m.scope()
    {
        reaches.push(("Machine", format!("On {}", m.name), scope));
    }
    reaches.push((
        "Connection",
        format!("On {conn}"),
        Scope::Connection(call.conn),
    ));
    reaches.push(("Everywhere", "Everywhere".into(), Scope::All));
    let mut menu = Menu::new(name)
        .label(label.trim_end_matches(" ▾"))
        .trigger(trigger)
        .open(open)
        .on_close(|s: &mut State| s.mcp.window.call_menu = None);
    for (reach, label, scope) in reaches {
        let mut after = s.mcp.settings.policy.clone();
        for &key in &keys {
            after.put(key, scope.clone(), Some(value), None);
        }
        let then = decide(call, &mut after, Instant::now());
        let item = MenuItem::new(label).key(format!("{name}/{reach}"));
        let item = match then.value() == value {
            true => item.description(does.clone()),
            false => item.disabled(true).description(still(&then, conn)),
        };
        let keys = keys.clone();
        menu = menu.item(item.on_select(move |s: &mut State| {
            s.mcp.window.call_menu = None;
            let p = &mut s.mcp.settings.policy;
            for &key in &keys {
                p.put(key, scope.clone(), Some(value), None);
            }
            let work = p.save();
            crate::mcp::save(s, work);
        }));
    }
    menu.build(k, layer)
}

/// Why a rule at a wider place wouldn't change `d`: the closer rule that decides it.
fn still(d: &Decision, conn: &str) -> String {
    let check = d.checks.iter().max_by_key(|c| c.value);
    let does = match check.map(|c| c.value) {
        Some(Value::Allow) => "allows it",
        Some(Value::Ask) => "asks",
        _ => "blocks it",
    };
    match check.map(|c| &c.source) {
        Some(Source::Rule(Scope::Machine { name, .. })) => {
            format!("The rule on {name} still {does}")
        }
        Some(Source::Rule(Scope::Connection(_))) => format!("The rule on {conn} still {does}"),
        _ => format!("A closer setting still {does}"),
    }
}
