#!/usr/bin/env bash
# shellcheck disable=SC2016  # documentation assertions are literal Markdown

set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"

actual_libraries="$(
  find "${repository}/lib/virtdev" -maxdepth 1 -type f -printf '%f\n' \
    | LC_ALL=C sort
)"
documented_libraries="$(
  awk '
    /^### Current libraries$/ { in_section = 1; next }
    in_section && /^#{1,6} / { exit }
    in_section && /^\| Library \|/ { in_table = 1; next }
    in_table && /^\|[-| ]+\|$/ { next }
    in_table && /^\| `/ { print; next }
    in_table { exit }
  ' "${repository}/DESIGN.md" \
    | sed -n 's/^| `\([^`]*\)` |.*/\1/p' \
    | LC_ALL=C sort
)"
if [[ "${documented_libraries}" != "${actual_libraries}" ]]; then
  printf 'DESIGN.md library inventory does not match lib/virtdev\n' >&2
  printf 'documented:\n%s\nactual:\n%s\n' \
    "${documented_libraries}" "${actual_libraries}" >&2
  exit 1
fi

layout_section() {
  awk '
    /^## Data [Ll]ayout$/ { in_layout = 1 }
    in_layout && /^## / && $0 !~ /^## Data [Ll]ayout$/ { exit }
    in_layout { print }
  ' "${1}"
}

layout_entries() {
  layout_section "${1}" | awk '
    /^```/ {
      if (in_code) exit
      in_code = 1
      next
    }
    in_code {
      entry = $0
      sub(/^[[:space:]]*/, "", entry)
      sub(/[[:space:]].*$/, "", entry)
      if (entry != "") print entry
    }
  '
}

entries="$(layout_entries "${repository}/DESIGN.md")"
for artifact in .virtdev-store installation-stage/ projects/ system.qcow2 home.qcow2 \
    guest-contract ssh-host/ host_key host_key.pub known_hosts nvram archives/ .id \
    .NAME.stage/ .NAME.pending .HH-MM-SS.stage/ .HH-MM-SS.pending; do
  grep -Fxq -- "${artifact}" <<< "${entries}" || {
    printf 'Undocumented storage artifact %s\n' "${artifact}" >&2
    exit 1
  }
done

for script in "${repository}"/bin/virtdev-*; do
  name="${script##*/virtdev-}"
  grep -Fq "\`${name}" "${repository}/README.md" || {
    printf 'Missing command %s in README.md\n' "${name}" >&2
    exit 1
  }
done

for phrase in --full --incremental --differential --flatten --delete --list \
    --replace --gpu --zone --client-option=-oExitOnForwardFailure=yes \
    'hardlink groups' 'guest set-id bits' 'extended attributes' 'stream receiving styled output'; do
  grep -Fiq -- "${phrase}" "${repository}/README.md" || exit 1
done
printf 'ok - library, commands and recovery layout are documented\n'
