# Release notes

## 3.2.1

- Run the repository checks directly with `just check` and `just verify`.
  The checks no longer require a Git hook or a separate check runner.
- Build the server and run the offline tests with `just sangulum` on Linux.

## 3.2.0

Ports the fixes of the original server up to v3.2.2. The Agent Skills it serves over MCP
since v3.2.0 are not included.

- NVF lookups cover all options again. The documentation now loads most of them from
  separate files, which left 64 of about 2,500. An incomplete catalogue is an error.
- `source=pinned` describes and lists NixOS options at the locked nixpkgs revision with
  `type=option` and `action=browse`.
- NixOS option searches rank a module's own options first, for example
  `services.nginx.*` for `nginx`.
- Requests answered with 502, 503 or 504 are repeated twice within their timeout.
- Wiki searches skip translations and redirects and show snippets without wikitext.
- Noogle results keep their Markdown and include the definition and source position.
- Program searches name the package attribute. Cache checks report a missing version
  as such. nix.dev searches no longer match unrelated short words. Home Manager
  options such as `__config__` keep their underscores.
- Both tools declare that they are read-only.
- `just live` checks the real services and `just upstream` lists unported changes.

## Rust fork

The fork uses the `mcp-nixos` binary for both supported stdio protocol revisions.
Pin a Git revision of this repository to reproduce a particular build.

Release notes for the original Python implementation are available in the
[upstream changelog](https://github.com/utensils/mcp-nixos/blob/v3.1.0/RELEASE_NOTES.md).
