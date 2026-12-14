#!/usr/bin/env bash
# Bump the workspace version in Cargo.toml, commit, and tag.
#
# Usage:
#   ./scripts/bump-version.sh patch      # 0.1.5 -> 0.1.6
#   ./scripts/bump-version.sh minor      # 0.1.5 -> 0.2.0
#   ./scripts/bump-version.sh major      # 0.1.5 -> 1.0.0
#   ./scripts/bump-version.sh 1.2.3      # explicit version

set -euo pipefail

LEVEL="${1:-}"

if [ -z "$LEVEL" ]; then
  echo "Usage: $0 <patch|minor|major|x.y.z>"
  exit 1
fi

# Ensure working tree is clean
if [ -n "$(git status --porcelain)" ]; then
  echo "Error: working tree is not clean. Commit or stash changes first."
  exit 1
fi

CURRENT_VERSION=$(awk -F'"' '/^\[workspace\.package\]/{in_pkg=1} in_pkg && /^version =/{print $2; exit}' Cargo.toml)
IFS='.' read -r MAJOR MINOR PATCH <<< "$CURRENT_VERSION"

case "$LEVEL" in
  patch) NEW_VERSION="${MAJOR}.${MINOR}.$((PATCH + 1))" ;;
  minor) NEW_VERSION="${MAJOR}.$((MINOR + 1)).0" ;;
  major) NEW_VERSION="$((MAJOR + 1)).0.0" ;;
  *)
    if [[ "$LEVEL" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
      NEW_VERSION="$LEVEL"
    else
      echo "Error: invalid version or bump level '$LEVEL'"
      exit 1
    fi
    ;;
esac

# Update workspace version in Cargo.toml
awk -v new_ver="$NEW_VERSION" '
  /^\[workspace\.package\]/ { in_pkg=1 }
  in_pkg && /^version = / { print "version = \"" new_ver "\""; in_pkg=0; next }
  { print }
' Cargo.toml > Cargo.toml.tmp && mv Cargo.toml.tmp Cargo.toml

# Refresh Cargo.lock for workspace member versions
cargo metadata --format-version 1 > /dev/null

# Commit and tag
git add Cargo.toml Cargo.lock
git commit -m "chore: bump version to $NEW_VERSION"
git tag "v$NEW_VERSION"

echo ""
echo "  ✓ Bumped $CURRENT_VERSION → v$NEW_VERSION"
echo "  ✓ Created commit and tag v$NEW_VERSION"
echo ""
echo "  To publish:"
echo "    git push origin main --tags"
