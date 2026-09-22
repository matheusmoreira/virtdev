#!/usr/bin/env bash
set -euo pipefail
repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
# shellcheck disable=SC1090
source "${repository}/lib/virtdev/import"
import network
scratch="$(mktemp -d)"
trap 'rm -rf -- "${scratch}"' EXIT
export XDG_CONFIG_HOME="${scratch}"
mkdir -p "${scratch}/virtdev/zones" "${scratch}/virtdev/projects/demo"
config="${scratch}/virtdev/projects/demo/zone"
zone_file="${scratch}/virtdev/zones/dev"
declare -a argv=()
for base in none wan lan full; do
  network_zone_command argv "${base}"
  [[ "${argv[*]}" == "--zone=${base}" ]]
done
printf 'base wan\nport 5432 tcp\nport 5353 tcp udp # local DNS\n' > "${zone_file}"
network_zone_command argv dev
[[ "${argv[*]}" == '--zone=wan --host-port=5432:tcp --host-port=5353:tcp --host-port=5353:udp' ]]
printf ' dev \n' > "${config}"
[[ "$(network_zone_default demo)" == dev ]]
for content in $'wan\nfull\n' $'no_such_zone\n' $'w a n\n'; do
  printf '%s' "${content}" > "${config}"
  [[ "$(network_zone_default demo)" == none ]]
done
printf 'full\0' > "${config}"
[[ "$(network_zone_default demo)" == none ]]
for content in $'port 53 udp\n' $'base full\nbase none\n' $'base typo\n' \
    $'base wan\nport 65536 tcp\n' $'base wan\nport 80 tcp tcp\n' \
    $'base wan\nport 80 icmp\n' $'base wan\nport 080 tcp\n'; do
  printf '%s' "${content}" > "${zone_file}"
  if network_zone_command argv dev 2>/dev/null; then exit 1; fi
done
printf 'base full\0' > "${zone_file}"
if network_zone_command argv dev 2>/dev/null; then exit 1; fi
printf 'base wan\n' > "${zone_file}"
for port in {1..64}; do printf 'port %d udp tcp\n' "${port}" >> "${zone_file}"; done
network_zone_command argv dev
(( ${#argv[@]} == 129 ))
printf 'port 54 udp\n' >> "${zone_file}"
if network_zone_command argv dev 2>/dev/null; then exit 1; fi
rm "${zone_file}"
ln -s "${config}" "${zone_file}"
if network_zone_command argv dev 2>/dev/null; then exit 1; fi
printf 'ok - rootless zone grammar, complete records, default denial and bounded host holes\n'

# A running unit keeps its launch identity even when its definition is absent,
# symlinked or invalid; resolving a new launch remains strict.
printf 'full\n' > "${config}"
for definition in missing invalid; do
  rm -f -- "${zone_file}"
  [[ "${definition}" != invalid ]] || printf 'base invalid\n' > "${zone_file}"
  for slice in virtdevnet-dev.slice virtdev-dev.slice; do
    [[ "$(network_zone_of_slice "${slice}")" == dev ]]
    [[ "$(network_zone_to_restore "${slice}")" == dev ]]
  done
  [[ "$(network_zone_default demo)" == full ]]
  if network_zone_valid dev; then exit 1; fi
done
for slice in app.slice virtdevnet-.slice virtdevnet-bad.name.slice virtdevnet-dev.slice.extra; do
  [[ "$(network_zone_of_slice "${slice}")" == none ]]
  [[ -z "$(network_zone_to_restore "${slice}")" ]]
done
printf 'ok - recorded launch zone survives mutable configuration without selecting a default\n'
