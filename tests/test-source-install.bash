#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

install_root="${test_tmp}/root"
install_output="${test_tmp}/install-output"
if ! make --no-print-directory -C "${repository}" \
    DESTDIR="${install_root}" PREFIX=/opt/virtdev install \
    >"${install_output}" 2>&1; then
  cat "${install_output}" >&2
  exit 1
fi

assert_copy() {
  local -r source="${1}" destination="${2}" expected_mode="${3}"
  if [[ ! -f "${destination}" || -L "${destination}" ]] \
      || ! cmp -s -- "${source}" "${destination}" \
      || [[ "$(stat -c '%a' -- "${destination}")" != "${expected_mode}" ]]; then
    printf 'installed file mismatch: %s\n' "${destination}" >&2
    exit 1
  fi
}

tools="${install_root}/opt/virtdev"
public=(backup clone console destroy disk gpu inspect install iso key list log
  monitor nuke path pid port restore ssh start status stop transfer wait)
private=(archive-gate connect copy-tree inspect-packets net netexec publish
  remove-tree rsync-ssh stop-acpi store vfio)
assert_copy "${repository}/bin/virtdev" "${tools}/bin/virtdev" 755
for command in "${public[@]}"; do
  assert_copy "${repository}/bin/virtdev-${command}" "${tools}/bin/virtdev-${command}" 755
done
for command in "${private[@]}"; do
  assert_copy "${repository}/libexec/virtdev/virtdev-${command}" \
    "${tools}/libexec/virtdev/virtdev-${command}" 755
done
[[ "$(find "${tools}/bin" -type f | wc -l)" == "$(( ${#public[@]} + 1 ))" ]]
[[ "$(find "${tools}/libexec/virtdev" -type f | wc -l)" == "${#private[@]}" ]]
# Never mix legacy writers with new libraries by overwriting a prefix.
legacy="${test_tmp}/legacy"
mkdir -p "${legacy}/opt/virtdev/bin"
echo keep > "${legacy}/opt/virtdev/bin/virtdev-move"
if make -C "${repository}" DESTDIR="${legacy}" PREFIX=/opt/virtdev install-built \
    > "${test_tmp}/upgrade" 2>&1; then exit 1; fi
grep -Fq 'Legacy launcher' "${test_tmp}/upgrade"
[[ "$(< "${legacy}/opt/virtdev/bin/virtdev-move")" == keep && ! -e "${legacy}/opt/virtdev/lib" ]]

for source in "${repository}"/lib/virtdev/*; do
  assert_copy "${source}" \
    "${install_root}/opt/virtdev/lib/virtdev/${source##*/}" 644
done

[[ ! -e "${install_root}/usr/lib/systemd/system/virtdev-firewall.service" ]]
[[ ! -e "${install_root}/opt/virtdev/bin/virtdev-firewall" ]]
"${install_root}/opt/virtdev/bin/virtdev-inspect" --help > "${test_tmp}/inspect-help"
grep -Fq -- '--pcap' "${test_tmp}/inspect-help"
# Exercise the installed ELF, pipe protocol and process supervisor, not just copies.
VIRTDEV_TEST_PREFIX="${install_root}/opt/virtdev" python3 -B "${repository}/tests/network_supervisor.py"

profile="${install_root}/opt/virtdev/share/virtdev/profile"
while IFS= read -r -d '' source; do
  relative="${source#"${repository}/iso/"}"
  assert_copy "${source}" "${profile}/${relative}" \
    "$(stat -c '%a' -- "${source}")"
done < <(find "${repository}/iso" -type f -print0)

source_link="${repository}/iso/airootfs/etc/systemd/system/multi-user.target.wants/virtdev-install.service"
installed_link="${profile}/airootfs/etc/systemd/system/multi-user.target.wants/virtdev-install.service"
if [[ ! -L "${installed_link}" \
    || "$(readlink -- "${installed_link}")" != "$(readlink -- "${source_link}")" ]]; then
  printf 'installed ISO profile lost its service symlink\n' >&2
  exit 1
fi

assert_copy "${repository}/README.md" \
  "${install_root}/opt/virtdev/share/doc/virtdev/README.md" 644
assert_copy "${repository}/MIGRATION.md" "${tools}/share/doc/virtdev/MIGRATION.md" 644
assert_copy "${repository}/DESIGN.md" \
  "${install_root}/opt/virtdev/share/doc/virtdev/DESIGN.md" 644
assert_copy "${repository}/LICENSE.AGPLv3" \
  "${install_root}/opt/virtdev/share/licenses/virtdev/LICENSE" 644
assert_copy "${repository}/man/virtdev-network.7" \
  "${install_root}/opt/virtdev/share/man/man7/virtdev-network.7" 644

installed_bin="${install_root}/opt/virtdev/bin"
PATH="${installed_bin}:/usr/bin" HOME="${test_tmp}" \
  "${installed_bin}/virtdev" --help > "${test_tmp}/help"
grep -Fqx '  clone' "${test_tmp}/help"
grep -Fqx '  gpu' "${test_tmp}/help"
"${installed_bin}/virtdev" help gpu > "${test_tmp}/gpu-help"
grep -Fq 'check|template|status' "${test_tmp}/gpu-help"
"${installed_bin}/virtdev" help start > "${test_tmp}/start-help"
grep -Fq -- '--gpu' "${test_tmp}/start-help"

probe_bin="${test_tmp}/probe-bin"
mkdir -- "${probe_bin}"
for command in cat dirname readlink realpath; do
  ln -s -- "/usr/bin/${command}" "${probe_bin}/${command}"
done
status=0
PATH="${probe_bin}" HOME="${test_tmp}" NO_COLOR=1 \
VIRTDEV_HOME="${test_tmp}/virtdev" VIRTDEV_CACHE="${test_tmp}/cache" \
  /usr/bin/bash "${installed_bin}/virtdev-iso" \
    >"${test_tmp}/iso-output" 2>&1 || status=$?
if (( status != 4 )) || ! grep -Fq 'mkarchiso not found' "${test_tmp}/iso-output"; then
  printf 'installed ISO command did not resolve its prefixed profile (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/iso-output" >&2
  exit 1
fi

printf 'ok - source install publishes the complete relocatable command layout\n'
printf 'ok - installed ISO profile preserves modes, links, and prefix discovery\n'
