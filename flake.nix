{
  description = "Nix crates and the minihydra build scheduler";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/release-26.11";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
    shelly.url = "github:CertainLach/shelly";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # DeterminateSystem's nix fork is controversial, but I don't mind it,
    # and it has lazy-trees support which is useful for fleet.
    nix = {
      url = "github:deltarocks/nix/fleet";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.flake-parts.follows = "flake-parts";
    };
  };
  outputs =
    inputs:
    let
      nixComponentsOverlay = final: prev: {
        inherit (inputs.nix.overlays.internal final prev) nixComponents2 nixDependencies2;
        nixComponents2Static = final.nixComponents2.overrideScope (
          _: _: {
            withStaticArchives = true;
          }
        );
        nixComponents2Musl = final.pkgsStatic.nixComponents2.overrideScope (
          _: _: {
            # https://github.com/BLAKE3-team/BLAKE3/blob/1.8.9/src/ffi_neon.rs#L36-L39
            libblake3 = final.pkgsStatic.libblake3.overrideAttrs (prev: {
              env = prev.env or { } // {
                NIX_CFLAGS_COMPILE = toString [
                  (prev.env.NIX_CFLAGS_COMPILE or "")
                  "-Dblake3_compress_in_place_portable=blake3_c_compress_in_place_portable"
                ];
              };
            });
          }
        );
      };
      staticLinking = import ./nix/static-linking.nix;
    in
    inputs.flake-parts.lib.mkFlake
      {
        inherit inputs;
      }
      {
        imports = [ inputs.shelly.flakeModule ];
        flake = {
          nixosModules.default = import ./nix/minihydra-shell.nix { inherit (inputs) self; };

          overlays.nixComponents = nixComponentsOverlay;

          lib = { inherit staticLinking; };

          # Used to test nix-eval bindings
          testData = {
            testObj = {
              v = "Hello";
            };
            testString = "hello";
            testPrimop = op: "PREFIX_" + (op "body" "_SUFFIX");
          };
        };
        systems = [
          "x86_64-linux"
          "aarch64-linux"
        ];
        perSystem =
          {
            system,
            pkgs,
            inputs',
            ...
          }:
          let
            rustFor =
              pkgs:
              (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml).override {
                enableLibsecret = false;
              };
            rust = rustFor pkgs;
            craneLib = (inputs.crane.mkLib pkgs).overrideToolchain rust;
            nixLibraries = with pkgs.nixComponents2Static; [
              nix-expr-c
              nix-flake-c
              nix-fetchers-c
              nix-store-c
            ];
            shellArgs = {
              pname = "minihydra-shell";
              inherit ((pkgs.lib.importTOML ./Cargo.toml).workspace.package) version;
              src = pkgs.lib.fileset.toSource {
                root = ./.;
                fileset = pkgs.lib.fileset.unions [
                  ./.cargo
                  ./Cargo.lock
                  ./Cargo.toml
                  ./crates
                ];
              };
              strictDeps = true;
              nativeBuildInputs = [
                pkgs.pkg-config
                pkgs.rustPlatform.bindgenHook
              ];
              buildInputs = [ pkgs.openssl ] ++ nixLibraries;
              env.PROTOC = "${pkgs.protobuf}/bin/protoc";
              cargoExtraArgs = "--locked -p minihydra-shell";
              doCheck = false;
              meta.mainProgram = "minihydra-shell";
            };
            static = staticLinking pkgs;
            staticCraneLib = (inputs.crane.mkLib pkgs.pkgsStatic).overrideToolchain rustFor;
            staticArgs = shellArgs // {
              pname = "minihydra-shell-static";
              nativeBuildInputs = [
                pkgs.pkgsStatic.buildPackages.pkg-config
                pkgs.pkgsStatic.buildPackages.rustPlatform.bindgenHook
              ];
              buildInputs = static.libraries;
              env = shellArgs.env // static.env;
            };
            treefmt = (inputs.treefmt-nix.lib.evalModule pkgs ./treefmt.nix).config.build;
          in
          {
            _module.args.pkgs = import inputs.nixpkgs {
              inherit system;
              overlays = [
                inputs.rust-overlay.overlays.default
                nixComponentsOverlay
              ];
            };
            packages.minihydra-shell = craneLib.buildPackage (
              shellArgs // { cargoArtifacts = craneLib.buildDepsOnly shellArgs; }
            );
            checks.formatting = treefmt.check inputs.self;
            checks.static = staticCraneLib.buildPackage (
              staticArgs
              // {
                cargoArtifacts = staticCraneLib.buildDepsOnly staticArgs;
                postInstall = ''
                  if $READELF --program-headers $out/bin/minihydra-shell | grep INTERP; then
                    exit 1
                  fi
                  $NM $out/bin/minihydra-shell | grep ' T mi_malloc$'
                '';
                dontStrip = true;
              }
            );
            shelly.shells.default = {
              factory = craneLib.devShell;
              packages = with pkgs; [
                rust

                pkg-config
                rustPlatform.bindgenHook
              ];
              buildInputs = [ pkgs.openssl ] ++ nixLibraries;
              environment.PROTOC = "${pkgs.protobuf}/bin/protoc";
            };
            formatter = treefmt.wrapper;
          };
      };
}
