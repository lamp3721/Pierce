# syntax=docker/dockerfile:1
# Pierce 镜像：控制台静态产物 + Go 控制面 + Rust 数据面，一个镜像三件套

# ---------- 1. 前端产物 ----------
FROM node:22-bookworm-slim AS web
WORKDIR /src/web
COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY web/ ./
RUN npm run build

# ---------- 2. Rust 数据面 ----------
FROM rust:1.85-bookworm AS rust
WORKDIR /src/rust
COPY rust/ ./
RUN cargo build --release --locked

# ---------- 3. Go 控制面 ----------
FROM golang:1.26-bookworm AS go
WORKDIR /src/go
COPY go/go.mod go/go.sum ./
RUN go mod download
COPY go/ ./
RUN CGO_ENABLED=0 go build -trimpath -ldflags "-s -w" -o /out/pierced ./cmd/pierced

# ---------- 4. 运行镜像 ----------
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates tzdata \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=go   /out/pierced                          /usr/local/bin/pierced
COPY --from=rust /src/rust/target/release/pierce-core  /usr/local/bin/pierce-core
COPY --from=web  /src/web/dist                         /app/web
COPY deploy/pierced.docker.toml                        /etc/pierce/pierced.toml

# 数据目录：SQLite、证书、JWT 密钥、控制口 socket
ENV PIERCE_DATA_DIR=/data
VOLUME ["/data"]

# 8080 控制台/API · 8443 公开网关（SNI/Host）· 7000 客户端接入
EXPOSE 8080 8443 7000

ENTRYPOINT ["/usr/local/bin/pierced"]
CMD ["--config", "/etc/pierce/pierced.toml"]
