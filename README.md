<img src="assets/icon.svg" width="64" height="64" alt="">

# baud

Native desktop VM manager for **VMware Cloud Director**, **Proxmox VE**, and **vSphere**, built in Rust on [Rune](https://github.com/anomalyco/rune) for macOS, Windows, and Linux.

## Features

- **Unified inventory**: Manage VMs, containers, vApps, and pools across all connections in one table.
- **Power and snapshots**: Control power states and take, revert, or delete snapshots.
- **Hardware**: Edit CPUs, memory, disks, and the guest OS type, and expose hardware virtualization for a nested hypervisor such as ESXi.
- **Built-in console**: View and interact in the main window, pop-outs, or picture-in-picture; capture screenshots and screen recordings.
- **Console tabs**: Keep several live consoles in one window as tabs, and move them between windows without reconnecting.
- **Clipboard**: Send text to the guest or copy the latest text it shared. If clipboard sharing is disabled, use **Type text** to send keystrokes.
- **Console links**: Open `vmrc://` links from Cloud Director's "Launch VM Remote Console" and the ESXi Host Client's "Launch remote console".
- **Provisioning**: Create VMs from scratch, ISOs, disk images, or OVF/OVA packages (with size and property options on Cloud Director and vSphere), and upload ISOs.
- **Monitoring and notes**: Track live tasks, history, resource usage, guest tools, and Markdown notes.
- **Security**: Credentials are stored in the OS keychain or read from files you name, never from the config itself.
- **MCP server**: Optional local agent endpoint (`127.0.0.1`) with per-action, per-connection, and per-VM approvals.

## Supported platforms

- [VMware Cloud Director](docs/vCD.md) (10.6+ / API 39.1)
- [Proxmox VE](docs/PVE.md) (8.x)
- [vSphere](docs/vSphere.md) (7.0+, vCenter and standalone ESXi)

## Installing

Download a release for macOS, Windows or Linux, or install it with Nix: see [INSTALL.md](INSTALL.md).

## Building and running

Requires Rust `1.99+` (edition 2024) and a C toolchain; `ffmpeg` is optional for video recording.

```sh
cargo run -p baud                      # run with saved connections
cargo run -p baud -- demo              # run with built-in offline demo (debug builds)
cargo build --profile local -p baud    # close to a release, faster to build
cargo build --release -p baud          # build release binary (slow)
cargo test --workspace                 # run tests
```

## Configuration

Settings and connection profiles are stored in `connections.toml` (override with `BAUD_CONFIG_FILE`):

| OS | Path |
|---|---|
| macOS | `~/Library/Application Support/baud/connections.toml` |
| Linux | `~/.config/baud/connections.toml` |
| Windows | `%APPDATA%\baud\connections.toml` |

```toml
[[connection]]
name = "Lab"
kind = "vcd"
endpoint = "https://vcloud.example.com/"
org = "MyOrg"
user = "alice"
password_file = "~/.secrets/vcd-password"   # optional; otherwise uses OS keychain

[[connection]]
name = "PVE"
kind = "proxmox"
endpoint = "https://pve.example.com:8006/"
token_id = "baud@pve!desktop"
fingerprint = "AB:CD:…"                       # optional; SHA-256 certificate pin

[[connection]]
name = "vCenter"
kind = "vsphere"
endpoint = "https://vcenter.example.com/"
user = "administrator@vsphere.local"
```

- **Secrets**: Stored in the OS keychain or referenced via `password_file` / `secret_file` (inline passwords are rejected).
- **Capture & favorites**: Stored in `[capture]` and `[favorites]` in `connections.toml` and managed in the UI.
- **vmrc:// links**: Opened by baud when no other app handles them. If another app (such as VMware Remote Console) does, baud asks at each launch until you choose, and saves the choice in `[links]`. Builds made with `cargo build` never claim the links on their own. Change this in **About baud** (the app menu on macOS, the bottom of the sidebar elsewhere).
- **Update check**: **About baud** checks GitHub for a newer release each time it opens.
- **Logs**: Written to `baud.log` in `~/Library/Logs/baud` (macOS), `%LOCALAPPDATA%\baud\Logs` (Windows), or `~/.local/state/baud/logs` (Linux); filter with `BAUD_LOG`.

## Console windows and tabs

A console you open from the machine list opens in the main window. Its toolbar moves it to picture-in-picture, to a pop-out window, or into a tab with **Open in a tab**: beside the only pop-out, into one you pick when there are several, or into a new pop-out when there are none. Opening a console that's already open shows it. Up to four consoles can be open outside the main window.

- **Switch**: Click a tab, or press ⌘⇧] and ⌘⇧[ on macOS, or Ctrl+Page Down and Ctrl+Page Up on Windows and Linux. Drag a tab to reorder it.
- **Move**: Right-click a tab (or press the Menu key or Shift+F10) for **Move to new window**, **Move to** another pop-out, **Picture in picture**, **Return to main window**, or **Close**. A move keeps the connection and any recording. Opening another console while the main window is recording moves the recording to its own window. A console from a `vmrc://` link that opened in a window of its own can't go to the main window.
- **Close**: Closing a pop-out with more than one live console, or with a recording, asks first. **Cancel** leaves them all running.
- **Background tabs**: Their connections, recordings, clipboard text, and typing carry on. Only the tab shown gets your keys and pointer.
- **Send all keys to the machine** (in **Console view options**): The system's shortcuts go to the guest too (⌘Tab, ⌘Space, and ⌘Q on macOS; Alt+Tab and the Windows or Super key on Windows and Linux), with the window's keys and the tab keys. Switch tabs with the pointer. On macOS, allow baud in **System Settings → Privacy & Security → Accessibility** first; some Linux desktops ask first, and others keep their own shortcuts.
- **Keep Computer Awake** (in **Capture options**): Off by default. While a console records, the computer doesn't sleep when idle; the display can still sleep and the screen can still lock. Saved as `keep_awake` in `[capture]`.

## Agent access (MCP)

Off by default. Enable in **Agents → Setup** (or `[mcp] enabled = true`) to serve Streamable HTTP at `http://127.0.0.1:2283/mcp` with a keychain-backed bearer token (`[mcp] token_file` for scripts). Setup generates snippets for Claude Code, Codex, Antigravity, OpenCode, and generic `mcp.json`.

| Mode | Read | Write | Destructive / Consoles |
|---|---|---|---|
| **Read only** | Allowed | Blocked | Blocked |
| **Ask every time** (default) | Allowed | Asks | Asks |
| **Approve most** | Allowed | Allowed | Asks |
| **Full access** | Allowed | Allowed | Allowed |

Configure global, per-connection, per-VM, and per-action rules in **Agents → Permissions**, and inspect or approve live calls in **Agents → Calls**. A rule you add to the file by hand while baud runs is kept, and applies at the next launch.

To adjust how fast an agent types, select a machine in **Agents → Permissions**.

## License

MIT
