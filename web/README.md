# pierce-console

Pierce 控制台（Vite + React 18 + TypeScript），产物输出到 `web/dist`，由 `pierced` 托管。
主要配置都在界面里完成：网关/连接池/端口限制/心跳、隧道、客户端（一次性 token + client.toml）、证书、登录密码。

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
| `/` | 概览：顶部版本状态条（当前/最新版本、自动更新状态徽标）、首次使用三步引导、统计卡、近 120s 手写 SVG 折线趋势、隧道流量表；SSE `/api/events` 实时刷新 |
| `/clients` | 客户端列表（在线、remote_addr、连接池 空闲/总数、版本）；新建后弹窗给出一次性 token、可复制的 `client.toml` 与启动命令 |
| `/tunnels` | 隧道列表（四色模式徽标、在线点、流量、`stats.error` 红色 pill + tooltip、行内开关、编辑/删除）；新建/编辑为右侧抽屉：四张模式卡片（port/tcp/https/http）+ 动画链路预览（TunnelPreview，三节点 + 轨道跑包，切换模式重放）+ 就地校验 |
| `/certs` | 证书列表（域名、到期时间、剩余天数徽标，<15 天变黄）、粘贴或选文件上传 PEM、删除确认 |
| `/settings` | 设置：「域名分流入口」（开关即时生效 + 实时监听状态/绑定失败原因，ingress_http_listen / ingress_https_listen 走底部保存条）、「隧道接入」（gateway_listen / tunnel_listen）、连接池、访问限制、心跳 分组卡片，字段级校验 + 默认值说明，底部固定保存条；单独「修改密码」卡片 |

SSE 用 `fetch` 流式读取（EventSource 无法带 `Authorization` 头）；断线指数退避重连，8s 无数据看门狗主动断开重连，401 统一清会话回登录。

## 目录

```
src/lib/        api.ts（fetch 封装/401/SSE）、types.ts、errors.ts、format.ts、events.tsx（SSE Context）、useLoader.ts（统一加载/错误/轮询）、useOverlay.ts（弹层 ESC/滚动锁）、mock.ts
src/components/ Layout、Sidebar、Card(+StatCard)、LineChart、Modal(+ConfirmDialog)、Drawer、TunnelDrawer、Table、Toast、State(LoadingState/ErrorBanner/RefreshButton)、CodeBlock、Onboarding、StatusDot、Switch
src/pages/      Login、Overview、Clients、Tunnels、Certs、Settings
```

## dev mock

`npm run dev` 时若 `/api/health` 不可用，会自动启用 `src/lib/mock.ts` 的演示数据（顶栏下方有提示条）；
也可在浏览器控制台执行 `localStorage.setItem('pierce.mock','1')` 强制启用。生产构建中 `mockEnabled()` 恒返回 false，不会启用。
