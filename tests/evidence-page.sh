#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new evidence --copy)"
python3 "$repo_root/tests/lib/evidence-page-server.py" "$consumer"
pass "the evidence server serves only the selected bead and reports missing evidence"
suite_passed
