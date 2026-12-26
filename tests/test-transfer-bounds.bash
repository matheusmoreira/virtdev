#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"
target_lock_pid=''
target_lock_release=''
cleanup() {
  if [[ -n "${target_lock_pid}" ]]; then
    [[ -z "${target_lock_release}" ]] || : > "${target_lock_release}"
    kill "${target_lock_pid}" 2>/dev/null || true
    wait "${target_lock_pid}" 2>/dev/null || true
  fi
  rm -rf -- "${test_tmp}"
}
trap cleanup EXIT

fixture_bin="${test_tmp}/bin"
command_fixture_bin="${test_tmp}/command-bin"
find_bin="${test_tmp}/find-bin"
virtdev_home="${test_tmp}/virtdev"
ssh_key="${test_tmp}/id"
mkdir -p "${fixture_bin}" "${command_fixture_bin}" \
  "${find_bin}" \
  "${virtdev_home}/projects/probe" \
  "${test_tmp}/archive-source"
cp "${repository}/tests/fixtures/ssh-backup" "${fixture_bin}/ssh"
cp "${repository}/tests/fixtures/systemctl" "${fixture_bin}/systemctl"
# shellcheck disable=SC2016  # generated fixture must retain literal expansions
printf '%s\n' \
  '#!/usr/bin/env bash' \
  'set -euo pipefail' \
  'phase=' \
  'verbose=0' \
  'for argument in "$@"; do' \
  '  case "${argument}" in' \
  '    --extract) phase=extraction ;;' \
  '    --list) [[ "${phase}" == extraction ]] || phase=path-listing ;;' \
  '    --verbose) verbose=1 ;;' \
  '  esac' \
  'done' \
  'if [[ "${phase}" == extraction && -n "${TRANSFER_EXTRACT_STARTED_FILE:-}" ]]; then' \
  '  : > "${TRANSFER_EXTRACT_STARTED_FILE}"' \
  'fi' \
  'if [[ "${phase}" == path-listing && "${verbose}" == 1 ]]; then' \
  '  phase=entry-accounting' \
  'fi' \
  'if [[ -n "${TRANSFER_HOST_TAR_STDERR_PHASE:-}"' \
  '    && "${TRANSFER_HOST_TAR_STDERR_PHASE}" == "${phase}" ]]; then' \
  '  if [[ "${TRANSFER_HOST_TAR_CONTROL_STDERR:-0}" == 1 ]]; then' \
  '    printf "\\001host-tar\\177\\n" >&2' \
  '  fi' \
  '  if (( ${TRANSFER_HOST_TAR_STDERR_BYTES:-0} > 0 )); then' \
  '    head -c "${TRANSFER_HOST_TAR_STDERR_BYTES}" /dev/zero | tr "\0" x >&2' \
  '  fi' \
  '  if (( ${TRANSFER_HOST_TAR_DELAY:-0} > 0 )); then' \
  '    sleep "${TRANSFER_HOST_TAR_DELAY}"' \
  '  fi' \
  'fi' \
  'exec /usr/bin/tar "$@"' \
  > "${fixture_bin}/tar"
chmod +x "${fixture_bin}/ssh" "${fixture_bin}/systemctl" \
  "${fixture_bin}/tar"
cp "${repository}/tests/fixtures/ssh-command" "${command_fixture_bin}/ssh"
cp "${repository}/tests/fixtures/systemctl" "${command_fixture_bin}/systemctl"
chmod +x "${command_fixture_bin}/ssh" "${command_fixture_bin}/systemctl"
install -m755 "${repository}/tests/fixtures/find-transfer" "${find_bin}/find"
mkdir -p "${test_tmp}/config/virtdev/triggers"
printf '#!/bin/sh\nexit 1\n' > "${test_tmp}/config/virtdev/triggers/pre-ssh"
chmod 700 "${test_tmp}/config/virtdev/triggers/pre-ssh"
printf '2222\n' > "${virtdev_home}/projects/probe/port"
printf 'ssh-host-identity=1\n' \
  > "${virtdev_home}/projects/probe/guest-contract"
