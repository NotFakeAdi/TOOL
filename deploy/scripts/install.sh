#!/usr/bin/env bash
# Install TOOL from a built checkout: binaries, dashboard, units, scripts,
# docs and example configs (never overwriting an edited config).
#
#   install.sh [--root DIR]
#
# Run from the repository root after
#   cargo build --release -p tool-engine -p tool-api
#   (cd dashboard && npm ci && npm run build)
#
# As root (the real install) it also creates the `tool` and `tool-api`
# system users and sets ownership. With --root DIR it installs under DIR
# instead of / and skips users and ownership, so the layout and the units
# can be checked without privileges (`systemd-analyze verify --root=DIR`).
# CARGO_TARGET_DIR is honoured when the build used one.
set -euo pipefail
umask 022

root=""
if [ "${1:-}" = "--root" ]; then
  root=${2:?"--root needs a directory"}
  shift 2
fi
[ "$#" -eq 0 ] || { echo "usage: $0 [--root DIR]" >&2; exit 2; }

target=${CARGO_TARGET_DIR:-target}/release
for f in "$target/engine" "$target/tool-api" dashboard/dist/main.js deploy/systemd/tool-engine.service; do
  [ -e "$f" ] || { echo "missing $f: build first (see the header), from the repository root" >&2; exit 1; }
done

privileged=0
if [ -z "$root" ]; then
  [ "$(id -u)" -eq 0 ] || { echo "run as root, or with --root DIR for a staging install" >&2; exit 1; }
  privileged=1
fi

own() { # own USER:GROUP MODE PATH...
  local who=$1 mode=$2; shift 2
  chmod "$mode" "$@"
  if [ "$privileged" -eq 1 ]; then chown "$who" "$@"; fi
}

if [ "$privileged" -eq 1 ]; then
  id -u tool >/dev/null 2>&1 || useradd --system --home /var/lib/tool --shell /usr/sbin/nologin tool
  id -u tool-api >/dev/null 2>&1 || useradd --system --home /var/lib/tool-api --shell /usr/sbin/nologin tool-api
fi

install -d "$root/opt/tool/bin" "$root/opt/tool/dashboard/dist" "$root/opt/tool/deploy/scripts" \
  "$root/opt/tool/docs" "$root/etc/systemd/system" "$root/etc/prometheus"
# The binaries being replaced are kept as *.prev: rollback is stop, move
# them back, start (docs/production-readiness.md).
for b in engine api; do
  if [ -e "$root/opt/tool/bin/$b" ]; then cp -p "$root/opt/tool/bin/$b" "$root/opt/tool/bin/$b.prev"; fi
done
install -m 0755 "$target/engine" "$root/opt/tool/bin/engine"
install -m 0755 "$target/tool-api" "$root/opt/tool/bin/api"
install -m 0644 dashboard/index.html dashboard/styles.css "$root/opt/tool/dashboard/"
install -m 0644 dashboard/dist/*.js "$root/opt/tool/dashboard/dist/"
install -m 0755 deploy/scripts/backup.sh deploy/scripts/restore.sh "$root/opt/tool/deploy/scripts/"
install -m 0644 docs/runbook.md "$root/opt/tool/docs/runbook.md"
install -m 0644 deploy/systemd/*.service deploy/systemd/*.timer "$root/etc/systemd/system/"
install -m 0644 deploy/prometheus/alerts.yml "$root/etc/prometheus/tool-alerts.yml"

install -d -m 0750 "$root/etc/tool"
own root:tool 0750 "$root/etc/tool"
# Examples are copied once; an existing (edited) config is never replaced.
copy_once() { # copy_once SRC DEST OWNER MODE
  if [ -e "$2" ]; then echo "kept existing $2"; else install -m "$4" "$1" "$2"; own "$3" "$4" "$2"; fi
}
copy_once deploy/config/engine.example.toml "$root/etc/tool/engine.toml" root:tool 0640
copy_once deploy/config/engine.env.example "$root/etc/tool/engine.env" root:tool 0640
copy_once deploy/config/api.example.toml "$root/etc/tool/api.toml" root:tool-api 0640

install -d -m 0700 "$root/var/lib/tool" "$root/var/lib/tool/keystore" "$root/var/backups/tool" "$root/var/lib/tool-api"
own tool:tool 0700 "$root/var/lib/tool" "$root/var/lib/tool/keystore" "$root/var/backups/tool"
own tool-api:tool-api 0700 "$root/var/lib/tool-api"

echo "installed under ${root:-/}"
cat <<'EOF'
Next (as root): edit /etc/tool/{engine.toml,engine.env,api.toml}; then create
the key and check the configuration with the secrets read from engine.env,
never typed on a command line:
  sudo -u tool sh -c 'set -a; . /etc/tool/engine.env; exec /opt/tool/bin/engine keys new --keystore /var/lib/tool/keystore/tool.keystore --label devnet-1'
  sudo -u tool sh -c 'set -a; . /etc/tool/engine.env; exec /opt/tool/bin/engine preflight --config /etc/tool/engine.toml'
  systemctl daemon-reload && systemctl enable --now tool-engine tool-api tool-backup.timer
EOF
