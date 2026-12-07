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
  # Build one ninja target that produces a single file. `passthru.target`
  # is the directory with that file at its build path.
, target ? null
  # Build these targets and collect the files they stand for into
  # `passthru.target`, each at its build path.
, targets ? null
  # Build `targets` (default: all) and run `cmake --install` into
  # `passthru.target`.
, install ? false
, cmakeFlags ? [ ]
, nativeBuildInputs ? [ ]
, ...
}@args':

assert lib.assertMsg (install || (target == null) != (targets == null))
  "mkCMakePackage: set exactly one of `target`, `targets` and `install`";

let
  buildTargets =
    if targets != null then targets
    else if install then [ "all" ]
    else [ target ];

  # The output of the final derivation that holds the result.
  outputName =
    if install || targets != null then "out"
    else builtins.replaceStrings ["/"] ["-"] target;

  ninjaDrv = stdenv.mkDerivation (builtins.removeAttrs args' [ "target" "targets" "install" ] // {
    name = "${name}.drv";

    # See mkMesonPackage: stdenv's `genericBuild` assumes `out` is set, but
    # builder-rpc-v0 leaves it unset.
    out = "/nonexistent";

    nativeBuildInputs = [
      cmake
      coreutils
      ninja
      nix-ninja
      nix-ninja-task
      patchelf
    ] ++ nativeBuildInputs;

    requiredSystemFeatures = [ "builder-rpc-v0" ];

    # Configuring and writing the build graph mostly add files and
    # derivations to the store, so it's cheaper here than on a remote builder
    # that would have to send all of them back.
    preferLocalBuild = true;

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
      # The setup hook passes absolute install directories below `$out`,
      # which doesn't exist here. Relative ones follow `cmake --install
      # --prefix`.
      "-DCMAKE_INSTALL_BINDIR=bin"
      "-DCMAKE_INSTALL_SBINDIR=sbin"
      "-DCMAKE_INSTALL_INCLUDEDIR=include"
      "-DCMAKE_INSTALL_MANDIR=share/man"
      "-DCMAKE_INSTALL_INFODIR=share/info"
      "-DCMAKE_INSTALL_DOCDIR=share/doc/${name}"
      "-DCMAKE_INSTALL_LIBDIR=lib"
      "-DCMAKE_INSTALL_LIBEXECDIR=libexec"
      "-DCMAKE_INSTALL_LOCALEDIR=share/locale"
    ] ++ lib.optionals install [
      # nix-ninja points the RPATH of built files at the store paths of the
      # libraries they need, so `cmake --install` couldn't find the build
      # tree RPATH it wants to replace. Link with the install RPATH instead.
      "-DCMAKE_BUILD_WITH_INSTALL_RPATH=ON"
      "-DCMAKE_INSTALL_RPATH=\$ORIGIN/../lib"
    ] ++ cmakeFlags;

    preConfigure = ''
      # Only the binary: as a build input, nix's dev output would propagate
      # its libraries' dependencies, such as boost, into the package's search
      # paths.
      export PATH="${lib.getBin nix}/bin:$PATH"
      export NIX_NINJA_DRV="true"
      export NIX_CONFIG="extra-experimental-features = nix-command ca-derivations dynamic-derivations"
    '' + args'.preConfigure or "";

    buildPhase = ''
      runHook preBuild
      nix-ninja ${lib.escapeShellArgs buildTargets}
      runHook postBuild
    '';

    dontUseNinjaInstall = true;
    dontUseNinjaCheck = true;

    # stdenv adds a -rpath with a self reference but self references are not
    # allowed by text output.
    NIX_NO_SELF_RPATH = true;

    # nix-ninja submits the output itself, and fixup would write to `$out`,
    # for example the propagated build inputs to `$out/nix-support`.
    dontFixup = true;

    __contentAddressed = true;
    outputHashMode = "text";
    outputHashAlgo = "sha256";

    passthru = {
      target = builtins.outputOf ninjaDrv.outPath outputName;
    };
  } // lib.optionalAttrs install {
    # Runs in the derivation that collects the build, where `$out` is set.
    NIX_NINJA_INSTALL = ''${cmake}/bin/cmake --install . --prefix "$out"'';
  } // lib.optionalAttrs (targets != null && !install) {
    NIX_NINJA_COLLECT = "true";
  });

in ninjaDrv
