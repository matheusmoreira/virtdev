#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

fixture_bin="${test_tmp}/bin"
mkdir "${fixture_bin}"
# shellcheck disable=SC2016  # expanded by the generated fixture
printf '#!/usr/bin/env bash\n: > "${SYSTEMD_RUN_MARKER:?}"\n' \
  > "${fixture_bin}/systemd-run"
chmod 0755 "${fixture_bin}/systemd-run"

virtdev_home="${test_tmp}/virtdev"
mkdir "${virtdev_home}"
"${repository}/libexec/virtdev/virtdev-store" "${virtdev_home}" admit current
mkdir "${virtdev_home}/projects/current"
output="${test_tmp}/output"
status=0
SYSTEMD_RUN_MARKER="${test_tmp}/systemd-run.called" \
PATH="${fixture_bin}:${repository}/tests/fixtures:${PATH}" \
NO_COLOR=1 VIRTDEV_HOME="${virtdev_home}" \
  "${repository}/bin/virtdev-start" --unfiltered current \
    >"${output}" 2>&1 || status=$?
if (( status != 104 )) || [[ -e "${test_tmp}/systemd-run.called" ]]; then
  printf 'start did not reject an incompatible project before launch (status %d)\n' \
    "${status}" >&2
  cat "${output}" >&2
  exit 1
fi

printf 'ok - start refuses an old guest before launching a unit\n'
