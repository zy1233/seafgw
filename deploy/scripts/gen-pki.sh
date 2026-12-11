#!/bin/sh
# Makes the certificates for seafgw mutual TLS.
#
#   gen-pki.sh OUT_DIR GATEWAY_NAME SERVER_NAME [SERVER_NAME ...]
#
# OUT_DIR/gateway-ca.crt   CA of the gateway client certificates (nginx).
# OUT_DIR/gateway.crt/.key client certificate of the gateway (seafgwd).
# OUT_DIR/server-ca.crt    private CA of the token endpoint (seafgwd).
# OUT_DIR/server.crt/.key  server certificate of the token endpoint (nginx).
#
# Keep gateway-ca.key and server-ca.key offline. The script prints the SHA-1
# fingerprint that "manage.py seafgw_gateway add --cert" also computes.
set -eu
[ $# -ge 3 ] || { echo "usage: $0 OUT_DIR GATEWAY_NAME SERVER_NAME..." >&2; exit 2; }
out=$1; gw=$2; shift 2
mkdir -p "$out"
cd "$out"
umask 077
days=3650

if [ ! -f gateway-ca.key ]; then
    openssl req -x509 -newkey rsa:3072 -nodes -keyout gateway-ca.key -out gateway-ca.crt \
        -days $days -subj "/CN=seafgw gateway CA" \
        -addext basicConstraints=critical,CA:true -addext keyUsage=critical,keyCertSign,cRLSign 2>/dev/null
fi
if [ ! -f server-ca.key ]; then
    openssl req -x509 -newkey rsa:3072 -nodes -keyout server-ca.key -out server-ca.crt \
        -days $days -subj "/CN=seafgw token endpoint CA" \
        -addext basicConstraints=critical,CA:true -addext keyUsage=critical,keyCertSign,cRLSign 2>/dev/null
fi

openssl req -newkey rsa:3072 -nodes -keyout gateway.key -out gateway.csr -subj "/CN=$gw" 2>/dev/null
printf 'basicConstraints=CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=clientAuth\n' > gw.ext
openssl x509 -req -in gateway.csr -CA gateway-ca.crt -CAkey gateway-ca.key -CAcreateserial \
    -out gateway.crt -days 825 -extfile gw.ext 2>/dev/null

san=""
for n in "$@"; do
    case $n in
        *[!0-9.]*) san="$san,DNS:$n" ;;
        *) san="$san,IP:$n" ;;
    esac
done
san=${san#,}
openssl req -newkey rsa:3072 -nodes -keyout server.key -out server.csr -subj "/CN=$1" 2>/dev/null
printf 'basicConstraints=CA:false\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=%s\n' "$san" > srv.ext
openssl x509 -req -in server.csr -CA server-ca.crt -CAkey server-ca.key -CAcreateserial \
    -out server.crt -days 825 -extfile srv.ext 2>/dev/null

rm -f gateway.csr server.csr gw.ext srv.ext
chmod 644 gateway-ca.crt server-ca.crt gateway.crt server.crt
echo "gateway certificate fingerprint (SHA-1):"
openssl x509 -in gateway.crt -noout -fingerprint -sha1 | sed 's/.*=//; s/://g' | tr 'A-F' 'a-f'
