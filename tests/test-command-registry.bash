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
for command in start stop backup gpu; do
  [[ "$(grep -Ec "^  ${command}$" "${test_tmp}/help")" == 1 ]]
done
for helper in archive-gate copy-tree exchange file-state netexec publish remove-tree stop-acpi vfio; do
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
for helper in archive-gate copy-tree exchange file-state netexec publish remove-tree stop-acpi vfio; do
  ln -s "${extension}" "${test_tmp}/virtdev-${helper}"
  status=0
  PATH="${test_tmp}:${PATH}" "${repository}/bin/virtdev" "${helper}" \
    >"${test_tmp}/output" 2>&1 || status=$?
  (( status == 64 ))
done
[[ ! -e "${apply_patch_marker}" ]]

status=0
"${repository}/bin/virtdev-stop" --acpi-only probe \
  >"${test_tmp}/output" 2>&1 || status=$?
(( status == 64 ))

grep -Fq '| 105 | SSH config contains a forbidden client-identity directive |' \
  "${repository}/CLAUDE.md"
grep -Fq "| \`ssh\` | Guest-contract checks, project host identities, strict shared transport argv, rsync wrapper, and bounded polling | 77, 78, 103, 104, 105 |" \
  "${repository}/DESIGN.md"

for script in virtdev-backup virtdev-restore virtdev-wait virtdev-transfer \
              virtdev-ssh; do
  header="$(sed -n '1,/^set -euo pipefail$/p' "${repository}/bin/${script}")"
  for code in 103 104; do
    if ! grep -Eq "^# +${code} " <<< "${header}"; then
      printf '%s does not document propagated exit %s\n' "${script}" "${code}" >&2
      exit 1
    fi
  done
done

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
maintain_header="$(sed -n '1,/^set -euo pipefail$/p' \
  "${repository}/bin/virtdev-maintain")"
grep -Eq '^# +103 ' <<< "${maintain_header}" \
  || { printf 'virtdev-maintain does not document propagated exit 103\n' >&2; exit 1; }

recreate_header="$(sed -n '1,/^set -euo pipefail$/p' \
  "${repository}/bin/virtdev-recreate")"
upgrade_header="$(sed -n '1,/^set -euo pipefail$/p' \
  "${repository}/bin/virtdev-upgrade")"
recreate_docs="$(sed -n '/^### Recreate$/,/^### Base system maintenance$/p' \
  "${repository}/README.md")"
maintain_docs="$(sed -n '/^### Base system maintenance$/,/^### Detaching a project$/p' \
  "${repository}/README.md")"
for flag in '--zone <zone>' --unfiltered; do
  grep -Fq -- "${flag}" <<< "${recreate_header}" \
    || { printf 'virtdev-recreate synopsis omits %s\n' "${flag}" >&2; exit 1; }
  grep -Fq -- "${flag}" <<< "${upgrade_header}" \
    || { printf 'virtdev-upgrade synopsis omits %s\n' "${flag}" >&2; exit 1; }
  grep -Fq -- "${flag}" <<< "${recreate_docs}" \
    || { printf 'recreate documentation omits %s\n' "${flag}" >&2; exit 1; }
  grep -Fq -- "${flag}" <<< "${maintain_docs}" \
    || { printf 'upgrade documentation omits %s\n' "${flag}" >&2; exit 1; }
done
grep -Fq -- '--unfiltered' <<< "${maintain_header}" \
  || { printf 'virtdev-maintain synopsis omits --unfiltered\n' >&2; exit 1; }
grep -Fq -- '--unfiltered' <<< "${maintain_docs}" \
  || { printf 'maintain documentation omits --unfiltered\n' >&2; exit 1; }

restore_header="$(sed -n '1,/^set -euo pipefail$/p' \
  "${repository}/bin/virtdev-restore")"
grep -Eq '^# +17 +reserved ' <<< "${restore_header}" \
  || { printf 'virtdev-restore exit 17 is not explicitly reserved\n' >&2; exit 1; }
if grep -Eq '(^|[[:space:]])error +17([[:space:]]|$)' \
    "${repository}/bin/virtdev-restore"; then
  printf 'virtdev-restore unexpectedly emits reserved exit 17\n' >&2
  exit 1
fi

printf 'ok - public commands and private helpers have explicit boundaries\n'
printf 'ok - shared SSH exit contracts are registered and documented\n'
printf 'ok - orchestration network flags and reserved exits match documentation\n'
