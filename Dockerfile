FROM rust:1.100-bookworm AS build
WORKDIR /src
RUN apt-get update && apt-get install -y --no-install-recommends cmake \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY tests/fixtures ./tests/fixtures
RUN cargo build --locked --release -p pansou-server

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && install -d -o 10001 -g 10001 -m 0700 /app/cache
WORKDIR /app
COPY --from=build /src/target/release/pansou-server /usr/local/bin/pansou-server
ENV CACHE_PATH=/app/cache
USER 10001:10001
EXPOSE 8888
ENTRYPOINT ["/usr/local/bin/pansou-server"]
