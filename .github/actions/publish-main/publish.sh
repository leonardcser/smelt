#!/usr/bin/env bash
# Adds the archives in $ARCHIVES to the prerelease `unstable`. SHA256SUMS lists
# the newest build last, and above each one a line `# <commit> <order>`, where
# <order> is the number of commits up to it. The file changes after its archives
# are there, and those it no longer lists go last, so a download works at any
# time.
set -euo pipefail

TAG=unstable
# Builds that stay besides the new one, for downloads that started.
KEPT=2

sums="$(mktemp -d)/SHA256SUMS"
if gh release view "$TAG" >/dev/null 2>&1; then
  if gh release view "$TAG" --json assets --jq '.assets[].name' | grep -qx SHA256SUMS; then
    gh release download "$TAG" --pattern SHA256SUMS --output "$sums"
  fi
else
  gh release create "$TAG" --prerelease --latest=false --target "$COMMIT" \
    --title "Builds of main" \
    --notes "The last commits of \`main\` that passed the tests, for automatic updates. The newest build is the last one in SHA256SUMS."
fi
touch "$sums"

commits() {
  sed -nE 's/.*-([0-9a-f]{40})\.tar\.gz$/\1/p' "$sums" | awk '!seen[$0]++'
}

order="$(git rev-list --count "$COMMIT")"
newest="$(awk '$1 == "#" { order = $3 } END { print order + 0 }' "$sums")"
if [ "$order" -lt "$newest" ]; then
  echo "a build of commit number $newest is published, and $COMMIT is number $order"
  exit 0
fi

kept="$(commits | grep -vx "$COMMIT" | tail -n "$KEPT" || true)"
listed="$(grep -F "${kept:-none}" "$sums" || true)"
{
  if [ -n "$listed" ]; then
    echo "$listed"
  fi
  echo "# $COMMIT $order"
  (cd "$ARCHIVES" && sha256sum -- *"-$COMMIT.tar.gz")
} >"$sums.new"
mv "$sums.new" "$sums"

gh release upload "$TAG" --clobber "$ARCHIVES"/*"-$COMMIT.tar.gz"
gh release upload "$TAG" --clobber "$sums"
gh release view "$TAG" --json assets --jq '.assets[].name' | while read -r name; do
  if [ "$name" != SHA256SUMS ] && ! grep -qF "  $name" "$sums"; then
    gh release delete-asset "$TAG" "$name" --yes
  fi
done
cat "$sums"