printf 'test private key\n' > "${ssh_key}"
chmod 600 "${ssh_key}"
(
  # shellcheck disable=SC2030  # project identity setup is isolated
  export VIRTDEV_HOME="${virtdev_home}"
  # shellcheck disable=SC1090
  source "${repository}/lib/virtdev/import"
  import ssh
  # shellcheck disable=SC1090
  source "${repository}/tests/support/store.bash"
  fixture_identity probe
  fixture_endpoint probe
)

run_transfer() {
  local -r archive="${1}" source="${2}" destination="${3}"
  shift 3
  env \
    PATH="${fixture_bin}:${PATH}" \
    HOME="${test_tmp}" \
    XDG_CONFIG_HOME="${test_tmp}/config" \
    NO_COLOR=1 \
    SYSTEMCTL_ACTIVE_STATE=active \
    VIRTDEV_HOME="${virtdev_home}" \
    VIRTDEV_SSH_KEY="${ssh_key}" \
    VIRTDEV_TRANSFER_MAX_BYTES=1024 \
    VIRTDEV_TRANSFER_MAX_ALLOCATED_BYTES=1048576 \
    VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES=8388608 \
    VIRTDEV_TRANSFER_MAX_ENTRIES=10 \
    VIRTDEV_TRANSFER_TIMEOUT=10 \
    VIRTDEV_TRANSFER_KILL_AFTER=1 \
    BACKUP_TAR_STREAM="${archive}" \
    "$@" \
    "${repository}/bin/virtdev-transfer" probe ":${source}" "${destination}"
}

printf 'payload\n' > "${test_tmp}/archive-source/item"
chmod 6755 "${test_tmp}/archive-source/item"
tar -C "${test_tmp}/archive-source" -cf "${test_tmp}/file.tar" \
  --transform='s,^item$,payload/item,' item

mkdir -p "${test_tmp}/pax-source/payload/item"
for index in 1 2 3 4; do
  : > "${test_tmp}/pax-source/payload/item/member-${index}"
done
tar --format=pax --pax-option='foo:=guest-controlled-value' \
  -C "${test_tmp}/pax-source" -cf "${test_tmp}/pax-warning.tar" \
  payload/item
destination="${test_tmp}/downloaded"
status=0
run_transfer "${test_tmp}/file.tar" file "${destination}" \
  >"${test_tmp}/success.output" 2>&1 || status=$?
if (( status != 0 )) || [[ ! -f "${destination}" || -u "${destination}" || -g "${destination}" ]] \
    || [[ "$(< "${destination}")" != payload ]]; then
  printf 'bounded file download failed (status %d)\n' "${status}" >&2
  cat "${test_tmp}/success.output" >&2
  exit 1
fi
if find "${test_tmp}" -maxdepth 2 -type d \
    -name '.virtdev-transfer.*' -print -quit | grep . >/dev/null; then
  printf 'successful download stranded its private stage\n' >&2
  exit 1
fi

printf 'ok - bounded download publishes one stable file atomically\n'

locked_destination="${test_tmp}/locked-destination"
target_lock_directory="${test_tmp}/target-locks"
target_lock_ready="${test_tmp}/target-lock.ready"
target_lock_release="${test_tmp}/target-lock.release"
(
  export HOME="${test_tmp}"
  # shellcheck disable=SC2031  # lock holder is isolated
  export VIRTDEV_HOME="${virtdev_home}"
  export VIRTDEV_LOCK_DIRECTORY="${target_lock_directory}"
  # shellcheck disable=SC1090
  source "${repository}/lib/virtdev/import"
  import lock
  lock_acquire_transfer_target "${locked_destination}"
  : > "${target_lock_ready}"
  while [[ ! -e "${target_lock_release}" ]]; do
    sleep 0.01
  done
) &
target_lock_pid=$!
for _ in {1..1000}; do
  [[ -e "${target_lock_ready}" ]] && break
  kill -0 "${target_lock_pid}" 2>/dev/null || break
  sleep 0.01
done
if [[ ! -e "${target_lock_ready}" ]] \
    || ! kill -0 "${target_lock_pid}" 2>/dev/null; then
  printf 'target-lock fixture did not acquire the public lock\n' >&2
  exit 1
