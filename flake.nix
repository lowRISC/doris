# Copyright lowRISC and contributors.
# Licensed under the Apache License, Version 2.0, see LICENSE for details.
# SPDX-License-Identifier: Apache-2.0

{
  description = "doris: Infrastructure Runner";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      treefmt-nix,
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = nixpkgs.legacyPackages.${system};
        docsTools = [
          pkgs.mdbook
          pkgs.mdbook-mermaid
        ];
        treefmt = treefmt-nix.lib.evalModule pkgs ./treefmt.nix;
        rustTools = [
          pkgs.cargo
          pkgs.rustc
          pkgs.clippy
          pkgs.rustfmt
          pkgs.rust-analyzer
          # rustc links wasm32 code, the plugins, with lld.
          pkgs.lld
        ];
        doris = pkgs.rustPlatform.buildRustPackage {
          pname = "doris";
          version = "0.1.0";
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./build.rs
              ./src
              ./tests
              ./assets
              ./wit
              ./sdk
              ./plugins
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          # build.rs builds the tool plugins for wasm32, which rustc links
          # with lld.
          nativeBuildInputs = [ pkgs.lld ];
          # The plugins' own unit tests, as well as doris's.
          cargoTestFlags = [ "--workspace" ];
          # The source tree tests make a git repository to hash.
          nativeCheckInputs = [ pkgs.git ];
        };
        # The crate's rustdoc, published under `api/` in the book. doris is a
        # binary, so its modules only appear with --document-private-items.
        apiDocs = doris.overrideAttrs (old: {
          pname = "doris-api-docs";
          buildPhase = ''
            runHook preBuild
            cargo doc --offline --no-deps --document-private-items
            runHook postBuild
          '';
          doCheck = false;
          installPhase = ''
            runHook preInstall
            cp -r target/doc $out
            runHook postInstall
          '';
        });
        docs = pkgs.stdenvNoCC.mkDerivation {
          pname = "doris-docs";
          version = "0.0.0";
          src = ./docs;
          nativeBuildInputs = docsTools;
          buildPhase = ''
            mdbook build --dest-dir $out
            cp -r --no-preserve=mode ${apiDocs} $out/api
            # rustdoc writes no top-level index for a single crate, but its help
            # and settings pages link to one.
            echo '<!doctype html><meta http-equiv="refresh" content="0; url=doris/index.html"><a href="doris/index.html">doris</a>' > $out/api/index.html
          '';
          dontInstall = true;
        };
        # Serves the book from the working tree, rebuilding and reloading the
        # browser on every edit. Extra arguments go to `mdbook serve`, such as
        # `nix run .#docs -- -p 3001`.
        serveDocs = pkgs.writeShellApplication {
          name = "doris-docs-serve";
          runtimeInputs = docsTools ++ [ pkgs.git ];
          text = ''
            root=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
            if [ ! -f "$root/docs/book.toml" ]; then
              echo "error: no docs/book.toml under $root; run this from the doris repo" >&2
              exit 1
            fi
            exec mdbook serve "$root/docs" --open "$@"
          '';
        };
      in
      {
        # `nix build .#docs` builds the documentation site into ./result: the
        # book, with the rustdoc under `api/`.
        packages.docs = docs;
        packages.api-docs = apiDocs;
        # `nix run .#docs` serves it live at http://localhost:3000.
        apps.docs = {
          type = "app";
          program = pkgs.lib.getExe serveDocs;
          meta.description = "Serve the doris book with live reload";
        };
        # `nix build` builds the doris binary.
        packages.default = doris;

        # `nix fmt` formats the whole tree.
        formatter = treefmt.config.build.wrapper;

        # `nix flake check` runs every check CI runs.
        checks = {
          formatting = treefmt.config.build.check self;
          inherit docs doris;
          docs-links =
            pkgs.runCommand "doris-docs-links"
              {
                nativeBuildInputs = [ pkgs.lychee ];
                # lychee builds an HTTP client even with --offline, which needs CA certificates.
                SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
              }
              ''
                # Internal links only: the build sandbox has no network. The site
                # is served under /doris/, which the 404 page's links name, so
                # check it there.
                mkdir site
                cp -r ${docs} site/doris
                lychee --offline --no-progress --root-dir "$PWD/site" site/doris
                touch $out
              '';
          # Every file carries copyright and licence information: the lowRISC
          # header, or an entry in REUSE.toml for vendored and generated files.
          reuse = pkgs.runCommand "doris-reuse" { nativeBuildInputs = [ pkgs.reuse ]; } ''
            reuse --root ${self} lint
            touch $out
          '';
        };

        devShells.default = pkgs.mkShell {
          packages =
            docsTools
            ++ rustTools
            ++ [
              treefmt.config.build.wrapper
              pkgs.lychee
              pkgs.reuse
            ];
        };
      }
    );
}
