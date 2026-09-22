#!/usr/bin/env bash

set -euo pipefail

test_script="$(readlink -f "${BASH_SOURCE[0]}")"
repository="$(dirname "${test_script%/*}")"
test_tmp="$(mktemp -d)"
trap 'rm -rf -- "${test_tmp}"' EXIT

# Exercise the real Make recipes and Cargo output paths with a tiny offline
# workspace. No project build products or sibling dependencies are touched.
cp -- "${repository}/GNUmakefile" "${test_tmp}/GNUmakefile"
mkdir -p -- "${test_tmp}"/{network/{core/src,linux/src,tools,target/release},libexec/virtdev,tests}
cat > "${test_tmp}/network/Cargo.toml" <<'EOF'
[workspace]
resolver = "2"
members = ["core", "linux"]
EOF
cat > "${test_tmp}/network/core/Cargo.toml" <<'EOF'
[package]
name = "network"
version = "0.0.0"
edition = "2021"
EOF
printf 'pub fn fixture() {}\n' > "${test_tmp}/network/core/src/lib.rs"
cat > "${test_tmp}/network/linux/Cargo.toml" <<'EOF'
[package]
name = "network-linux"
version = "0.0.0"
edition = "2021"

[features]
runtime = []

[[bin]]
name = "virtdev-net"
path = "src/main.rs"
required-features = ["runtime"]
EOF
cat > "${test_tmp}/network/linux/src/main.rs" <<'EOF'
fn main() {
    println!("fresh network helper");
}
EOF
cat > "${test_tmp}/network/Cargo.lock" <<'EOF'
version = 3

[[package]]
name = "network"
version = "0.0.0"

[[package]]
name = "network-linux"
version = "0.0.0"
EOF

# The old recipe built successfully into the redirected directory but installed
# this stale helper from the default directory.
printf '#!/usr/bin/env bash\nprintf "stale network helper\\n"\n' \
  > "${test_tmp}/network/target/release/virtdev-net"
chmod 0755 "${test_tmp}/network/target/release/virtdev-net"

export VIRTDEV_TEST_CARGO
VIRTDEV_TEST_CARGO="$(command -v cargo)"
export VIRTDEV_TEST_CARGO_LOG="${test_tmp}/cargo.log"
export CARGO_HOME="${test_tmp}/cargo-home"
unset CARGO_BUILD_TARGET
export CARGO_TARGET_DIR="${test_tmp}/redirected-target"
export CARGO_BUILD_JOBS=1
cat > "${test_tmp}/cargo-wrapper" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "${1}" >> "${VIRTDEV_TEST_CARGO_LOG}"
exec "${VIRTDEV_TEST_CARGO}" "$@"
EOF
chmod 0755 "${test_tmp}/cargo-wrapper"

run_make() {
  if ! make --no-print-directory -C "${test_tmp}" CARGO=./cargo-wrapper \
      "$@" > "${test_tmp}/make.log" 2>&1; then
    cat "${test_tmp}/make.log" >&2
    exit 1
  fi
}

run_make libexec/virtdev/virtdev-net
helper_output="$("${test_tmp}/libexec/virtdev/virtdev-net")"
if [[ "${helper_output}" != 'fresh network helper' ]]; then
  printf 'network build installed a stale helper with CARGO_TARGET_DIR set\n' >&2
  exit 1
fi
[[ "$(< "${VIRTDEV_TEST_CARGO_LOG}")" == build ]]
cmp -- "${test_tmp}/network/target/release/virtdev-net" \
  "${test_tmp}/libexec/virtdev/virtdev-net"

# A configured target triple adds a directory even when it selects this host.
# Keep a stale default artifact to distinguish the built executable by behavior.
fixture_host="$(rustc -vV | sed -n 's/^host: //p')"
[[ -n "${fixture_host}" ]]
# Cargo may hardlink this name to its cached executable. Replace the directory
# entry so the stale fixture does not overwrite the cache through that link.
rm -- "${test_tmp}/network/target/release/virtdev-net"
printf '#!/usr/bin/env bash\nprintf "stale network helper\\n"\n' \
  > "${test_tmp}/network/target/release/virtdev-net"
CARGO_BUILD_TARGET="${fixture_host}" run_make libexec/virtdev/virtdev-net
[[ "$("${test_tmp}/libexec/virtdev/virtdev-net")" == 'fresh network helper' ]]
cmp -- "${test_tmp}/network/target/${fixture_host}/release/virtdev-net" \
  "${test_tmp}/libexec/virtdev/virtdev-net"
mkdir "${test_tmp}/.cargo"
printf '[build]\ntarget = "%s"\n' "${fixture_host}" > "${test_tmp}/.cargo/config.toml"
run_make libexec/virtdev/virtdev-net
[[ "$("${test_tmp}/libexec/virtdev/virtdev-net")" == 'fresh network helper' ]]
rm -- "${test_tmp}/.cargo/config.toml"
# Force a fresh default-target artifact before the check recipe below.
rm -- "${test_tmp}/network/target/release/virtdev-net"

# Substitute minimal fixture tests while executing the actual Cargo recipes.
printf ':\n' > "${test_tmp}/tests/run"
cat > "${test_tmp}/network/tools/test_fixture.py" <<'EOF'
import subprocess
import unittest


class BuildFixture(unittest.TestCase):
    def test_installed_helper(self):
        output = subprocess.check_output(["libexec/virtdev/virtdev-net"], text=True)
        self.assertEqual(output, "fresh network helper\n")
EOF
: > "${VIRTDEV_TEST_CARGO_LOG}"
run_make check compiled_helpers= inspection_helper= shell_sources=
if [[ "$(< "${VIRTDEV_TEST_CARGO_LOG}")" != $'build\nfmt\nbuild\ntest' ]]; then
  printf 'network check did not consistently use the configured Cargo command\n' >&2
  cat "${VIRTDEV_TEST_CARGO_LOG}" >&2
  exit 1
fi
[[ -x "${test_tmp}/network/target/debug/virtdev-net" ]]
[[ ! -e "${CARGO_TARGET_DIR}" ]]
printf 'ok - network build installs the fresh helper despite redirected Cargo output\n'
printf 'ok - network check uses the configured Cargo command and canonical target directory\n'
printf 'ok - environment and configuration target triples install the reported Cargo artifact\n'
