# Pierce — 本地质量门 / 构建 / 端到端验收 / 开发
#   make          等同于 make help（列出全部目标）
#   make check    统一质量门：Go(gofmt/build/vet/test) → Rust(fmt/clippy/test) → Web(tsc/build)
#   make fmt      自动格式化 Go 与 Rust（不碰 web）
#   make build    构建 Rust 数据面 + Go 控制面 + 前端产物
#   make e2e      起全栈跑端到端验收（scripts/e2e.sh，退出码 0 = 全过）
#   make bench    数据面基线测量（scripts/bench.sh）
#   make dev      起 pierced(:8080) + 前端 vite(:5173，代理 /api)
#   make clean    清掉 bin/ 与 tmp-e2e/

SHELL := /bin/bash
ROOT  := $(patsubst %/,%,$(dir $(abspath $(lastword $(MAKEFILE_LIST)))))

GO    ?= go
GOFMT ?= gofmt
CARGO ?= cargo
NPM   ?= npm
NPX   ?= npx

# Go/Rust 编译与测试的临时目录。本机 /tmp 为 noexec，默认放到用户缓存目录；
# 可用 make check GO_TMPDIR=/path 覆盖。
GO_TMPDIR ?= $(HOME)/.cache/go-tmp

.DEFAULT_GOAL := help
.NOTPARALLEL:

.PHONY: help check check-go check-rust check-web fmt fmt-go fmt-rust \
        build build-rust build-go build-web e2e bench dev clean

help:
	@printf '\033[1mPierce 本地目标\033[0m\n'
	@printf '  \033[36m%-16s\033[0m %s\n' \
	  'make check'      '统一质量门：Go → Rust → Web，串行、失败即停' \
	  'make fmt'        '自动格式化：gofmt -w . + cargo fmt（不碰 web）' \
	  'make build'      '构建 Rust 数据面 + Go 控制面 + 前端产物' \
	  'make build-rust' '只构建 Rust 数据面（cargo build --release）' \
	  'make build-go'   '只构建 Go 控制面（bin/pierced）' \
	  'make build-web'  '只构建前端（缺 node_modules 时先 npm ci）' \
	  'make e2e'        '全栈端到端验收（scripts/e2e.sh）' \
	  'make bench'      '数据面基线测量（scripts/bench.sh）' \
	  'make dev'        '开发模式：pierced(:8080) + vite(:5173)' \
	  'make clean'      '清掉 bin/ 与 tmp-e2e/' \
	  'make help'       '显示本列表（默认目标）'
	@printf '\n  Go 临时目录：%s（make check GO_TMPDIR=... 可改）\n' '$(GO_TMPDIR)'

# ---------------------------------------------------------------------------
# 统一质量门
# ---------------------------------------------------------------------------
check:
	@start=$$(date +%s); \
	printf '\n\033[1m== make check：统一质量门（Go → Rust → Web，串行，失败即停）\033[0m\n'; \
	$(MAKE) --no-print-directory check-go || exit 1; \
	$(MAKE) --no-print-directory check-rust || exit 1; \
	$(MAKE) --no-print-directory check-web || exit 1; \
	printf '\n\033[32m== make check 全部通过\033[0m  总耗时 %ss\n' "$$(( $$(date +%s) - start ))"

check-go:
	@command -v $(GO) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 go 命令。Go 控制面需要 Go 工具链（含 gofmt），请安装后加入 PATH。\n'; exit 1; }
	@command -v $(GOFMT) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 gofmt 命令。请安装 Go 工具链后加入 PATH。\n'; exit 1; }
	@mkdir -p '$(GO_TMPDIR)'
	@t=$$(date +%s); \
	printf '\n\033[1m[1/3] Go 控制面：gofmt / build / vet / test\033[0m\n'; \
	cd '$(ROOT)/go' || exit 1; \
	out=$$($(GOFMT) -l .); \
	if [ -n "$$out" ]; then \
	  printf '以下文件未 gofmt（跑 make fmt 自动修复）：\n%s\n' "$$out"; exit 1; \
	fi; \
	echo '  gofmt ok'; \
	TMPDIR='$(GO_TMPDIR)' $(GO) build ./... || exit 1; echo '  go build ok'; \
	TMPDIR='$(GO_TMPDIR)' $(GO) vet ./... || exit 1; echo '  go vet ok'; \
	TMPDIR='$(GO_TMPDIR)' $(GO) test ./... || exit 1; echo '  go test ok'; \
	printf '  Go 阶段耗时 %ss\n' "$$(( $$(date +%s) - t ))"

