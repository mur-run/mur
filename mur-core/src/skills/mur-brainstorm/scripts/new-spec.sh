#!/bin/sh
# Create a dated design-spec skeleton (MUR mur-brainstorm, step 6).
# Usage: new-spec.sh <topic> [specs-dir]
# Prints the created path on stdout and nothing else. Never overwrites.
set -eu

usage="usage: new-spec.sh <topic> [specs-dir]"
if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
  echo "$usage" >&2
  exit 2
fi

topic=$1
dir=${2:-docs/superpowers/specs}

slug=$(printf '%s' "$topic" \
  | LC_ALL=C tr 'ABCDEFGHIJKLMNOPQRSTUVWXYZ' 'abcdefghijklmnopqrstuvwxyz' \
  | LC_ALL=C tr -c 'a-z0-9-' '-' \
  | tr -s '-' \
  | sed 's/^-//; s/-$//')

if [ -z "$slug" ]; then
  echo "new-spec.sh: topic \"$topic\" has no ASCII letters or digits (e.g. a Chinese-only topic); pass an English slug" >&2
  exit 1
fi

if [ ! -d "$dir" ]; then
  echo "new-spec.sh: specs dir \"$dir\" does not exist; create it or pass the right one" >&2
  exit 1
fi

today=$(date +%Y-%m-%d)
path="$dir/$today-$slug-design.md"

set -C
if ! { cat >"$path" <<EOF
# $topic — design

**Date:** $today
**Status:** Draft

## Problem

## Decisions

## Design

## Testing

## Non-goals
EOF
} 2>/dev/null; then
  echo "new-spec.sh: $path already exists or cannot be created; refusing to overwrite" >&2
  exit 1
fi

printf '%s\n' "$path"
