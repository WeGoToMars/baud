{
  description = "Native desktop manager for virtual machines on Cloud Director, Proxmox VE and vSphere";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      devSystems = linuxSystems ++ [
        "aarch64-darwin"
      ];
      forSystems = systems: f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forSystems linuxSystems (pkgs: rec {
        baud = pkgs.callPackage ./nix/package.nix { };
        default = baud;
      });

      checks = forSystems linuxSystems (pkgs: {
        baud = self.packages.${pkgs.stdenv.hostPlatform.system}.baud;
      });

      overlays.default = final: _prev: {
        baud = final.callPackage ./nix/package.nix { };
      };

      devShells = forSystems devSystems (
        pkgs:
        let
          system = pkgs.stdenv.hostPlatform.system;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;
        in
        {
          default = pkgs.mkShell {
            inputsFrom = lib.optionals isLinux [ self.packages.${system}.baud ];

            packages =
              with pkgs;
              [
                cargo
                clippy
                pkg-config
                rust-analyzer
                rustc
                rustfmt
              ]
              ++ lib.optionals isLinux [ xdg-utils ];

            RUST_FONTCONFIG_DLOPEN = "1";

            LD_LIBRARY_PATH = lib.optionalString isLinux (
              lib.makeLibraryPath self.packages.${system}.baud.buildInputs
            );
          };
        }
      );

      formatter = forSystems devSystems (pkgs: pkgs.nixfmt);
    };
}
