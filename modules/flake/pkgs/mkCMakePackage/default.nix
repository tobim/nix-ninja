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
  # Configure in a derivation of its own, which runs again only when a file
  # that configuring reads changes, or when files are added, removed or
  # renamed. Configuring runs on a skeleton of `src` with the contents of
  # those files and an empty placeholder for every other file, which is
  # enough for globs. `src` must be a path available during evaluation.
, cacheConfigure ? false
  # Files, relative to `src`, whose contents configuring reads, besides every
  # `CMakeLists.txt`, `*.cmake` and `*.in`. The build fails when CMake
  # recorded a file it read that the skeleton lacks.
, configureInputs ? [ ]
, cmakeFlags ? [ ]
, nativeBuildInputs ? [ ]
, ...
}@args':

assert lib.assertMsg (install || (target == null) != (targets == null))
  "mkCMakePackage: set exactly one of `target`, `targets` and `install`";

let
  userArgs = builtins.removeAttrs args' [
    "target"
    "targets"
    "install"
    "cacheConfigure"
    "configureInputs"
  ];

  buildTargets =
    if targets != null then targets
    else if install then [ "all" ]
    else [ target ];

  # The output of the final derivation that holds the result.
  outputName =
    if install || targets != null then "out"
    else builtins.replaceStrings ["/"] ["-"] target;

  # CMake runs the build tool during configuration, for example for
  # `try_compile` and `check_cxx_source_compiles`, so it gets the real ninja.
  # nix-ninja only builds the requested target afterwards.
  allCmakeFlags = [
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

  # The skeleton of `src` that the configure derivation runs on.
  srcRoot = if builtins.isAttrs src then src.outPath else src;
  # The name of the directory `src` unpacks to. A name can't refer to the
  # store path it's taken from.
  srcName =
    let base = builtins.unsafeDiscardStringContext (baseNameOf (toString srcRoot));
    in if lib.isStorePath (toString srcRoot) then builtins.substring 33 (-1) base else base;

  isConfigureInput = relative:
    let base = baseNameOf relative;
    in base == "CMakeLists.txt"
      || lib.hasSuffix ".cmake" base
      || lib.hasSuffix ".in" base
      || builtins.elem relative configureInputs;

  relativeToSrc = path: lib.removePrefix "${toString srcRoot}/" (toString path);

  configureFiles = builtins.path {
    name = srcName;
    path = srcRoot;
    filter = path: type: type == "directory" || isConfigureInput (relativeToSrc path);
  };

  placeholders =
    let
      walk = dir: prefix: lib.concatLists (lib.mapAttrsToList
        (entry: type:
          let relative = if prefix == "" then entry else "${prefix}/${entry}";
          in if type == "directory" then walk (dir + "/${entry}") relative
          else lib.optional (!isConfigureInput relative) relative)
        (builtins.readDir dir));
    in walk srcRoot "";

  # Built with the package's stdenv, which the build needs anyway. It only
  # copies files, so it's cheaper to build than to fetch.
  skeleton = stdenv.mkDerivation {
    name = srcName;
    # Every line ends with a newline, so that `read` sees the last one too.
    placeholders = lib.concatMapStrings (file: "${file}\n") placeholders;
    passAsFile = [ "placeholders" ];
    preferLocalBuild = true;
    allowSubstitutes = false;
    buildCommand = ''
      cp -r ${configureFiles} $out
      chmod -R u+w $out
      while IFS= read -r file; do
        mkdir -p "$out/$(dirname "$file")"
        touch "$out/$file"
      done < "$placeholdersPath"
    '';
  };

  configured = stdenv.mkDerivation (userArgs // {
    name = "${name}-configured";
    src = skeleton;
    nativeBuildInputs = [ cmake ninja ] ++ nativeBuildInputs;
    cmakeFlags = allCmakeFlags;
    # The same install prefix as in the build, rather than this output.
    prefix = "/nonexistent";
    dontBuild = true;
    doCheck = false;
    doInstallCheck = false;
    installPhase = ''
      cp -r . $out
    '';
    dontFixup = true;
    passthru = { };
  });

  # Copies the configured build directory into the full source tree, and
  # checks that configuring didn't read a file that the skeleton only had as
  # a placeholder: CMake records the files it read as inputs of the rule
  # that configures again.
  useConfigured = ''
    runHook preConfigure
    source_dir=$PWD
    mkdir -p build
    cp -r ${configured}/. build
    chmod -R u+w build
    cd build

    missing=()
    while IFS= read -r file; do
      case "$file" in
        "$PWD" | "$PWD"/*) continue ;;
        "$source_dir"/*) ;;
        *) continue ;;
      esac
      relative=''${file#"$source_dir"/}
      if [[ -s "$file" && ! -s "${skeleton}/$relative" ]]; then
        missing+=("$relative")
      fi
    done < <(awk '
      /^build build\.ninja/ {
        line = $0
        while (line ~ /\$$/ && (getline continuation) > 0) {
          sub(/\$$/, "", line)
          line = line continuation
        }
        split(line, parts, " \\| ")
        n = split(parts[2], files, " ")
        for (i = 1; i <= n; i++) print files[i]
        exit
      }' build.ninja)
    if (( ''${#missing[@]} )); then
      echo "Configuring read files that aren't configure inputs:" >&2
      printf '  %s\n' "''${missing[@]}" >&2
      echo "Add them to configureInputs of mkCMakePackage." >&2
      exit 1
    fi
    runHook postConfigure
  '';

  ninjaDrv = stdenv.mkDerivation (userArgs // {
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

    cmakeFlags = allCmakeFlags;

    buildPhase = ''
      runHook preBuild
      # Only the binary: as a build input, nix's dev output would propagate
      # its libraries' dependencies, such as boost, into the package's search
      # paths.
      export PATH="${lib.getBin nix}/bin:$PATH"
      export NIX_NINJA_DRV="true"
      export NIX_CONFIG="extra-experimental-features = nix-command ca-derivations dynamic-derivations"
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
    } // lib.optionalAttrs cacheConfigure {
      inherit configured skeleton;
    };
  } // lib.optionalAttrs cacheConfigure {
    configurePhase = useConfigured;
    # The configure derivation ran these.
    preConfigure = "";
    postConfigure = "";
  } // lib.optionalAttrs install {
    # Runs in the derivation that collects the build, where `$out` is set.
    NIX_NINJA_INSTALL = ''${cmake}/bin/cmake --install . --prefix "$out"'';
  } // lib.optionalAttrs (targets != null && !install) {
    NIX_NINJA_COLLECT = "true";
  });

in ninjaDrv
