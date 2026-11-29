FROM rust:1-bookworm AS builder

WORKDIR /build
COPY rust/Cargo.toml rust/Cargo.lock ./
COPY rust/crates ./crates
RUN cargo build --workspace --release

FROM debian:bookworm-slim

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl gcc g++ python3 \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /build/target/release/newbie-api /usr/local/bin/newbie-api
COPY --from=builder /build/target/release/newbie-worker /usr/local/bin/newbie-worker
COPY --from=builder /build/target/release/newbie-grader /usr/local/bin/newbie-grader
COPY static ./static

# Problem data is NOT baked into the image. At runtime the backend reads from
# Supabase or protected local problem roots. Keep .env OUT of the image:
# secrets come from host env vars, never from files.

EXPOSE 8000
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD curl -fsS http://127.0.0.1:8000/api/health || exit 1
CMD ["newbie-api", "--host", "0.0.0.0", "--port", "8000"]
