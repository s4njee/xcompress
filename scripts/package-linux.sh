#!/bin/sh
set -eu

if [ "$#" -gt 1 ]; then
    printf 'Usage: %s [output-directory]\n' "$0" >&2
    exit 2
fi
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
out=${1:-"$root/target/dist"}
mkdir -p -- "$out"
out=$(CDPATH='' cd -- "$out" && pwd)
cd -- "$root"

export LC_ALL=C
rust_host=$(rustc -vV | sed -n 's/^host: //p')
if [ "$(uname -s)" != Linux ] || [ "$rust_host" != x86_64-unknown-linux-gnu ]; then
    printf 'This bundle recipe targets native x86-64 GNU/Linux builds.\n' >&2
    exit 2
fi
epoch=${SOURCE_DATE_EPOCH:-0}
case "$epoch" in
    *[!0-9]*)
        printf 'SOURCE_DATE_EPOCH must be a nonnegative integer.\n' >&2
        exit 2
        ;;
esac
version=$(cargo metadata --locked --no-deps --format-version 1 |
    python3 -c 'import json, sys; print(next(p["version"] for p in json.load(sys.stdin)["packages"] if p["name"] == "xc-cli"))')
name="xc-$version-$rust_host"
target_dir=${CARGO_TARGET_DIR:-"$root/target"}

cargo build --release --locked --target "$rust_host" --target-dir "$target_dir" --bin xc --bin xct
stage=$(mktemp -d "$out/.xc-package.XXXXXX")
trap 'rm -r -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
bundle="$stage/$name"
docs="$bundle/share/doc/xc"
install -d "$bundle/bin" "$bundle/share/man/man1" "$docs/docs" "$docs/bench" "$docs/tests/fixtures"
install -m 755 "$target_dir/$rust_host/release/xc" "$target_dir/$rust_host/release/xct" "$bundle/bin/"
install -m 644 man/xc.1 man/xct.1 "$bundle/share/man/man1/"
install -m 644 README.md LICENSE plan.md "$docs/"
install -m 644 docs/*.md docs/*.tsv "$docs/docs/"
install -m 644 bench/streaming.py bench/xc_progress.py bench/waitrss.c "$docs/bench/"
install -m 644 crates/xc-cli/tests/fixtures/README.md crates/xc-cli/tests/fixtures/libarchive-COPYING "$docs/tests/fixtures/"

{
    printf 'Package: %s\nTarget: %s\n' "$name" "$rust_host"
    if [ -r /etc/os-release ]; then
        sed -n 's/^PRETTY_NAME=/Build system: /p' /etc/os-release
    fi
    printf 'Rust: '
    rustc --version
    printf 'Build libc: '
    getconf GNU_LIBC_VERSION
    for binary in xc xct; do
        readelf -W --version-info "$bundle/bin/$binary" > "$stage/versions"
        floor=$(awk '/Name: GLIBC_[0-9]/ { for (i = 1; i < NF; i++) if ($i == "Name:") print $(i + 1) }' "$stage/versions" |
            sort -V | tail -n 1)
        printf '\n%s direct glibc symbol floor: %s\n' "$binary" "${floor:-unknown}"
        printf '%s direct ELF library dependencies:\n' "$binary"
        readelf -W --dynamic "$bundle/bin/$binary" > "$stage/dynamic"
        sed -n 's/^.*Shared library: \[\([^]]*\)\].*$/  \1/p' "$stage/dynamic"
    done
} > "$docs/BUILD-INFO"

tar --format=ustar --sort=name --mtime="@$epoch" --owner=0 --group=0 --numeric-owner \
    --mode='u+rwX,go+rX,go-w' -C "$stage" -cf "$stage/$name.tar" "$name"
gzip -n -9 "$stage/$name.tar"
(cd -- "$stage" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
mv -- "$stage/$name.tar.gz" "$stage/$name.tar.gz.sha256" "$out/"
printf '%s\n' "$out/$name.tar.gz"
