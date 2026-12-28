{
  lib,
  rustPlatform,
  makeWrapper,
  fontconfig,
  icu,
  libglvnd,
  libxkbcommon,
  libx11,
  libxcb,
  vulkan-loader,
  wayland,
  xdg-utils,
}:
let
  root = ../.;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
  cargoLock = lib.importTOML (root + "/Cargo.lock");

  # Rune is pinned to one git commit, so every crate from it shares one source hash.
  runeHash = "sha256-CBBLg1cH/NNqNpjvurJNSiK91sqPT0608eeRqPzVEqI=";
  runeCrates = builtins.filter (
    pkg: lib.hasPrefix "git+https://github.com/anomalyco/rune" (pkg.source or "")
  ) cargoLock.package;
  runeHashes = builtins.listToAttrs (
    map (pkg: {
      name = "${pkg.name}-${pkg.version}";
      value = runeHash;
    }) runeCrates
  );

  # Opened at run time. libglvnd supplies libEGL for the GLES fallback; ICU breaks Thai, Lao,
  # Khmer, Burmese and Japanese text into words and sorts names by locale. On X11, Rune talks to
  # the server through libxcb and uses libX11 only for input methods.
  runtimeLibs = [
    fontconfig
    icu
    libglvnd
    libxkbcommon
    libx11
    libxcb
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

  # Lets baud take vmrc:// links, or ask to, when it starts, as the released builds do.
  env.BAUD_OFFICIAL_BUILD = "1";

  # Workspace tests expect Vulkan lavapipe and an in-memory credential store, covered by CI.
  doCheck = false;

  nativeBuildInputs = [ makeWrapper ];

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

  # The dev shell puts the same libraries on LD_LIBRARY_PATH.
  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Native desktop manager for virtual machines on Cloud Director, Proxmox VE and vSphere";
    homepage = "https://github.com/WeGoToMars/baud";
    license = lib.licenses.mit;
    mainProgram = "baud";
    platforms = lib.platforms.linux;
  };
}
