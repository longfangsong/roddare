# Build the certificate Service, then ship a small runtime image with CA
# certificates.
FROM rust:1-bookworm AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p roddare-certs

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/roddare-certs /usr/local/bin/roddare-certs
COPY crates/roddare-certs/config.example.yaml /etc/roddare-certs/config.example.yaml
ENTRYPOINT ["roddare-certs"]
CMD ["--config", "/etc/roddare-certs/config.yaml"]
