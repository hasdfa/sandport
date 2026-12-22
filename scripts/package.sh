#!/usr/bin/env bash
# Package the server and, when supplied, the dashboard from the repository root.
set -euo pipefail
export LC_ALL=C
target=${1:?Pass a Linux musl target}
binary=${2:-target/$target/release/sandport}
dashboard=${3:-}
case "$target" in
  x86_64-unknown-linux-musl) machine=X86-64 ;;
  aarch64-unknown-linux-musl) machine=AArch64 ;;
  *) echo "Unsupported target $target" >&2; exit 1 ;;
esac
version=$(cargo metadata --locked --no-deps --format-version 1 | jq -er '.packages[] | select(.name == "sandport") | .version')
grep -Fqx "Sandport $version | Third-party software notices" THIRD-PARTY-NOTICES.txt
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

check_static() {
  readelf -hlWd "$1" > "$stage/elf"
  grep -q "Machine:.*$machine" "$stage/elf"
  if grep -Eq 'INTERP|\(NEEDED\)' "$stage/elf"; then
    echo "Expected a static ELF: $1" >&2
    exit 1
  fi
}

archive() {
  local name=$1
  shift
  tar -C "$stage/$name" --format=ustar --sort=name --numeric-owner --owner=0 --group=0 \
    --mode='u+rwX,go+rX,go-w' --mtime=@0 -cf - "$@" | gzip -n -9 > "$stage/archive.tar.gz"
  mv "$stage/archive.tar.gz" "$out/$name-v$version-$target.tar.gz"
}

check_static "$binary"
cargo tree --locked --prefix none --target "$target" --edges normal,build |
  awk '$1 != "sandport" {sub(/^v/,"",$2); print $1, $2}' | sort -u > "$stage/crates"
awk '/^Additional packages in locked metadata only/ {exit} NR > 1 && $3 == "|" {print $1, $2}' THIRD-PARTY-NOTICES.txt |
  sort -u > "$stage/notices"
diff -u "$stage/crates" "$stage/notices"

out="dist/v$version"
mkdir -p "$out" "$stage/sandport"
install -m 755 "$binary" "$stage/sandport/sandport"
install -m 755 docs/examples/quickstart.sh "$stage/sandport/quickstart.sh"
cp --parents LICENSE README.md THIRD-PARTY-NOTICES.txt dashboard/README.md docs/{operations.md,developer-tools.md,volumes.md,compatibility.csv,examples/quickstart.sh} tests/kortix/README.md "$stage/sandport/"
archive sandport LICENSE README.md THIRD-PARTY-NOTICES.txt dashboard docs quickstart.sh sandport tests

if [[ -n "$dashboard" ]]; then
  check_static "$dashboard"
  cargo tree --locked --manifest-path dashboard/server/Cargo.toml --prefix none --target "$target" --edges normal,build |
    awk '$1 != "sandport-dashboard" {sub(/^v/,"",$2); print $1, $2}' | sort -u > "$stage/dashboard-crates"
  comm -23 "$stage/dashboard-crates" "$stage/notices" > "$stage/missing"
  if [[ -s "$stage/missing" ]]; then
    echo "Missing dashboard notices" >&2
    cat "$stage/missing" >&2
    exit 1
  fi
  test -s dashboard/dist/index.html
  test -s dashboard/dist/licenses.txt
  dir="$stage/sandport-dashboard"
  mkdir -p "$dir/dist"
  install -m 755 "$dashboard" "$dir/sandport-dashboard"
  cp LICENSE THIRD-PARTY-NOTICES.txt dashboard/README.md "$dir/"
  cp -R dashboard/dist/{assets,index.html,licenses.txt} "$dir/dist/"
  archive sandport-dashboard LICENSE README.md THIRD-PARTY-NOTICES.txt dist sandport-dashboard
fi
