#!/bin/bash
# build.sh: makes all that the programs beside it need, in .built/: virtax 0.1.24 with Portage in it, of that the machine
# monitor, the guest kernel of that release, and a disk with a small system for the machine. The first time takes some
# minutes, and nothing is installed.
#
# It needs Ubuntu 24.04 or the like on x86-64, Rust (https://rustup.rs), and
#   sudo apt install build-essential busybox-static curl e2fsprogs git iproute2 python3 xz-utils linux-headers-$(uname -r)
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p .built
built=$PWD/.built portage=$(cd .. && pwd)

for tool in busybox cargo curl gcc git make mkfs.ext4 xz; do
    command -v "$tool" > /dev/null || { echo "build.sh needs $tool, see the top of this file" >&2; exit 1; }
done

# virtax 0.1.24 as it was released, with the files that Portage adds and with its changes to virtax's own.
virtax=$built/virtax commit=f7e1cdbd367136525934cd8ce0f84f4637a5a61b
made=$(cd "$portage" && find source patches -type f -print0 | sort -z | xargs -0 sha256sum | sha256sum | cut -d ' ' -f 1)
if [ "$(cat "$built/portage" 2> /dev/null || true)" != "$made" ]; then
    echo "getting virtax 0.1.24 and adding Portage"
    if [ ! -d "$virtax/.git" ]; then
        git init -q "$virtax"
        git -C "$virtax" remote add origin https://github.com/boxd-sh/virtax
        git -C "$virtax" fetch -q --depth 1 origin "$commit"
    fi
    git -C "$virtax" checkout -q --force "$commit"
    git -C "$virtax" clean -fdq -e target
    git -C "$virtax" apply --whitespace=nowarn "$portage"/patches/*.patch
    cp -R "$portage/source/." "$virtax/"
    echo "$made" > "$built/portage"
fi

# virtax's monitor is built beside a kernel module of virtax's that is written in Zig, by the very version that virtax's
# ./setup names. The module is not used here, but cargo builds it all the same.
version=$(sed -n 's/^zig_version=//p' "$virtax/setup")
sum=$(sed -n '/^x86_64)/,/;;/s/^ *zig_sha256=//p' "$virtax/setup")
if [ "$(zig version 2> /dev/null || true)" != "$version" ]; then
    if [ ! -x "$built/zig/zig" ]; then
        echo "getting zig $version"
        curl -fsSL -o "$built/zig.tar.xz" "https://ziglang.org/download/$version/zig-x86_64-linux-$version.tar.xz"
        echo "$sum  $built/zig.tar.xz" | sha256sum --check --quiet
        mkdir -p "$built/zig"
        tar -xf "$built/zig.tar.xz" -C "$built/zig" --strip-components 1
        rm "$built/zig.tar.xz"
    fi
    export PATH=$built/zig:$PATH
fi

echo "building virtax's machine monitor"
(cd "$virtax" && cargo build --release --locked -p virtax-vmm)
target=${CARGO_TARGET_DIR:-$virtax/target}
install -m 755 "$target/release/virtax-vmm" "$target/release/portage-try" "$built/"

if [ ! -f "$built/bzImage" ]; then
    echo "getting the guest kernel of virtax 0.1.24"
    from=https://storage.googleapis.com/virtax-releases/releases/0.1.24
    guest=virtax-guest-x86_64.tar.gz
    curl -fsSL -o "$built/$guest" "$from/$guest"
    curl -fsSL "$from/SHA256SUMS" | grep " $guest\$" | (cd "$built" && sha256sum --check --quiet)
    tar -xzf "$built/$guest" -C "$built" ./bzImage
    rm "$built/$guest"
fi

echo "making the machine's disk"
gcc -O2 -static -pthread -o "$built/check" check.c
system=$(mktemp -d)
trap 'rm -rf "$system"' EXIT
mkdir -p "$system"/{bin,data,dev,etc,proc,sys,tmp}
cp "$(command -v busybox)" "$system/bin/busybox"
cp "$built/check" "$system/bin/check"
install -m 755 init "$system/init"
rm -f "$built/disk.img"
truncate -s 200M "$built/disk.img"
mkfs.ext4 -q -E root_owner=0:0 -d "$system" "$built/disk.img"
echo "done: sudo ./watch.py shows a machine, and sudo ./run.py checks one"
