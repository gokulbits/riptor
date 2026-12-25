# syntax=docker/dockerfile:1
# Headless Riptor (riptord + riptor-cli) with remote control and the web interface.
# python3 runs search plugins; openvpn and wireguard-tools run the app-only VPN when the
# container gets NET_ADMIN and /dev/net/tun. See README.md, "Docker".

FROM rust:1-slim-trixie AS build
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake make perl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
# The release profile's settings; CI turns them down for images it only tests.
ARG CARGO_PROFILE_RELEASE_LTO=true
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
ARG CARGO_PROFILE_RELEASE_OPT_LEVEL=3
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p riptor-daemon -p riptor-vpn-helper \
    && mkdir /out \
    && cp target/release/riptord target/release/riptor-cli target/release/riptor-vpn-helper /out/

FROM debian:trixie-slim
ARG DEBIAN_FRONTEND=noninteractive
# setpriv is split out of util-linux on newer Debian; either way it has to be there.
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata python3 \
        openvpn wireguard-tools iproute2 \
    && (apt-get install -y --no-install-recommends setpriv || true) \
    && command -v setpriv \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/ /usr/local/bin/
COPY --chmod=755 docker/entrypoint.sh /usr/local/bin/riptor-entrypoint

ENV HOME=/config \
    PUID=1000 \
    PGID=1000 \
    UMASK=022 \
    RIPTOR_SOCKET_DIR=/tmp/riptor \
    RIPTOR_DOWNLOAD_DIR=/downloads \
    RIPTOR_PEER_PORT=6881 \
    RIPTOR_WEBUI=on \
    RIPTOR_WEBUI_PORT=8080

VOLUME ["/config", "/downloads"]
EXPOSE 8080/tcp 6881/tcp 6881/udp
HEALTHCHECK --interval=30s --timeout=10s --start-period=60s --retries=3 \
    CMD riptor-cli stats > /dev/null || exit 1
ENTRYPOINT ["riptor-entrypoint"]
