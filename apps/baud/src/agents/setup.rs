//! Setup: the server's switch and port, the token, each agent's setup to copy, and the
//! clients seen since launch.

use std::borrow::Cow;
use std::time::Duration;

use rune::{El, ScrollSpec, TextEdit, Transition, Tx, col, el, icon, row, text};
use rune_kit::{
    Button, ButtonVariant, Callout, IconButton, IconButtonMetrics, Kit, SegmentedControl, Switch,
    TextArea, TextAreaMetrics, TextInput, glyphs,
};

use crate::State;

/// How long a copied token stays on the clipboard.
const ON_CLIPBOARD: Duration = Duration::from_secs(120);

/// How long the copy button shows its check, in seconds.
const COPIED: f64 = 1.5;

/// The token as Setup shows it. The view runs every frame, `token_file`'s token is read only
/// to copy, and a shared screen shows the field.
const MASK: &str = "••••••••";

/// The agents to set up, as the picker names them, and where their setup goes.
const AGENTS: [(Snippet, &str, &str); 5] = [
    (Snippet::ClaudeCode, "Claude Code", TERMINAL),
    (Snippet::Codex, "Codex", "Add this to ~/.codex/config.toml."),
    (Snippet::Antigravity, "Antigravity", TERMINAL),
    (Snippet::OpenCode, "OpenCode", TERMINAL),
    (
        Snippet::Json,
        "Other",
        "Add this to the client's MCP settings.",
    ),
];
const TERMINAL: &str = "Run this in a terminal.";

