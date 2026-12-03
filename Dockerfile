# Builder matches the runtime's Debian release so the binary links against the same glibc
FROM rust:1-trixie AS builder
WORKDIR /src

# Build dependencies from the manifests first so they are cached in their own layer
COPY Cargo.toml Cargo.lock ./
RUN mkdir src \
    && echo 'fn main() {}' > src/main.rs \
    && touch src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
RUN touch src/main.rs src/lib.rs \
    && cargo build --release --locked

# distroless/cc ships glibc, libgcc and the CA bundle (rustls-platform-verifier uses the system store)
FROM gcr.io/distroless/cc-debian13:nonroot
COPY --from=builder /src/target/release/subgate /usr/local/bin/subgate

# The server reads config.yml from its cwd; mount the config dir (with profile files) at /app.
# Runs as nonroot (uid 65532): mounted files must be readable by it (or use --user "$(id -u):$(id -g)").
WORKDIR /app
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/subgate"]
