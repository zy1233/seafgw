#!/bin/sh
# Builds cdc_golden from a seafile-server checkout and writes golden files.
#   tests/protocol-golden/gen.sh /path/to/seafile-server
# Output: tests/protocol-golden/data/*.bin and *.cdc (committed).
set -eu
SRC=${1:?path to a haiwen/seafile-server checkout}
HERE=$(cd "$(dirname "$0")" && pwd)
BUILD=$(mktemp -d)
trap 'rm -rf "$BUILD"' EXIT
cc -O2 -o "$BUILD/cdc_golden" \
   -I"$HERE/stub" -I"$SRC/common/cdc" $(pkg-config --cflags glib-2.0) \
   "$HERE/cdc_golden.c" "$SRC/common/cdc/cdc.c" "$SRC/common/cdc/rabin-checksum.c" \
   $(pkg-config --libs glib-2.0) -lcrypto
mkdir -p "$HERE/data"
python3 "$HERE/make_inputs.py" "$HERE/data"
for f in "$HERE"/data/*.bin; do
    "$BUILD/cdc_golden" "$f" > "${f%.bin}.cdc"
done
echo "golden files written to $HERE/data"
