#!/usr/bin/env bash
# shellcheck disable=SC2154  # repository and paths belong to the fixture
set -euo pipefail

fixture_identity() {
  local dir="${VIRTDEV_HOME}/projects/$1/ssh-host"
  mkdir -m 700 -- "${dir}"
  /usr/bin/ssh-keygen -qt ed25519 -N '' -C '' -f "${dir}/host_key"
  /usr/bin/ssh-keygen -y -f "${dir}/host_key" > "${dir}/host_key.pub"
  printf 'virtdev-%s %s\n' "$1" "$(< "${dir}/host_key.pub")" > "${dir}/known_hosts"
}

fixture_endpoint() {
  local dir="${VIRTDEV_HOME}/projects/$1"
  local ticks
  ticks="$(awk '{print $22}' "/proc/$$/stat")"
  printf '%s\n' "${2:-2222}" > "${dir}/port"
  printf 'v1 ready %s %s %s\n' "$$" "${ticks}" "${2:-2222}" > "${dir}/network.state"
}
