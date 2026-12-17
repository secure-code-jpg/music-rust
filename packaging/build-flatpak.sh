#!/bin/sh
set -eu

root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
app_id=io.github.secure_code_jpg.PlainMusic
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

cd "$root"
mkdir -p "$stage/source/.cargo" "$root/dist"
cp Cargo.toml Cargo.lock LICENSE "$stage/source/"
cp -R src packaging "$stage/source/"
cp "packaging/$app_id.yml" "$stage/"
cargo vendor --locked --versioned-dirs "$stage/source/vendor" > /dev/null
# Cargo resolves every target in the lockfile. Only ship notices for the
# dependency graph of the native Linux build.
cargo tree --locked --edges normal,build --prefix none --format '{p}' > "$stage/tree"
awk 'NR > 1 {print $1 "-" substr($2, 2)}' "$stage/tree" | sort -u > "$stage/crates"
while IFS= read -r package; do
    crate="$stage/source/vendor/$package"
    test -d "$crate"
    for notice in "$crate"/LICENSE* "$crate"/COPYING* "$crate"/NOTICE* "$crate"/fonts/*.txt; do
        if [ -f "$notice" ]; then
            install -Dm644 "$notice" "$stage/source/dependency-licenses/${crate##*/}/${notice##*/}"
        fi
    done
done < "$stage/crates"
cat > "$stage/source/.cargo/config.toml" <<'CONFIG'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
CONFIG

flatpak-builder --user --disable-rofiles-fuse --install-deps-from=flathub \
    --state-dir="$root/.flatpak-builder" --repo="$stage/repo" \
    "$stage/build" "$stage/$app_id.yml"
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$stage/repo" "$root/dist/PlainMusic.flatpak" "$app_id" master
