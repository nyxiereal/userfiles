# syntax=docker/dockerfile:1

FROM rust:1.100-alpine AS builder

WORKDIR /build

RUN apk add --no-cache musl-dev

COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY templates ./templates

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --locked --release && cp target/release/uets-server /build/uets-server

FROM alpine:3.24

RUN apk add --no-cache ca-certificates libgcc

WORKDIR /app
COPY --from=builder /build/uets-server ./uets-server

VOLUME /app/data

EXPOSE 5000

ENV DATA_DIR=/app/data
HEALTHCHECK --interval=30s --timeout=5s --start-period=30s \
    CMD wget -q -O /dev/null http://127.0.0.1:5000/health || exit 1

CMD ["./uets-server"]
