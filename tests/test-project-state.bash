#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

export VIRTDEV_HOME="${test_tmp}/virtdev"
mkdir -p "${VIRTDEV_HOME}/projects/probe"
printf '2222\n' > "${VIRTDEV_HOME}/projects/probe/port"

export PATH="${repository}/tests/fixtures:${PATH}"
# shellcheck disable=SC1090
source "${repository}/lib/virtdev/import"
import machine

assert_state() {
  local -r active_state="${1}" expected="${2}"
  export SYSTEMCTL_ACTIVE_STATE="${active_state}"
  local actual
  actual="$(machine_state probe)"
  if [[ "${actual}" != "${expected}" ]]; then
    printf 'ActiveState %s mapped to %s, expected %s\n' \
      "${active_state}" "${actual}" "${expected}" >&2
    exit 1
  fi
}

assert_state active running
assert_state inactive stopped
assert_state failed stopped
assert_state activating starting
assert_state deactivating stopping
assert_state reloading unknown

export SYSTEMCTL_ACTIVE_STATE=active
if [[ "$(machine_state myId)" != running ]]; then
  printf 'fixture confused a project name with a requested systemd property\n' >&2
  exit 1
fi

SYSTEMCTL_ACTIVE_STATE=activating
export SYSTEMCTL_ACTIVE_STATE
if machine_is_running probe || machine_is_stopped probe; then
  printf 'transitional state satisfied a terminal predicate\n' >&2
  exit 1
fi

export SYSTEMCTL_UNREACHABLE=1
if [[ "$(machine_state probe)" != unknown ]] \
    || machine_is_running probe || machine_is_stopped probe \
    || ! machine_is_unreachable probe; then
  printf 'unreachable manager did not map to fail-closed unknown state\n' >&2
  exit 1
fi
unset SYSTEMCTL_UNREACHABLE

mkdir -p "${VIRTDEV_HOME}/projects/alpha" "${VIRTDEV_HOME}/projects/beta"
state_map_file="${test_tmp}/state-map"
printf '%s\n' \
  'virtdev-alpha.service active' \
  'virtdev-beta.service deactivating' > "${state_map_file}"
export SYSTEMCTL_STATE_MAP_FILE="${state_map_file}"
table="$("${repository}/bin/virtdev-list")"
grep -Eq '^alpha +- +running-offline ' <<< "${table}"
grep -Eq '^beta +- +stopping ' <<< "${table}"
table="$(SYSTEMCTL_HOME="${test_tmp}" "${repository}/bin/virtdev-list")"
grep -Eq '^alpha +- +unknown ' <<< "${table}"
grep -Eq '^beta +- +unknown ' <<< "${table}"
unset SYSTEMCTL_STATE_MAP_FILE

export SYSTEMCTL_UNREACHABLE=1
if [[ "$("${repository}/bin/virtdev-status" probe)" != unknown ]]; then
  printf 'virtdev-status hid an unreachable manager\n' >&2
  exit 1
fi
list_state="$("${repository}/bin/virtdev-list" 2>/dev/null \
  | awk '$1 == "probe" { print $3 }')"
if [[ "${list_state}" != unknown ]]; then
  printf 'virtdev-list hid an unreachable manager as %s\n' \
    "${list_state}" >&2
  exit 1
fi
unset SYSTEMCTL_UNREACHABLE

for state_case in \
    active:running-offline inactive:stopped activating:starting \
    deactivating:stopping reloading:unknown; do
  active_state="${state_case%%:*}"
  expected="${state_case#*:}"
  export SYSTEMCTL_ACTIVE_STATE="${active_state}"
  if [[ "$("${repository}/bin/virtdev-status" probe)" != "${expected}" ]]; then
    printf 'virtdev-status hid %s as another state\n' "${active_state}" >&2
    exit 1
  fi
  list_state="$("${repository}/bin/virtdev-list" 2>/dev/null \
    | awk '$1 == "probe" { print $3 }')"
  if [[ "${list_state}" != "${expected}" ]]; then
    printf 'virtdev-list hid %s as %s\n' \
      "${active_state}" "${list_state}" >&2
    exit 1
  fi
done

printf 'ok - status exposes transitional and indeterminate runtime states\n'
printf 'ok - running and stopped predicates remain fail-closed\n'
