# Build the runtime as its own binary. The context is `runtime/`, not the repo
# root: the workspace and lockfile are independent from the gateway's.
FROM rust:1.101-bookworm@sha256:2c873f08f668851095c2df73442a1a3097ba696d5a3ad46b05b52b69cf6b2e19 AS builder

WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY migrations ./migrations
COPY src ./src

RUN cargo build --release --locked --bin api-runtime

FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f

COPY --from=builder /app/target/release/api-runtime /usr/local/bin/api-runtime

USER nonroot:nonroot
EXPOSE 8081 8082

# The bare default is loopback for `cargo run`; a container must accept traffic
# on its pod interface or probes and service traffic never arrive.
ENV RUNTIME_BIND=0.0.0.0:8081

ENTRYPOINT ["/usr/local/bin/api-runtime"]
