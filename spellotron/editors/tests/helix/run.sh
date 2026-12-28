#!/usr/bin/env bash
# Runs the Helix real-client test against the real spellotron binary.
#
# Helix has no headless mode, so the test in helix_client_test.py drives the actual `hx` binary
# under a pseudo terminal and reads its LSP transport log. Point HX at a Helix binary and
# SPELLOTRON_BIN at the checker; both default to the copies on PATH. HELIX_RUNTIME is auto-detected
# from the binary's location when unset. The person's own Helix configuration is never read.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
exec python3 "$here/helix_client_test.py"
