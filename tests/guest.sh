#!/bin/bash
# guest.sh: makes what a machine boots, in .built/: the guest kernel of virtax 0.1.24, as virtax released it, and a disk with
# a small system on it, busybox and `check`. build.sh and get.sh do this at their end.
set -euo pipefail
cd "$(dirname "$0")"
built=$PWD/.built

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
