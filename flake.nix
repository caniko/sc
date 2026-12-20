{
  description = "SmartCool — intelligent fan control daemon";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
    nix-pklx.url = "git+https://github.com/caniko/nix-pklx.git";
    plinth = {
      url = "git+https://github.com/caniko/plinth";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.crane.follows = "crane";
      inputs.rust-overlay.follows = "rust-overlay";
    };

    harbor-rs = {
      url = "git+https://github.com/caniko/harbor-rs.git?ref=trunk&rev=d43ae828e6c33744f744b1d84df8e632c6cee4a9";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.crane.follows = "crane";
      inputs.rust-overlay.follows = "rust-overlay";
    };

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    git-hooks = {
      url = "github:cachix/git-hooks.nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs @ {
    self,
    nixpkgs,
    plinth,
    harbor-rs,
    rust-overlay,
    treefmt-nix,
    git-hooks,
    ...
  }: let
    systems = [
      "x86_64-linux"
      "aarch64-linux"
    ];
    forSystems = nixpkgs.lib.genAttrs systems;

    pkgsFor = system:
      import nixpkgs {
        inherit system;
        overlays = [
          (import rust-overlay)
          self.overlays.default
        ];
      };

    rawPkgsFor = system:
      import nixpkgs {
        inherit system;
        overlays = [(import rust-overlay)];
      };

    mkPackages = system: let
      pkgs = rawPkgsFor system;
      harbor = harbor-rs.lib;
      toolchain = harbor.mkToolchain {inherit pkgs;};
      inherit (toolchain) craneLib;
      nativeBuildInputs = harbor.mkRustNativeBuildInputs {
        inherit pkgs;
        extra = [pkgs.pkg-config];
      };
      buildCache = harbor.mkBuildCachePolicy {
        inherit pkgs;
        buildPackageSet = pkgs.buildPackages;
        sccachePackage = harbor-rs.packages.${system}.sccache;
        cacheRoot = "/tmp/sccache";
        namespaceScope = "canix-rust";
        namespaceGeneration = 5;
      };
      cacheRust = package: buildCache.withRustCache {inherit package;};
      commonArgs = {
        src = craneLib.cleanCargoSource ./.;
        rsHarborCargoTomlContents = builtins.readFile ./Cargo.toml;
        strictDeps = true;
        pname = "smartcool";
        version = "0.1.0";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        nativeBuildInputs = nativeBuildInputs ++ [pkgs.makeWrapper];
      };
      cargoArtifacts = cacheRust (craneLib.buildDepsOnly commonArgs);
      buildPackage = package:
        cacheRust (craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            pname = package;
            cargoExtraArgs = "--package ${package}";
            postInstall = pkgs.lib.optionalString (package == "smartcool") ''
              wrapProgram $out/bin/sc --prefix PATH : ${pkgs.lib.makeBinPath [pkgs.pulseaudio pkgs.coreutils pkgs.util-linux]}
            '';
            meta.mainProgram =
              if package == "smartcool"
              then "sc"
              else package;
          }
        ));
      docs = pkgs.stdenvNoCC.mkDerivation {
        pname = "smartcool-docs";
        version = "0.1.0";
        src = nixpkgs.lib.fileset.toSource {
          root = ./.;
          fileset = nixpkgs.lib.fileset.maybeMissing ./docs;
        };
        nativeBuildInputs = [pkgs.mdbook];
        phases = ["buildPhase" "installPhase"];
        buildPhase = ''
          cp -r --no-preserve=mode $src/docs docs
          mdbook build docs
        '';
        installPhase = ''
          cp -r docs/book $out
        '';
      };
      plinthProject = plinth.packages.${system}.plinth-project;
      projectSite = pkgs.stdenvNoCC.mkDerivation {
        pname = "smartcool-site";
        version = "0.1.0";
        src = nixpkgs.lib.fileset.toSource {
          root = ./.;
          fileset = nixpkgs.lib.fileset.unions [
            (nixpkgs.lib.fileset.maybeMissing ./website)
          ];
        };
        nativeBuildInputs = [plinthProject];
        phases = ["buildPhase" "installPhase"];
        buildPhase = ''
          cp -r --no-preserve=mode $src/website website
          plinth-project build --config website/plinth-project.toml --out public
        '';
        installPhase = ''
          mkdir -p $out
          cp -r public/. $out/
          mkdir -p $out/docs
          cp -r ${docs}/. $out/docs/
        '';
      };
    in rec {
      smartcool = buildPackage "smartcool";
      sc-nixgen = buildPackage "sc-nixgen";
      inherit docs;
      site = projectSite;
      default = smartcool;
    };

    mkChecks = system: let
      pkgs = rawPkgsFor system;
      harbor = harbor-rs.lib;
      toolchain = harbor.mkToolchain {inherit pkgs;};
      inherit (toolchain) craneLib;
      packages = mkPackages system;
      nativeBuildInputs = harbor.mkRustNativeBuildInputs {
        inherit pkgs;
        extra = [pkgs.pkg-config];
      };
      buildCache = harbor.mkBuildCachePolicy {
        inherit pkgs;
        buildPackageSet = pkgs.buildPackages;
        sccachePackage = harbor-rs.packages.${system}.sccache;
        cacheRoot = "/tmp/sccache";
        namespaceScope = "canix-rust";
        namespaceGeneration = 5;
      };
      cacheRust = package: buildCache.withRustCache {inherit package;};
      commonArgs = {
        src = craneLib.cleanCargoSource ./.;
        rsHarborCargoTomlContents = builtins.readFile ./Cargo.toml;
        strictDeps = true;
        pname = "smartcool";
        version = "0.1.0";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        inherit nativeBuildInputs;
      };
      cargoArtifacts = cacheRust (craneLib.buildDepsOnly commonArgs);
      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
      pre-commit-check = git-hooks.lib.${system}.run {
        src = ./.;
        hooks = import ./nix/pre-commit.nix {
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
        };
      };
      moduleChecks = import ./nix/module-tests.nix {
        inherit nixpkgs system;
        pkgs = pkgsFor system;
        smartcoolModule = self.nixosModules.default;
        package = packages.smartcool;
        pklx = inputs.nix-pklx.packages.${system}.pklx;
      };
      pklValidate =
        pkgs.runCommand "pkl-validate" {
          src = ./.;
          buildInputs = [
            inputs.nix-pklx.packages.${system}.pklx
            pkgs.cacert
            pkgs.coreutils
            pkgs.findutils
          ];
          SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        } ''
          cd "$src"
          failures=0
          while IFS= read -r file; do
            echo "validating: $file"
            tmp="$(mktemp)"
            if ! pklx eval "$file" -o "$tmp" >/dev/null 2>&1; then
              echo "FAIL: $file" >&2
              failures=$((failures + 1))
            fi
            rm -f "$tmp"
          done < <(find . \
            -path ./target -prune -o \
            -path ./.git -prune -o \
            -name '*.pkl' -type f -print | sort)

          if [ "$failures" -gt 0 ]; then
            echo "ERROR: $failures Pkl file(s) failed validation" >&2
            exit 1
          fi

          touch "$out"
        '';
    in {
      inherit (packages) smartcool sc-nixgen;
      pkl-validate = pklValidate;
      cargo-test = cacheRust (craneLib.cargoTest (
        commonArgs
        // {
          inherit cargoArtifacts;
          cargoTestExtraArgs = "--workspace --all-features";
        }
      ));
      cargo-clippy = cacheRust (craneLib.cargoClippy (
        commonArgs
        // {
          inherit cargoArtifacts;
          cargoClippyExtraArgs = "--workspace --all-targets --all-features -- -D warnings";
        }
      ));
      cargo-fmt = craneLib.cargoFmt {src = ./.;};
      formatting = treefmtEval.config.build.check self;
      module-daemon = moduleChecks.module-daemon;
      module-quiet-daemon = moduleChecks.module-quiet-daemon;
      module-nvidia = moduleChecks.module-nvidia;
      module-asusd = moduleChecks.module-asusd;
      module-asusd-assertions = moduleChecks.module-asusd-assertions;
      module-asusd-quiet = moduleChecks.module-asusd-quiet;
      cli-runnable = pkgs.runCommand "smartcool-cli-runnable" {} ''
        ${pkgs.lib.getExe packages.smartcool} --help >/dev/null
        ${pkgs.lib.getExe packages.sc-nixgen} --help >/dev/null
        touch $out
      '';
      # Fail if flake inputs ever point at the retired Codeberg/Codefloe
      # mirrors again (fleet migrated to github.com/caniko/*).
      # sourceUrl package metadata is excluded: informational only, not fetched.
      host-pinning = let
        # Split across literals so this file never matches its own pattern.
        staleHosts = "cod" + "eberg|cod" + "efloe";
      in
        pkgs.runCommand "sc-host-pinning" {} ''
          if ${pkgs.lib.getExe pkgs.ripgrep} -v "sourceUrl" ${./flake.nix} ${./flake.lock} \
            | ${pkgs.lib.getExe pkgs.ripgrep} -q "${staleHosts}"; then
            echo "ERROR: retired forge host in flake inputs:" >&2
            ${pkgs.lib.getExe pkgs.ripgrep} -v "sourceUrl" ${./flake.nix} ${./flake.lock} \
              | ${pkgs.lib.getExe pkgs.ripgrep} -n "${staleHosts}" >&2 || true
            exit 1
          fi
          touch $out
        '';
      pre-commit = pre-commit-check;
    };
  in {
    overlays.default = final: _prev: mkPackages final.stdenv.hostPlatform.system;

    packages = forSystems mkPackages;

    formatter = forSystems (system: let
      pkgs = rawPkgsFor system;
    in
      (treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix)).config.build.wrapper);

    devShells = forSystems (system: let
      pkgs = rawPkgsFor system;
      harbor = harbor-rs.lib;
      toolchain = harbor.mkToolchain {inherit pkgs;};
      treefmtEval = treefmt-nix.lib.evalModule pkgs (import ./nix/treefmt.nix);
      pre-commit-check = git-hooks.lib.${system}.run {
        src = ./.;
        hooks = import ./nix/pre-commit.nix {
          inherit pkgs;
          treefmtWrapper = treefmtEval.config.build.wrapper;
        };
      };
      plinthProject = plinth.packages.${system}.plinth-project;
      defaultShell = toolchain.craneLib.devShell {
        packages =
          [
            inputs.nix-pklx.packages.${system}.pklx
            pkgs.cargo-audit
            pkgs.cargo-deny
            pkgs.mdbook
            plinthProject
            # Native checks must work before the project package compiles.
            pkgs.pulseaudio
            pkgs.util-linux
          ]
          ++ pre-commit-check.enabledPackages;
        shellHook = ''
          if ! git config --get core.hooksPath >/dev/null; then
            ${pre-commit-check.shellHook}
          fi
        '';
      };
    in {
      default = defaultShell;
      docs = pkgs.mkShell {packages = [pkgs.mdbook];};
    });

    nixosModules.default = import ./nix/module.nix;

    checks = forSystems mkChecks;
  };
}
