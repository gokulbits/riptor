#!/bin/sh
# Starts riptord as PUID:PGID, or as the user the container already runs as.
set -eu

umask "${UMASK:-022}"

# Anything that isn't an option runs as given, e.g. `docker run ... riptor-cli --help`.
if [ "$#" -gt 0 ] && [ "${1#-}" = "$1" ]; then
    exec "$@"
fi

if [ "$(id -u)" != 0 ]; then
    if [ -n "${RIPTOR_VPN_CONFIG:-}" ]; then
        echo "riptor: the VPN needs the container to start as root (it drops to PUID itself); remove user:" >&2
    fi
    exec riptord --data-dir /config "$@"
fi

PUID="${PUID:-1000}"
PGID="${PGID:-1000}"
for id in "$PUID" "$PGID"; do
    case "$id" in
        '' | *[!0-9]*)
            echo "riptor: PUID and PGID must be numbers" >&2
            exit 1
            ;;
    esac
done
if [ "$PUID" = 0 ]; then
    echo "riptor: running as root (PUID=0); pick another PUID if you can" >&2
fi

mkdir -p /config /downloads
# Only when the owner changed, so a big /config isn't walked every start.
if [ "$(stat -c %u:%g /config)" != "$PUID:$PGID" ]; then
    chown -R "$PUID:$PGID" /config
fi
# A fresh, empty volume; never someone's existing files.
if [ "$(stat -c %u /downloads)" = 0 ] && [ -z "$(ls -A /downloads)" ]; then
    chown "$PUID:$PGID" /downloads
fi
# Left over from a run as another user, it would be refused.
rm -rf "${RIPTOR_SOCKET_DIR:-/tmp/riptor}"

# The VPN service stays root so OpenVPN can make the tunnel, and answers only PUID.
if [ -c /dev/net/tun ]; then
    riptor-vpn-helper serve --uid "$PUID" &
    for _ in 1 2 3 4 5 6 7 8 9 10; do
        [ -S "/run/riptor-vpn-sock/$PUID/service.sock" ] && break
        sleep 0.5
    done
elif [ -n "${RIPTOR_VPN_CONFIG:-}" ]; then
    echo "riptor: RIPTOR_VPN_CONFIG is set, but there's no /dev/net/tun; add devices: [/dev/net/tun] and cap_add: [NET_ADMIN]" >&2
fi

exec setpriv --reuid="$PUID" --regid="$PGID" --clear-groups --no-new-privs \
    riptord --data-dir /config "$@"
