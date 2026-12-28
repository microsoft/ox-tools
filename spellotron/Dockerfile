# Copyright (c) Microsoft Corporation.
# Licensed under the MIT License.
#
# A `spellotron` that needs nothing installed on the host.
#
# The image carries the static musl binary and a dictionary, which is all the tool needs at run
# time. Nothing is compiled here: the binary comes from the release archive for the tag being
# built, checksum and all, exactly as it would if a person downloaded it.
#
#   `docker build -f spellotron/Dockerfile --build-arg VERSION=0.1.0 -t spellotron:0.1.0 .`
#   `docker run --rm -v "$PWD:/work" spellotron:0.1.0 check`
#
# The working directory is `/work`, so mounting a repository there is the whole of the setup, and
# the configuration file and word lists in it are found the way they always are.

# The base image is pinned by digest, and Dependabot proposes updates to it.
FROM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f AS fetch

ARG VERSION
ARG TARGETARCH=amd64

RUN apk add --no-cache curl github-cli python3 tar

COPY --chmod=755 spellotron/ci/validate-archive.py /usr/local/bin/validate-archive
COPY --chmod=755 spellotron/ci/verify-release.sh /usr/local/bin/verify-release

RUN set -eu; \
    if ! printf '%s\n' "${VERSION}" | grep -Eq '^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?(\+[0-9A-Za-z]+([.-][0-9A-Za-z]+)*)?$'; then \
      echo "VERSION must be a complete semantic version without a leading v" >&2; exit 1; \
    fi; \
    case "${TARGETARCH}" in \
      amd64) target=x86_64-unknown-linux-musl ;; \
      arm64) target=aarch64-unknown-linux-musl ;; \
      *) echo "spellotron publishes no static Linux binary for ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    base="https://github.com/microsoft/ox-tools/releases/download/cargo-spellotron-v${VERSION}"; \
    mkdir /download; \
    cd /download; \
    curl -fsSL --max-time 120 --retry 3 --retry-max-time 300 \
      -O "${base}/spellotron-${target}.tar.gz"; \
    curl -fsSL --max-time 120 --retry 3 --retry-max-time 300 \
      -O "${base}/spellotron-${target}.tar.gz.sha256"; \
    curl -fsSL --max-time 120 --retry 3 --retry-max-time 300 \
      -O "${base}/spellotron-${target}.tar.gz.sigstore.json"; \
    sha256sum -c "spellotron-${target}.tar.gz.sha256"; \
    verify-release "spellotron-${target}.tar.gz" "${VERSION}" \
      "spellotron-${target}.tar.gz.sigstore.json"; \
    validate-archive "spellotron-${target}.tar.gz" --require spellotron; \
    tar xzf "spellotron-${target}.tar.gz"; \
    install -D -m 755 spellotron /out/spellotron

FROM alpine:3.22@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f

LABEL org.opencontainers.image.title="spellotron" \
      org.opencontainers.image.description="Spell checking for source code and prose." \
      org.opencontainers.image.source="https://github.com/microsoft/ox-tools" \
      org.opencontainers.image.licenses="MIT"

# The binary carries an en_US word list of its own, so this is not what makes the image work. It is
# what makes it answer well: the packaged list is the larger and more current of the two, and it is
# what a developer's own machine has. Two megabytes in an image that is built once a release is a
# price worth paying for that agreement. `hunspell-en` is a set of `.aff` and `.dic` files and
# nothing else, it unpacks into `/usr/share/hunspell`, which `spellotron` searches without being told
# to, and every English locale comes with it, so `--language en_GB` works too.
RUN apk add --no-cache hunspell-en

COPY --from=fetch /out/spellotron /usr/local/bin/spellotron
COPY spellotron/LICENSE /usr/share/licenses/spellotron/LICENSE
COPY crates/cargo-spellotron-lib/dictionaries/en_US/LICENSE.txt /usr/share/licenses/spellotron/dictionary-LICENSE.txt
COPY crates/cargo-spellotron-lib/corrections/LICENSE.txt /usr/share/licenses/spellotron/corrections-LICENSE.txt

RUN addgroup -S spellotron \
    && adduser -S -D -G spellotron -h /home/spellotron spellotron \
    && mkdir -p /work \
    && chown spellotron:spellotron /work

WORKDIR /work

USER spellotron

ENTRYPOINT ["spellotron"]
CMD ["check"]