pub fn tab(s: &State, k: &Kit) -> El {
    let settings = &s.mcp.settings;
    let switch = Switch::new(settings.enabled)
        .label("Agent server")
        .on_toggle(|s: &mut State| crate::mcp::set_enabled(s, !s.mcp.settings.enabled))
        .build(k)
        .key("setup-server");
    let port = TextInput::new(&s.mcp.window.port)
        .label("Port")
        .width(Some(90.0))
        .on_edit(|s: &mut State| &mut s.mcp.window.port)
        .on_submit(set_port)
        .build(k)
        .key("setup-port");
    let server = row().gap(12.0).center_y().child(switch).child(port);
    let unreadable = (!settings.unreadable.is_empty()).then(|| {
        let callout = Callout::warning()
            .title("Agents are Read only until you fix the settings file and restart baud")
            .description(settings.unreadable.join("\n"));
        callout.build(k).key("setup-unreadable")
    });

    let from_file = settings
        .token_file
        .as_ref()
        .map(|f| f.display().to_string());
    let token_line = match &from_file {
        Some(file) => format!("The token comes from {file}."),
        None => "Resetting the token signs every client out.".into(),
    };
    // The file is read only when copying: a view runs every frame.
    let have = from_file.is_some() || s.mcp.token().is_some();
    let copy = Button::new("Copy token")
        .disabled(!have)
        .on_press_tx(|s: &mut State, tx| _ = copy_snippet(s, tx, Snippet::Token));
    let reset = Button::new("Reset token")
        .variant(ButtonVariant::Danger)
        .disabled(from_file.is_some())
        .help(from_file.as_ref().map_or("", |_| "Set by a file"))
        .on_press(crate::mcp::reset_token);
    let tokens = row()
        .key("setup-copy")
        .gap(8.0)
        .child(copy.build(k).key("copy/Token"))
        .child(reset.build(k).key("setup-reset"));

    col()
        .key("setup")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .px(20.0)
        .pb(20.0)
        .gap(14.0)
        .scroll(ScrollSpec::default())
        .child(heading("Server", k))
        .child(server)
        .children(unreadable)
        .child(heading("Clients", k))
        .child(
            text(token_line)
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(agent(s, have, k))
        .child(tokens)
        .children(clients(s, k))
}

fn heading(title: &str, k: &Kit) -> El {
    text(title.to_owned()).font(k.ty.body_medium)
}

/// The agent picker, where the picked agent's setup goes, and that setup in a field with its
/// token masked, beside a button that copies it and turns into a check for a while.
fn agent(s: &State, have: bool, k: &Kit) -> El {
    let w = &s.mcp.window;
    let picked = AGENTS.iter().position(|(a, ..)| *a == w.agent).unwrap_or(0);
    let picker = SegmentedControl::new(&AGENTS.map(|(_, name, _)| name), Some(picked))
        .label("Agent")
        .fit()
        .on_pick(|s: &mut State, i, _| {
            s.mcp.window.agent = AGENTS[i].0;
            s.mcp.window.copied = None;
        });
    let shown = shown(s);
    let edit = match w.setup.text == shown {
        true => Cow::Borrowed(&w.setup),
        false => Cow::Owned(TextEdit::new(shown)),
    };
    // Monospace, as a terminal or a config file shows it.
    let mut mono = k.clone();
    mono.metrics.text_area = Some(TextAreaMetrics {
        style: k.ty.mono,
        ..TextAreaMetrics::kit(k)
    });
    let field = TextArea::new(&edit)
        .label("Setup to copy")
        .width(None)
        .auto_grow(1, 12)
        .read_only(true)
        .spellcheck(false)
        .on_edit(field)
        .on_input_copy(|s: &mut State, _, tx| {
            // What the hook returns is copied as is, not as a secret the clipboard drops, and
            // with nothing returned Rune copies the selection: the mask. So copy as the button
            // does, and leave nothing selected for Rune to copy after it.
            let edit = field(s);
            edit.set_caret(edit.focus);
            copy_agent(s, tx);
            None
        })
        .build(&mono)
        .key("setup-command");
    let (glyph, name, label, ink) = match w.copied {
        Some(_) => (&glyphs::CHECK, "copied", "Copied", Some(k.c.success.fg)),
        None => (&glyphs::COPY, "copy", "Copy", None),
    };
    let size = IconButtonMetrics::kit(k).regular.icon;
    let swap = Transition::scale(0.6).allow_small_scale();
    let copy = IconButton::from_el_with(move |rest| {
        let ink = ink.unwrap_or(rest);
        icon(glyph, size).key(name).color(ink).transition(swap)
    })
    .label(label)
    .disabled(!have)
    .on_press_tx(|s: &mut State, tx| copy_agent(s, tx))
    .build(k)
    .key(format!("copy/{:?}", w.agent));
    let hint = AGENTS[picked].2;
    col()
        .key("setup-agent-setup")
        .w_full()
        .gap(8.0)
        .child(picker.build(k).key("setup-agent").self_start())
        .child(text(hint).font(k.ty.small).color(k.c.text_muted).wrap())
        .child(
            row()
                .w_full()
                .gap(8.0)
                .items_start()
                .child(el().grow(1.0).min_w(0.0).child(field))
                .child(copy),
        )
}

/// The clients seen since launch, as they name themselves, each with its last call.
fn clients(s: &State, k: &Kit) -> Vec<El> {
    let mut seen: Vec<(String, String)> = Vec::new();
    for c in s.mcp.calls.list().iter().rev() {
        if !seen.iter().any(|(name, _)| *name == c.client) {
            let last = c.action.clone().unwrap_or_else(|| c.tool.clone());
            seen.push((c.client.clone(), last));
        }
    }
    let line = |(name, last): (String, String)| text(format!("{name}  {last}")).font(k.ty.small);
    seen.into_iter().map(line).collect()
}

/// A new port from Setup's field: kept for the next launch, and a running server moves to it.
fn set_port(s: &mut State, _: &mut Tx) {
    let typed = s.mcp.window.port.text.trim().parse::<u16>();
    let Some(port) = typed.ok().filter(|&p| p != 0) else {
        let text = "A port is a number from 1 to 65535.".to_owned();
        s.dispatch(baud_engine::Command::Notify(
            baud_engine::NoticeKind::Error,
            text,
        ));
        return;
    };
    s.mcp.settings.port = port;
    if s.mcp.settings.enabled {
        crate::mcp::start(s);
    }
    let work = s.mcp.settings.save_server();
    s.off_thread("Couldn't save the settings for agents", work);
}

/// What Setup copies: the token, or an agent's setup with it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Snippet {
    Token,
    #[default]
    ClaudeCode,
    Codex,
    Antigravity,
    OpenCode,
    Json,
}

