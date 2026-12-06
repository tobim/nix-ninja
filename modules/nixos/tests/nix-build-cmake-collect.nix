{ self, pkgs, lib, ... }@args:

import ./nix-build.nix {
  flakeOutput = "example-cmake-collect";
  inputsFrom = [ pkgs.example-cmake-collect ];
  cmdline = "hello";
  expectedStdout = "Hello CMake example!";
} args
