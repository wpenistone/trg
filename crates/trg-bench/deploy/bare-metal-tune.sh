#!/usr/bin/env bash
set -euo pipefail

# Reproducible Linux bare-metal isolation profile for a dedicated trg worker.
# Run as root on a dedicated machine (mini-PC / bare-metal server).

ISOL_CPUS="${ISOL_CPUS:-2-7}"
LISTEN_ADDR="${LISTEN_ADDR:-127.0.0.1:7700}"
WORKER_USER="${WORKER_USER:-trg-worker}"
ENV_FILE="/etc/trg-worker.env"

echo "[1/6] Pinning CPU frequency governor to performance and disabling boost jitter..."
for gov in /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor; do
  [ -w "$gov" ] && echo performance > "$gov"
done
if [ -w /sys/devices/system/cpu/intel_pstate/no_turbo ]; then
  echo 1 > /sys/devices/system/cpu/intel_pstate/no_turbo
elif [ -w /sys/devices/system/cpu/cpufreq/boost ]; then
  echo 0 > /sys/devices/system/cpu/cpufreq/boost
fi

echo "[2/6] Disabling THP compaction spikes, pinning ASLR, and exposing RAPL energy counters..."
if [ -w /sys/kernel/mm/transparent_hugepage/enabled ]; then
  echo madvise > /sys/kernel/mm/transparent_hugepage/enabled
fi
if [ -w /sys/kernel/mm/transparent_hugepage/defrag ]; then
  echo never > /sys/kernel/mm/transparent_hugepage/defrag
fi
# Pin ASLR on dedicated single-tenant lab hosts to remove code/stack layout variance.
if [ -w /proc/sys/kernel/randomize_va_space ]; then
  echo 0 > /proc/sys/kernel/randomize_va_space
fi

echo "[3/6] Creating unprivileged worker account, RAPL read permissions, and bearer token..."
if ! id -u "${WORKER_USER}" >/dev/null 2>&1; then
  useradd --system --create-home --home-dir /var/lib/trg-worker --shell /usr/sbin/nologin "${WORKER_USER}"
fi
# Grant read-only RAPL energy_uj access to the worker account (CVE-2020-8694 defaults to 0400 root).
for rapl in /sys/class/powercap/intel-rapl*/energy_uj /sys/class/powercap/intel-rapl*/max_energy_range_uj; do
  if [ -e "$rapl" ]; then
    chgrp "${WORKER_USER}" "$rapl" 2>/dev/null || true
    chmod 0440 "$rapl" 2>/dev/null || true
  fi
done
if [ ! -f "${ENV_FILE}" ]; then
  TOKEN="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
  printf 'TRG_WORKER_TOKEN=%s\n' "${TOKEN}" > "${ENV_FILE}"
  chown root:"${WORKER_USER}" "${ENV_FILE}"
  chmod 0640 "${ENV_FILE}"
fi

echo "[4/6] Disabling swap and dropping page cache..."
swapoff -a 2>/dev/null || true
sync && echo 3 > /proc/sys/vm/drop_caches

echo "[5/6] Writing hardened systemd unit for single-tenant trg worker..."
cat <<EOF >/etc/systemd/system/trg-worker.service
[Unit]
Description=trg single-tenant bare-metal benchmark worker
After=network-online.target

[Service]
Type=simple
User=${WORKER_USER}
Group=${WORKER_USER}
WorkingDirectory=/var/lib/trg-worker
EnvironmentFile=${ENV_FILE}
ExecStart=/usr/bin/taskset -c ${ISOL_CPUS} /usr/local/bin/trg worker --listen ${LISTEN_ADDR}
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
ReadWritePaths=/var/lib/trg-worker
CPUWeight=10000
IOWeight=10000
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

echo "[6/6] Reloading systemd (tunnel via SSH or Tailscale/mTLS if accessing remotely)..."
systemctl daemon-reload
systemctl enable --now trg-worker.service
echo "Done. Worker listening on http://${LISTEN_ADDR} with token in ${ENV_FILE}"
