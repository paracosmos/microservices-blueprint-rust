#!/usr/bin/env sh
# Installs the pinned oasdiff release into <dir> after checking its SHA-256.
#
#   scripts/ci/install-oasdiff.sh <dir>
set -eu

version=1.46.0
case $(uname -s)-$(uname -m) in
  Linux-x86_64) asset=linux_amd64 sum=f426537c8798109d096d2b72e63b02bfcc1de03f3b732c215032b872f76b39c9 ;;
  Linux-aarch64 | Linux-arm64) asset=linux_arm64 sum=10b4eaab5e1f43021a9963b9087710b0603c430cb14b24c5897568cffce275a9 ;;
  Darwin-*) asset=darwin_all sum=a3e21a4d715f4b53ab2cef7cc5c8ec3da5916eefb60c318bf34a829ec0ab05ec ;;
  *) echo "no oasdiff build for $(uname -s) $(uname -m)" >&2; exit 1 ;;
esac
[ $# -eq 1 ] || { echo "usage: scripts/ci/install-oasdiff.sh <dir>" >&2; exit 2; }
dir=$1
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
tarball="oasdiff_${version}_${asset}.tar.gz"
curl -fsSL -o "$tmp/$tarball" "https://github.com/oasdiff/oasdiff/releases/download/v$version/$tarball"
if command -v sha256sum > /dev/null; then
  echo "$sum  $tmp/$tarball" | sha256sum -c - > /dev/null
else
  echo "$sum  $tmp/$tarball" | shasum -a 256 -c - > /dev/null
fi
tar -xzf "$tmp/$tarball" -C "$tmp" oasdiff
mkdir -p "$dir"
install -m 0755 "$tmp/oasdiff" "$dir/oasdiff"
"$dir/oasdiff" --version
