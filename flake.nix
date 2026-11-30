{
  description = "sistem-jedan";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";
    nixpkgs-zig.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-zig,
      rust-overlay,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ rust-overlay.overlays.default ];
            }
          )
        );
      toolchain = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      rocEcho =
        pkgs:
        pkgs.runCommand "roc-echo-wasm-0.1.0"
          {
            src = pkgs.fetchurl {
              url = "https://github.com/roc-lang/roc/releases/download/0.1.0/echo.wasm.zst";
              hash = "sha256-MCUkHPcADs0FKjWQwkOsvWizi6sECz+KDJ3hTLVOkKo=";
            };
            nativeBuildInputs = [ pkgs.zstd ];
          }
          ''
            mkdir -p "$out"
            zstd -d "$src" -o "$out/echo.wasm"
          '';
      zig = pkgs: nixpkgs-zig.legacyPackages.${pkgs.stdenv.hostPlatform.system}.zig_0_17;
      roc =
        pkgs:
        let
          version = "0.1.0";
          assets = {
            x86_64-linux = {
              name = "linux_x86_64";
              hash = "sha256-QPPkP3YtvxhZcgFzmm9kW63NBe2/nqNTgFxUU6kzbP0=";
            };
            aarch64-linux = {
              name = "linux_arm64";
              hash = "sha256-Y1w4oBKP3HfP5PIl7NLiE+JPBP5l48y6/qXKIOBB0B8=";
            };
            aarch64-darwin = {
              name = "macos_apple_silicon";
              hash = "sha256-YUPtfrK1vrrvpsS0j5fe3g6XZE1P3gdrYlgHbL7PxQQ=";
            };
          };
          asset = assets.${pkgs.stdenv.hostPlatform.system};
        in
        pkgs.stdenvNoCC.mkDerivation {
          pname = "roc";
          inherit version;
          src = pkgs.fetchurl {
            url = "https://github.com/roc-lang/roc/releases/download/${version}/roc-${asset.name}-${version}.tar.gz";
            inherit (asset) hash;
          };
          nativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux [ pkgs.makeWrapper ];
          dontConfigure = true;
          dontBuild = true;
          dontStrip = true;
          installPhase = ''
            runHook preInstall
            install -Dm755 roc "$out/bin/roc"
            install -Dm644 LICENSE "$out/share/licenses/roc/LICENSE"
            install -Dm644 legal_details "$out/share/doc/roc/legal_details"
            ${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''cp -R darwin "$out/bin/darwin"''}
            runHook postInstall
          '';
          postFixup = pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            wrapProgram "$out/bin/roc" --prefix PATH : ${
              pkgs.lib.makeBinPath [
                pkgs.coreutils
                pkgs.stdenv.cc
              ]
            }
          '';
          meta = {
            mainProgram = "roc";
            license = pkgs.lib.licenses.upl;
            sourceProvenance = [ pkgs.lib.sourceTypes.binaryNativeCode ];
          };
        };
    in
    {
      packages = forAllSystems (pkgs: {
        default =
          (pkgs.makeRustPlatform {
            rustc = toolchain pkgs;
            cargo = toolchain pkgs;
          }).buildRustPackage
            {
              pname = "sistem-jedan";
              version = "0.1.0";
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.unions [
                  ./Cargo.toml
                  ./Cargo.lock
                  ./src
                  ./tests
                ];
              };
              cargoLock.lockFile = ./Cargo.lock;
              nativeCheckInputs = [ pkgs.cacert ];
              preCheck = ''
                export ROC_ECHO_WASM=${rocEcho pkgs}/echo.wasm
              '';
              meta.mainProgram = "sistem-jedan";
            };
      });

      checks = forAllSystems (pkgs: {
        default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (toolchain pkgs)
            (zig pkgs)
            (roc pkgs)
          ];
          ROC_ECHO_WASM = "${rocEcho pkgs}/echo.wasm";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