/// `snippet` for the server on `port`, with `token` in it.
fn snippet(snippet: Snippet, port: u16, token: &str) -> String {
    let url = format!("http://127.0.0.1:{port}/mcp");
    match snippet {
        Snippet::Token => token.to_owned(),
        Snippet::ClaudeCode => format!(
            "claude mcp add --transport http baud {url} --header \"Authorization: Bearer {token}\""
        ),
        // baud asks the owner itself, so Codex needn't ask again: without this, `codex exec`
        // refuses the tools marked destructive, such as console_act.
        Snippet::Codex => format!(
            "[mcp_servers.baud]\nurl = \"{url}\"\nhttp_headers = {{ Authorization = \"Bearer {token}\" }}\ndefault_tools_approval_mode = \"approve\"\n"
        ),
        Snippet::Antigravity => {
            format!("agy mcp add --header \"Authorization: Bearer {token}\" baud {url}")
        }
        // In the user's own config: a project's opencode.json, which may be committed, never
        // gets the token.
        Snippet::OpenCode => format!(
            "opencode mcp add --global --url {url} --header \"Authorization=Bearer {token}\" baud"
        ),
        Snippet::Json => format!(
            "{:#}",
            serde_json::json!({"mcpServers": {"baud": {
                "type": "http",
                "url": url,
                "headers": {"Authorization": format!("Bearer {token}")},
            }}})
        ),
    }
}

/// The picked agent's setup with the token masked, as Setup's field shows it: without Codex's
/// closing newline, which would show as an empty last line.
fn shown(s: &State) -> String {
    let shown = snippet(s.mcp.window.agent, s.mcp.settings.port, MASK);
    shown.trim_end().to_owned()
}

/// Setup's field, caught up with the pick and the port before the runtime moves its caret: the
/// view shows what [`shown`] gives in the meantime.
fn field(s: &mut State) -> &mut TextEdit {
    let shown = shown(s);
    let edit = &mut s.mcp.window.setup;
    if edit.text != shown {
        *edit = TextEdit::new(shown);
    }
    edit
}

/// The token agents send: the keychain's, or the one in `token_file`.
fn token(s: &State) -> Option<String> {
    match &s.mcp.settings.token_file {
        Some(file) => crate::config::mcp::read_token(file).ok(),
        None => s.mcp.token().map(str::to_owned),
    }
}

/// Copies `snippet` with the token in it, as a secret the clipboard drops after a while. False
/// when there's no token to put in it.
fn copy_snippet(s: &mut State, tx: &mut Tx, which: Snippet) -> bool {
    let Some(token) = token(s) else { return false };
    tx.copy_secret(snippet(which, s.mcp.settings.port, &token), ON_CLIPBOARD);
    true
}

/// Copies the picked agent's setup, and its button shows a check for a while.
fn copy_agent(s: &mut State, tx: &mut Tx) {
    if copy_snippet(s, tx, s.mcp.window.agent) {
        let due = tx.clock() + COPIED;
        s.mcp.window.copied = Some(due);
        tx.wake_at(due);
    }
}

/// The window's poll: the copy button's check turns back once its time is up, and moves as it
/// does, as a poll's changes otherwise land at once. True when it did.
pub fn poll(s: &mut State, now: f64, tx: &mut Tx) -> bool {
    let w = &mut s.mcp.window;
    if w.copied.is_none_or(|due| now < due) {
        return false;
    }
    w.copied = None;
    tx.animated();
    true
}