fi
status=0
run_transfer "${test_tmp}/file.tar" file "${locked_destination}" \
  env VIRTDEV_LOCK_DIRECTORY="${target_lock_directory}" \
  >"${test_tmp}/target-lock.output" 2>&1 || status=$?
: > "${target_lock_release}"
wait "${target_lock_pid}"
target_lock_pid=''
if (( status != 75 )) || [[ -e "${locked_destination}" ]]; then
  printf 'target-lock contention was not fail-safe (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/target-lock.output" >&2
  exit 1
fi

printf 'ok - concurrent publications to one host target are serialized\n'

mkdir -p "${test_tmp}/live-guest/tree/sub"
printf 'live\n' > "${test_tmp}/live-guest/tree/sub/file"
live_destination="${test_tmp}/live-destination"
status=0
env \
  PATH="${command_fixture_bin}:${PATH}" \
  HOME="${test_tmp}" \
  XDG_CONFIG_HOME="${test_tmp}/config" \
  NO_COLOR=1 \
  SYSTEMCTL_ACTIVE_STATE=active \
  VIRTDEV_HOME="${virtdev_home}" \
  VIRTDEV_SSH_KEY="${ssh_key}" \
  VIRTDEV_TRANSFER_MAX_BYTES=1024 \
  VIRTDEV_TRANSFER_MAX_ALLOCATED_BYTES=1048576 \
  VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES=8388608 \
  VIRTDEV_TRANSFER_MAX_ENTRIES=10 \
  VIRTDEV_TRANSFER_TIMEOUT=10 \
  VIRTDEV_TRANSFER_KILL_AFTER=1 \
  "${repository}/bin/virtdev-transfer" probe \
    ":${test_tmp}/live-guest/tree/" "${live_destination}" \
    >"${test_tmp}/live.output" 2>&1 || status=$?
if (( status != 0 )) \
    || [[ "$(< "${live_destination}/sub/file")" != live ]]; then
  printf 'real remote tar command path failed (status %d)\n' "${status}" >&2
  cat "${test_tmp}/live.output" >&2
  exit 1
fi

printf 'ok - remote tar command captures exact trailing-slash contents\n'

mkdir -p "${test_tmp}/directory-source/item"
printf 'new\n' > "${test_tmp}/directory-source/item/new"
printf 'linked\n' > "${test_tmp}/directory-source/item/hard-one"
ln "${test_tmp}/directory-source/item/hard-one" \
  "${test_tmp}/directory-source/item/hard-two"
chmod 6755 "${test_tmp}/directory-source/item/hard-one"
chmod 2775 "${test_tmp}/directory-source/item"
tar -C "${test_tmp}/directory-source" -cf "${test_tmp}/directory.tar" \
  --transform='s,^item,payload/item,' item
safe_mode_destination="${test_tmp}/safe-mode-destination"
status=0
run_transfer "${test_tmp}/directory.tar" remote-dir \
  "${safe_mode_destination}" >"${test_tmp}/safe-mode.output" 2>&1 \
  || status=$?
if (( status != 0 )) \
    || [[ "$(stat -c '%a' -- "${safe_mode_destination}")" != 775 \
      || "$(stat -c '%a' -- "${safe_mode_destination}/hard-one")" != 755 \
      || "$(stat -c '%i' -- "${safe_mode_destination}/hard-one")" \
        != "$(stat -c '%i' -- "${safe_mode_destination}/hard-two")" ]]; then
  printf 'download publication retained unsafe set-id modes or split hardlinks (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/safe-mode.output" >&2
  exit 1
fi
# An existing directory may receive one new child. Existing entries
# (including symlinks) and directory merges leave all old bytes untouched.
directory="${test_tmp}/container"
mkdir "${directory}"
run_transfer "${test_tmp}/directory.tar" remote-dir "${directory}"
[[ "$(< "${directory}/remote-dir/new")" == new ]]
printf 'keep\n' > "${directory}/remote-dir/new"
ln -s downloaded "${test_tmp}/link"
for target in "${directory}" "${destination}" "${test_tmp}/link"; do
  status=0
  run_transfer "${test_tmp}/directory.tar" remote-dir "${target}" >/dev/null 2>&1 || status=$?
  (( status == 15 ))
