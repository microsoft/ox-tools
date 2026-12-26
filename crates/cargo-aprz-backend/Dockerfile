# syntax=docker/dockerfile:1

FROM ubuntu:24.04

# Source analysis needs Git and Cargo metadata; certificate roots support every
# upstream HTTPS client. The artifact build happens outside this thin runtime image.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates git tini \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 aprz \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin aprz

COPY cargo-aprz-backend /usr/local/bin/cargo-aprz-backend
COPY cargo /usr/local/bin/cargo
RUN chmod 755 /usr/local/bin/cargo-aprz-backend /usr/local/bin/cargo

USER aprz
WORKDIR /home/aprz
ENV HOME=/home/aprz
ENV CARGO_HOME=/home/aprz/.cargo

EXPOSE 8080

ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/cargo-aprz-backend"]
