#!/usr/bin/env bash
# Builds and pushes one Vynil package with the agent image of the same release.
# Usage: publish-box.sh <box directory> <package repository> <version> <agent image repository>
# Reads USERNAME and PASSWORD (registry credentials). CONTAINER selects the engine
# (default docker). The repository is never modified.
set -euo pipefail

BOX="$1" REPOSITORY="$2" VERSION="$3" AGENT="$4"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cp -r "$BOX/." "$WORK/"
sed -i "s|app_version:.*|app_version: ${VERSION}|" "$WORK/package.yaml"
# mktemp creates a 0700 directory, the agent runs as nobody.
chmod -R a+rX "$WORK"

"${CONTAINER:-docker}" run --rm -v "$WORK:/src:ro" -e USERNAME -e PASSWORD \
  "ghcr.io/${AGENT}:${VERSION}" \
  package build --source /src --tag "$VERSION" --registry ghcr.io --name "$REPOSITORY"
