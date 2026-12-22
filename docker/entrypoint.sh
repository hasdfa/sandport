#!/bin/sh
set -eu

case "${1:-serve}" in
    --help|-h|--version|-V|doctor|list|inspect|logs|metrics|stop|start|backup|verify-backup|restore|firewall)
        exec /usr/local/bin/sandport "$@" ;;
esac

if [ "$PWD" = / ] || ! awk -v root="$PWD" '$5 == root { found=1 } END { exit !found }' /proc/self/mountinfo; then
    echo "Bind a private host directory at the same absolute path and set --workdir to that path." >&2
    exit 1
fi
if [ ! -S /var/run/docker.sock ]; then
    echo "Mount the host Docker socket at /var/run/docker.sock." >&2
    exit 1
fi

# The host daemon mounts the running executable into each guest by its absolute path.
umask 077
tmp=$(mktemp ./.sandport-helper.XXXXXXXX)
trap 'rm -f "$tmp"' EXIT
cp /usr/local/bin/sandport "$tmp"
chmod 755 "$tmp"
mv -fT "$tmp" ./.sandport-helper
exec "$PWD/.sandport-helper" "$@"
