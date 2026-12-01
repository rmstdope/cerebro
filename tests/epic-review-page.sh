#!/usr/bin/env bash
#
# Proves `scripts/epic-review-page` (cb-zeih.9): the loopback server behind the epic review page.
# It answers only a request that carries its token, on its own Host, reads the rollup through
# `epic-evidence` and saves a decision only through `epic-review`, with an argument list. Both are
# stubbed here; their own suites prove them.
#
#     bash tests/epic-review-page.sh

set -euo pipefail
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/tests/lib/consumer.sh"

consumer="$(consumer_new epic-review-page --copy)"
python3 "$repo_root/tests/lib/epic-review-page-server.py" "$consumer" "$work_dir/stubs"
pass "the epic review server answers only its token, reads the rollup and saves decisions through epic-review"
suite_passed
