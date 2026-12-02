{
  description = "ariadne - read-only codebase search MCP server";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, flake-utils, rust-overlay }:
    flake-utils.lib.eachDefaultSystem (system:
      let
        overlays = [ (import rust-overlay) ];
        pkgs = import nixpkgs { inherit system overlays; };

        # Single version source of truth: rust-toolchain.toml.
        rustToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };
      in
      {
        packages.default = rustPlatform.buildRustPackage {
          pname = "ariadne";
          version = "0.1.0";
          # Only the Rust workspace: indexer/ (Bun/TS) must not affect this derivation.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./crates
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.protobuf
            pkgs.cmake
            pkgs.pkg-config
            pkgs.cacert
          ];
          buildInputs = [ pkgs.zstd pkgs.aws-lc ];

          # reqwest/rustls loads the OS trust store eagerly; the sandbox has none.
          preCheck = ''
            export SSL_CERT_FILE=${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt
          '';
        };

        devShells.default = pkgs.mkShell {
          nativeBuildInputs = [
            rustToolchain
            pkgs.cargo-tarpaulin
            pkgs.pkg-config
            pkgs.protobuf
            pkgs.cmake
            pkgs.git
            # Bun runs the TypeScript indexer in indexer/ (biome comes from its devDependencies).
            pkgs.bun
            # The plan-cycle pipeline validates flake.nix with nixpkgs-fmt.
            pkgs.nixpkgs-fmt
          ];

          env = {
            RUST_BACKTRACE = "1";
          };
        };
      }
    );
}
