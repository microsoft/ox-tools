# syntax=docker/dockerfile:1

FROM ubuntu:24.04 AS builder

# The builder installs the pinned toolchain so release artifacts and the runtime Cargo
# executable use the same compiler distribution.
ENV RUSTUP_HOME=/root/.rustup
ENV CARGO_HOME=/root/.cargo
ENV PATH=/root/.cargo/bin:$PATH

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates curl build-essential git \
    && rm -rf /var/lib/apt/lists/* \
    && curl --proto '=https' --tlsv1.2 --silent --show-error --fail https://sh.rustup.rs -o /root/rustup-init \
    && sh /root/rustup-init -y --profile minimal --default-toolchain 1.99.1 --no-modify-path \
    && rm /root/rustup-init

WORKDIR /src
COPY . .
RUN cargo build --release --locked -p cargo-aprz-backend

FROM ubuntu:24.04 AS runtime

# Source analysis needs Git and Cargo metadata; certificate roots support every
# upstream HTTPS client. No compiler or documentation is included at runtime.
RUN apt-get update \
    && apt-get install --yes --no-install-recommends ca-certificates git \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 aprz \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin aprz

COPY --from=builder /src/target/release/cargo-aprz-backend /usr/local/bin/cargo-aprz-backend
COPY --from=builder /root/.rustup/toolchains/1.99.1-x86_64-unknown-linux-gnu/bin/cargo /usr/local/bin/cargo

USER aprz
WORKDIR /home/aprz
ENV HOME=/home/aprz
ENV CARGO_HOME=/home/aprz/.cargo

EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/cargo-aprz-backend"]
