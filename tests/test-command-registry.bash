#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

extension="${test_tmp}/virtdev-probe-extension"
apply_patch_marker="${test_tmp}/called"
sed "s|@MARKER@|${apply_patch_marker}|" > "${extension}" <<'SCRIPT'
#!/usr/bin/env bash
printf '%s\n' "$*" > '@MARKER@'
SCRIPT
chmod 755 "${extension}"

PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" --help > "${test_tmp}/help"
for command in start stop backup gpu clone install restore; do
  [[ "$(grep -Ec "^  ${command}$" "${test_tmp}/help")" == 1 ]]
done
for helper in archive-gate connect copy-tree exchange file-state net netexec inspect-packets publish remove-tree stop-acpi vfio store rsync-ssh \
  create detach generation maintain move recreate seal stale upgrade; do
  if grep -Eq "^  ${helper}$" "${test_tmp}/help"; then
    printf 'private helper was advertised: %s\n' "${helper}" >&2
    exit 1
  fi
done
grep -Fqx 'External commands on PATH:' "${test_tmp}/help"
grep -Fqx '  probe-extension' "${test_tmp}/help"

PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" \
  probe-extension one two
[[ "$(< "${apply_patch_marker}")" == 'one two' ]]

rm -f -- "${apply_patch_marker}"
for helper in archive-gate connect copy-tree exchange file-state net netexec inspect-packets publish remove-tree stop-acpi vfio store rsync-ssh \
  create detach generation maintain move recreate seal stale upgrade; do
  ln -s "${extension}" "${test_tmp}/virtdev-${helper}"
  status=0
  PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" "${helper}" \
    >"${test_tmp}/output" 2>&1 || status=$?
  (( status == 64 ))
  status=0
  PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" help "${helper}" \
    >"${test_tmp}/output" 2>&1 || status=$?
  (( status == 64 ))
  PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" --help > "${test_tmp}/help"
  ! grep -Fxq "  ${helper}" "${test_tmp}/help" || exit 1
done
[[ ! -e "${apply_patch_marker}" ]]

status=0
"${repository}/bin/virtdev-stop" --acpi-only probe \
  >"${test_tmp}/output" 2>&1 || status=$?
(( status == 64 ))

start_header="$(sed -n '1,/^set -euo pipefail$/p' \
  "${repository}/bin/virtdev-start")"
for code in 103 104; do
  grep -Eq "^#.*exit ${code} " <<< "${start_header}" \
    || { printf 'virtdev-start does not document propagated exit %s\n' \
      "${code}" >&2; exit 1; }
done
for code in 12 13 14 16 17 18 19 20 23 24 25 26; do
  grep -Eq "^#.*[^0-9]${code}([^0-9]|$)" <<< "${start_header}" \
    || { printf 'virtdev-start launch result %s is undocumented\n' \
      "${code}" >&2; exit 1; }
  grep -Eq "error ${code}( |$)" "${repository}/bin/virtdev-start" \
    || { printf 'virtdev-start documents unused launch result %s\n' \
      "${code}" >&2; exit 1; }
done
grep -Fq 'returns its raw status' <<< "${start_header}"
# shellcheck disable=SC2016  # literal source contract
grep -Fq 'exit "${submission_status}"' "${repository}/bin/virtdev-start"
printf 'ok - public commands and private helpers have explicit boundaries\n'
printf 'ok - shared SSH exit contracts are registered and documented\n'
