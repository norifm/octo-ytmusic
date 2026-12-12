FROM rust:1-slim-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends git && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --release --locked

# noVNC, which shows the sign-in browser on the account page.
FROM debian:bookworm-slim AS novnc
ADD https://github.com/novnc/noVNC/archive/refs/tags/v1.7.0.tar.gz /novnc.tar.gz
RUN mkdir /novnc && tar -xzf /novnc.tar.gz -C /novnc --strip-components=1 noVNC-1.7.0/core noVNC-1.7.0/vendor noVNC-1.7.0/LICENSE.txt

FROM debian:bookworm-slim
# Firefox on its own screen (Xvnc) for signing in; it runs only while someone signs in.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates firefox-esr tigervnc-standalone-server matchbox-window-manager fonts-dejavu-core && rm -rf /var/lib/apt/lists/*
COPY --from=novnc /novnc /usr/share/novnc
COPY --from=build /src/target/release/octo-ytmusic /usr/local/bin/octo-ytmusic
# The numbers handed to octo-fiesta, and the covers' certificate authority, must outlive the
# container: keep /data on a volume.
ENV IDS_FILE=/data/ids.tsv
# resources.tidal.com over TLS, for covers while browsing (see the README).
ENV COVERS_PORT=443
# The account page, and the signed-in session apart from /data, which octo-fiesta mounts.
ENV ACCOUNT_PORT=8091
ENV ACCOUNT_FILE=/account/session.json
VOLUME /data /account
EXPOSE 8090 8091 443
# Healthy once the bundle octo-fiesta trusts is written.
HEALTHCHECK --interval=2s --timeout=2s --retries=30 CMD test -f /data/ca-bundle.crt
CMD ["octo-ytmusic"]
