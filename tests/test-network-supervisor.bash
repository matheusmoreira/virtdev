#!/usr/bin/env bash
set -euo pipefail
repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
python3 -B "${repository}/tests/network_supervisor.py"
