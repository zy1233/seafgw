#!/bin/bash
# Installs the seafgw_token plugin into a Seafile docker container and
# registers one gateway.
#
#   setup-server.sh -c CONTAINER -n GATEWAY_NAME -C GATEWAY_CERT -i CIDRS [-g GROUP_ID]
#                   [-o NGINX_CONF_OUT]
#
# -c  Seafile container (default: seafile)
# -n  gateway name, 1 to 30 characters (device name "seafgw@<name>")
# -C  client certificate of the gateway (PEM)
# -i  source addresses the gateway may use, comma-separated CIDR
# -g  only members of this Seafile group may use the gateway
# -o  write the nginx server block for the token endpoint here
# -u  seahub address for that nginx (default: http://seafile:80)
#
# The script can run again: it keeps the existing secret and settings.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
plugin_src=$(cd "$here/../../seahub-plugin" && pwd)/seafgw_token
container=seafile name="" cert="" ips="" group="" out="" upstream=http://seafile:80
while getopts c:n:C:i:g:o:u: opt; do
    case $opt in
        c) container=$OPTARG ;; n) name=$OPTARG ;; C) cert=$OPTARG ;; i) ips=$OPTARG ;;
        g) group=$OPTARG ;; o) out=$OPTARG ;; u) upstream=$OPTARG ;;
        *) sed -n '2,16p' "$0"; exit 2 ;;
    esac
done
[ -n "$name" ] && [ -f "$cert" ] && [ -n "$ips" ] || { sed -n '2,16p' "$0"; exit 2; }

dx() { docker exec "$container" "$@"; }
# seahub.sh python-env always exits 0, so look at the output.
manage() {
    local out
    out=$(dx bash -c 'cd /opt/seafile/seafile-server-latest && ./seahub.sh python-env python3 seahub/manage.py "$@" 2>&1' _ "$@")
    printf '%s\n' "$out" | grep -v 'Load disk config' || true
    if printf '%s' "$out" | grep -qE 'Traceback|CommandError|Unknown command|^Error'; then
        echo "manage.py $1 failed" >&2
        exit 1
    fi
}

conf=$(dx bash -c 'readlink -f /opt/seafile/conf')/seahub_settings.py

# 1. Plugin code. A read-only mount at /opt/seafgw-plugin wins; else copy it
#    to the data volume so it stays when the container is made again.
if dx test -f /opt/seafgw-plugin/seafgw_token/__init__.py; then
    plugin_dir=/opt/seafgw-plugin
else
    plugin_dir=/shared/seafgw-plugin
    dx mkdir -p "$plugin_dir"
    dx rm -rf "$plugin_dir/seafgw_token"
    docker cp "$plugin_src" "$container:$plugin_dir/seafgw_token"
    dx find "$plugin_dir" -name __pycache__ -prune -exec rm -rf {} +
fi

# 2. seahub settings.
if dx grep -q '^# seafgw begin' "$conf"; then
    secret=$(dx sed -n 's/^SEAFGW_PROXY_SECRET = "\(.*\)"$/\1/p' "$conf")
else
    secret=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')
    docker exec -i "$container" bash -c "cat >> '$conf'" <<SET

# seafgw begin
import sys as _seafgw_sys
if "$plugin_dir" not in _seafgw_sys.path:
    _seafgw_sys.path.append("$plugin_dir")  # seahub pops sys.path[0] later
EXTRA_INSTALLED_APPS = list(globals().get("EXTRA_INSTALLED_APPS", [])) + ["seafgw_token"]
EXTRA_MIDDLEWARE = list(globals().get("EXTRA_MIDDLEWARE", [])) + ["seafgw_token.middleware.SeafgwTokenMiddleware"]
SEAFGW_PROXY_SECRET = "$secret"
# seafgw end
SET
fi
[ -n "$secret" ] || { echo "SEAFGW_PROXY_SECRET not found in $conf" >&2; exit 1; }

# 3. Tables and the gateway.
manage migrate seafgw_token
docker cp "$cert" "$container:/tmp/seafgw-gateway.crt"
if manage seafgw_gateway list | awk '{print $1}' | grep -qx "$name"; then
    manage seafgw_gateway remove --name "$name"
fi
args=(add --name "$name" --cert /tmp/seafgw-gateway.crt --ips "$ips")
[ -n "$group" ] && args+=(--group-id "$group")
manage seafgw_gateway "${args[@]}"
dx rm -f /tmp/seafgw-gateway.crt

# 4. nginx server block for the token endpoint.
if [ -n "$out" ]; then
    mkdir -p "$(dirname "$out")"
    sed -e "s#SEAHUB_UPSTREAM#$upstream#" -e "s#SEAFGW_PROXY_SECRET#$secret#" \
        "$here/nginx-seafgw.conf" > "$out"
    chmod 600 "$out"
    echo "nginx configuration: $out"
fi

# 5. seahub loads the middleware at start.
docker restart "$container" >/dev/null
echo "done; $container restarts now"
