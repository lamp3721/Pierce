package config

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// EnsureFile writes a commented default config to path when it does not exist
// yet. It never overwrites an existing file (including an empty one), and is a
// no-op for an empty path.
func EnsureFile(path string) (created bool, err error) {
	if path == "" {
		return false, nil
	}
	if _, err := os.Stat(path); err == nil {
		// Existing file (or directory) is left untouched.
		return false, nil
	} else if !os.IsNotExist(err) {
		return false, fmt.Errorf("stat config %s: %w", path, err)
	}

	// Content reflects Default() with PIERCE_* overrides applied, so the file
	// is exactly what Load would resolve from this environment.
	cfg := Default()
	if err := applyEnv(cfg); err != nil {
		return false, fmt.Errorf("resolve default config: %w", err)
	}
	cfg.TunnelListen = NormalizeEntryList(cfg.TunnelListen)
	cfg.PublicListen = NormalizeEntryList(cfg.PublicListen)
	cfg.UpdateURL = strings.TrimSpace(cfg.UpdateURL)
	if err := cfg.Validate(); err != nil {
		return false, fmt.Errorf("default config is invalid: %w", err)
	}

	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return false, fmt.Errorf("create config dir: %w", err)
	}
	data := renderDefaultConfig(cfg)
	if err := os.WriteFile(path, []byte(data), 0o600); err != nil {
		return false, fmt.Errorf("write config %s: %w", path, err)
	}
	return true, nil
}

func renderDefaultConfig(c *Config) string {
	str := tomlQuote
	bool := func(v bool) string {
		if v {
			return "true"
		}
		return "false"
	}
	intv := func(v int) string { return strconv.Itoa(v) }
	list := func(v []string) string {
		parts := make([]string, len(v))
		for i, s := range v {
			parts[i] = tomlQuote(s)
		}
		return "[" + strings.Join(parts, ", ") + "]"
	}

	var b []byte
	b = append(b, "# pierced configuration.\n"...)
	b = append(b, "# 首次启动自动生成；已存在的文件永远不会被覆盖。\n"...)
	b = append(b, "# 所有项都可用对应的 PIERCE_* 环境变量覆盖（更新项见 [update] 表注释）。\n\n"...)

	lines := []struct {
		key, value, comment string
	}{
		{"listen", str(c.Listen), "控制台 + REST API（管理面，独立安全域）"},
		{"data_dir", str(c.DataDir), "SQLite、证书、JWT 密钥、控制口 socket 的目录；相对路径按本配置文件所在目录解析（默认 ./data，留在解压目录内）"},
		{"rust_bin", str(c.RustBin), "数据面 pierce-server 路径；相对路径按 pierced 所在目录解析（默认 ./pierce-server，发布包与 pierced 同目录）"},
		{"tunnel_listen", list(c.TunnelListen), "客户端接入口：只接受 pierce 客户端（明文帧，或 TLS + ALPN pierce/1），不接受任何浏览器流量；默认只开 5000"},
		{"public_listen", list(c.PublicListen), "公网接入口：同一端口 http/https 都接（按首字节判定），按 Host/SNI 路由到隧道；不需要公网访问就留空 []"},
		{"allow_plain_token", bool(c.AllowPlainToken), "是否继续接受 v1 明文 token HELLO（旧客户端兼容，默认 true）；关闭后旧客户端（auth=token）将无法上线"},
		{"admin_user", str(c.AdminUser), "首次启动写入 SQLite 的管理员用户名，之后改密码走控制台"},
		{"admin_password", str(c.AdminPassword), "首次启动以 bcrypt 写入 SQLite，之后改密码走 POST /api/auth/password"},
		{"pool_target", intv(c.PoolTarget), "每个客户端预建 work 连接目标数"},
		{"pool_low", intv(c.PoolLow), "空闲池低水位，低于此值触发 NEED_WORK 补池"},
		{"pool_max", intv(c.PoolMax), "空闲池上限（idle+inflight 均不可超）"},
		{"http_idle_per_tunnel", intv(c.HTTPIdlePerTunnel), "mode=http 每隧道已附着连接复用上限"},
		{"heartbeat_sec", intv(c.HeartbeatSec), "控制连接心跳间隔（秒）"},
		{"web_dir", str(c.WebDir), "控制台静态产物目录（SPA 回退 index.html）；相对路径按本配置文件所在目录解析（默认 ./web）"},
		{"port_range", str(c.PortRange), "可选：port 模式 bind_port 允许范围，留空 = 不限（如 10000-20000）；tunnel/public 入口与控制台端口始终保留"},
	}

	for i, l := range lines {
		if i > 0 {
			b = append(b, '\n')
		}
		b = append(b, l.key...)
		b = append(b, " = "...)
		b = append(b, l.value...)
		b = append(b, "   # "...)
		b = append(b, l.comment...)
		b = append(b, '\n')
	}

	// Update policy lives in its own [update] table (the flat update_* keys are
	// still accepted for backward compatibility).
	b = append(b, "\n\n# 更新配置（一份专门的块；旧的平铺 update_* 键仍向后兼容，同一项两处都写时本表优先）\n"...)
	b = append(b, "[update]\n"...)
	updateLines := []struct {
		key, value, comment string
	}{
		{"url", str(c.UpdateURL), "版本清单 URL；留空 = 关闭自动更新，非空必须是 https"},
		{"dir", str(c.UpdateDir), "自托管更新包目录：放进 pierce-server-<版本>-<target>.tar.gz 可离线自更新服务端，放进 pierce-client-<版本>-<target>.tar.gz 则客户端直接从本服务下载；相对路径按本配置文件所在目录解析（默认 ./update，留空则关闭自托管）"},
		{"base_url", str(c.UpdateBaseURL), "本服务对外基础 URL（如 https://pierce.example.com），用于拼自托管下载地址；留空则按请求的 scheme+Host 自动推导"},
		{"interval_sec", intv(c.UpdateIntervalSec), "自动更新检查周期（秒），范围 60-86400"},
		{"timeout_sec", intv(c.UpdateTimeoutSec), "清单拉取/校验/健康检查的总超时（秒），范围 1-3600；下载单次尝试的兜底上限为其 ×6"},
		{"stall_timeout_sec", intv(c.UpdateStallTimeoutSec), "下载静默（无字节）超时（秒），范围 1-600：连续这么久没读到任何字节才取消本次尝试，有进展就重置"},
		{"keep_backups", intv(c.UpdateKeepBackups), "保留上一版 .bak 的个数，范围 0-10，默认 1 以便回滚"},
		{"insecure", bool(c.UpdateCheckInsecure), "true 时跳过清单/下载的 TLS 校验（仅自签内网测试用）"},
	}
	for i, l := range updateLines {
		if i > 0 {
			b = append(b, '\n')
		}
		b = append(b, l.key...)
		b = append(b, " = "...)
		b = append(b, l.value...)
		b = append(b, "   # "...)
		b = append(b, l.comment...)
		b = append(b, '\n')
	}
	return string(b)
}

// tomlQuote renders a TOML basic string with the escapes TOML supports.
func tomlQuote(s string) string {
	var b strings.Builder
	b.WriteByte('"')
	for _, r := range s {
		switch r {
		case '\\':
			b.WriteString(`\\`)
		case '"':
			b.WriteString(`\"`)
		case '\n':
			b.WriteString(`\n`)
		case '\r':
			b.WriteString(`\r`)
		case '\t':
			b.WriteString(`\t`)
		default:
			b.WriteRune(r)
		}
	}
	b.WriteByte('"')
	return b.String()
}
