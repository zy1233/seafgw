#!/bin/bash
# Starts seafgwd, then smbd in the foreground. On SIGTERM it stops smbd
# first, then seafgwd, which uploads pending changes and unmounts.
set -euo pipefail

CONF=${SEAFGW_CONFIG:-/etc/seafgw/seafgwd.toml}
USERS=${SEAFGW_USERS_FILE:-/etc/seafgw/users}
# SMB back end: vfs (Samba VFS module, default) or fuse (FUSE mount).
BACKEND=${SEAFGW_SMB_BACKEND:-vfs}

[ -f "$CONF" ] || { echo "missing $CONF" >&2; exit 1; }
mkdir -p /run/seafgw /srv/seafgw /var/lib/seafgw /var/log/samba
# smb.conf includes this file; it holds the optional local settings.
if [ -f /etc/seafgw/smb.local.conf ]; then
    cp /etc/seafgw/smb.local.conf /run/seafgw/smb.local.conf
else
    : > /run/seafgw/smb.local.conf
fi
case $BACKEND in
    vfs|fuse) cp "/etc/samba/seafgw/share-$BACKEND.conf" /run/seafgw/smb.shares.conf ;;
    *) echo "SEAFGW_SMB_BACKEND must be vfs or fuse, not '$BACKEND'" >&2; exit 1 ;;
esac

# Local users, one "name:password[:uid]" per line. The password is for
# SMB. Give the uid when NFS clients use the user: it must be the user's
# uid on the clients. Not needed when the gateway is an AD domain member
# (put the domain settings in /etc/seafgw/smb.local.conf and join the
# domain).
if [ -f "$USERS" ]; then
    while IFS=: read -r name pw uid; do
        case $name in ''|\#*) continue ;; esac
        if ! id "$name" >/dev/null 2>&1; then
            useradd -M -d /nonexistent -s /usr/sbin/nologin ${uid:+-u "$uid"} "$name"
        fi
        printf '%s\n%s\n' "$pw" "$pw" | smbpasswd -a -s "$name" >/dev/null
    done < "$USERS"
fi

seafgwd serve --config "$CONF" &
gw=$!
want=/run/seafgw/ctl.sock
[ "$BACKEND" = vfs ] && want=/run/seafgw/vfs.sock
for _ in $(seq 1 50); do
    [ -S /run/seafgw/ctl.sock ] && [ -S "$want" ] && break
    kill -0 $gw 2>/dev/null || { echo "seafgwd stopped" >&2; exit 1; }
    sleep 0.2
done

smbd --foreground --no-process-group --debug-stdout &
smb=$!

stop() {
    kill -TERM $smb 2>/dev/null || true
    wait $smb 2>/dev/null || true
    kill -TERM $gw 2>/dev/null || true
    wait $gw 2>/dev/null || true
    exit 0
}
trap stop TERM INT

# Exit when one of them stops.
wait -n $gw $smb
stop
