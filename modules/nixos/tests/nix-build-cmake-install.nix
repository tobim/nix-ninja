{ self, pkgs, lib, ... }@args:

import ./nix-build.nix {
  flakeOutput = "example-cmake-install";
  inputsFrom = [ pkgs.example-cmake-install ];
  cmdline = "bin/hello";
  expectedStdout = "Hello from the installed CMake example!";
} args