done
status=0
run_transfer "${test_tmp}/directory.tar" remote-dir/ "${directory}" >/dev/null 2>&1 || status=$?
(( status == 15 ))
[[ "$(< "${directory}/remote-dir/new")" == keep && "$(< "${destination}")" == payload ]]
[[ -L "${test_tmp}/link" && ! -e "${directory}/new" ]]
status=0
run_transfer "${test_tmp}/file.tar" file/ "${directory}/bad" >/dev/null 2>&1 || status=$?
[[ "${status}" == 14 && ! -e "${directory}/bad" ]]
printf 'ok - downloads refuse overwrite and merge, including a trailing source slash\n'
sync_fault="${test_tmp}/publish-sync-fail.so"
cc -shared -fPIC -Wall -Wextra -Werror \
  -o "${sync_fault}" "${repository}/tests/support/publish-sync-fail.c"
destination="${test_tmp}/post-sync"
status=0
run_transfer "${test_tmp}/file.tar" file "${destination}" \
  LD_PRELOAD="${sync_fault}" >"${test_tmp}/publish-sync.output" 2>&1 \
  || status=$?
preserved_transaction="$(find "${test_tmp}" -maxdepth 2 -type d \
  -name '.virtdev-transfer.*' -print -quit)"
if (( status != 16 )) || [[ "$(< "${destination}")" != payload ]] \
    || [[ -z "${preserved_transaction}" ]]; then
  printf 'committed publication sync failure was misclassified (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/publish-sync.output" >&2
  exit 1
fi
rm -rf --one-file-system -- "${preserved_transaction}"

pre_sync_fault="${test_tmp}/publish-pre-sync-fail.so"
cc -std=c99 -shared -fPIC -Wall -Wextra -Wpedantic -Werror \
  -o "${pre_sync_fault}" \
  "${repository}/tests/support/publish-pre-sync-fail.c"
for publication_kind in absent existing; do
  pre_sync_destination="${test_tmp}/pre-sync-${publication_kind}"
  if [[ "${publication_kind}" == existing ]]; then
    printf 'unchanged\n' > "${pre_sync_destination}"
  fi
  status=0
  run_transfer "${test_tmp}/file.tar" file \
    "${pre_sync_destination}" LD_PRELOAD="${pre_sync_fault}" \
    >"${test_tmp}/pre-sync-${publication_kind}.output" 2>&1 || status=$?
  if (( status != 15 )) \
      || [[ "${publication_kind}" == absent && -e "${pre_sync_destination}" ]] \
      || [[ "${publication_kind}" == existing \
        && "$(< "${pre_sync_destination}")" != unchanged ]] \
      || find "${test_tmp}" -maxdepth 2 -type d \
        -name '.virtdev-transfer.*' -print -quit | grep . >/dev/null; then
    printf 'known-unpublished %s failure was misclassified (status %d)\n' \
      "${publication_kind}" "${status}" >&2
    cat "${test_tmp}/pre-sync-${publication_kind}.output" >&2
    exit 1
  fi
done

publish_stall="${test_tmp}/publish-stall.so"
cc -std=c99 -shared -fPIC -Wall -Wextra -Wpedantic -Werror \
  -o "${publish_stall}" "${repository}/tests/support/publish-stall.c"
for stall_mode in before after; do
  stall_root="${test_tmp}/publish-stall-${stall_mode}"
  stall_destination="${stall_root}/destination"
  stall_marker="${test_tmp}/publish-stall-${stall_mode}.marker"
  mkdir "${stall_root}"
  status=0
  run_transfer "${test_tmp}/file.tar" file "${stall_destination}" \
    env LD_PRELOAD="${publish_stall}" \
      PUBLISH_STALL_MODE="${stall_mode}" \
      PUBLISH_STALL_MARKER="${stall_marker}" \
      VIRTDEV_TRANSFER_TIMEOUT=3 \
    >"${test_tmp}/publish-stall-${stall_mode}.output" 2>&1 || status=$?
  stall_transaction="$(find "${stall_root}" -maxdepth 1 -type d \
    -name '.virtdev-transfer.*' -print -quit)"
  if (( status != 16 )) || [[ ! -e "${stall_marker}" \
        || -z "${stall_transaction}" ]] \
      || [[ "${stall_mode}" == before && -e "${stall_destination}" ]] \
      || [[ "${stall_mode}" == after \
        && "$(< "${stall_destination}")" != payload ]]; then
    printf '%s-rename publisher stall lost uncertainty (status %d)\n' \
      "${stall_mode}" "${status}" >&2
    cat "${test_tmp}/publish-stall-${stall_mode}.output" >&2
    exit 1
  fi
  rm -rf --one-file-system -- "${stall_transaction}"
