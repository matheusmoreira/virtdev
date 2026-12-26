#!/usr/bin/env bash

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
test_tmp="$(mktemp -d)"

cleanup() {
  mountpoint -q "${test_tmp}/home/late tree/mounted" \
    && umount "${test_tmp}/home/late tree/mounted"
  mountpoint -q "${test_tmp}/home/store/projects/probe/mounted" \
    && umount "${test_tmp}/home/store/projects/probe/mounted"
  mountpoint -q "${test_tmp}/home/cache/mounted" \
    && umount "${test_tmp}/home/cache/mounted"
  rm -rf --one-file-system -- "${test_tmp}"
}
trap cleanup EXIT

if ! unshare --user --map-root-user --mount true 2>/dev/null; then
  printf 'destructive mount tests require an unprivileged user/mount namespace\n' >&2
  exit 1
fi

export DESTRUCTIVE_TEST_REPOSITORY="${repository}"
export DESTRUCTIVE_TEST_TMP="${test_tmp}"

unshare --user --map-root-user --mount bash -s <<'NAMESPACE'
set -euo pipefail

# The namespace maps our user to root, which has no host login directory.
mkdir -m 0700 "${DESTRUCTIVE_TEST_TMP}/users"
mount --bind "${DESTRUCTIVE_TEST_TMP}/users" /run/user
test_home="${DESTRUCTIVE_TEST_TMP}/home"
store="${test_home}/store"
cache="${test_home}/cache"
locks="${test_home}/locks"
output="${DESTRUCTIVE_TEST_TMP}/output"
fixture_bin="${DESTRUCTIVE_TEST_TMP}/bin"
mkdir -p "${fixture_bin}"
export PATH="${fixture_bin}:${DESTRUCTIVE_TEST_REPOSITORY}/tests/fixtures:${PATH}"

# shellcheck disable=SC1090
source "${DESTRUCTIVE_TEST_REPOSITORY}/lib/virtdev/mount"

helper_source="${test_home}/helper source"
helper_tree="${test_home}/helper tree"
helper_mount="${helper_tree}/mounted"
mkdir -p "${helper_source}" "${helper_mount}"
printf 'outside helper tree\n' > "${helper_source}/sentinel"
mount --bind "${helper_source}" "${helper_mount}"

mount_path=""
status=0
mount_remove_tree "${helper_tree}" mount_path || status=$?
if (( status != 1 )) || [[ "${mount_path}" != "${helper_mount}" ]] \
    || [[ ! -f "${helper_source}/sentinel" ]]; then
  printf 'mount-aware helper did not preserve a mounted tree (status %d)\n' \
    "${status}" >&2
  exit 1
fi
guidance="$(mount_cleanup_guidance "${helper_tree}")"
printf -v quoted_helper_mount '%q' "${helper_mount}"
if [[ "${guidance}" != *"umount -- ${quoted_helper_mount}"* \
      || "${guidance}" == *'rm -rf'* ]]; then
  printf 'mounted-tree guidance was destructive or incomplete\n%s\n' \
    "${guidance}" >&2
  exit 1
fi
umount "${helper_mount}"
mount_remove_tree "${helper_tree}" mount_path
[[ ! -e "${helper_tree}" && -f "${helper_source}/sentinel" ]]

late_source="${test_home}/late source"
late_tree="${test_home}/late tree"
late_mount="${late_tree}/mounted"
late_gate="${DESTRUCTIVE_TEST_TMP}/remove-tree-gate.so"
mkdir -p "${late_source}" "${late_mount}"
printf 'outside late tree\n' > "${late_source}/sentinel"
gcc -std=c99 -Wall -Wextra -Wpedantic -Werror -shared -fPIC \
  -o "${late_gate}" \
  "${DESTRUCTIVE_TEST_REPOSITORY}/tests/support/remove-tree-gate.c"
status=0
mount_path="$(
  REMOVE_TREE_GATE_NAME=mounted \
  REMOVE_TREE_GATE_SOURCE="${late_source}" \
  REMOVE_TREE_GATE_TARGET="${late_mount}" \
  LD_PRELOAD="${late_gate}" \
    "${DESTRUCTIVE_TEST_REPOSITORY}/libexec/virtdev/virtdev-remove-tree" \
      "${late_tree}"
)" || status=$?
if (( status != 1 )) || [[ "${mount_path}" != "${late_mount}" ]] \
    || [[ ! -f "${late_source}/sentinel" ]]; then
  printf 'descriptor remover crossed a late bind mount (status %d)\n' \
    "${status}" >&2
  exit 1
fi
umount "${late_mount}"
mount_remove_tree "${late_tree}" mount_path
[[ ! -e "${late_tree}" && -f "${late_source}/sentinel" ]]

mkdir -p "${store}/projects/probe/mounted" "${cache}" "${locks}"
printf 'project data\n' > "${store}/projects/probe/disk"
mount -t tmpfs tmpfs "${store}/projects/probe/mounted"
printf 'mounted project data\n' > "${store}/projects/probe/mounted/sentinel"

status=0
HOME="${test_home}" \
VIRTDEV_HOME="${store}" \
VIRTDEV_LOCK_DIRECTORY="${locks}" \
SYSTEMCTL_ACTIVE_STATE=inactive \
NO_COLOR=1 \
  "${DESTRUCTIVE_TEST_REPOSITORY}/bin/virtdev-destroy" --yes probe \
    >"${output}" 2>&1 || status=$?
if (( status != 6 )); then
  printf 'destroy accepted a nested filesystem (status %d)\n' "${status}" >&2
  cat "${output}" >&2
  exit 1
fi
grep -Fq "${store}/projects/probe/mounted" "${output}"
[[ -f "${store}/projects/probe/disk" \
   && -f "${store}/projects/probe/mounted/sentinel" ]]
umount "${store}/projects/probe/mounted"

bind_source="${test_home}/bind-source"
bind_target="${cache}/mounted"
mkdir -p "${bind_source}" "${bind_target}"
printf 'outside cache\n' > "${bind_source}/sentinel"
mount --bind "${bind_source}" "${bind_target}"

status=0
printf 'nuke\n' | HOME="${test_home}" \
  VIRTDEV_HOME="${store}" \
  VIRTDEV_CACHE="${cache}" \
  VIRTDEV_LOCK_DIRECTORY="${locks}" \
  SYSTEMCTL_ACTIVE_STATE=inactive \
  NO_COLOR=1 \
  "${DESTRUCTIVE_TEST_REPOSITORY}/bin/virtdev-nuke" \
    >"${output}" 2>&1 || status=$?
if (( status != 6 )); then
  printf 'nuke accepted a bind mount (status %d)\n' "${status}" >&2
  cat "${output}" >&2
  exit 1
fi
grep -Fq "${bind_target}" "${output}"
[[ -f "${bind_source}/sentinel" && -f "${store}/projects/probe/disk" ]]
umount "${bind_target}"

printf 'ok - destroy and nuke refuse nested filesystems and bind mounts\n'
printf 'ok - descriptor removal refuses a mount introduced after its precheck\n'
NAMESPACE
