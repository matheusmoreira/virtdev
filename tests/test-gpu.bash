#!/usr/bin/env bash
set -euo pipefail

repository="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"
python3 -IB "${repository}/tests/gpu.py"
python3 -IB "${repository}/tests/gpu_launch.py"
