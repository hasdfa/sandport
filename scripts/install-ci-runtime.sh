#!/usr/bin/env bash
# Runs on a disposable GitHub-hosted Docker runner.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true && "${RUNNER_ENVIRONMENT:-}" == github-hosted ]]
cd "${RUNNER_TEMP:?}"
case "${1:?Pass gvisor or kata}" in
  gvisor)
    curl -fsSL --retry 3 https://github.com/google/gvisor/releases/download/release-20261222.0/gvisor-x86_64.tar.zstd -o runsc.tar.zst
    echo 'e4423520273a343a3ad51b3147036999553facaec9a06fdf1039282d868b6496  runsc.tar.zst' | sha256sum --check
    sudo tar --zstd -xf runsc.tar.zst -C /usr/local/bin runsc gvisor-bin
    config=/etc/docker/daemon.json
    if sudo test -e "$config"; then
      sudo cat "$config" > daemon.json
    else
      echo '{}' > daemon.json
    fi
    sudo mkdir /tmp/runsc-debug
    jq '.runtimes.runsc = {path:"/usr/local/bin/runsc",runtimeArgs:["--debug","--debug-log=/tmp/runsc-debug/"]}' daemon.json | sudo tee "$config" > /dev/null
    sudo systemctl restart docker
    ;;
  kata)
    test -c /dev/kvm || { echo 'This runner has no /dev/kvm' >&2; exit 1; }
    echo 'KERNEL=="kvm", GROUP="kvm", MODE="0666", OPTIONS+="static_node=kvm"' | sudo tee /etc/udev/rules.d/99-kvm.rules
    sudo udevadm control --reload-rules
    sudo udevadm trigger --name-match=kvm
    sudo udevadm settle
    test -r /dev/kvm && test -w /dev/kvm
    curl -fsSL --retry 3 https://github.com/kata-containers/kata-containers/releases/download/4.5.0/kata-go-static-4.5.0-amd64.tar.zst -o kata.tar.zst
    echo 'f4159b24c3057f8426f4054cec3cd3721aa6b050b0ca836a3f2e3bf64f213dcf  kata.tar.zst' | sha256sum --check
    sudo tar --zstd -xf kata.tar.zst -C /
    sudo ln -s /opt/kata/bin/containerd-shim-kata-v2 /usr/local/bin/containerd-shim-kata-v2
    ;;
  *) exit 2 ;;
esac
