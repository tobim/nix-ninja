{ lib
, cmake
, coreutils
, ninja
, nix
, nix-ninja
, nix-ninja-task
, patchelf
, stdenv
}:

{ name ? "${args'.pname}-${args'.version}"
, src
, target
, cmakeFlags ? [ ]
, nativeBuildInputs ? [ ]
, ...
}@args':

let
  normalizedTarget = builtins.replaceStrings ["/"] ["-"] target;

  ninjaDrv = stdenv.mkDerivation (args' // {
    name = "${name}.drv";

    # See mkMesonPackage: stdenv's `genericBuild` assumes `out` is set, but
    # builder-rpc-v0 leaves it unset.
    out = "/nonexistent";

    nativeBuildInputs = [
      cmake
      coreutils
      ninja
      nix
      nix-ninja
      nix-ninja-task
      patchelf
    ] ++ nativeBuildInputs;

    requiredSystemFeatures = [ "builder-rpc-v0" ];

    # CMake runs the build tool during configuration, for example for
    # `try_compile` and `check_cxx_source_compiles`, so it gets the real ninja.
    # nix-ninja only builds the requested target afterwards.
    cmakeFlags = [
      "-GNinja"
      "-DCMAKE_MAKE_PROGRAM=${ninja}/bin/ninja"
      # Module scanning adds dyndep bindings, which nix-ninja doesn't support.
      "-DCMAKE_CXX_SCAN_FOR_MODULES=OFF"
      # A linker depfile gives link steps `deps = gcc`, so nix-ninja would
      # scan their object files for includes in a separate derivation. The
      # final target then has no fixed derivation to hand out.
      "-DCMAKE_LINK_DEPENDS_USE_LINKER=OFF"
    ] ++ cmakeFlags;

    preConfigure = ''
      export NIX_NINJA_DRV="true"
      export NIX_CONFIG="extra-experimental-features = nix-command ca-derivations dynamic-derivations"
    '';

    buildPhase = ''
      runHook preBuild
      nix-ninja ${lib.escapeShellArg target}
      runHook postBuild
    '';

    dontUseNinjaInstall = true;
    dontUseNinjaCheck = true;

    # stdenv adds a -rpath with a self reference but self references are not
    # allowed by text output.
    NIX_NO_SELF_RPATH = true;

    __contentAddressed = true;
    outputHashMode = "text";
    outputHashAlgo = "sha256";

    passthru = {
      target = builtins.outputOf ninjaDrv.outPath normalizedTarget;
    };
  });

in ninjaDrv
