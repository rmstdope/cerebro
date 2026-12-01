#!/usr/bin/env bash
set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new evidence --copy)"
python3 "$repo_root/tests/lib/evidence-page-server.py" "$consumer"
pass "the evidence server serves only the selected bead and reports missing evidence"

consumer="$(consumer_new evidence-at --copy)"
python3 "$repo_root/tests/lib/evidence-page-at.py" "$consumer"
pass "--at serves the evidence committed at a head, and --since what changed in code after an approved one"
suite_passed
