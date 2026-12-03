#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ge 1 ]]; then
    root=$1
else
    root=$(git rev-parse --show-toplevel)
fi
cd "$root"

failed=0
while IFS= read -r invocation; do
    if [[ "$invocation" != *"--max-time"* ]]; then
        printf 'network curl invocation has no --max-time: %s\n' "$invocation" >&2
        failed=1
    fi

    if [[ "$invocation" =~ --retry([=\ ]|$) ]] \
        && [[ "$invocation" != *"--retry-max-time"* ]]; then
        printf 'retrying curl invocation has no --retry-max-time: %s\n' "$invocation" >&2
        failed=1
    fi
done < <(
    git grep -nE \
        '(^[[:space:]]*(((if[[:space:]]+!?)|RUN)[[:space:]]*)?|\$\([[:space:]]*|[;&|][[:space:]]*)curl[[:space:]]+' \
        -- spellotron '.github/workflows/spellotron*.yml' \
        ':(exclude)spellotron/DISTRIBUTION.md' \
        || true
)

exit "$failed"