done

printf 'ok - publication failures preserve uncertain results\n'

mkdir -p "${test_tmp}/oversize-source"
head -c 1025 /dev/zero | tr '\0' x > "${test_tmp}/oversize-source/item"
tar -C "${test_tmp}/oversize-source" -cf "${test_tmp}/oversize.tar" \
  --transform='s,^item$,payload/item,' item
destination="${test_tmp}/oversize"
status=0
run_transfer "${test_tmp}/oversize.tar" file "${destination}" \
  >"${test_tmp}/oversize.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${destination}" ]]; then
  printf 'logical-byte overflow changed the destination (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/oversize.output" >&2
  exit 1
fi

transaction_limit_destination="${test_tmp}/transaction-limit-destination"
transaction_capture_pid="${test_tmp}/transaction-limit-capture.pid"
status=0
run_transfer "${test_tmp}/file.tar" file "${transaction_limit_destination}" \
  VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES=4096 \
  BACKUP_PID_FILE="${transaction_capture_pid}" \
  >"${test_tmp}/transaction-limit.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${transaction_limit_destination}" ]] \
    || [[ -e "${transaction_capture_pid}" ]] \
    || ! grep -Fq 'aggregate byte budget' \
      "${test_tmp}/transaction-limit.output"; then
  printf 'aggregate transaction overflow published data (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/transaction-limit.output" >&2
  exit 1
fi

extraction_limit_destination="${test_tmp}/extraction-limit-destination"
extraction_started="${test_tmp}/extraction-limit.started"
status=0
run_transfer "${test_tmp}/file.tar" file "${extraction_limit_destination}" \
  VIRTDEV_TRANSFER_MAX_TRANSACTION_BYTES=160000 \
  TRANSFER_EXTRACT_STARTED_FILE="${extraction_started}" \
  >"${test_tmp}/extraction-limit.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${extraction_limit_destination}" \
      || -e "${extraction_started}" ]] \
    || ! grep -Fq 'extraction would exceed the aggregate' \
      "${test_tmp}/extraction-limit.output"; then
  printf 'aggregate extraction budget was not enforced before writing (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/extraction-limit.output" >&2
  exit 1
fi

mkdir -p "${test_tmp}/entries-source/item"
for entry in 1 2 3; do
  : > "${test_tmp}/entries-source/item/${entry}"
done
tar -C "${test_tmp}/entries-source" -cf "${test_tmp}/entries.tar" \
  --transform='s,^item,payload/item,' item
entry_destination="${test_tmp}/entry-destination"
status=0
run_transfer "${test_tmp}/entries.tar" tree "${entry_destination}" \
  VIRTDEV_TRANSFER_MAX_ENTRIES=2 \
  >"${test_tmp}/entries.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${entry_destination}" ]]; then
  printf 'entry overflow published a destination (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/entries.output" >&2
  exit 1
fi

deep_relative=item
for (( depth = 0; depth < 129; depth++ )); do
  deep_relative+='/d'
done
mkdir -p "${test_tmp}/deep-source/${deep_relative}"
printf 'deep\n' > "${test_tmp}/deep-source/${deep_relative}/file"
tar -C "${test_tmp}/deep-source" -cf "${test_tmp}/deep.tar" \
  --transform='s,^item,payload/item,' item
