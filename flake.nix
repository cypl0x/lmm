{
  description = "lmm — lend my machine: a decentralized P2P build network that extends Nix";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    systems.url = "github:nix-systems/default";

    flake-utils = {
      url = "github:numtide/flake-utils";
      inputs.systems.follows = "systems";
    };

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  # Binary cache, so that using lmm does not require first building it.
  # A build tool that takes twenty minutes to install is a build tool people
  # do not install.
  nixConfig = {
    extra-substituters = [ "https://lmm.cachix.org" ];
    extra-trusted-public-keys = [
      "lmm.cachix.org-1:0000000000000000000000000000000000000000000="
    ];
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      rust-overlay,
      crane,
      treefmt-nix,
      ...
    }:
    let
      # System-independent outputs.
      topLevel = {
        # NixOS module, for running a build server as a hardened service.
        nixosModules = {
          default = self.nixosModules.lmm;
          lmm = import ./nix/module.nix { inherit self; };
        };

        overlays.default = final: _prev: {
          lmm = self.packages.${final.stdenv.hostPlatform.system}.lmm;
        };

        # Hydra jobset. Named `hydraJobs` so `hydra-eval-jobs` finds it without
        # any additional configuration.
        hydraJobs = {
          lmm = builtins.mapAttrs (_: p: p.lmm) self.packages;
          checks = self.checks;
        };
      };
      # Systems we build for.
      #
      # x86_64-darwin is deliberately absent: nixpkgs 26.11 dropped support for
      # it, and evaluating any output for that system now fails outright.
      # Listing it would not produce Intel Mac binaries, only a flake that
      # cannot be evaluated. Intel Macs are reachable today by pinning nixpkgs
      # to the 26.05 darwin branch, and can be restored here whenever upstream
      # support returns.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    topLevel
    // flake-utils.lib.eachSystem systems (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        inherit (pkgs) lib;

        # ---------------------------------------------------------------------
        # Toolchain
        #
        # A single pinned toolchain drives dev shells, checks and packages so
        # that `nix build` and `cargo build` inside `nix develop` agree.
        # ---------------------------------------------------------------------
        rustToolchain = pkgs.rust-bin.stable.latest.default.override {
          extensions = [
            "rust-src"
            "rust-analyzer"
            "clippy"
            "rustfmt"
          ];
          targets = lib.optionals pkgs.stdenv.hostPlatform.isLinux [
            "x86_64-unknown-linux-gnu"
            "aarch64-unknown-linux-gnu"
            "x86_64-pc-windows-gnu"
          ];
        };

        craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;

        # Keep NAR/derivation test fixtures in the build sandbox alongside the
        # usual Rust sources.
        src = lib.fileset.toSource {
          root = ./.;
          fileset = lib.fileset.unions [
            (craneLib.fileset.commonCargoSources ./.)
            (lib.fileset.maybeMissing ./crates/lmm-nix/tests/fixtures)
            (lib.fileset.maybeMissing ./crates/lmm-tui/assets)
          ];
        };

        # ---------------------------------------------------------------------
        # Platform-specific build inputs
        # ---------------------------------------------------------------------
        linuxDeps = lib.optionals pkgs.stdenv.hostPlatform.isLinux (
          with pkgs;
          [
            # GPU capability probing (CUDA / ROCm / Vulkan detection at runtime)
            libdrm
            udev
            # gpui / wayland + x11
            vulkan-loader
            # gpui links against these directly; the X11 backend needs xcb and
            # xkbcommon-x11 even on a Wayland session, because it decides at
            # runtime which to use.
            wayland
            libxkbcommon
            libxcb
            libx11
            libxcursor
            libxi
            libxrandr
            fontconfig
            freetype
            openssl
          ]
        );

        darwinDeps = lib.optionals pkgs.stdenv.hostPlatform.isDarwin (
          with pkgs;
          [
            libiconv
          ]
        );

        commonArgs = {
          inherit src;
          strictDeps = true;

          nativeBuildInputs = with pkgs; [
            pkg-config
            protobuf
          ];

          buildInputs = linuxDeps ++ darwinDeps;

          # Reproducibility: no vendored build clocks, no network.
          SOURCE_DATE_EPOCH = "0";
          PROTOC = "${pkgs.protobuf}/bin/protoc";
        };

        cargoArtifacts = craneLib.buildDepsOnly (commonArgs // { pname = "lmm-deps"; });

        # ---------------------------------------------------------------------
        # Packages
        # ---------------------------------------------------------------------
        lmm = craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = "lmm";
            # The GUI shell pulls gpui, which is heavy and platform-gated; it is
            # built as a separate output so `nix run` stays fast.
            cargoExtraArgs = "--locked --bin lmm --package lmm-cli";
            doCheck = false;

            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];

            postInstall = ''
              wrapProgram $out/bin/lmm \
                --suffix PATH : ${lib.makeBinPath [ pkgs.nix ]}
            '';

            meta = {
              description = "Lend my machine — P2P distributed Nix builds";
              homepage = "https://github.com/wolfhard/lmm";
              license = lib.licenses.mit;
              mainProgram = "lmm";
              platforms = lib.platforms.unix ++ lib.platforms.windows;
            };
          }
        );

        # The desktop shell, built separately: gpui pulls a large graphics
        # stack, so `nix run` on the CLI should not have to wait for it.
        lmm-gui = craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = "lmm-gui";
            cargoExtraArgs = "--locked --bin lmm-gui --package lmm-gui";
            doCheck = false;

            nativeBuildInputs = commonArgs.nativeBuildInputs ++ [ pkgs.makeWrapper ];

            postInstall = ''
              wrapProgram $out/bin/lmm-gui \
                --suffix PATH : ${lib.makeBinPath [ pkgs.nix ]} \
                --suffix LD_LIBRARY_PATH : ${lib.makeLibraryPath linuxDeps}

              install -Dm644 ${./nix/flatpak/net.lmm.Lmm.desktop} \
                $out/share/applications/net.lmm.Lmm.desktop
              install -Dm644 ${./nix/flatpak/net.lmm.Lmm.metainfo.xml} \
                $out/share/metainfo/net.lmm.Lmm.metainfo.xml
            '';

            meta = {
              description = "lmm desktop shell";
              homepage = "https://github.com/wolfhard/lmm";
              license = lib.licenses.mit;
              mainProgram = "lmm-gui";
              platforms = lib.platforms.linux ++ lib.platforms.darwin;
            };
          }
        );

        # The desktop shell on a machine with no GPU — a VM, a CI runner, or an
        # Xvfb display behind VNC.
        #
        # gpui renders through Vulkan, so a headless X server needs a software
        # driver or the app aborts with NoSupportedDeviceFound. lavapipe (Mesa's
        # llvmpipe-based ICD) provides one. Slow, but correct.
        lmm-gui-headless = pkgs.writeShellApplication {
          name = "lmm-gui-headless";
          runtimeInputs = [ lmm-gui ];
          text = ''
            export DISPLAY="''${DISPLAY:-:1}"
            export VK_DRIVER_FILES="${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.${pkgs.stdenv.hostPlatform.linuxArch}.json"
            # VK_ICD_FILENAMES is the older name; set both so this works across
            # loader versions.
            export VK_ICD_FILENAMES="$VK_DRIVER_FILES"
            export LD_LIBRARY_PATH="${
              lib.makeLibraryPath [
                pkgs.vulkan-loader
                pkgs.mesa
              ]
            }''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

            exec lmm-gui "$@"
          '';
        };

        # ---------------------------------------------------------------------
        # Cross compilation
        #
        # Windows is cross-compiled from Linux with the mingw-w64 toolchain.
        # The Darwin targets are not cross-compiled: Apple's SDK cannot be
        # redistributed, so those are built natively on Darwin runners instead
        # of pretending they work from here.
        # ---------------------------------------------------------------------
        crossFor =
          crossSystem: rustTarget:
          let
            crossPkgs = import nixpkgs {
              inherit system;
              crossSystem = {
                config = crossSystem;
              };
              overlays = [ (import rust-overlay) ];
            };

            crossToolchain = pkgs.rust-bin.stable.latest.default.override {
              targets = [ rustTarget ];
            };

            crossCrane = (crane.mkLib pkgs).overrideToolchain crossToolchain;

            envTarget = lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] rustTarget);
          in
          crossCrane.buildPackage {
            inherit src;
            pname = "lmm-${crossSystem}";
            strictDeps = true;
            doCheck = false;

            cargoExtraArgs = "--locked --bin lmm --package lmm-cli --target ${rustTarget}";

            nativeBuildInputs = [
              crossPkgs.stdenv.cc
              pkgs.pkg-config
            ];

            # rustc's windows-gnu target links `-l:libpthread.a`, which mingw
            # does not ship in its default library path. Without this the link
            # fails on any crate that spawns a thread — which, for anything
            # built on tokio, is all of them.
            buildInputs = [ crossPkgs.windows.mingw_w64_pthreads ];

            "CARGO_TARGET_${envTarget}_LINKER" = "${crossPkgs.stdenv.cc.targetPrefix}cc";

            # `ring` and other crates with C or assembly components compile it
            # through cc-rs, which looks for these per-target variables. Without
            # them it silently builds nothing for the target and the link fails
            # on every symbol the assembly was meant to provide.
            "CC_${envTarget}" = "${crossPkgs.stdenv.cc.targetPrefix}cc";
            "AR_${envTarget}" = "${crossPkgs.stdenv.cc.targetPrefix}ar";
            TARGET_CC = "${crossPkgs.stdenv.cc.targetPrefix}cc";
            TARGET_AR = "${crossPkgs.stdenv.cc.targetPrefix}ar";

            HOST_CC = "${pkgs.stdenv.cc.nativePrefix}cc";
          };

        # ---------------------------------------------------------------------
        # Flatpak
        #
        # Built from the already-built store path rather than by re-running the
        # build inside flatpak-builder: the Nix build is the reproducible one,
        # and building twice invites the two to disagree.
        # ---------------------------------------------------------------------
        flatpak =
          pkgs.runCommand "lmm-flatpak"
            {
              nativeBuildInputs = [ pkgs.flatpak-builder ];
              meta.description = "Flatpak bundle of lmm";
            }
            ''
              mkdir -p $out
              cp ${./nix/flatpak/net.lmm.Lmm.yml} $out/net.lmm.Lmm.yml
              cp ${./nix/flatpak/net.lmm.Lmm.desktop} $out/net.lmm.Lmm.desktop
              cp ${./nix/flatpak/net.lmm.Lmm.metainfo.xml} $out/net.lmm.Lmm.metainfo.xml

              # Record which store path the manifest refers to, so a bundle can be
              # traced back to the exact build it came from.
              echo "${lmm}" > $out/nix-store-path
            '';

        treefmt = treefmt-nix.lib.evalModule pkgs {
          projectRootFile = "flake.nix";
          programs.nixfmt.enable = true;
          programs.rustfmt = {
            enable = true;
            package = rustToolchain;
          };
          programs.taplo.enable = true;
        };
      in
      {
        packages = {
          default = lmm;
          inherit lmm lmm-gui;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          inherit flatpak lmm-gui-headless;
          lmm-windows-x86_64 = crossFor "x86_64-w64-mingw32" "x86_64-pc-windows-gnu";
          lmm-windows-aarch64 = crossFor "aarch64-w64-mingw32" "aarch64-pc-windows-gnullvm";
        };

        apps = {
          default = flake-utils.lib.mkApp { drv = lmm; };
          lmm = flake-utils.lib.mkApp { drv = lmm; };
          gui = flake-utils.lib.mkApp { drv = lmm-gui; };
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          gui-headless = flake-utils.lib.mkApp { drv = lmm-gui-headless; };
        };

        checks = {
          inherit lmm;

          clippy = craneLib.cargoClippy (
            commonArgs
            // {
              inherit cargoArtifacts;
              pname = "lmm-clippy";
              cargoClippyExtraArgs = "--all-targets -- --deny warnings";
            }
          );

          test = craneLib.cargoNextest (
            commonArgs
            // {
              inherit cargoArtifacts;
              pname = "lmm-test";
              partitions = 1;
              partitionType = "count";
            }
          );

          fmt = treefmt.config.build.check self;
        };

        formatter = treefmt.config.build.wrapper;

        devShells.default = craneLib.devShell {
          checks = self.checks.${system};

          packages =
            (with pkgs; [
              cargo-nextest
              cargo-watch
              cargo-deny
              nixfmt-rfc-style
              nix-output-monitor
              just
            ])
            ++ commonArgs.nativeBuildInputs
            ++ commonArgs.buildInputs;

          LD_LIBRARY_PATH = lib.makeLibraryPath linuxDeps;
          PROTOC = "${pkgs.protobuf}/bin/protoc";
          RUST_BACKTRACE = "1";
        };
      }
    );
}
