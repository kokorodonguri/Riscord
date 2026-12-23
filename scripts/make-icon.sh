#!/usr/bin/env bash
# assets/riscord.svg から Windows の exe に埋め込む riscord.ico を作る（ImageMagick が必要）
set -euo pipefail
cd "$(dirname "$0")/../assets"
magick -background none -density 384 riscord.svg \
  -define icon:auto-resize=256,64,48,32,24,16 riscord.ico
