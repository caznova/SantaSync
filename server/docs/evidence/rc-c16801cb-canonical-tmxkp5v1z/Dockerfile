FROM rust:1.90-bookworm@sha256:3914072ca0c3b8aad871db9169a651ccfce30cf58303e5d6f2db16d1d8a7e58f AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
RUN cargo build --jobs 6 --locked --release -p ssync-server

FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e
RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 ssync && useradd --uid 10001 --gid ssync --no-create-home ssync \
    && mkdir /data && chown ssync:ssync /data
COPY --from=build /src/target/release/ssync-server /usr/local/bin/ssync-server
USER 10001:10001
ENV SSYNC_DATA_DIR=/data SSYNC_LISTEN=0.0.0.0:8787
EXPOSE 8787
HEALTHCHECK --interval=30s --timeout=5s --start-period=30m --retries=3 CMD curl --fail --silent http://127.0.0.1:8787/v1/health > /dev/null || exit 1
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/ssync-server"]
