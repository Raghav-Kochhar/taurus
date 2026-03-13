#!/usr/bin/env bash
set -euo pipefail

required_tools=(
  transmission-cli
  opentracker
  mktorrent
)

missing=0
for tool in "${required_tools[@]}"; do
  if command -v "$tool" >/dev/null 2>&1; then
    printf 'found %s: %s\n' "$tool" "$(command -v "$tool")"
  else
    printf 'missing %s\n' "$tool" >&2
    missing=1
  fi
done

if [[ "$missing" -ne 0 ]]; then
  printf '\ninstall the missing tools before running the local interoperability lab.\n' >&2
  exit 1
fi
