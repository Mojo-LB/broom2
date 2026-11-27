#!/bin/sh
# broom-diag.sh - makes a Linux diskless golden (Ubuntu) the diagnostics golden (Diagnostics page). Run it ON THE
# GOLDEN from its maintenance machine, then shut down and Save:
#   curl -fsS http://<server>/broom-diag.sh | sudo sh
# Install (no argument):
#  - the test tools, from the distribution's own archive;
#  - the distribution's current kernel and NVIDIA's driver as the distribution built it for that kernel (signed with
#    the kernel's key: it loads under Secure Boot; nothing is compiled here), with nvidia-smi, Vulkan and OpenCL;
#  - the kernel's own memory test at every start (memtest=): all free RAM is tested before anything uses it, and a
#    faulty region is set aside instead of crashing the tests;
#  - /usr/local/sbin/broom-diag with broom-diag.service, which at every start asks the server for this machine's run
#    (GET /api/diag/job) and, with one, runs the server's agent (GET /broom-diag.py). No run: nothing happens.
# Optional, not fetched from here: the graphics-memory tester memtest_vulkan as /opt/broom-diag/memtest_vulkan.
# ASCII only. Logs to the journal (journalctl -t broom-diag).
set -u
SRV='__SERVER__'
DST=/usr/local/sbin/broom-diag
UNIT=/etc/systemd/system/broom-diag.service
log() {
  logger -t broom-diag "$*" 2>/dev/null || true
  echo "broom-diag: $*"
}

install_self() {
  [ "$(id -u)" = 0 ] || { echo "Run as root (sudo)."; exit 1; }
  command -v apt-get >/dev/null 2>&1 || { log "needs apt (Debian / Ubuntu)"; exit 1; }
  export DEBIAN_FRONTEND=noninteractive
  log "tools from the distribution's archive ..."
  apt-get update -q || { log "apt-get update failed (no internet from here?)"; exit 1; }
  apt-get install -y -q --no-install-recommends python3 curl dmidecode pciutils usbutils util-linux ethtool \
    lm-sensors stress-ng smartmontools nvme-cli || { log "installing the tools failed"; exit 1; }
  # Not everywhere, and not needed for the run to work: each missing one is one skipped test.
  for p in vkmark vulkan-tools mokutil; do
    apt-get install -y -q --no-install-recommends "$p" || log "$p not installed (its test is skipped)"
  done
  # The distribution's current kernel, and NVIDIA's driver as the distribution built it for exactly that kernel
  # (their "-generic" packages always name the same kernel). RTX 50 cards need the open modules of a recent branch.
  apt-get install -y -q --no-install-recommends linux-generic || log "the kernel was not updated"
  K=$(apt-cache depends linux-image-generic 2>/dev/null | sed -n 's/.*Depends: linux-image-\([0-9].*\)$/\1/p' | head -n 1)
  NV=""
  for b in 595 580 615; do
    if apt-cache show "linux-modules-nvidia-$b-open-generic" 2>/dev/null | grep -q '^Depends:.*linux-modules-nvidia-'; then
      NV="$b"
      break
    fi
  done
  if [ -n "$NV" ]; then
    log "NVIDIA driver $NV (open modules) as built for kernel ${K:-?} ..."
    apt-get install -y -q --no-install-recommends "linux-modules-nvidia-$NV-open-generic" "nvidia-utils-$NV" \
      "libnvidia-compute-$NV" "libnvidia-gl-$NV" libvulkan1 ocl-icd-libopencl1 python3-pyopencl clinfo \
      || log "NVIDIA driver not installed (the graphics tests are skipped)"
    # A later kernel or driver update would separate the two: this golden keeps what it was set up with.
    apt-mark hold linux-generic linux-image-generic linux-headers-generic "linux-modules-nvidia-$NV-open-generic" \
      "nvidia-utils-$NV" "libnvidia-compute-$NV" "libnvidia-gl-$NV" >/dev/null 2>&1 || true
  else
    log "the archive has no NVIDIA driver built for this distribution's kernel (the graphics tests are skipped)"
  fi
  mkdir -p /opt/broom-diag /etc/default/grub.d
  # Four patterns over all free memory before anything uses it (about a minute for 32 GB).
  echo 'GRUB_CMDLINE_LINUX="$GRUB_CMDLINE_LINUX memtest=4"' > /etc/default/grub.d/broom-diag.cfg
  update-grub >/dev/null 2>&1 || log "update-grub failed: the early RAM test will be reported as not run"
  # Nothing that changes the golden's software behind the tests' back.
  systemctl mask apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service >/dev/null 2>&1 || true
  curl -fsS "http://$SRV/broom-diag.sh" -o "$DST.new" || { log "download from $SRV failed"; exit 1; }
  chmod 755 "$DST.new" && mv "$DST.new" "$DST"
  cat > "$UNIT" <<UNITEOF
[Unit]
Description=Broom diagnostics: this machine's run, if the server holds one
Wants=network-online.target
After=network-online.target broom-diskless.service

[Service]
Type=simple
ExecStart=$DST run
Restart=no
# A test that runs out of memory loses that test, not the agent that reports it.
OOMPolicy=continue
OOMScoreAdjust=-900

[Install]
WantedBy=multi-user.target
UNITEOF
  mkdir -p /etc/systemd/system/multi-user.target.wants
  ln -sf "$UNIT" /etc/systemd/system/multi-user.target.wants/broom-diag.service
  log "installed (server $SRV, kernel ${K:-?} from the next start, NVIDIA ${NV:-none}): shut down, then Save the golden"
}

run_boot() {
  R=""
  i=0
  while [ $i -lt 60 ]; do
    R=$(curl -sS -m 5 -w '\nHTTP=%{http_code}\n' "http://$SRV/api/diag/job" 2>/dev/null) && break
    R=""
    i=$((i + 1))
    sleep 2
  done
  [ -n "$R" ] || { log "server $SRV not reachable - no run"; exit 0; }
  get() { printf '%s\n' "$R" | sed -n "s/^$1=//p" | head -n 1 | tr -cd 'A-Za-z0-9,._-'; }
  [ "$(get HTTP)" = 200 ] || { log "no run for this machine (answer $(get HTTP))"; exit 0; }
  RUN=$(get RUN)
  [ -n "$RUN" ] || { log "no run in the server's answer"; exit 0; }
  curl -fsS -m 30 "http://$SRV/broom-diag.py" -o /run/broom-diag.py || { log "agent not fetched from $SRV"; exit 1; }
  log "run $RUN: $(get TESTS), $(get MINUTES) min, start $(get BOOT)"
  exec python3 -u /run/broom-diag.py "$SRV" "$RUN" "$(get MINUTES)" "$(get TESTS)" "$(get AFTER)" "$(get BOOT)"
}

case "${1:-install}" in
  install) install_self ;;
  run) run_boot ;;
  *) echo "usage: broom-diag [install|run]"; exit 2 ;;
esac
