# pierce-console

Pierce 控制台（Vite + React 18 + TypeScript），产物输出到 `web/dist`，由 `pierced` 托管。

## 命令

```bash
npm install
npm run dev      # http://localhost:5173，/api 代理到 http://localhost:8080
npm run build    # tsc --noEmit + vite build → dist/index.html
npm run preview  # 预览生产构建（:4173，同样代理 /api → :8080）
```

## 页面

| 路由 | 说明 |
|---|---|
| `/login` | 登录，token 存 `localStorage`（`pierce.token`） |
| `/` | 概览：统计卡、近 120s 手写 SVG 折线趋势、隧道流量表；SSE `/api/events` 实时刷新 |
| `/clients` | 客户端列表（在线、remote_addr、连接池 空闲/总数、版本）、新建（一次性 token 可复制）、删除 |
| `/tunnels` | 隧道列表与新建/编辑（https/http/tcp/port 四模式：https 默认、port 端口直达需 `bind_port`/`bind_addr`）、多域名、path_prefix、本地目标、启用开关、`stats.error` 红色标记 |
| `/certs` | 证书列表（域名、有效期）、粘贴/选择文件上传 PEM、删除 |

SSE 用 `fetch` 流式读取（EventSource 无法带 `Authorization` 头）；断线指数退避重连，8s 无数据看门狗主动断开重连，401 统一清会话回登录。

## 目录

```
src/lib/       api.ts（fetch 封装/401/SSE）、types.ts、errors.ts、format.ts、events.tsx（SSE Context）、mock.ts
src/components/ Layout、Sidebar、Card(+StatCard)、LineChart、Modal(+ConfirmDialog)、Table、Toast、StatusDot、Switch
src/pages/     Login、Overview、Clients、Tunnels、Certs
```

## dev mock

`npm run dev` 时若 `/api/health` 不可用，会自动启用 `src/lib/mock.ts` 的演示数据（顶栏下方有提示条）；
也可在浏览器控制台执行 `localStorage.setItem('pierce.mock','1')` 强制启用。生产构建中 `mockEnabled()` 恒返回 false，不会启用。
