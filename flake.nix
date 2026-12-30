{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    systems.url = "github:nix-systems/default";

    rust-overlay.url = "github:oxalica/rust-overlay";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = import inputs.systems;

      perSystem =
        {
          self',
          system,
          ...
        }:
        let
          pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [
              inputs.rust-overlay.overlays.default
            ];
          };
          lib = pkgs.lib;
          # Keep in sync with `rust-version` in Cargo.toml.
          rustToolchain = pkgs.rust-bin.stable."1.100.0".default.override {
            extensions = [
              "rust-src"
              "rust-analyzer"
              "clippy"
            ];
          };
          craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rustToolchain;

          # Libraries that Apace loads at runtime via `dlopen` (wingy + wgpu).
          # They are not needed to *build*, but a Apace app needs them on
          # `LD_LIBRARY_PATH` to open a window and talk to the GPU.
          runtimeLibs = lib.optionals pkgs.stdenv.isLinux [
            pkgs.wayland
            pkgs.libxkbcommon
            pkgs.libGL
            pkgs.vulkan-loader
            pkgs.libx11
            pkgs.libxcursor
            pkgs.libxi
            pkgs.libxrandr
            pkgs.libxcb
          ];

          # Dependencies needed to build Apace:
          #   * openssl     -> openssl-sys, via reqwest in apace-net
          #   * fontconfig  -> yeslogic-fontconfig-sys, via parley/fontique
          rustBuildInputs = [
            pkgs.openssl
          ]
          ++ lib.optionals pkgs.stdenv.isLinux (
            [ pkgs.fontconfig ] ++ runtimeLibs
          )
          ++ lib.optionals pkgs.stdenv.isDarwin [
            pkgs.apple-sdk
            pkgs.libiconv
          ];

          # `python3` is required at build time to generate code for `stylot`.
          rustNativeBuildInputs = [
            pkgs.pkg-config
            pkgs.python3
          ];

          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
          fullSrc = pkgs.lib.cleanSource ./.;

          commonArgs = {
            src = fullSrc;
            strictDeps = true;
            buildInputs = rustBuildInputs;
            nativeBuildInputs = rustNativeBuildInputs;
          };

          rustPackage =
            package:
            {
              binary ? package,
              features ? [ ],
            }:
            craneLib.buildPackage (
              commonArgs
              // {
                pname = package;
                version = cargoToml.workspace.package.version;
                # Build the application and its dependencies in one derivation.
                cargoArtifacts = null;
                cargoExtraArgs = "--locked --package ${package} ${
                  lib.concatStringsSep " " (map (f: "--features ${f}") features)
                }";
                doCheck = false; # Disable tests to avoid building deps for them
                nativeBuildInputs = rustNativeBuildInputs ++ [ pkgs.makeWrapper ];
                installPhaseCommand = ''
                  mkdir -p $out/bin
                  cp target/release/${binary} $out/bin/
                ''
                + lib.optionalString pkgs.stdenv.isLinux ''
                  wrapProgram $out/bin/${binary} \
                    --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}
                '';
              }
            );
        in
        {
          # The Markdown and HTML viewer in `apps/readme`.
          packages.rdme = rustPackage "rdme" {
            binary = "rdme";
          };
          packages.default = self'.packages.rdme;

          devShells.default = pkgs.mkShell {
            name = "apace-dev";
            buildInputs = rustBuildInputs;
            nativeBuildInputs = rustNativeBuildInputs ++ [
              rustToolchain
            ];
            shellHook = ''
              # For rust-analyzer 'hover' tooltips to work.
              export RUST_SRC_PATH="${rustToolchain}/lib/rustlib/src/rust/library";
            ''
            + lib.optionalString pkgs.stdenv.isLinux ''
              # Apace dlopen's these at runtime; make them discoverable when
              # running examples/apps from inside the dev shell.
              export LD_LIBRARY_PATH="${lib.makeLibraryPath runtimeLibs}:$LD_LIBRARY_PATH"
            '';
          };
        };
    };
}
