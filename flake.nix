{
  description = "ariadne - read-only codebase search MCP server";

  # bun2nix (devShell CLI and the bun-nix-fresh check) is cached by
  # nix-community. Flakes consuming this one ignore nixConfig.
  nixConfig = {
    extra-substituters = [
      "https://nix-community.cachix.org"
    ];
    extra-trusted-public-keys = [
      "nix-community.cachix.org-1:mB9FSh9qf2dCimDSUo8Zy7bkq5CX+/rkCWyvRCYg3Fs="
    ];
  };

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # bun2nix turns indexer/bun.lock into indexer/bun.nix.generated and
    # installs it in the sandbox. Pinned to the fork commit of
    # nix-community/bun2nix PR #110 (accepts lockfileVersion 1-3); switch back
    # to upstream once it is released.
    bun2nix = {
      url = "github:Mic92/bun2nix/0456acb1b7394fc14c414b056aa889df5124943a";
      inputs.nixpkgs.follows = "nixpkgs-bun";
    };
    # Dedicated nixpkgs for bun: keeps the indexer on the bun that wrote
    # bun.lock (lockfileVersion 2 needs bun >= 1.4). home-manager's nixpkgs
    # (bun 1.3.13) cannot read it, and its nixpkgs.follows does not apply to
    # this input. Bump it deliberately together with bun.lock.
    nixpkgs-bun.url = "github:nixos/nixpkgs/2786a2a72088ecf32aea5b3ec52099e6a7cff78f";
  };

  outputs = { self, nixpkgs, nixpkgs-bun, flake-utils, rust-overlay, bun2nix }:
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
        # The Rust MCP server (packages.default); builds on every system.
        ariadneServer = rustPlatform.buildRustPackage {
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

        # The Bun indexer ships only where LanceDB has a prebuilt addon
        # (x86_64-darwin has none); the Rust server above builds everywhere.
        hasIndexer = builtins.elem system [ "aarch64-darwin" "x86_64-linux" "aarch64-linux" ];

        # Separate nixpkgs instance for the indexer toolchain (bun, bun2nix); the
        # Rust server and everything else stay on pkgs. The bun2nix overlay only
        # adds bunPkgs.bun2nix (CLI, hook, fetchBunDeps).
        bunPkgs = import nixpkgs-bun {
          inherit system;
          overlays = [ bun2nix.overlays.default ];
        };

        # Tree-sitter grammar .wasm files (see nix/grammars.nix).
        grammars = pkgs.callPackage ./nix/grammars.nix { };

        indexer = bunPkgs.callPackage ./nix/indexer.nix { inherit grammars; };

        indexerPackages = { inherit indexer grammars; };

        indexerChecks = {
          # Packaged launcher behaviour: basename, exec, grammars default, strict
          # arguments, cwd isolation, the refresh lock on fd 0 and no shipped tests.
          # bunPkgs: the script runs under the same bun as the indexer.
          indexer-wrapper = bunPkgs.runCommand "check-indexer-wrapper" { nativeBuildInputs = [ bunPkgs.bun ]; } ''
            bash ${./nix/check-indexer-wrapper.sh} ${indexer} ${grammars}
            touch "$out"
          '';

          # Regenerates the bun2nix output from indexer/bun.lock in the sandbox and
          # diffs it against the committed indexer/bun.nix.generated, so a bun.lock
          # change without regenerating fails nix flake check.
          # Fix: nix develop . --command bash -c 'cd indexer && bun2nix -o bun.nix.generated'
          bun-nix-fresh = bunPkgs.runCommand "check-bun-nix-fresh" { nativeBuildInputs = [ bunPkgs.bun2nix ]; } ''
            cp ${./indexer/bun.lock} bun.lock
            cp ${./indexer/package.json} package.json
            bun2nix -o bun-fresh.nix
            if ! diff ${./indexer/bun.nix.generated} bun-fresh.nix; then
              echo "ERROR: indexer/bun.nix.generated is stale; regenerate it (see the Fix line in flake.nix)"
              exit 1
            fi
            touch "$out"
          '';
        };
      in
      {
        packages = { default = ariadneServer; } // pkgs.lib.optionalAttrs hasIndexer indexerPackages;

        checks = pkgs.lib.optionalAttrs hasIndexer indexerChecks;

        devShells.default = pkgs.mkShell {
          nativeBuildInputs = [
            rustToolchain
            pkgs.cargo-tarpaulin
            pkgs.pkg-config
            pkgs.protobuf
            pkgs.cmake
            pkgs.git
            # Bun runs the TypeScript indexer in indexer/ (biome comes from its devDependencies).
            # Must stay in step with nixpkgs-bun (the indexer's bun).
            pkgs.bun
            # The plan-cycle pipeline validates flake.nix with nixpkgs-fmt.
            pkgs.nixpkgs-fmt
            # bun2nix (not on x86_64-darwin) regenerates the lock translation:
            #   cd indexer && bun2nix -o bun.nix.generated
          ] ++ pkgs.lib.optional hasIndexer bunPkgs.bun2nix;

          env = {
            RUST_BACKTRACE = "1";
          };
        };
      }
    );
}