status=0
run_transfer "${test_tmp}/deep.tar" tree "${entry_destination}" \
  VIRTDEV_TRANSFER_MAX_ENTRIES=200 \
  VIRTDEV_TRANSFER_MAX_ALLOCATED_BYTES=4194304 \
  >"${test_tmp}/deep.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${entry_destination}" ]] \
    || ! grep -Fq 'nesting depth' "${test_tmp}/deep.output"; then
  printf 'deep archive path was not rejected before extraction (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/deep.output" >&2
  exit 1
fi

printf 'ok - tree, transaction, entry, and depth limits fail before publication\n'

mkdir -p "${test_tmp}/internal-link-source/item"
printf 'linked\n' > "${test_tmp}/internal-link-source/item/data"
ln -s data "${test_tmp}/internal-link-source/item/link"
tar -C "${test_tmp}/internal-link-source" \
  -cf "${test_tmp}/internal-link.tar" \
  --transform='flags=rh;s,^item,payload/item,' item
internal_link_destination="${test_tmp}/internal-link-destination"
status=0
run_transfer "${test_tmp}/internal-link.tar" tree \
  "${internal_link_destination}" >"${test_tmp}/internal-link.output" 2>&1 \
  || status=$?
if (( status != 0 )) \
    || [[ "$(readlink -- "${internal_link_destination}/link")" != data ]] \
    || [[ "$(< "${internal_link_destination}/data")" != linked ]]; then
  printf 'confined internal symlink was not preserved (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/internal-link.output" >&2
  exit 1
fi

mkdir -p "${test_tmp}/symlink-source/item"
ln -s ../../escape "${test_tmp}/symlink-source/item/link"
tar -C "${test_tmp}/symlink-source" -cf "${test_tmp}/symlink.tar" \
  --transform='flags=rh;s,^item,payload/item,' item
unsafe_destination="${test_tmp}/unsafe-destination"
status=0
run_transfer "${test_tmp}/symlink.tar" tree "${unsafe_destination}" \
  >"${test_tmp}/symlink.output" 2>&1 || status=$?
