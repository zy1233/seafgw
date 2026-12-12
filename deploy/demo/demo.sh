#!/bin/bash
# seafgw demo: Seafile CE, the token endpoint with mTLS and the gateway.
#
#   ./demo.sh up      start everything (first start takes some minutes)
#   ./demo.sh down    stop, keep data
#   ./demo.sh clean   stop and delete all data and certificates
#
# Then connect to \\<host>\seafile on port 1445 (SEAFGW_DEMO_SMB_PORT) as
# alice / demo-alice-smb or admin / demo-admin-smb.
set -euo pipefail
cd "$(dirname "$0")"
web_port=${SEAFGW_DEMO_WEB_PORT:-8000}
smb_port=${SEAFGW_DEMO_SMB_PORT:-1445}
nfs_port=${SEAFGW_DEMO_NFS_PORT:-12049}
admin_pw=${SEAFGW_DEMO_ADMIN_PASSWORD:-demo-admin}
web=http://127.0.0.1:$web_port
dc() { docker compose "$@"; }

wait_web() {
    for _ in $(seq 1 120); do
        if curl -fsS "$web/api2/ping/" 2>/dev/null | grep -q pong; then return 0; fi
        sleep 5
    done
    echo "Seafile did not start; see: docker compose logs seafile" >&2
    exit 1
}

json() { python3 -c "import json,sys; print(json.load(sys.stdin)$1)"; }

up() {
    mkdir -p run/pki run/nginx-pki run/gateway/pki
    [ -f run/pki/gateway.crt ] || ../scripts/gen-pki.sh run/pki demo seafgw-tokenproxy >/dev/null
    cp run/pki/server.crt run/pki/server.key run/pki/gateway-ca.crt run/nginx-pki/
    cp run/pki/gateway.crt run/pki/gateway.key run/pki/server-ca.crt run/gateway/pki/

    dc up -d db redis seafile
    echo "waiting for Seafile ..."
    wait_web
    ../server/setup-server.sh -c seafgw-demo-seafile -n demo -C run/pki/gateway.crt \
        -i 172.16.0.0/12,10.0.0.0/8,192.168.0.0/16 -o run/nginx.conf -u http://seafile:80
    wait_web

    # Demo user alice.
    # setup-server.sh restarts Seafile; retry until the new seahub answers.
    tok=
    for _ in $(seq 1 60); do
        tok=$(curl -fsS -d username=admin@seafgw.demo -d "password=$admin_pw" "$web/api2/auth-token/" 2>/dev/null | json '["token"]' 2>/dev/null) && break
        sleep 5
    done
    [ -n "$tok" ] || { echo "cannot log in to Seafile as admin" >&2; exit 1; }
    # Create alice once (a second PUT fails on Seafile 13).
    if ! curl -fsS -o /dev/null -d username=alice@seafgw.demo -d password=demo-alice "$web/api2/auth-token/" 2>/dev/null; then
        curl -fsS -o /dev/null -X PUT -H "Authorization: Token $tok" \
            -d password=demo-alice -d is_active=true "$web/api2/accounts/alice@seafgw.demo/"
    fi

    cat > run/gateway/seafgwd.toml <<CONF
[server]
url = "http://seafile"

[gateway]
name = "demo"
check_interval_secs = 15
block_cache_mb = 1024

[users]
email_domain = "seafgw.demo"

[token]
mode = "delegated"
url = "https://seafgw-tokenproxy:8443/api/v2.1/seafgw/user-token/"
client_cert = "/etc/seafgw/pki/gateway.crt"
client_key = "/etc/seafgw/pki/gateway.key"
ca = "/etc/seafgw/pki/server-ca.crt"

[nfs]
enabled = true
export = "/seafile"
# Docker's port proxy hides the client address and port.
allowed_networks = ["0.0.0.0/0"]
require_privileged_port = false
CONF
    printf 'alice:demo-alice-smb:1000\nadmin:demo-admin-smb:1001\n' > run/gateway/users
    chmod 600 run/gateway/users run/gateway/pki/gateway.key

    docker image inspect seafgw:latest >/dev/null 2>&1 || dc --profile gateway build seafgw
    dc --profile gateway up -d
    cat <<MSG

seafgw demo is running.
  Seafile web:  $web  (admin@seafgw.demo / $admin_pw, alice@seafgw.demo / demo-alice)
  SMB share:    \\\\<this host>\\seafile, port $smb_port
                users alice / demo-alice-smb, admin / demo-admin-smb
  Linux test:   smbclient //127.0.0.1/seafile -p $smb_port -U alice%demo-alice-smb -c ls
  NFS:          sudo mount -t nfs -o vers=3,nolock,port=$nfs_port,mountport=$nfs_port <this host>:/seafile /mnt
                uid 1000 = alice, uid 1001 = admin; files under /mnt/<user>/<library>
                (demo only: the NFS port accepts every client)
MSG
}

case ${1:-up} in
    up) up ;;
    down) dc --profile gateway down ;;
    clean) dc --profile gateway down -v; rm -rf run ;;
    *) sed -n '2,10p' "$0"; exit 2 ;;
esac
