#!/usr/bin/env bash
# Package one previously tested static release binary from the repository root.
set -euo pipefail
export LC_ALL=C
target=${1:?Pass a Linux musl target}
binary=${2:-target/$target/release/sandport}
case "$target" in
  x86_64-unknown-linux-musl) machine=X86-64 ;;
  aarch64-unknown-linux-musl) machine=AArch64 ;;
  *) echo "Unsupported target $target" >&2; exit 1 ;;
esac
version=$(cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "sandport") | .version')
grep -Fqx "Sandport $version | Third-party software notices" THIRD-PARTY-NOTICES.txt
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

readelf -hlWd "$binary" > "$stage/elf"
grep -q "Machine:.*$machine" "$stage/elf"
if grep -Eq 'INTERP|\(NEEDED\)' "$stage/elf"; then
  echo "Expected a static ELF" >&2
  exit 1
fi
cargo tree --locked --prefix none --target "$target" --edges normal,build |
  awk '$1 != "sandport" {sub(/^v/,"",$2); print $1, $2}' | sort -u > "$stage/crates"
awk '/^Additional packages in locked metadata only/ {exit} NR > 1 && $3 == "|" {print $1, $2}' THIRD-PARTY-NOTICES.txt |
  sort -u > "$stage/notices"
diff -u "$stage/crates" "$stage/notices"

out="dist/v$version"
mkdir -p "$out" "$stage/package"
install -m 755 "$binary" "$stage/package/sandport"
install -m 755 docs/examples/quickstart.sh "$stage/package/quickstart.sh"
cp --parents LICENSE README.md THIRD-PARTY-NOTICES.txt docs/{operations.md,developer-tools.md,volumes.md,compatibility.csv,examples/quickstart.sh} tests/kortix/README.md "$stage/package/"
tar -C "$stage/package" --format=ustar --sort=name --numeric-owner --owner=0 --group=0 \
  --mode='u+rwX,go+rX,go-w' --mtime=@0 -cf - LICENSE README.md THIRD-PARTY-NOTICES.txt docs quickstart.sh sandport tests |
  gzip -n -9 > "$stage/archive.tar.gz"
mv "$stage/archive.tar.gz" "$out/sandport-v$version-$target.tar.gz"
