#!/usr/bin/env bash
# Requires Bun, rsvg-convert (librsvg) and cwebp (libwebp).
set -euo pipefail
exec bun "$(dirname "$0")/generate-icons.mjs"
