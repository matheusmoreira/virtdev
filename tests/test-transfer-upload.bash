#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d --tmpdir virtdev-test-transfer-upload.XXXXXXXXXX)"
trap 'rm -rf -- "${test_tmp}"' EXIT

fixture_bin="${test_tmp}/bin"
virtdev_home="${test_tmp}/virtdev"
ssh_key="${test_tmp}/id"
mkdir -p "${fixture_bin}" "${virtdev_home}/projects/probe"
cp "${repository}/tests/fixtures/rsync-transfer" "${fixture_bin}/rsync"
cp "${repository}/tests/fixtures/systemctl" "${fixture_bin}/systemctl"
chmod 755 "${fixture_bin}/rsync" "${fixture_bin}/systemctl"
printf '2222\n' > "${virtdev_home}/projects/probe/port"
printf 'ssh-host-identity=1\n' \
  > "${virtdev_home}/projects/probe/guest-contract"
printf 'test private key\n' > "${ssh_key}"
chmod 600 "${ssh_key}"
(
  export VIRTDEV_HOME="${virtdev_home}"
  # shellcheck disable=SC1090
  source "${repository}/lib/virtdev/import"
  import ssh
  # shellcheck disable=SC1090
  source "${repository}/tests/support/store.bash"
  fixture_identity probe
  fixture_endpoint probe
)

run_upload() {
  env \
    PATH="${fixture_bin}:${PATH}" \
    HOME="${test_tmp}" \
    XDG_CONFIG_HOME="${test_tmp}/config" \
    NO_COLOR=1 \
    SYSTEMCTL_ACTIVE_STATE=active \
    VIRTDEV_HOME="${virtdev_home}" \
    VIRTDEV_SSH_KEY="${ssh_key}" \
    VIRTDEV_TRANSFER_TIMEOUT=10 \
    VIRTDEV_TRANSFER_KILL_AFTER=1 \
    VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=64 \
    "$@" \
    "${repository}/bin/virtdev-transfer" probe \
      "${test_tmp}/source with spaces" ':remote path'
}

printf 'payload\n' > "${test_tmp}/source with spaces"
argv_file="${test_tmp}/rsync.argv"
status=0
run_upload VIRTDEV_TRANSFER_TIMEOUT=1 SYSTEMCTL_SHOW_DELAY=4 RSYNC_ARGV_FILE="${argv_file}" \
  >"${test_tmp}/slow-manager" 2>&1 || status=$?
[[ "${status}" == 12 && ! -e "${argv_file}" ]]
# A local preflight failure must reach the caller before rsync can write.
for part in guest-contract ssh-host/known_hosts; do
  required="${virtdev_home}/projects/probe/${part}"
  mv "${required}" "${test_tmp}/saved"
  expected=103
  if [[ "${part}" == guest-contract ]]; then expected=104; fi
  status=0
  run_upload RSYNC_ARGV_FILE="${argv_file}" >"${test_tmp}/refused" 2>&1 || status=$?
  [[ "${status}" == "${expected}" && ! -e "${argv_file}" ]]
  mv "${test_tmp}/saved" "${required}"
done
run_upload RSYNC_ARGV_FILE="${argv_file}" \
  > "${test_tmp}/success.output" 2>&1
mapfile -d '' -t rsync_argv < "${argv_file}"
if (( ${#rsync_argv[@]} != 8 )) \
    || [[ "${rsync_argv[0]}" != -a \
      || "${rsync_argv[1]}" != --checksum \
      || "${rsync_argv[2]}" != --quiet \
      || "${rsync_argv[3]}" != -e \
      || "${rsync_argv[5]}" != -- \
      || "${rsync_argv[6]}" != "${test_tmp}/source with spaces" \
      || "${rsync_argv[7]}" != 'dev@127.0.0.1:remote path' \
      || "${rsync_argv[4]}" != "\"${repository}/libexec/virtdev/virtdev-rsync-ssh\"" ]]; then
  printf 'supervised upload changed rsync argv or skipped its installed adapter\n' >&2
  exit 1
fi

status=0
run_upload RSYNC_STDERR_BYTES=65 \
  > "${test_tmp}/overflow.output" 2>&1 || status=$?
if (( status != 11 )) \
    || ! grep -Fq 'diagnostics exceeded their output budget' \
      "${test_tmp}/overflow.output" \
    || (( $(stat -c '%s' "${test_tmp}/overflow.output") > 4096 )); then
  printf 'upload diagnostics were not bounded (status %d)\n' "${status}" >&2
  cat "${test_tmp}/overflow.output" >&2
  exit 1
fi

for rsync_status in 23 255; do
  status=0
  run_upload RSYNC_STATUS="${rsync_status}" \
    > "${test_tmp}/failure-${rsync_status}.output" 2>&1 || status=$?
  if (( status != 13 )) \
      || ! grep -Fq "exit ${rsync_status}" \
        "${test_tmp}/failure-${rsync_status}.output" \
      || ! grep -Fq 'may contain a partial update' \
        "${test_tmp}/failure-${rsync_status}.output"; then
    printf 'upload failure %d was misclassified (status %d)\n' \
      "${rsync_status}" "${status}" >&2
    cat "${test_tmp}/failure-${rsync_status}.output" >&2
    exit 1
  fi
done

pid_file="${test_tmp}/rsync.pid"
status=0
# Leave a whole second for preflight even when the clock ticks immediately.
run_upload VIRTDEV_TRANSFER_TIMEOUT=2 RSYNC_DELAY=5 RSYNC_IGNORE_TERM=1 \
  RSYNC_PID_FILE="${pid_file}" > "${test_tmp}/timeout.output" 2>&1 \
  || status=$?
if (( status != 12 )) || [[ ! -s "${pid_file}" ]] \
    || kill -0 "$(< "${pid_file}")" 2>/dev/null; then
  printf 'upload deadline did not terminate rsync (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/timeout.output" >&2
  exit 1
fi

printf 'ok - uploads preserve argv and bound time and diagnostics\n'

# Exercise the actual rsync receiver and installed SSH adapter. The second
# upload has the same size and mtime as the first.
mkdir -p "${test_tmp}/config/virtdev/triggers" "${test_tmp}/receiver"
printf '#!/bin/sh\nexit 1\n' > "${test_tmp}/config/virtdev/triggers/pre-ssh"
chmod 700 "${test_tmp}/config/virtdev/triggers/pre-ssh"
install -m 0755 "${repository}/tests/fixtures/ssh-command" "${fixture_bin}/ssh"
rm "${fixture_bin}/rsync"
(
  cd "${test_tmp}/receiver"
  run_upload
  cmp -- "${test_tmp}/source with spaces" 'remote path'
  printf 'changed\n' > "${test_tmp}/source with spaces"
  touch -r 'remote path' "${test_tmp}/source with spaces"
  run_upload
  cmp -- "${test_tmp}/source with spaces" 'remote path'
)
printf 'ok - rsync refreshes same-size, same-time files without interactive hooks\n'
