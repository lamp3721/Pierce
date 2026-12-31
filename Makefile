# Pierce — 构建 / 端到端验收 / 开发
#   make build   构建 Rust 数据面 + Go 控制面 + 前端产物
#   make e2e     起全栈跑端到端验收（退出码 0 = 全过）
#   make dev     起 pierced(:8080) + 前端 vite(:5173，代理 /api)
#   make clean   清掉 bin/ 与 tmp-e2e/

SHELL := /bin/bash
ROOT  := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))

.PHONY: build build-rust build-go build-web e2e dev clean

build: build-rust build-go build-web

build-rust:
	cd $(ROOT)/rust && cargo build --release

build-go:
	cd $(ROOT)/go && go build -o $(ROOT)/bin/pierced ./cmd/pierced

build-web:
	cd $(ROOT)/web && { test -d node_modules || npm ci; } && npm run build

e2e: build
	bash $(ROOT)/scripts/e2e.sh

dev: build-go build-rust build-web
	@echo "pierced: http://127.0.0.1:8080   vite: http://127.0.0.1:5173"
	@( cd $(ROOT)/go && ../bin/pierced --config pierced.toml & \
	   PID=$$!; cd $(ROOT)/web && npm run dev; kill $$PID 2>/dev/null )

clean:
	rm -rf $(ROOT)/bin $(ROOT)/tmp-e2e
