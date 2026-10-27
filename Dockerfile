FROM rust:1.93.1-bookworm@sha256:7c4ae649a84014c467d79319bbf17ce2632ae8b8be123ac2fb2ea5be46823f31 AS build
WORKDIR /build
RUN apt-get update && apt-get install -y --no-install-recommends cmake && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
RUN mkdir src && printf 'fn main() {}\n' > src/main.rs && cargo build --release --locked && rm -r src
COPY src ./src
RUN touch src/main.rs && cargo build --release --locked

FROM debian:bookworm-slim@sha256:7ff6ba31527b9e336162fa061746c366c4b2032f4d2cff2078bea43f78efe3f8
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=build /build/target/release/mcp-relay /usr/local/bin/mcp-relay
ENV MCP_RELAY_HOME=/data MCP_RELAY_VAULT_KEY_FILE=/run/secrets/vault-key
USER 1000:1000
EXPOSE 7811
HEALTHCHECK --interval=30s --timeout=10s --start-period=10s --retries=3 CMD ["mcp-relay", "status"]
ENTRYPOINT ["mcp-relay"]
CMD ["serve"]
