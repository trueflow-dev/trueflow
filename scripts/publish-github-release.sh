#!/usr/bin/env bash
set -euo pipefail

die() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

[[ $# == 2 ]] || die "usage: $0 TAG ARTIFACT_DIR"
tag=$1
[[ $tag =~ ^v[0-9][A-Za-z0-9.+-]*$ ]] || die "invalid release tag: $tag"
cd -- "$2"

arm="trueflow-$tag-aarch64-apple-darwin.tar.gz"
linux="trueflow-$tag-x86_64-unknown-linux-musl.tar.gz"
sums="trueflow-$tag-SHA256SUMS.txt"

shopt -s nullglob dotglob
archives=(*.tar.gz)
[[ ${#archives[@]} == 2 ]] || die "expected exactly two release archives"
for archive in "$arm" "$linux"; do
  [[ -f $archive && ! -L $archive && -s $archive ]] || die "missing or invalid archive: $archive"
done

[[ ! -L $sums ]] || die "invalid checksum path: $sums"
if command -v shasum >/dev/null 2>&1; then
  shasum -a 256 "$arm" "$linux" >"$sums"
else
  sha256sum "$arm" "$linux" >"$sums"
fi

gh release create "$tag" "$arm" "$linux" "$sums" --draft --verify-tag
gh release edit "$tag" --draft=false
