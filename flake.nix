{
  description = "Kurogane";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    { nixpkgs, ... }@inputs:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
    in
    inputs.flake-utils.lib.eachSystem supportedSystems (
      system:
      let
        pkgs = import nixpkgs { inherit system; };
        craneLib = inputs.crane.mkLib pkgs;
        kurogane = pkgs.callPackage ./nix/package.nix { inherit craneLib; };
      in
      {
        packages = {
          default = kurogane;
          inherit kurogane;
          inherit (kurogane) cef-binary;
        };

        apps.default = {
          type = "app";
          program = "${kurogane}/bin/kurogane";
          inherit (kurogane) meta;
        };

        devShells.default = pkgs.mkShell {
          inputsFrom = [ kurogane ];
          packages = with pkgs; [
            rustc
            cargo
            clippy
            rustfmt
          ];

          # Applications started from the shell load the Nix store's CEF
          env.CEF_PATH = "${kurogane.cef-binary}";
        };

        checks = {
          inherit kurogane;
          bundle-fixture = pkgs.callPackage ./nix/bundleFixture.nix {
            inherit craneLib kurogane;
            src = ./.;
          };
        }
        // kurogane.cef-binary.tests;
      }
    );
}