check-rust:
	@command -v $(CARGO) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 cargo 命令。Rust 数据面需要 Rust 工具链（含 rustfmt、clippy），请安装后加入 PATH。\n'; exit 1; }
	@mkdir -p '$(GO_TMPDIR)'
	@t=$$(date +%s); \
	printf '\n\033[1m[2/3] Rust 数据面：fmt --check / clippy -D warnings / test\033[0m\n'; \
	cd '$(ROOT)/rust' || exit 1; \
	TMPDIR='$(GO_TMPDIR)' $(CARGO) fmt --all -- --check || { \
	  printf 'rustfmt 检查失败（跑 make fmt 自动修复）\n'; exit 1; }; \
	echo '  cargo fmt --check ok'; \
	TMPDIR='$(GO_TMPDIR)' $(CARGO) clippy --all-targets -- -D warnings || exit 1; echo '  cargo clippy ok'; \
	TMPDIR='$(GO_TMPDIR)' $(CARGO) test || exit 1; echo '  cargo test ok'; \
	printf '  Rust 阶段耗时 %ss\n' "$$(( $$(date +%s) - t ))"

check-web:
	@command -v $(NPM) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 npm 命令。Web 控制台需要 Node.js（含 npm/npx），请安装后加入 PATH。\n'; exit 1; }
	@t=$$(date +%s); \
	printf '\n\033[1m[3/3] Web 控制台：tsc --noEmit / vite build\033[0m\n'; \
	cd '$(ROOT)/web' || exit 1; \
	if [ -d node_modules ]; then \
	  echo '  node_modules 已存在，跳过 npm ci'; \
	else \
	  echo '  node_modules 不存在，先 npm ci'; $(NPM) ci || exit 1; \
	fi; \
	$(NPX) tsc --noEmit || exit 1; echo '  tsc --noEmit ok'; \
	$(NPM) run build || exit 1; echo '  vite build ok'; \
	printf '  Web 阶段耗时 %ss\n' "$$(( $$(date +%s) - t ))"

# ---------------------------------------------------------------------------
# 格式化
# ---------------------------------------------------------------------------
fmt: fmt-go fmt-rust
	@echo '格式化完成（web 不在 make fmt 范围内）'

fmt-go:
	@command -v $(GOFMT) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 gofmt 命令。请安装 Go 工具链后加入 PATH。\n'; exit 1; }
	@cd '$(ROOT)/go' && $(GOFMT) -w . && echo '  gofmt -w go/ 完成'

fmt-rust:
	@command -v $(CARGO) >/dev/null 2>&1 || { \
	  printf '\033[31m错误\033[0m：找不到 cargo 命令。请安装 Rust 工具链后加入 PATH。\n'; exit 1; }
	@cd '$(ROOT)/rust' && $(CARGO) fmt --all && echo '  cargo fmt rust/ 完成'

# ---------------------------------------------------------------------------
# 构建 / 验收 / 开发
# ---------------------------------------------------------------------------
build: build-rust build-go build-web

build-rust:
	cd '$(ROOT)/rust' && $(CARGO) build --release

build-go:
	cd '$(ROOT)/go' && $(GO) build -o '$(ROOT)/bin/pierced' ./cmd/pierced

build-web:
	cd '$(ROOT)/web' && { test -d node_modules || $(NPM) ci; } && $(NPM) run build

e2e: build
	bash '$(ROOT)/scripts/e2e.sh'

bench:
	bash '$(ROOT)/scripts/bench.sh'

dev: build-go build-rust build-web
	@echo "pierced: http://127.0.0.1:8080   vite: http://127.0.0.1:5173"
	@( cd '$(ROOT)/go' && ../bin/pierced --config '$(ROOT)/go/pierced.toml' & \
	   PID=$$!; cd '$(ROOT)/web' && $(NPM) run dev; kill $$PID 2>/dev/null )

clean:
	rm -rf '$(ROOT)/bin' '$(ROOT)/tmp-e2e'
