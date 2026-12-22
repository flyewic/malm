{
  description = "malm: fast, Nix-backed dev environment manager with pluggable backends";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      crane,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
          in
          f { inherit pkgs system; }
        );

      toolchainChannel = (builtins.fromTOML (builtins.readFile ./rust-toolchain.toml)).toolchain.channel;
      workspaceVersion = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).workspace.package.version;

      mkBuildRustToolchain = pkgs: pkgs.rust-bin.stable.${toolchainChannel}.minimal;
      mkDevRustToolchain = pkgs: pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

      mkMalm =
        pkgs:
        let
          lib = pkgs.lib;
          craneLib = (crane.mkLib pkgs).overrideToolchain mkBuildRustToolchain;
          src = lib.cleanSourceWith {
            src = ./.;
            filter =
              path: type:
              (lib.hasSuffix ".md" path && lib.hasInfix "/docs/" path)
              || (craneLib.filterCargoSources path type);
          };

          commonArgs = {
            inherit src;
            pname = "malm";
            version = workspaceVersion;
            strictDeps = true;
            cargoExtraArgs = "-p malm";
            doCheck = false;
          };

          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
        in
        craneLib.buildPackage (
          commonArgs
          // {
            inherit cargoArtifacts;
            nativeBuildInputs = [ pkgs.installShellFiles ];

            postInstall = lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
              installShellCompletion --cmd malm \
                --bash <($out/bin/malm completions bash) \
                --zsh <($out/bin/malm completions zsh) \
                --fish <($out/bin/malm completions fish)
            '';

            meta = {
              description = "Fast, Nix-backed dev environment manager with pluggable backends";
              homepage = "https://github.com/flyewic/malm";
              license = lib.licenses.asl20;
              mainProgram = "malm";
              platforms = supportedSystems;
            };
          }
        );
    in
    {
      packages = forAllSystems (
        { pkgs, ... }:
        let
          malm = mkMalm pkgs;
          dev-rust = mkDevRustToolchain pkgs;
        in
        {
          inherit malm dev-rust;
          default = malm;
        }
      );

      overlays.default = final: _prev: {
        malm = self.packages.${final.stdenv.hostPlatform.system}.malm;
      };

      devShells = forAllSystems (
        { pkgs, ... }:
        {
          default = pkgs.mkShell {
            packages = [
              (mkDevRustToolchain pkgs)
              pkgs.just
              pkgs.nixfmt
            ];
          };
        }
      );
    };
}
