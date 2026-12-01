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
      zig = pkgs: nixpkgs-zig.legacyPackages.${pkgs.stdenv.hostPlatform.system}.zig_0_17;
      rocSystem1 =
        pkgs:
        let
          github =
            owner: repo: rev: hash:
            pkgs.fetchFromGitHub {
              inherit
                owner
                repo
                rev
                hash
                ;
            };
          zigPackages = pkgs.linkFarm "roc-0.1.0-zig-packages" {
            "bytebox-0.0.1-SXc2sdymDwDisdVtvnk6RwklNLD8_0tN9QeOk-beQvJB" =
              github "lukewilliamboswell" "bytebox" "a47174a91c2b03fe9f7982ca914633a15123b017"
                "sha256-aWsZD59HV8FUhM0J8NV83i7hFOnwBJjsq8Tcpo6Sa3k=";
            "stable_array-0.1.0-3ihgvVtnAADGV_7qnu3FIy1wTYraU_qBy17aAAOAREAx" =
              github "lukewilliamboswell" "zig-stable-array" "62d68d6c5a4c412e2aa82fad1f90eaed061ea39b"
                "sha256-Joqt+xPwlyR3oz+ncH/1+LQwIyayunRJ1Yt4lwGTsgQ=";
            "zstd-1.5.7-1-KEItkAMwAAD6OKY3m0OOmXG7aL-aLUfrDqbP5J5oYapU" =
              github "allyourcodebase" "zstd" "e1a501be57f42c541e8a5597e4b59a074dfd09a3"
                "sha256-SID1V9gJTr2z/+kMp48+/GZ8IBW6HE695CGomF4RGOw=";
            "N-V-__8AAGxifwAAGwXwvsnl_aOXFGLZTeYCu0WBhuEXr96u" =
              github "facebook" "zstd" "f8745da6ff1ad1e7bab384bd1f9d742439278e99"
                "sha256-tNFWIT9ydfozB8dWcmTMuZLCQmQudTFJIkSr0aG7S44=";
          };
        in
        pkgs.stdenvNoCC.mkDerivation {
          pname = "roc-system1-wasm";
          version = "0.1.0";
          src =
            github "roc-lang" "roc" "ee835686f9eae076bee7422c26e7cf8deb20aa0e"
              "sha256-eYy8v4RcU7+yzFRZSS17on/hErx1Czv6hIZnUdPL3ZQ=";
          patches = [ ./guest/roc-0.1.0.patch ];
          nativeBuildInputs = [ (zig pkgs) ];
          dontConfigure = true;
          buildPhase = ''
            runHook preBuild
            install -m644 ${./guest/system1.zig} src/echo_platform/system1.zig
            cp -r --no-preserve=mode ${./guest/platform} src/echo_platform/system1
            mkdir -p "$TMPDIR/no-llvm/include" "$TMPDIR/no-llvm/lib"
            export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache"
            zig build build-system1-wasm \
              --system ${zigPackages} \
              -Droc-deps-path="$TMPDIR/no-llvm" \
              -Dcoverage=false \
              -j"$NIX_BUILD_CORES"
            runHook postBuild
          '';
          installPhase = ''
            runHook preInstall
            install -Dm644 zig-out/lib/system1/roc-system1.wasm "$out/roc-system1.wasm"
            runHook postInstall
          '';
          meta.license = pkgs.lib.licenses.upl;
        };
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
      package =
        pkgs:
        let
          interpreter = rocSystem1 pkgs;
        in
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
                ./README.md
                ./src
              ];
            };
            cargoLock.lockFile = ./Cargo.lock;
            ROC_SYSTEM1_WASM = "${interpreter}/roc-system1.wasm";
            nativeBuildInputs = [ pkgs.removeReferencesTo ];
            postInstall = ''
              remove-references-to -t ${toolchain pkgs} "$out/bin/sistem-jedan"
            '';
            disallowedReferences = [
              interpreter
              (toolchain pkgs)
            ];
            nativeCheckInputs = [ pkgs.cacert ];
            meta.mainProgram = "sistem-jedan";
          };
      smoke =
        pkgs: sistem-jedan:
        pkgs.runCommand "sistem-jedan-smoke" { nativeBuildInputs = [ pkgs.cacert ]; } ''
          export HOME="$TMPDIR/home"
          bin=${pkgs.lib.getExe sistem-jedan}
          mkfifo requests
          "$bin" < requests > responses 2> log &
          server=$!
          exec 3> requests
          printf '%s\n' \
            '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"0"}}}' \
            '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
            '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"execute","arguments":{"code":"main! = || {\n    Output.write!(Json.to_str({ message: \"Hello from Roc\" }))?\n    Ok({})\n}\n"}}}' >&3
          for _ in $(seq 1200); do
            grep -q '"id":1' responses && break
            sleep 0.1
          done
          exec 3>&-
          wait "$server"
          cat log
          grep -F '{"result":{"message":"Hello from Roc"}}' responses
          printf '%s\n' '[provider]' 'endpoint = "https://example.com/"' 'model = "m"' 'api_key = "k"' \
            '[execution]' 'memory_limit_mb = 64' > small.toml
          if "$bin" --config small.toml < /dev/null 2> small.log; then
            echo "startup accepted a memory limit below the interpreter minimum" >&2
            exit 1
          fi
          cat small.log
          grep -F 'set execution.memory_limit_mb to 214 or more' small.log
          touch "$out"
        '';
    in
    {
      packages = forAllSystems (pkgs: {
        roc-system1 = rocSystem1 pkgs;
        default = package pkgs;
      });

      checks = forAllSystems (
        pkgs:
        let
          sistem-jedan = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        in
        {
          default = sistem-jedan;
          smoke = smoke pkgs sistem-jedan;
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = [
            (toolchain pkgs)
            (zig pkgs)
            (roc pkgs)
          ];
          ROC_SYSTEM1_WASM = "${rocSystem1 pkgs}/roc-system1.wasm";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
