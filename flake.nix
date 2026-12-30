{
  description = "NASty - NAS System built on NixOS and bcachefs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

    # Tailscale advances independently from the appliance's system nixpkgs.
    # Only the Tailscale package is consumed from this input; the rest of the
    # system remains on the tested nixpkgs pin above.
    tailscale-nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    # ── bcachefs override (optional) ──────────────────────────────
    # Pinned to v1.40.2 release tag.
    # To revert to pure nixpkgs: comment out these two lines.
    # No other changes needed — bcachefs.nix defaults to pkgs.bcachefs-tools.
    bcachefs-tools.url = "github:koverstreet/bcachefs-tools/v1.40.2";
    bcachefs-tools.inputs.nixpkgs.follows = "nixpkgs";

    # ── lanzaboote (Secure Boot for NixOS) ─────────────────────────
    # Pinned but inert by default. The lanzaboote module is loaded
    # into every NASty NixOS configuration so the `boot.lanzaboote.*`
    # option space exists, but `boot.lanzaboote.enable` stays false
    # unless the operator flips `nasty.secureBoot.enable = true`
    # (per-box opt-in, same shape as TPM2 binding). On boxes that
    # never opt in this is just a `flake.lock` entry and a few option
    # declarations — no boot path changes, no `lzbt` in the closure.
    #
    # Why pinned in nasty (not just in the wrapper): operators
    # shouldn't pick a lanzaboote rev — its protocol with sd-stub /
    # the firmware key formats / the install-hook contract are all
    # things NASty needs to test against, so we own the version.
    #
    # nixpkgs.follows: keeps lanzaboote's nixpkgs aligned with
    # nasty's, so cachix-substituted artifacts match by content
    # hash and we don't ship a second nixpkgs in the closure.
    lanzaboote.url = "github:nix-community/lanzaboote/v1.2.0";
    lanzaboote.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { self, nixpkgs, tailscale-nixpkgs, bcachefs-tools, lanzaboote, ... }: let
    # Helper to build packages for a given system.
    #
    # The overlay wraps `fetchurl` so every curl invocation sends an
    # identifying User-Agent. crates.io enforces its long-standing
    # crawler policy (https://crates.io/policies) by rejecting
    # unidentifying UAs — `curl/X.Y.Z` is on the blocklist as of early
    # 2026, which makes `rustPlatform.importCargoLock` fail with HTTP
    # 403 for any crate tarball not already in the binary cache.
    # nixpkgs has a fix in flight (NixOS/nixpkgs#512735) but it will
    # take weeks to propagate; until then this overlay keeps every
    # PR that bumps a crate version unblocked.
    #
    # The UA matches the policy's recommended shape
    # (`appname (contact)`) so we don't need to dodge enforcement
    # again next time it tightens.
    mkPkgs = system: import nixpkgs {
      inherit system;
      overlays = [ (final: prev: {
        fetchurl = args:
          # Guard with isAttrs because some callers in nixpkgs (e.g.
          # makeOverridable wrappers / callPackage auto-call) pass a
          # function-shaped value here at evaluation time; only
          # actual fetch requests (attribute sets carrying url + hash)
          # get the User-Agent injection.
          if builtins.isAttrs args then
            prev.fetchurl (args // {
              curlOptsList = (args.curlOptsList or []) ++
                [ "-A" "nasty-engine-build (github.com/nasty-project/nasty)" ];
            })
          else
            prev.fetchurl args;
      }) ];
    };
    nasty-version = (builtins.fromTOML (builtins.readFile ./engine/Cargo.toml)).workspace.package.version;
    rootLock = builtins.fromJSON (builtins.readFile ./flake.lock);
    installerNastyOwner = "nasty-project";
    installerNastyRepo = "nasty";

    mkEngine = system: let
      pkgs = mkPkgs system;
      # The engine source plus the out-of-tree files it pulls in at
      # compile time:
      #   - `nixos/system-flake/flake.nix.template` and `flake.nix` are
      #     embedded via `include_str!` from `engine/nasty-system/src/update.rs`
      #     (wrapper-flake rendering + canonical bcachefs-tools ref).
      #   - `vendor/swagger-ui/` is embedded via `include_dir!` from
      #     `engine/nasty-engine/src/swagger_ui.rs` — the Swagger UI
      #     assets served at `/api/docs`.
      # Each path-up navigation walks out of `engine/` into the repo
      # root, so the Nix sandbox must contain these files at their
      # canonical relative positions for `cargo build` to compile.
      #
      # Why fileset.toSource (not just `src = ./.;`): the engine
      # source-hash only depends on engine sources + these few files.
      # Adding unrelated repo changes (docs, webui, nixos modules)
      # doesn't invalidate the Rust build cache.
      engineSrc = pkgs.lib.fileset.toSource {
        root = ./.;
        fileset = pkgs.lib.fileset.unions [
          ./engine
          ./nixos/system-flake/flake.nix.template
          ./flake.nix
          ./vendor/swagger-ui
        ];
      };
    in pkgs.rustPlatform.buildRustPackage {
      pname = "nasty-engine";
      version = nasty-version;
      src = engineSrc;
      # `engineSrc` unpacks to `source/`; cargo runs from the engine
      # subdirectory so it finds the workspace Cargo.toml.
      sourceRoot = "source/engine";
      cargoLock.lockFile = ./engine/Cargo.lock;
      # webauthn-rs (added for #289 PR #1) pulls openssl-sys
      # transitively via webauthn-rs-core's COSE signature
      # verification path. The Nix sandbox doesn't expose system
      # headers, so the `openssl-sys` build script needs pkg-config
      # to locate the openssl libs the rest of the closure already
      # depends on. `nativeBuildInputs` is the right home for
      # pkg-config (it runs at build time on the host); `openssl`
      # itself goes in `buildInputs` so its dev headers land in the
      # CFLAGS / LD path the build script reads.
      nativeBuildInputs = [ pkgs.pkg-config ];
      buildInputs = [ pkgs.openssl ];
      # `rustPlatform.buildRustPackage` defaults to `doCheck = true`,
      # which runs `cargo test` in the test profile after the build
      # phase has already compiled everything in the release profile.
      # Different cargo profile → different cfg → different artifact
      # hashes → no sharing between phases → every crate gets compiled
      # twice (test-profile then release-profile). ~9 minutes per arch
      # on the CI runners.
      #
      # The test pass/fail signal is already covered by the standalone
      # `Engine (fmt, clippy, test)` CI job, which runs
      # `cargo test --workspace --all-targets` on a vanilla Ubuntu
      # runner. The Nix sandbox build phase still runs (this only
      # gates the check phase), so the sandbox-visibility gate — the
      # point of `nix-engine-build.yml`, catching `-sys` crates with
      # missing nix-side deps like openssl-sys → pkg-config + openssl
      # above — is unaffected. What's lost is narrowly "tests pass
      # even inside the hermetic sandbox", and the engine's test suite
      # isn't sandbox-fragile.
      doCheck = false;
      # Bake the flake's source rev into the engine binary as
      # NASTY_GIT_SHA, picked up by engine/nasty-system/build.rs and
      # exposed at runtime via option_env!. The engine uses this as
      # the authoritative answer to "what nasty rev am I" — see the
      # check() flow in update.rs. `self.rev` is set when the flake
      # tree is clean (committed); `self.dirtyRev` is set when
      # uncommitted changes are present (cargo / dev iteration); the
      # final "unknown" fallback is for flakes evaluated without git
      # at all (extremely unusual but possible).
      NASTY_GIT_SHA = self.rev or self.dirtyRev or "unknown";
      meta = {
        description = "NASty NAS engine";
        license = pkgs.lib.licenses.gpl3Only;
      };
    };

    mkWebui = system: let pkgs = mkPkgs system; in pkgs.buildNpmPackage {
      pname = "nasty-webui";
      version = nasty-version;
      src = ./webui;
      npmDepsHash = "sha256-MhHEpa+/mmymWrbuJUZyT2qyTpwXgB3vcIOZ2YGbDxQ=";
      npmFlags = [ "--legacy-peer-deps" ];
      buildPhase = ''
        npm run prepare
        npm run build
      '';
      installPhase = ''
        mkdir -p $out/share/nasty-webui
        cp -r build/* $out/share/nasty-webui/
      '';
    };

    mkBcachefsTools = system: let
      pkgs = mkPkgs system;
      sourceVersion = (builtins.fromTOML (builtins.readFile "${bcachefs-tools}/Cargo.toml")).package.version;
      # v1.40.0 made the module Rust; its own module-build.nix builds it.
      # Older releases, which operators may pin in their wrapper flake,
      # keep nixpkgs' recipe and its kernel compat patches.
      rustModule = pkgs.lib.versionAtLeast sourceVersion "1.40.0";
      # Override nixpkgs' bcachefs-tools with HEAD source from the flake input.
      # Using the nixpkgs package as the base preserves the `dkms` output and
      # `passthru.kernelModule` that the NixOS bcachefs module needs to build
      # the out-of-tree DKMS kernel module automatically via boot.bcachefs.package.
      # importCargoLock reads Cargo.lock directly — no pre-computed vendor hash needed.
      #
      # CONFIG_BCACHEFS_QUOTA: bcachefs is an out-of-tree DKMS module, so
      # its own Kconfig is never processed by the host kernel's build system.
      # We patch the DKMS Makefile to inject -DCONFIG_BCACHEFS_QUOTA directly,
      # enabling the VFS quotactl_ops (sb->s_qcop) that setquota/repquota need.
      base = pkgs.bcachefs-tools.overrideAttrs (old: let
        sourceCargoLock = builtins.fromTOML (builtins.readFile "${bcachefs-tools}/Cargo.lock");
        # Hashes of the git dependencies bcachefs-tools pins, by exact
        # Cargo.lock source. Only the ones the pinned Cargo.lock uses are
        # passed on: importCargoLock rejects an unused hash, and operators
        # may override bcachefs to a release with fewer git dependencies.
        gitSourceHashes = {
          "git+https://github.com/koverstreet/fuser?branch=destroy-before-reply#88195892644d78da0f90c84ad52fbe916cbd1886" = "sha256-ncPvPzPNBGTaZ7PDJW8+RkPKtnYuxIm/svRUE3wkunI=";
          # v1.40.0
          "git+https://github.com/koverstreet/ferrilab.git?branch=bcachefs#dd4c18fb01446d3ade2d092008ea252448cbe91f" = "sha256-2FM3UHfgGFURKG7C7pCEDacmwVQ+XMqDmsG99ObNSeM=";
          "git+https://github.com/koverstreet/ferrilab.git?branch=funty-2#ded21eef82690033055be24b9b0b9e24af2e6ebe" = "sha256-Mxw4uzKQcNPJYWmMnS/I6yPT4OL0XrraUmhbnJJsqFg=";
          "git+https://github.com/koverstreet/g2p.git?branch=bcachefs#a0bf3f340bf3e29d0cc1203aaa8f8fb3ae691841" = "sha256-JnhkipuL3cIHdX53B9H9qBrG0DrroCpN+KCwT8lTSfw=";
          "git+https://github.com/koverstreet/nestify.git?rev=49f93fbf42c10d7bffe502f0e51287a0a4e767ad#49f93fbf42c10d7bffe502f0e51287a0a4e767ad" = "sha256-wsrKB0j2OqH5Vj2ywxEVRzsc6dhNLAIpsaBSkCpNW9k=";
          "git+https://github.com/Rust-for-Linux/pin-init?branch=main#1293076ad341d75a7d0a1e9551845f389cca447c" = "sha256-4eoSI02bAf9q0QZdtg2tGIbQ3wFgEmCbF5WG8O1GH4g=";
          "git+https://github.com/koverstreet/walkdir?branch=same-file-system-by#a69461cf12b3a54cd1ffbc71a60154c4e4929e6d" = "sha256-kZ1eG4+7JlKqbKlD8ThDdQGW89EaWZhXPmgjRKJOS3s=";
        };
      in {
        version = sourceVersion;
        src = bcachefs-tools;
        cargoDeps = pkgs.rustPlatform.importCargoLock {
          lockFile = "${bcachefs-tools}/Cargo.lock";
          outputHashes = builtins.listToAttrs (pkgs.lib.concatMap
            (package: pkgs.lib.optional (gitSourceHashes ? ${package.source or ""}) {
              name = "${package.name}-${package.version}";
              value = gitSourceHashes.${package.source};
            })
            (sourceCargoLock.package or []));
        };
        # nixpkgs' postPatch also rewrites the Makefile's binary path for
        # CARGO_BUILD_TARGET; v1.40.0's Makefile handles that itself, and
        # the rewrite's --replace-fail would abort the build.
        postPatch = if rustModule then ''
          substituteInPlace src/commands/mount.rs \
            --replace-fail 'std::process::Command::new("modprobe")' 'std::process::Command::new("${pkgs.lib.getExe' pkgs.kmod "modprobe"}")'
        '' else old.postPatch or "";
        # bcachefs-tools v1.38.3 added libunwind as a pkg-config dep
        # (Makefile:113 fails with "pkg-config error: libunwind" without it).
        # Nixpkgs' base derivation hasn't picked this up yet, so we add it
        # to buildInputs here so the override builds against the new release.
        buildInputs = (old.buildInputs or []) ++ [ pkgs.libunwind ];
        # v1.38.8 drives the `bindgen` CLI from fs/build.rs (codegen.rs
        # execs $BINDGEN, default "bindgen") instead of using bindgen as
        # a build-dependency library. rust-bindgen is the wrapped binary
        # with its libclang plumbing included.
        nativeBuildInputs = (old.nativeBuildInputs or []) ++ [ pkgs.rust-bindgen ];
        # v1.39.3 adds a mount generator. Keep it in this derivation's output
        # instead of the read-only systemd package returned by pkg-config.
        makeFlags = (old.makeFlags or []) ++ [
          "PKGCONFIG_GENERATORDIR=$(out)/lib/systemd/system-generators"
        ];
      });
      withNastyModulePatch = module: module.overrideAttrs (kOld: {
        postPatch = (kOld.postPatch or "") + ''
          # Quota needs no patching since v1.38.8: fs/Makefile enables
          # CONFIG_BCACHEFS_QUOTA for DKMS builds whenever the host
          # kernel has CONFIG_QUOTA (NixOS kernels do), routed through
          # bcachefs-config-cppflags so the C compile and bindgen agree
          # on struct layout. Any future config injection here must use
          # that variable too — a bare `ccflags-y +=` diverges from
          # bindgen and corrupts memory silently (see fs/Makefile).
          # @NASTY_DEBUG_CHECKS_LINE@
        '';
      });
    in base.overrideAttrs (old: {
      passthru = old.passthru // {
        # From v1.40.0 the module recipe comes from the pinned release: the
        # module needs rustc, cargo, rust-src and libclang, and nixpkgs'
        # kernel-module.nix carries compat patches for the release it
        # packages. Both argument sets stay explicit so `callPackage` fills
        # them; nixpkgs' needs `rustPlatform` too.
        kernelModule = if rustModule
          then { lib, stdenv, kernelModuleMakeFlags, kernel, rustPlatform, llvmPackages, rustc, cargo }:
            withNastyModulePatch (import "${bcachefs-tools}/module-build.nix" base {
              inherit lib stdenv kernelModuleMakeFlags kernel rustPlatform llvmPackages;
              # Its defaults read the deprecated rustPlatform.rust.{rustc,cargo},
              # which warn on every evaluation; these are the same packages.
              moduleRustc = rustc;
              moduleCargo = cargo;
            })
          else { lib, stdenv, kernelModuleMakeFlags, kernel, rustPlatform }:
            withNastyModulePatch (old.passthru.kernelModule {
              inherit lib stdenv kernelModuleMakeFlags kernel rustPlatform;
            });
      };
    });

    mkInstaller = system: let
      pkgs = mkPkgs system;
      template = builtins.readFile ./nixos/system-flake/flake.nix.template;
      hashBody = pkgs.lib.concatStringsSep "\n" (
        builtins.filter
          (line: !(pkgs.lib.hasInfix "@WRAPPER_FLAKE_VERSION@" line))
          (pkgs.lib.splitString "\n" (pkgs.lib.removeSuffix "\n" template))
      );
      wrapperVersion = "sha256-${builtins.substring 0 16 (builtins.hashString "sha256" hashBody)}";
      renderedFlake = builtins.replaceStrings
        [ "@NASTY_VERSION@" "@LOCAL_SYSTEM@" "@WRAPPER_FLAKE_VERSION@" ]
        [ "v${nasty-version}" system wrapperVersion ]
        template;
      systemFlake = pkgs.runCommand "nasty-installer-system-flake" {} ''
        mkdir -p "$out"
        cp ${./nixos/system-flake/hardware-configuration.nix} "$out/hardware-configuration.nix"
        cp ${./nixos/system-flake/networking.nix} "$out/networking.nix"
        cp ${pkgs.writeText "nasty-system-flake.nix" renderedFlake} "$out/flake.nix"
      '';
    in pkgs.writeShellApplication {
      name = "nasty-install";
      runtimeInputs = with pkgs; [
        coreutils
        dosfstools
        e2fsprogs
        gawk
        gnugrep
        gnused
        gptfdisk
        jq
        nix
        nixos-install-tools
        parted
        systemd
        util-linux
      ];
      text = ''
        export NASTY_INSTALL_SYSTEM=${system}
        export NASTY_SYSTEM_FLAKE=${systemFlake}
        export NASTY_INSTALL_BOOT_HELPER=${./nixos/installer-boot.sh}
        exec ${pkgs.bash}/bin/bash ${./nixos/installer.sh} "$@"
      '';
    };

    mkNixosConfigs = system: let
      pkgs = mkPkgs system;
      nasty-engine = mkEngine system;
      nasty-webui = mkWebui system;
      nasty-bcachefs-tools = mkBcachefsTools system;
      nasty-tailscale = tailscale-nixpkgs.legacyPackages.${system}.tailscale;
      installerNastyRef = "v${nasty-version}";
      installerSystemFlakeNix = builtins.replaceStrings
        [ "@NASTY_VERSION@" "@LOCAL_SYSTEM@" ]
        [ installerNastyRef system ]
        (builtins.readFile ./nixos/system-flake/flake.nix.template);
      # No seed flake.lock is bundled. PR #343 tried a minimal seed
      # (just nasty pre-resolved); install-time `nix flake lock` then
      # tripped on `nixpkgs follows non-existent input nasty/nixpkgs`
      # because nasty's own input subgraph wasn't in the wrapper's
      # lock either. Iterating the bundle further reintroduces the
      # follows-shape gymnastics PRs #340/#341 went through and the
      # class of bug they kept missing.
      #
      # iso.nix runs `nix flake lock` after bootstrap-system-flake
      # writes flake.nix and before nixos-install starts. Without a
      # seed lock to disagree with, nix builds the entire transitive
      # graph from the rendered template's input declarations
      # — fetching nasty + nixpkgs + bcachefs-tools from upstream.
      # That's ~20s of install-time network the operator's box can
      # afford (the install already needs network for binary cache
      # substitution).
      nastySystemFlakeSnapshot = pkgs.runCommand "nasty-system-flake-snapshot" {} ''
        mkdir -p "$out"
        cp ${self}/flake.nix "$out/flake.nix"
        cp ${self}/flake.lock "$out/flake.lock"
      '';
      installerSystemFlake = pkgs.runCommand "nasty-system-flake" {} ''
        mkdir -p "$out"
        cp ${./nixos/system-flake/hardware-configuration.nix} "$out/hardware-configuration.nix"
        cp ${./nixos/system-flake/networking.nix} "$out/networking.nix"
        cp ${pkgs.writeText "nasty-system-flake.nix" installerSystemFlakeNix} "$out/flake.nix"
      '';
    in rec {
      # Full NASty appliance configuration
      nasty = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nasty-tailscale nastySystemFlakeSnapshot lanzaboote; };
        modules = [
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix

          ./nixos/modules/nasty.nix
          ./nixos/configuration.nix
        ];
      };

      nasty-rootfs = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nasty-tailscale nastySystemFlakeSnapshot lanzaboote; };
        modules = [
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix
          ./nixos/modules/nasty.nix
          ./nixos/configuration.nix
          ({ lib, ... }: {
            boot.isContainer = true;
            # `boot.isContainer = true` flips
            # `networking.useHostResolvConf` to true by default (so
            # containers inherit the host's DNS), but nasty.nix also
            # enables systemd-resolved — and the two trip the
            # "Using host resolv.conf is not supported with
            # systemd-resolved" assertion.  This rootfs is bundled
            # into the ISO as a store path, so the failed assertion
            # blocks every ISO build.  Force-disable host resolv.conf
            # here; nothing actually consumes /etc/resolv.conf inside
            # this container payload (it's a pre-built closure, not
            # a running container).
            networking.useHostResolvConf = lib.mkForce false;
          })
        ];
      };

      # ISO image for installation
      nasty-iso = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = {
          inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nixpkgs;
          nasty-rootfs-toplevel = nasty-rootfs.config.system.build.toplevel;
          installerSystemFlake = installerSystemFlake;
        };
        modules = [
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix
          "${nixpkgs}/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix"
          ./nixos/iso.nix
        ];
      };

      # Alternative ISO with systemd-boot for hardware where GRUB EFI fails
      # (e.g. ODROID H3 with JSL firmware)
      # Build: nix build .#nixosConfigurations.nasty-iso-sd.config.system.build.isoImage
      nasty-iso-sd = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = {
          inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nixpkgs;
          nasty-rootfs-toplevel = nasty-rootfs.config.system.build.toplevel;
          installerSystemFlake = installerSystemFlake;
        };
        modules = [
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix
          "${nixpkgs}/nixos/modules/installer/cd-dvd/installation-cd-minimal.nix"
          ./nixos/iso.nix
          ({ lib, ... }: {
            # Use systemd-boot instead of GRUB for EFI
            boot.loader.grub.enable = lib.mkForce false;
            boot.loader.systemd-boot.enable = lib.mkForce true;
          })
        ];
      };

      # QEMU VM for testing
      nasty-vm = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nasty-tailscale nastySystemFlakeSnapshot lanzaboote; };
        modules = [
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix

          ./nixos/modules/nasty.nix
          ./nixos/configuration.nix
          ./nixos/vm.nix
        ];
      };

      # Cloud/CI disk image (Oracle Cloud compatible)
      nasty-cloud = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = { inherit nasty-engine nasty-webui nasty-version nasty-bcachefs-tools nasty-tailscale nastySystemFlakeSnapshot lanzaboote; };
        modules = [
          "${nixpkgs}/nixos/modules/virtualisation/oci-image.nix"
          ./nixos/modules/bcachefs.nix
          ./nixos/modules/linuxquota.nix
          ./nixos/modules/nasty.nix
          ./nixos/tls.nix
          ./nixos/cloud.nix
        ];
      };
    };

  in {
    # Export packages for both architectures
    packages.x86_64-linux = {
      engine = mkEngine "x86_64-linux";
      webui = mkWebui "x86_64-linux";
      bcachefs-tools = mkBcachefsTools "x86_64-linux";
      tailscale = tailscale-nixpkgs.legacyPackages.x86_64-linux.tailscale;
      installer = mkInstaller "x86_64-linux";
      nasty-rootfs = (mkNixosConfigs "x86_64-linux").nasty-rootfs.config.system.build.toplevel;
      nasty-cloud-image = (mkNixosConfigs "x86_64-linux").nasty-cloud.config.system.build.OCIImage;
      default = mkEngine "x86_64-linux";
    };

    packages.aarch64-linux = {
      engine = mkEngine "aarch64-linux";
      webui = mkWebui "aarch64-linux";
      bcachefs-tools = mkBcachefsTools "aarch64-linux";
      tailscale = tailscale-nixpkgs.legacyPackages.aarch64-linux.tailscale;
      installer = mkInstaller "aarch64-linux";
      nasty-rootfs = (mkNixosConfigs "aarch64-linux").nasty-rootfs.config.system.build.toplevel;
      nasty-cloud-image = (mkNixosConfigs "aarch64-linux").nasty-cloud.config.system.build.OCIImage;
      default = mkEngine "aarch64-linux";
    };

    # NixOS module
    nixosModules = {
      nasty = ./nixos/modules/nasty.nix;
      bcachefs = ./nixos/modules/bcachefs.nix;
      linuxquota = ./nixos/modules/linuxquota.nix;
      appliance-base = ./nixos/appliance-base.nix;
    };

    # NixOS configurations for both architectures
    nixosConfigurations = (mkNixosConfigs "x86_64-linux") // (
      let configs = mkNixosConfigs "aarch64-linux"; in {
        "nasty-aarch64" = configs.nasty;
        "nasty-rootfs-aarch64" = configs.nasty-rootfs;
        "nasty-iso-aarch64" = configs.nasty-iso;
        "nasty-vm-aarch64" = configs.nasty-vm;
        "nasty-cloud-aarch64" = configs.nasty-cloud;
      }
    );

    # Integration tests built via `nix build .#checks.x86_64-linux.<name>`.
    # Run by .github/workflows/integration.yml on push to main + manual dispatch.
    checks.x86_64-linux = let
      pkgs = mkPkgs "x86_64-linux";
      nasty-engine = mkEngine "x86_64-linux";
      nasty-webui = mkWebui "x86_64-linux";
      nasty-bcachefs-tools = mkBcachefsTools "x86_64-linux";
    in {
      # target.service is restored only after the engine has remapped persisted
      # LUN identities. NixOS must not independently restart an active changed
      # unit during a generation switch or it races the engine's quiesce step.
      iscsi-engine-owned-lifecycle = let
        restartIfChanged =
          (mkNixosConfigs "x86_64-linux").nasty.config.systemd.services.target.restartIfChanged;
      in pkgs.runCommand "iscsi-engine-owned-lifecycle" {} ''
        test "${nixpkgs.lib.boolToString restartIfChanged}" = false
        touch "$out"
      '';
      tailscale-independent-package = let
        config = (mkNixosConfigs "x86_64-linux").nasty.config;
        expected = tailscale-nixpkgs.legacyPackages.x86_64-linux.tailscale;
        moduleArgs = builtins.functionArgs (import ./nixos/modules/nasty.nix);
      in pkgs.runCommand "tailscale-independent-package" {} ''
        test "${config.services.nasty.tailscale.package}" = "${expected}"
        test "${nixpkgs.lib.boolToString config.systemd.services.nasty-tailscale.stopIfChanged}" = false
        test "${nixpkgs.lib.boolToString (moduleArgs ? nasty-tailscale)}" = false
        touch "$out"
      '';
      bcachefs-smoke = import ./nixos/tests/bcachefs-smoke.nix {
        inherit pkgs nasty-bcachefs-tools;
      };
      appliance-smoke = import ./nixos/tests/appliance-smoke.nix {
        inherit pkgs nasty-engine nasty-webui nasty-bcachefs-tools;
        nasty-tailscale = tailscale-nixpkgs.legacyPackages.x86_64-linux.tailscale;
      };
      ad-dc = import ./nixos/tests/ad-dc.nix {
        inherit pkgs nasty-engine nasty-webui nasty-bcachefs-tools;
      };
      dhcp-relay = import ./nixos/tests/dhcp-relay.nix {
        inherit pkgs nasty-engine nasty-webui nasty-bcachefs-tools;
      };
      recovery-material = import ./nixos/tests/recovery-material.nix {
        inherit pkgs;
      };
    };
  };
}
