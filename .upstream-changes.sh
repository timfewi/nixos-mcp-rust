#!/usr/bin/env bash
# List changes to the original Python server after the revision in .upstream-revision.
set -euo pipefail

cd "$(dirname "$0")"
reviewed=$(<.upstream-revision)
git fetch --quiet --no-tags https://github.com/utensils/mcp-nixos.git main
latest=$(git rev-parse FETCH_HEAD)
pending=$(git log --reverse --date=short --format='- %h %ad %s' "$reviewed..$latest" -- mcp_nixos ':!mcp_nixos/__init__.py')

if [[ -z "$pending" ]]; then
  printf 'No upstream changes to review since %s.\n' "${reviewed:0:7}"
  exit 0
fi

printf 'Upstream changes to review since %s:\n\n%s\n\n' "${reviewed:0:7}" "$pending"
printf 'Port what applies, then write %s to .upstream-revision.\n' "$latest"
exit 1
