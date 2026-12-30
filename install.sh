#!/bin/bash
# Builds this app and installs it. The download from the releases on GitHub is
# built already, there it only installs.
#
#   ./install.sh               build and install
#   ./install.sh --uninstall   remove it again, your settings stay
#
# PREFIX=~/.local ./install.sh installs only for you, without a password.
# For packages, DESTDIR=somewhere copies everything there, without sudo.
set -e
cd "$(dirname "$(readlink -f "$0")")"
name=$(sed -n 's/^name = "\(.*\)"/\1/p' Cargo.toml | head -1)
prefix=${PREFIX:-/usr/local}
target=$DESTDIR$prefix
sudo=
# Only ask for the password if this folder belongs to somebody else.
folder=$target
while [ ! -e "$folder" ]; do folder=$(dirname "$folder"); done
[ -w "$folder" ] || sudo=sudo

files=(
    "755 bin/$name"
    "644 share/applications/$name.desktop"
    "644 share/icons/hicolor/scalable/apps/$name.svg"
    "644 share/rusty-desktop/apps/$name.toml"
    "644 share/licenses/$name/LICENSE"
)

refresh() {
    [ -n "$DESTDIR" ] && return
    # So that "Open with" and the icons are known right away.
    $sudo update-desktop-database -q "$target/share/applications" 2>/dev/null || true
    $sudo gtk-update-icon-cache -qtf "$target/share/icons/hicolor" 2>/dev/null || true
}

if [ "$1" = --uninstall ]; then
    for file in "${files[@]}"; do $sudo rm -f "$target/${file#* }"; done
    $sudo rmdir "$target/share/licenses/$name" 2>/dev/null || true
    refresh
    echo "Removed $name. The settings are still in ~/.config/$name."
    exit
fi

if [ "$(id -u)" = 0 ] && [ -z "$DESTDIR" ]; then
    echo "Please run this as a normal user, it asks for the password when it needs it."
    exit 1
fi
if [ -e ready-made ]; then
    built=target/release/$name
    if [ -z "$DESTDIR" ] && ldd "$built" 2>&1 | grep -E "not found"; then
        echo "Please install what is missing, and update your system."
        exit 1
    fi
else
    command -v cargo >/dev/null || { echo "Rust is missing, see https://rustup.rs"; exit 1; }
    cargo build --release --locked
    built=${CARGO_TARGET_DIR:-target}/release/$name
fi

for file in "${files[@]}"; do
    path=${file#* }
    case $path in
        bin/*) from=$built ;;
        */LICENSE) from=LICENSE ;;
        *) from=$path ;;
    esac
    $sudo install -Dm"${file%% *}" "$from" "$target/$path"
done
refresh
echo "Done. Start it with: $name"
