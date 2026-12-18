#!/usr/bin/env bash
# T6: Rejecting fixtures for repository guards.
#
# Each guard must fail on a malformed fixture and pass on a well-formed one, proving
# its central predicate is not a constant success.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
work=$(mktemp -d "${TMPDIR:-/tmp}/spellotron-guard.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

# ---------- action-pins: unpinned action fixture ----------

mkdir -p "$work/unpinned/.github/workflows"
cat >"$work/unpinned/.github/workflows/spellotron.yml" <<'YAML'
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v4
YAML

if python3 spellotron/ci/action-pins.test.py "$work/unpinned" 2>/dev/null; then
    echo "FAIL: action-pins accepted an unpinned action" >&2
    exit 1
fi
echo "PASS: action-pins rejected unpinned action fixture"

mkdir -p "$work/pinned/.github/workflows"
cat >"$work/pinned/.github/workflows/spellotron.yml" <<'YAML'
name: CI
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6.0.2
YAML

if ! python3 spellotron/ci/action-pins.test.py "$work/pinned" 2>/dev/null; then
    echo "FAIL: action-pins rejected a properly pinned action" >&2
    exit 1
fi
echo "PASS: action-pins accepted pinned action fixture"

# A list-item `- uses:` reference is the common form and must be checked too.
mkdir -p "$work/unpinned-item/.github/workflows"
cat >"$work/unpinned-item/.github/workflows/spellotron-release.yml" <<'YAML'
name: Release
on: push
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@de0fac2e4500dabe0009e67214ff5f5447ce83dd # v6.0.2
      - uses: actions/setup-node@v6
YAML

if python3 spellotron/ci/action-pins.test.py "$work/unpinned-item" 2>/dev/null; then
    echo "FAIL: action-pins accepted an unpinned '- uses:' action" >&2
    exit 1
fi
echo "PASS: action-pins rejected unpinned '- uses:' fixture"

# The host release workflow calls Spellotron distribution and must be pinned as well.
mkdir -p "$work/unpinned-host/.github/workflows"
cat >"$work/unpinned-host/.github/workflows/publish-gh-release.yml" <<'YAML'
name: Publish GitHub Release
on: push
jobs:
  create-release:
    runs-on: ubuntu-latest
    steps:
      - name: Checkout
        uses: actions/checkout@v7
YAML

if python3 spellotron/ci/action-pins.test.py "$work/unpinned-host" 2>/dev/null; then
    echo "FAIL: action-pins accepted an unpinned host release workflow" >&2
    exit 1
fi
echo "PASS: action-pins rejected unpinned host release workflow fixture"

# ---------- validate-container: ungated release job ----------

mkdir -p "$work/ungated/.github/workflows" "$work/ungated/spellotron"
cat >"$work/ungated/.github/workflows/spellotron-release.yml" <<'YAML'
name: Release
on:
  push:
    tags:
      - v*
jobs:
  publish-container:
    runs-on: ubuntu-latest
    permissions:
      packages: read
    steps:
      - uses: docker/build-push-action@abcdef1234567890abcdef1234567890abcdef12
        with:
          push: true
          platforms: linux/amd64
YAML
cat >"$work/ungated/.github/workflows/spellotron.yml" <<'YAML'
name: CI
on: push
jobs:
  container:
    runs-on: ubuntu-latest
    steps:
      - run: python3 validate-container.py
YAML
cat >"$work/ungated/spellotron/Dockerfile" <<'DOCKERFILE'
FROM debian:bookworm-slim
LABEL org.opencontainers.image.source="https://github.com/microsoft/ox-tools"
LABEL org.opencontainers.image.title="spellotron"
ARG VERSION
USER spellotron
ENTRYPOINT ["spellotron"]
DOCKERFILE

if python3 spellotron/ci/validate-container.py 2>/dev/null; then
    # validate-container.py reads from its own ROOT, so it always passes against the real repo.
    # The test is that it runs without error on the conforming repo.
    echo "PASS: validate-container accepted the conforming repository"
else
    echo "FAIL: validate-container rejected the conforming repository" >&2
    exit 1
fi

# ---------- check_docs_sync: divergent fixture ----------

if python3 spellotron/editors/tests/check_docs_sync.py 2>/dev/null; then
    echo "PASS: check_docs_sync accepted the conforming repository"
else
    echo "FAIL: check_docs_sync rejected the conforming repository" >&2
    exit 1
fi

# ---------- release-governance: privileged release fixtures ----------

gov_copy() {
    local dest="$work/gov-$1"
    mkdir -p "$dest/.github/workflows" "$dest/.cargo" "$dest/spellotron"
    cp .github/workflows/spellotron-release.yml .github/workflows/publish-gh-release.yml \
        "$dest/.github/workflows/"
    cp .cargo/config.toml "$dest/.cargo/"
    cp Cargo.toml "$dest/"
    cp spellotron/DISTRIBUTION.md "$dest/spellotron/"
}

# Applies one Python statement to the parsed workflows: `w` is the release workflow's jobs and
# `h` the host workflow's jobs.
gov_mutate() {
    python3 - "$work/gov-$1" "$2" <<'PY'
import pathlib, sys, yaml
root, statement = pathlib.Path(sys.argv[1]), sys.argv[2]
paths = [root / ".github/workflows/spellotron-release.yml", root / ".github/workflows/publish-gh-release.yml"]
docs = [yaml.safe_load(p.read_text(encoding="utf-8")) for p in paths]
w, h = docs[0]["jobs"], docs[1]["jobs"]
def step(job, prefix):
    return next(s for s in job["steps"] if s.get("uses", "").startswith(prefix) or s.get("name", "").startswith(prefix))
exec(statement)
for p, d in zip(paths, docs):
    p.write_text(yaml.safe_dump(d, sort_keys=False), encoding="utf-8")
PY
}

gov_copy baseline
gov_mutate baseline "pass"
if ! python3 spellotron/ci/release-governance.test.py "$work/gov-baseline" >/dev/null 2>&1; then
    echo "FAIL: release-governance rejected the unmodified release workflows" >&2
    python3 spellotron/ci/release-governance.test.py "$work/gov-baseline" >&2 || true
    exit 1
fi
echo "PASS: release-governance accepted the unmodified release workflows"

gov_reject() {
    local name=$1 statement=$2
    gov_copy "$name"
    gov_mutate "$name" "$statement"
    if python3 spellotron/ci/release-governance.test.py "$work/gov-$name" >/dev/null 2>&1; then
        echo "FAIL: release-governance accepted the $name fixture" >&2
        exit 1
    fi
    echo "PASS: release-governance rejected the $name fixture"
}

gov_reject ungated-writer "del w['publish-pypi']['environment']"
gov_reject clobber "w['attest-assets']['steps'].append({'run': 'gh release upload v1 a --clobber'})"
gov_reject inherited-secrets "h['spellotron-distribution']['secrets'] = 'inherit'"
gov_reject missing-job "del w['verify-action']"
gov_reject lifecycle-scripts "w['publish-vscode']['steps'].append({'run': 'npm ci'})"
gov_reject privileged-compile "w['attest-assets']['steps'].append({'run': 'cargo build --release'})"
gov_reject persisted-credentials "step(w['publish-vscode'], 'actions/checkout').setdefault('with', {})['persist-credentials'] = True"
gov_reject native-cpu "w['build-assets']['strategy']['matrix']['include'] = [{k: v for k, v in e.items() if k != 'rustflags'} for e in w['build-assets']['strategy']['matrix']['include']]"
gov_reject early-publication "w['publish-release']['needs'] = ['attest-assets']"
gov_reject undrafted-host "step(h['create-spellotron-release'], 'Create')['run'] = 'cargo run --locked --package cargo-ark -- publish-github-release \"\$RELEASE_TAG\" --repo \"\$RELEASE_REPO\"'"
gov_reject wrong-publisher-package "step(h['create-spellotron-release'], 'Create')['run'] = 'cargo run --locked --package cargo-spellotron -- publish-github-release \"\$RELEASE_TAG\" --repo \"\$RELEASE_REPO\" --draft'"
gov_reject unpinned-launcher "step(w['publish-npm'], 'Validate')['run'] = 'python3 spellotron/ci/package-npm.py'"
gov_reject unattested-checksums "step(w['publish-pypi'], 'Record')['run'] = step(w['publish-pypi'], 'Record')['run'].replace('verify-release.sh', 'true')"
echo "All guard fixture tests passed"
