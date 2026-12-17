# Build the gateway binary, then ship a small runtime image with CA certificates.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p roddare-gateway

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/roddare-gateway /usr/local/bin/roddare-gateway
COPY crates/roddare-gateway/config.example.yaml /etc/roddare-gateway/config.example.yaml
ENTRYPOINT ["roddare-gateway"]
CMD ["--config", "/etc/roddare-gateway/config.yaml"]
