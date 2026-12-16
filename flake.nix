{
  description = "Akort: orchestration-first coding agent platform";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
    }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      toolchainFor = pkgs: (rust-overlay.lib.mkRustBin { } pkgs).fromRustupToolchainFile ./rust-toolchain.toml;
      akortFor =
        pkgs:
        pkgs.callPackage ./nix/package.nix {
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchainFor pkgs;
            rustc = toolchainFor pkgs;
          };
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        akort = akortFor pkgs;
        default = akort;
      });

      overlays.default = final: _prev: { akort = akortFor final; };

      nixosModules.default = import ./nix/nixos-module.nix self;
      darwinModules.default = import ./nix/darwin-module.nix self;

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ (akortFor pkgs) ];
          packages = [
            (toolchainFor pkgs)
            pkgs.nodejs_22
          ];
          LD_LIBRARY_PATH = lib.optionalString pkgs.stdenv.hostPlatform.isLinux (
            lib.makeLibraryPath (akortFor pkgs).runtimeLibs
          );
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
