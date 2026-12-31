pkgs:
let
  inherit (pkgs.pkgsStatic) stdenv llvmPackages nixDependencies2;
  inherit (stdenv.hostPlatform.rust) rustcTarget cargoEnvVarTarget;

  # Nix defines what it wraps, other programs do not:
  # https://github.com/deltarocks/nix/tree/fleet/nix-meson-build-support/common
  unwrapped = stdenv.mkDerivation {
    name = "unwrapped";
    dontUnpack = true;
    buildPhase = ''
      cat > throw.c <<'EOF'
      _Noreturn void __real___cxa_throw(void *, void *, void (*)(void *));
      _Noreturn void __wrap___cxa_throw(void *e, void *t, void (*d)(void *)) {
        __real___cxa_throw(e, t, d);
      }
      EOF
      cat > assert.c <<'EOF'
      _Noreturn void __real___assert_fail(const char *, const char *, int, const char *);
      _Noreturn void __wrap___assert_fail(const char *a, const char *f, int l, const char *n) {
        __real___assert_fail(a, f, l, n);
      }
      EOF
      $CC -O2 -c throw.c assert.c
      $AR rcs libunwrapped.a throw.o assert.o
    '';
    installPhase = "install -D -t $out/lib libunwrapped.a";
  };

  linker = stdenv.cc.override {
    bintools = stdenv.cc.bintools.override {
      extraBuildCommands = ''
        echo "${nixDependencies2.mimalloc}/lib/mimalloc.o" >> $out/nix-support/libc-ldflags-before
        echo "--wrap=__cxa_throw --wrap=__assert_fail" >> $out/nix-support/libc-ldflags-before
        echo "-L${llvmPackages.libunwind}/lib" >> $out/nix-support/libc-ldflags
        echo "-Bstatic --start-group ${unwrapped}/lib/libunwrapped.a -lstdc++ -lunwind -lc --end-group" >> $out/nix-support/libc-ldflags
      '';
    };
  };
in
{
  inherit linker;

  libraries = with pkgs.nixComponents2Musl; [
    nix-expr-c
    nix-flake-c
    nix-fetchers-c
    nix-store-c
  ];

  env = {
    CARGO_BUILD_TARGET = rustcTarget;
    "CARGO_TARGET_${cargoEnvVarTarget}_LINKER" = "${linker}/bin/${linker.targetPrefix}cc";
    # https://github.com/NixOS/nixpkgs/pull/515233
    "CARGO_TARGET_${cargoEnvVarTarget}_RUSTFLAGS" =
      "-Crelocation-model=static -Clink-self-contained=no";
  };
}
