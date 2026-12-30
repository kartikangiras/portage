#!/bin/bash
# get.sh: gets what the programs beside it need into .built/, without building anything: GitHub's servers built it of these
# very files, and tested it. It is the same that build.sh makes here in some minutes.
#
#   ./get.sh           gets it, some 20 MB
#   ./get.sh --name    says what GitHub calls it, for the files as they are here
#
# It needs Ubuntu 24.04 or the like on x86-64, and
#   sudo apt install busybox-static curl e2fsprogs iproute2 python3 xz-utils
set -euo pipefail
cd "$(dirname "$0")"
from=${FROM:-https://github.com/kartikangiras/portage/releases/download/built}
sums=$(cd .. && find source patches tests/check.c -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum)
name=portage-$(sha256sum <<< "$sums" | cut -c 1-12).tar.xz
if [ "${1:-}" = --name ]; then
    echo "$name"
    exit
fi

for tool in busybox curl mkfs.ext4 xz; do
    command -v "$tool" > /dev/null || { echo "get.sh needs $tool, see the top of this file" >&2; exit 1; }
done
mkdir -p .built
echo "getting $name"
if ! curl -fsSL -o ".built/$name" "$from/$name"; then
    echo "GitHub has none that was built of the files as they are here: ./build.sh builds it on this computer" >&2
    exit 1
fi
tar -xJf ".built/$name" -C .built
rm ".built/$name"
./guest.sh
