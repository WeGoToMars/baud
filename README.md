<img src="assets/icon.svg" width="64" height="64" alt="">

# baud

Native desktop VM manager for **VMware Cloud Director**, **Proxmox VE**, and **vSphere**, built in Rust on [Rune](https://github.com/anomalyco/rune) for macOS, Windows, and Linux.

## Features

- **Unified inventory**: Manage VMs, containers, vApps, and pools across all connections in one table.
- **Power and snapshots**: Control power states and take, revert, or delete snapshots.
- **Hardware**: Edit CPUs, memory, disks, and the guest OS type, and expose hardware virtualization for a nested hypervisor such as ESXi.
- **Built-in console**: View and interact in the main window, pop-outs, or picture-in-picture; capture PNGs and MP4s (`ffmpeg`).
- **Clipboard**: Send text to the guest or copy the latest text it shared. If clipboard sharing is disabled, use **Type text** to send keystrokes.
- **Console links**: Open `vmrc://` links from Cloud Director's "Launch VM Remote Console" and the ESXi Host Client's "Launch remote console". A VM in a saved vSphere connection opens from its row; any other console opens in its own window.
- **Provisioning**: Create VMs from scratch, ISOs, disk images, or OVF/OVA packages (with size and property options on Cloud Director and vSphere), and upload ISOs.
- **Monitoring and notes**: Track live tasks, history, resource usage, guest tools, and Markdown notes.
- **Security**: OS keychain or external secret files (never inline passwords), plus OS TLS trust or SHA-256 certificate pinning.
- **MCP server**: Optional local agent endpoint (`127.0.0.1`) with per-action, per-connection, and per-VM approvals.

## Supported platforms

- [VMware Cloud Director](docs/vCD.md) (10.6+ / API 39.1)
- [Proxmox VE](docs/PVE.md) (8.x)
- [vSphere](docs/vSphere.md) (7.0+, vCenter and standalone ESXi)

## Building and running

Requires Rust `1.99+` (edition 2024) and a C toolchain; `ffmpeg` is optional for video recording.

```sh
cargo run -p baud               # run with saved connections
cargo run -p baud -- demo       # run with built-in offline demo (debug builds)
cargo build --release -p baud   # build release binary
cargo test --workspace          # run tests
```

### Nix and NixOS

The flake builds baud from source for x86_64 and aarch64 Linux. Pin a release by its tag:

```sh
nix run github:WeGoToMars/baud/v0.3.0          # run a release
nix profile add github:WeGoToMars/baud/v0.3.0  # install it
```

In a NixOS flake:

```nix
inputs.baud.url = "github:WeGoToMars/baud/v0.3.0";

# in a module
environment.systemPackages = [ inputs.baud.packages.${pkgs.stdenv.hostPlatform.system}.default ];
```

The package builds with the flake's own nixpkgs. To build it with yours instead, add `inputs.baud.overlays.default` to `nixpkgs.overlays` and install `pkgs.baud`; your nixpkgs then needs the Rust version above.

From a checkout, `nix build` leaves baud in `result/bin/baud`, and `nix develop` opens a shell for the cargo commands above, with Rust and, on Linux, the libraries baud loads.

### Alpine and other musl-based Linux

There are no prebuilt musl packages; building from source is best effort. Install Rust (with `rustup`) and `build-base`, build with musl linked dynamically (baud opens its graphics and windowing libraries at run time), and install those libraries:

```sh
RUSTFLAGS="-C target-feature=-crt-static" cargo build --release --locked -p baud
apk add libgcc vulkan-loader mesa-vulkan-intel libx11 libxcb libxkbcommon-x11 wayland-libs-client
```

Replace `mesa-vulkan-intel` with your GPU's driver: `mesa-vulkan-ati` for AMD, `mesa-vulkan-nouveau` for NVIDIA, or `mesa-vulkan-swrast` without a GPU. Saving passwords needs a keyring such as GNOME Keyring or KWallet, and the file picker needs `xdg-desktop-portal`.

## Configuration

Settings and connection profiles live in `connections.toml` (override with `BAUD_CONFIG_FILE`):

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
- **vmrc:// links**: Opened by baud when no other app opens them. If another app (such as VMware Remote Console) has them, baud asks at each launch until you choose, and saves the choice in `[links]`. Change it in **About baud** (the app menu on macOS, the foot of the sidebar elsewhere).
- **Update check**: **About baud** checks GitHub for a newer release each time it opens, sending only baud's user agent.
- **Logs**: Written to `baud.log` in `~/Library/Logs/baud` (macOS), `%LOCALAPPDATA%\baud\Logs` (Windows), or `~/.local/state/baud/logs` (Linux); filter with `BAUD_LOG`.

## Agent access (MCP)

Off by default. Enable in **Agents → Setup** (or `[mcp] enabled = true`) to serve Streamable HTTP at `http://127.0.0.1:2283/mcp` with a keychain-backed bearer token (`[mcp] token_file` for scripts). Setup generates snippets for Claude Code, Codex, Antigravity, OpenCode, and generic `mcp.json`.

| Mode | Read | Write | Destructive / Consoles |
|---|---|---|---|
| **Read only** | Allowed | Blocked | Blocked |
| **Ask every time** (default) | Allowed | Asks | Asks |
| **Approve most** | Allowed | Allowed | Asks |
| **Full access** | Allowed | Allowed | Allowed |

Configure global, per-connection, per-VM, and per-action rules in **Agents → Permissions**, and inspect or approve live calls in **Agents → Calls**.

To adjust how fast an agent types, select a machine in **Agents → Permissions**.

## License

MIT
