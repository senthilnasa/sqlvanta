# syntax=docker/dockerfile:1.7
#
# Targets:
#   cli  - sqlvanta-cli on debian-slim (default)
#   app  - desktop GUI for Linux hosts with X11 or Wayland
#
#   docker build --target cli -t sqlvanta-cli .
#   docker build --target app -t sqlvanta .

ARG RUST_VERSION=1
ARG DEBIAN=bookworm

FROM rust:${RUST_VERSION}-${DEBIAN} AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY vendor ./vendor
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p sqlvanta-cli -p sqlvanta \
 && mkdir -p /out \
 && cp target/release/sqlvanta-cli target/release/sqlvanta /out/

FROM debian:${DEBIAN}-slim AS runtime-base
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tini \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --uid 10001 sqlvanta \
 && mkdir -p /data /backups \
 && chown sqlvanta:sqlvanta /data /backups
ENV SQLVANTA_DATA_DIR=/data
VOLUME ["/data"]
USER sqlvanta
WORKDIR /home/sqlvanta

FROM runtime-base AS app
USER root
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      libgl1 libegl1 libx11-6 libx11-xcb1 libxcursor1 libxrandr2 libxi6 \
      libxkbcommon0 libxkbcommon-x11-0 libwayland-client0 libwayland-egl1 \
      fonts-dejavu-core fonts-noto-core procps \
 && rm -rf /var/lib/apt/lists/*
USER sqlvanta
COPY --from=build /out/sqlvanta /usr/local/bin/sqlvanta
COPY --from=build /out/sqlvanta-cli /usr/local/bin/sqlvanta-cli
HEALTHCHECK --interval=30s --timeout=5s --start-period=20s CMD pgrep -x sqlvanta >/dev/null || exit 1
ENTRYPOINT ["/usr/bin/tini", "--"]
CMD ["sqlvanta"]

FROM runtime-base AS cli
COPY --from=build /out/sqlvanta-cli /usr/local/bin/sqlvanta-cli
HEALTHCHECK --interval=60s --timeout=5s CMD sqlvanta-cli --version >/dev/null || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "sqlvanta-cli"]
CMD ["--help"]
