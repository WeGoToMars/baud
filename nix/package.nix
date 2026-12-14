{
  lib,
  rustPlatform,
  pkg-config,
  makeWrapper,
  fontconfig,
  libxkbcommon,
  libx11,
  libxcursor,
  libxi,
  libxrandr,
  libxcb,
  libxext,
  libxfixes,
  libxrender,
  vulkan-loader,
  wayland,
  xdg-utils,
}:
let
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
  cargoLock = lib.importTOML (root + "/Cargo.lock");

  # Rune is pinned to one git commit, so every crate from it shares one source hash.
  runeHash = "sha256-s6C3Hyj9fHvX0f0M1EiSVmWtn4+kt4+5re8YCX9TsXk=";
  runeCrates = builtins.filter (
    pkg: lib.hasPrefix "git+https://github.com/anomalyco/rune" (pkg.source or "")
  ) cargoLock.package;
  runeCrate = lib.findFirst (
    pkg: pkg.name == "rune"
  ) (throw "rune missing from Cargo.lock") runeCrates;
  runeHashes = builtins.listToAttrs (
    map (pkg: {
      name = "${pkg.name}-${pkg.version}";
      value = runeHash;
    }) runeCrates
  );

  runtimeLibs = [
    fontconfig
    libxkbcommon
    libx11
    libxcursor
    libxi
    libxrandr
    libxcb
    libxext
    libxfixes
    libxrender
    vulkan-loader
    wayland
  ];
in
rustPlatform.buildRustPackage {
  pname = "baud";
  version = cargoToml.workspace.package.version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/apps")
      (root + "/crates")
      (root + "/assets/icon.png")
      (root + "/assets/icon.svg")
      (root + "/assets/linux/io.github.wegotomars.baud.desktop")
    ];
  };

  cargoLock = {
    lockFile = root + "/Cargo.lock";
    outputHashes = runeHashes;
  };

  cargoBuildFlags = [
    "-p"
    "baud"
  ];

  # rune-text embeds default fonts via a workspace-relative path (../../../rune/assets), while
  # importCargoLock unpacks each git workspace crate as <name>-<version>.
  postPatch = ''
    ln -sfn "rune-${runeCrate.version}" "$cargoDepsCopy/rune"
  '';

  # Workspace tests expect Vulkan lavapipe and an in-memory credential store, covered by CI.
  doCheck = false;

  # fontique loads fontconfig via dlopen; keeping it dynamic avoids hard-linking the build path.
  RUST_FONTCONFIG_DLOPEN = "1";

  nativeBuildInputs = [
    makeWrapper
    pkg-config
  ];

  # x11-dl reads libdir from pkg-config at build time; the same libraries stay in RUNPATH below.
  buildInputs = runtimeLibs;

  postInstall = ''
    install -Dm644 assets/linux/io.github.wegotomars.baud.desktop \
      "$out/share/applications/io.github.wegotomars.baud.desktop"
    install -Dm644 assets/icon.png \
      "$out/share/icons/hicolor/512x512/apps/io.github.wegotomars.baud.png"
    install -Dm644 assets/icon.svg \
      "$out/share/icons/hicolor/scalable/apps/io.github.wegotomars.baud.svg"
  '';

  # Patch dlopened libraries into RUNPATH rather than wrapping LD_LIBRARY_PATH so child processes
  # such as ffmpeg keep using system libraries.
  postFixup = ''
    patchelf --add-rpath "${lib.makeLibraryPath runtimeLibs}" "$out/bin/baud"
    wrapProgram "$out/bin/baud" \
      --suffix PATH : "${lib.makeBinPath [ xdg-utils ]}"
  '';

  meta = {
    description = "Native desktop manager for virtual machines on Cloud Director, Proxmox VE and vSphere";
    homepage = "https://github.com/WeGoToMars/baud";
    license = lib.licenses.mit;
    mainProgram = "baud";
    platforms = lib.platforms.linux;
  };
}
