#!/usr/bin/env bash
# shellcheck disable=SC2154  # machine constants provided by import

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

export VIRTDEV_HOME="${test_tmp}/virtdev"
export PATH="${repository}/tests/fixtures:${PATH}"
mkdir -p "${VIRTDEV_HOME}"
"${repository}/libexec/virtdev/virtdev-store" "${VIRTDEV_HOME}" admit probe
mkdir "${VIRTDEV_HOME}/projects/probe"

# shellcheck disable=SC1090
source "${repository}/lib/virtdev/import"
import machine project

machine_target_require probe
if [[ "${VIRTDEV_MACHINE_UNIT}" != virtdev-probe \
      || "${VIRTDEV_MACHINE_RUNTIME_DIR}" != "${VIRTDEV_HOME}/projects/probe" ]]; then
  printf 'ordinary project descriptor is inconsistent\n' >&2
  exit 1
fi

# Clients must use the same short socket paths as the service.
(
  alias_home="${test_tmp}/$(printf '%120s' '' | tr ' ' x)"
  ln -s "${VIRTDEV_HOME}" "${alias_home}"
  VIRTDEV_HOME="${alias_home}" machine_target_require probe
  [[ "${VIRTDEV_MACHINE_RUNTIME_DIR}" == "$(realpath -e "${VIRTDEV_HOME}/projects/probe")" ]]
)

(
  mkdir "${VIRTDEV_HOME}/projects/-x"
  status=0
  SYSTEMCTL_ACTIVE_STATE=inactive "${repository}/bin/virtdev-port" -- -x \
    >"${test_tmp}/port" 2>&1 || status=$?
  [[ "${status}" == 4 ]]
  grep -Fq 'virtdev status -- -x' "${test_tmp}/port"
  [[ "$(SYSTEMCTL_ACTIVE_STATE=inactive "${repository}/bin/virtdev-status" -- -x)" == stopped ]]
  rmdir "${VIRTDEV_HOME}/projects/-x"
)

expect_missing_path_resource() {
  local -r target="${1}" resource="${2}"
  local status=0
  NO_COLOR=1 "${repository}/bin/virtdev-path" "${target}" "${resource}" \
    > "${test_tmp}/path-output" 2>&1 || status=$?
  if (( status != 4 )); then
    printf 'path accepted missing/unsafe %s %s resource (status %d)\n' \
      "${target}" "${resource}" "${status}" >&2
    cat "${test_tmp}/path-output" >&2
    exit 1
  fi
}

for resource in system-image home-image backups; do
  expect_missing_path_resource probe "${resource}"
done
printf 'system\n' > "${VIRTDEV_HOME}/projects/probe/system.qcow2"
printf 'outside\n' > "${test_tmp}/outside-image"
ln -s "${test_tmp}/outside-image" \
  "${VIRTDEV_HOME}/projects/probe/home.qcow2"
mkdir -p "${VIRTDEV_HOME}/archives" "${test_tmp}/outside-backups"
ln -s "${test_tmp}/outside-backups" "${VIRTDEV_HOME}/archives/probe"
expect_missing_path_resource probe home-image
expect_missing_path_resource probe backups
if [[ "$("${repository}/bin/virtdev-path" probe system-image)" \
      != "${VIRTDEV_HOME}/projects/probe/system.qcow2" ]]; then
  printf 'path rejected an existing ordinary project image\n' >&2
  exit 1
fi
rm -f -- "${VIRTDEV_HOME}/projects/probe/home.qcow2" \
  "${VIRTDEV_HOME}/archives/probe"
printf 'home\n' > "${VIRTDEV_HOME}/projects/probe/home.qcow2"
mkdir "${VIRTDEV_HOME}/archives/probe"
if [[ "$("${repository}/bin/virtdev-path" probe home-image)" \
        != "${VIRTDEV_HOME}/projects/probe/home.qcow2" \
      || "$("${repository}/bin/virtdev-path" probe backups)" \
        != "${VIRTDEV_HOME}/archives/probe" ]]; then
  printf 'path rejected existing typed project resources\n' >&2
  exit 1
fi

for reserved in base maintenance firewall; do
  if machine_target_resolve "${reserved}"; then exit 1; fi
done
ln -s probe "${VIRTDEV_HOME}/projects/link"
if machine_target_require link; then exit 1; fi
printf 'ok - machine names and paths reject reserved targets, symlinks and missing resources\n'
