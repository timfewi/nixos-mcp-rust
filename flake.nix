{
  description = "Rust MCP server for Nix packages, options and flakes";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/23bf3288d87fd6d46b0f2ef6e7050b770839f5d6";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      forSystems = lib.genAttrs [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      mkMcpNixos =
        { pkgs }:
        let
          inherit (pkgs) lib;
          manifest = lib.importTOML ./Cargo.toml;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = manifest.package.name;
          inherit (manifest.package) version;
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./LICENSE
              ./README.md
              ./src
              ./tests
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.aws-lc ];
          meta = {
            inherit (manifest.package) description;
            homepage = manifest.package.repository;
            license = lib.licenses.mit;
            mainProgram = manifest.package.name;
          };
        };
    in
    {
      lib.mkMcpNixos = mkMcpNixos;
      overlays.default = final: _: { mcp-nixos = mkMcpNixos { pkgs = final; }; };

      packages = forSystems (system: rec {
        mcp-nixos = mkMcpNixos { pkgs = nixpkgs.legacyPackages.${system}; };
        default = mcp-nixos;
      });

      apps = forSystems (system: rec {
        mcp-nixos = {
          type = "app";
          program = lib.getExe self.packages.${system}.mcp-nixos;
          meta.description = self.packages.${system}.mcp-nixos.meta.description;
        };
        default = mcp-nixos;
      });

      checks = forSystems (system: {
        inherit (self.packages.${system}) mcp-nixos;
      });

      devShells = forSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (self.packages.${system}.mcp-nixos) cargoDeps;
          inherit (pkgs.rustPackages_1_100) cargo rustc;
          awsLc = pkgs.symlinkJoin {
            name = "aws-lc";
            paths = [
              pkgs.aws-lc.dev
              pkgs.aws-lc
            ];
          };
          offlineCargo = pkgs.writeShellScriptBin "cargo" ''
            export AWS_LC_SYS_SYSTEM_DIR=${awsLc}
            export NIX_LDFLAGS="-rpath ${pkgs.aws-lc}/lib"
            exec ${cargo}/bin/cargo "$@" \
              --config 'source.crates-io.replace-with="vendored-sources"' \
              --config 'source.vendored-sources.directory="${cargoDeps}"'
          '';
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.default ];
            packages = with pkgs; [
              cargo-audit
              clippy
              rust-analyzer
              rustfmt
            ];
          };
        }
        // lib.optionalAttrs (system == "x86_64-linux") {
          sangulum = pkgs.mkShellNoCC {
            SANGULUM_RUST_V1_PATH = lib.makeBinPath [
              offlineCargo
              rustc
              pkgs.findutils
              pkgs.gnugrep
              pkgs.gnused
            ];
          };
        }
      );

      formatter = forSystems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
