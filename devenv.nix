{ pkgs, ... }:
{
  devenv.latestVersion = "2.4.0";

  packages = [
    pkgs.aws-lc
    pkgs.bashInteractive
    pkgs.biome
    pkgs.cargo
    pkgs.cargo-audit
    pkgs.clippy
    pkgs.coreutils
    pkgs.deadnix
    pkgs.git
    pkgs.jq
    pkgs.just
    pkgs.nix
    pkgs.nixfmt
    pkgs.pkg-config
    pkgs.shfmt
    pkgs.rust-analyzer
    pkgs.rustc
    pkgs.rustfmt
    pkgs.statix
  ];

  enterTest = "just check";
}