if (( status != 14 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'escaping symlink was not rejected before publication (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/symlink.output" >&2
  exit 1
fi

control_symlink_source="${test_tmp}/control-symlink-source"
control_symlink_name=$'control-\033[2J\nspoof'
mkdir -p "${control_symlink_source}/item"
ln -s ../../escape -- \
  "${control_symlink_source}/item/${control_symlink_name}"
tar -C "${control_symlink_source}" -cf "${test_tmp}/control-symlink.tar" \
  --transform='flags=rh;s,^item,payload/item,' item
status=0
run_transfer "${test_tmp}/control-symlink.tar" tree "${unsafe_destination}" \
  >"${test_tmp}/control-symlink.output" 2>&1 || status=$?
if (( status != 14 )) \
    || LC_ALL=C grep -q $'\033' "${test_tmp}/control-symlink.output" \
    || grep -Fxq spoof "${test_tmp}/control-symlink.output" \
    || ! grep -Fq '\nspoof' "${test_tmp}/control-symlink.output"; then
  printf 'guest-controlled symlink diagnostic was not neutralized (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/control-symlink.output" >&2
  exit 1
fi

find_timeout_root="${test_tmp}/find-timeout-root"
find_timeout_destination="${find_timeout_root}/destination"
find_timeout_marker="${test_tmp}/find-timeout.marker"
mkdir "${find_timeout_root}"
status=0
run_transfer "${test_tmp}/internal-link.tar" tree \
  "${find_timeout_destination}" \
  env PATH="${find_bin}:${fixture_bin}:${PATH}" \
    TRANSFER_FIND_DELAY=30 TRANSFER_FIND_MARKER="${find_timeout_marker}" \
    VIRTDEV_TRANSFER_TIMEOUT=3 \
  >"${test_tmp}/find-timeout.output" 2>&1 || status=$?
if (( status != 12 )) || [[ ! -e "${find_timeout_marker}" \
      || -e "${find_timeout_destination}" ]]; then
  printf 'symlink enumeration escaped the total deadline (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/find-timeout.output" >&2
  exit 1
fi

mkdir -p "${test_tmp}/special-source/item"
mkfifo "${test_tmp}/special-source/item/fifo"
tar -C "${test_tmp}/special-source" -cf "${test_tmp}/special.tar" \
  --transform='s,^item,payload/item,' item
status=0
run_transfer "${test_tmp}/special.tar" tree "${unsafe_destination}" \
  >"${test_tmp}/special.output" 2>&1 || status=$?
if (( status != 14 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'special archive member was not rejected (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/special.output" >&2
  exit 1
fi

mkdir -p "${test_tmp}/root-link-source"
ln -s sibling "${test_tmp}/root-link-source/item"
tar -C "${test_tmp}/root-link-source" -cf "${test_tmp}/root-link.tar" \
  --transform='flags=rh;s,^item$,payload/item,' item
status=0
run_transfer "${test_tmp}/root-link.tar" link "${unsafe_destination}" \
  >"${test_tmp}/root-link.output" 2>&1 || status=$?
if (( status != 14 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'unconfined root symlink was not rejected (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/root-link.output" >&2
  exit 1
fi

cp "${test_tmp}/file.tar" "${test_tmp}/trailing-data.tar"
printf 'trailing-data' >> "${test_tmp}/trailing-data.tar"
status=0
run_transfer "${test_tmp}/trailing-data.tar" file "${unsafe_destination}" \
  >"${test_tmp}/trailing-data.output" 2>&1 || status=$?
if (( status != 14 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'archive trailing data was not rejected (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/trailing-data.output" >&2
  exit 1
fi

cp "${test_tmp}/file.tar" "${test_tmp}/duplicate.tar"
tar -C "${test_tmp}/archive-source" -rf "${test_tmp}/duplicate.tar" \
  --transform='s,^item$,payload/item,' item
status=0
run_transfer "${test_tmp}/duplicate.tar" file "${unsafe_destination}" \
  >"${test_tmp}/duplicate.output" 2>&1 || status=$?
if (( status != 14 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'duplicate archive member was not rejected (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/duplicate.output" >&2
  exit 1
fi

printf 'ok - links are confined and malformed archive structure is rejected\n'

status=0
run_transfer "${test_tmp}/file.tar" file "${unsafe_destination}" \
  BACKUP_SSH_STATUS=1 >"${test_tmp}/remote-failure.output" 2>&1 \
  || status=$?
if (( status != 13 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'remote tar failure published a valid-looking archive (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/remote-failure.output" >&2
  exit 1
fi

status=0
run_transfer "${test_tmp}/file.tar" file "${unsafe_destination}" \
  VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=64 BACKUP_STDERR_BYTES=65 \
  >"${test_tmp}/stderr.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'diagnostic overflow was not bounded before publication (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/stderr.output" >&2
  exit 1
fi

status=0
run_transfer "${test_tmp}/file.tar" file "${unsafe_destination}" \
  VIRTDEV_TRANSFER_TIMEOUT=1 BACKUP_STREAM_DELAY=5 \
  >"${test_tmp}/timeout.output" 2>&1 || status=$?
if (( status != 12 )) || [[ -e "${unsafe_destination}" ]]; then
  printf 'absolute transfer timeout was not enforced (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/timeout.output" >&2
  exit 1
fi

pax_destination="${test_tmp}/pax-destination"
status=0
run_transfer "${test_tmp}/pax-warning.tar" tree "${pax_destination}" \
  VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=512 \
  >"${test_tmp}/pax-success.output" 2>&1 || status=$?
if (( status != 0 )) \
    || [[ ! -f "${pax_destination}/member-4" ]] \
    || ! grep -Fq "Ignoring unknown extended header keyword 'foo'" \
      "${test_tmp}/pax-success.output"; then
  printf 'bounded host tar warnings changed a valid download (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/pax-success.output" >&2
  exit 1
fi

pax_overflow_root="${test_tmp}/pax-overflow-root"
pax_overflow_destination="${pax_overflow_root}/destination"
mkdir "${pax_overflow_root}"
status=0
run_transfer "${test_tmp}/pax-warning.tar" tree \
  "${pax_overflow_destination}" VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=64 \
  >"${test_tmp}/pax-overflow.output" 2>&1 || status=$?
if (( status != 11 )) || [[ -e "${pax_overflow_destination}" ]] \
    || ! grep -Fq 'output budget during download path listing' \
      "${test_tmp}/pax-overflow.output" \
    || (( $(stat -c '%s' "${test_tmp}/pax-overflow.output") > 4096 )) \
    || find "${pax_overflow_root}" -maxdepth 1 -type d \
      -name '.virtdev-transfer.*' -print -quit | grep . >/dev/null; then
  printf 'real PAX diagnostics escaped the host tar output bound (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/pax-overflow.output" >&2
  exit 1
fi

sanitized_root="${test_tmp}/host-tar-sanitized-root"
sanitized_destination="${sanitized_root}/destination"
mkdir "${sanitized_root}"
status=0
run_transfer "${test_tmp}/file.tar" file "${sanitized_destination}" \
  VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=64 \
  TRANSFER_HOST_TAR_STDERR_PHASE=path-listing \
  TRANSFER_HOST_TAR_CONTROL_STDERR=1 \
  >"${test_tmp}/host-tar-sanitized.output" 2>&1 || status=$?
if (( status != 0 )) || [[ ! -f "${sanitized_destination}" ]] \
    || ! grep -Fq '?host-tar?' "${test_tmp}/host-tar-sanitized.output"; then
  printf 'host tar diagnostics were not sanitized (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/host-tar-sanitized.output" >&2
  exit 1
fi

for phase in path-listing entry-accounting extraction; do
  phase_root="${test_tmp}/host-tar-${phase}-root"
  phase_destination="${phase_root}/destination"
  mkdir "${phase_root}"
  status=0
  run_transfer "${test_tmp}/file.tar" file "${phase_destination}" \
    VIRTDEV_REMOTE_DIAGNOSTIC_MAX_BYTES=64 \
    TRANSFER_HOST_TAR_STDERR_PHASE="${phase}" \
    TRANSFER_HOST_TAR_STDERR_BYTES=1048576 \
    >"${test_tmp}/host-tar-${phase}.output" 2>&1 || status=$?
  if (( status != 11 )) || [[ -e "${phase_destination}" ]] \
      || ! grep -Fq 'Host tar diagnostics exceeded their output budget' \
        "${test_tmp}/host-tar-${phase}.output" \
      || (( $(stat -c '%s' "${test_tmp}/host-tar-${phase}.output") > 4096 )) \
      || find "${phase_root}" -maxdepth 1 -type d \
        -name '.virtdev-transfer.*' -print -quit | grep . >/dev/null; then
    printf 'host tar %s diagnostics escaped their bound (status %d)\n' \
      "${phase}" "${status}" >&2
    cat "${test_tmp}/host-tar-${phase}.output" >&2
    exit 1
  fi
done

tar_timeout_root="${test_tmp}/host-tar-timeout-root"
tar_timeout_destination="${tar_timeout_root}/destination"
mkdir "${tar_timeout_root}"
status=0
run_transfer "${test_tmp}/file.tar" file "${tar_timeout_destination}" \
  VIRTDEV_TRANSFER_TIMEOUT=2 \
  TRANSFER_HOST_TAR_STDERR_PHASE=path-listing TRANSFER_HOST_TAR_DELAY=5 \
  >"${test_tmp}/host-tar-timeout.output" 2>&1 || status=$?
if (( status != 12 )) || [[ -e "${tar_timeout_destination}" ]] \
    || ! grep -Fq 'path validation exceeded the transfer deadline' \
      "${test_tmp}/host-tar-timeout.output" \
    || find "${tar_timeout_root}" -maxdepth 1 -type d \
      -name '.virtdev-transfer.*' -print -quit | grep . >/dev/null; then
  printf 'host tar escaped the absolute transfer deadline (status %d)\n' \
    "${status}" >&2
  cat "${test_tmp}/host-tar-timeout.output" >&2
  exit 1
fi

if find "${test_tmp}" -type d -name '.virtdev-transfer.*' \
    -print -quit | grep . >/dev/null; then
  printf 'failed bounded downloads stranded private stages\n' >&2
  exit 1
fi

printf 'ok - transport diagnostics, failures, and total time are bounded\n'
printf 'ok - every host tar decoder has bounded sanitized diagnostics\n'
