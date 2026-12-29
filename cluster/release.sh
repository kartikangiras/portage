#!/bin/bash
# release.sh WORKER VMM [VERSION]: a release of virtax for virtax-install to take, with the worker and the vmm of this branch.
#
# Everything else in it is virtax's own release 0.1.24, which this branch stands on, fetched from where virtax-install
# fetches it and checked against its sums. The release is made in the folder releases/ beside this file; serve this
# folder to the servers and say its address under [release] in the cluster file. A later build needs a VERSION of its own
# there and here, such as 0.1.24-two-servers.2: the servers take a version only once.
set -euo pipefail
[ $# = 2 ] || [ $# = 3 ] || { sed -n '2,9s/^# \?//p' "$0" >&2; exit 2; }
worker=$(realpath "$1") vmm=$(realpath "$2")
base=0.1.24 version=${3:-0.1.24-two-servers} arch=$(uname -m)
from=https://storage.googleapis.com/virtax-releases/releases/$base
out=$(realpath "$(dirname "$0")")/releases/$version
server=virtax-server-linux-$arch.tar.gz

mkdir -p "$out"
cd "$out"
curl -fsSL -o sums "$from/SHA256SUMS"
for file in "$server" "virtax-guest-$arch.tar.gz" "virtax-host-dkms_${base}_all.deb" manifest.json; do
    curl -fsSL -o "$file" "$from/$file"
    grep " \*\?$file\$" sums | sha256sum --check --quiet
done

mkdir server
tar -xzf "$server" -C server
install -m 755 "$worker" server/bin/virtax-worker
install -m 755 "$vmm" server/bin/virtax-vmm
tar -czf "$server" -C server .
rm -r server sums

python3 - "$version" <<'P'
import json, sys
manifest = json.load(open("manifest.json"))
manifest["version"] = sys.argv[1]
manifest["knows"].append("worker.lend")
json.dump(manifest, open("manifest.json", "w"), indent=2)
P
rm -f SHA256SUMS
sha256sum -- * > SHA256SUMS
echo "$out"
