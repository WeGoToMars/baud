# Installing baud

Download baud from the [latest release](https://github.com/WeGoToMars/baud/releases/latest). Every platform has an x86_64 and an ARM64 build.

## macOS

1. Download `baud-aarch64-apple-darwin.zip` (Apple silicon) or `baud-x86_64-apple-darwin.zip` (Intel).
2. Unzip it and move `baud.app` to Applications.
3. The app isn't notarized, so macOS blocks its first launch. Open System Settings → Privacy & Security → Open Anyway, or run:

   ```sh
   xattr -dr com.apple.quarantine /Applications/baud.app
   ```

## Windows

Download `baud-x86_64-pc-windows-msvc.zip` (or `baud-aarch64-pc-windows-msvc.zip` on ARM), unzip it and run `baud.exe`.

## Linux

Install the package for your distribution. It adds baud to the app menu and registers it for `vmrc://` links:

```sh
sudo apt install ./baud-*-unknown-linux-gnu.deb                          # Debian, Ubuntu
sudo dnf install ./baud-*-unknown-linux-gnu.rpm                          # Fedora
sudo zypper install --allow-unsigned-rpm ./baud-*-unknown-linux-gnu.rpm  # openSUSE
```

On other glibc-based distributions, unpack `baud-*-unknown-linux-gnu.tar.gz` and run `baud`.

baud draws on the GPU through Vulkan. Without a Vulkan driver it draws on the CPU, which is slower. Choosing a folder for screenshots and recordings needs `xdg-desktop-portal` 1.8 or newer.

### Nix and NixOS

The flake builds baud from source for x86_64 and aarch64 Linux. Pin a release by its tag:

```sh
nix run github:WeGoToMars/baud/v0.3.1          # run a release
nix profile add github:WeGoToMars/baud/v0.3.1  # install it
```

In a NixOS flake:

```nix
inputs.baud.url = "github:WeGoToMars/baud/v0.3.1";

# in a module
environment.systemPackages = [ inputs.baud.packages.${pkgs.stdenv.hostPlatform.system}.default ];
```

The package builds with the flake's own nixpkgs. To build it with yours instead, add `inputs.baud.overlays.default` to `nixpkgs.overlays` and install `pkgs.baud`; your nixpkgs then needs the Rust version the [README](README.md#building-and-running) names.

From a checkout, `nix build` leaves baud in `result/bin/baud`, and `nix develop` opens a shell for the README's cargo commands, with Rust and, on Linux, the libraries baud loads.

### Alpine and other musl-based Linux

There are no prebuilt musl packages; building from source is best effort. Install Rust (with `rustup`) and `build-base`, build with musl linked dynamically (baud opens its graphics and windowing libraries at run time), and install those libraries:

```sh
RUSTFLAGS="-C target-feature=-crt-static" cargo build --release --locked -p baud
apk add libgcc vulkan-loader mesa-vulkan-intel libx11 libxcb libxkbcommon-x11 wayland-libs-client
```

Replace `mesa-vulkan-intel` with your GPU's driver: `mesa-vulkan-ati` for AMD, `mesa-vulkan-nouveau` for NVIDIA, or `mesa-vulkan-swrast` without a GPU. Saving passwords needs a keyring such as GNOME Keyring or KWallet, and the file picker needs `xdg-desktop-portal`.

## From source

See [Building and running](README.md#building-and-running) in the README.
