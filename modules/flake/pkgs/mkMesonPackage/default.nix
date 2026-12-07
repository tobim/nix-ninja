{ lib
, coreutils
, meson
, nix
, nix-ninja
, nix-ninja-task
, patchelf
, stdenv
}:

{ name ? "${args'.pname}-${args'.version}"
, src
, target
, nativeBuildInputs ? [ ]
, ...
}@args':

let
  normalizedTarget = builtins.replaceStrings ["/"] ["-"] target;

  ninjaDrv = stdenv.mkDerivation (args' // {
    name = "${name}.drv";

    # Unfortunately stdenv's `genericBuild` assumes the `out` variable is set.
    # That is generally a reasonable assumption as it is handled by nix,
    # but it is intentionally left unset when running with `builder-rpc-v0`.
    # For basic programs it is possible to avoid this hack by running `builtins.derivation`
    # directly, without nixpkgs.
    # For more complex programs, however, stdenv is necessary to run hooks, such as from `pkg-config`.
    out = "/nonexistent";

    nativeBuildInputs = [
      coreutils
      meson
      nix-ninja
      nix-ninja-task
      patchelf
    ] ++ nativeBuildInputs;

    requiredSystemFeatures = [ "builder-rpc-v0" ];

    # Configuring and writing the build graph mostly add files and
    # derivations to the store, so it's cheaper here than on a remote builder
    # that would have to send all of them back.
    preferLocalBuild = true;

    preConfigure = ''
      # Only the binary: as a build input, nix's dev output would propagate
      # its libraries' dependencies, such as boost, into the package's search
      # paths.
      export PATH="${lib.getBin nix}/bin:$PATH"
      export NIX_NINJA_DRV="true"
      export NINJA="${nix-ninja}/bin/nix-ninja"
      export NIX_CONFIG="extra-experimental-features = nix-command ca-derivations dynamic-derivations"
    '' + args'.preConfigure or "";

    buildPhase = ''
      runHook preBuild
      nix-ninja ${target}
      runHook postBuild
    '';

    dontUseMesonInstall = true;
    dontUseMesonCheck = true;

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
      target = builtins.outputOf ninjaDrv.outPath normalizedTarget;
    };
  });

in ninjaDrv
