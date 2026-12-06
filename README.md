# bark-worker

自用 Bark 推送服务端，Rust stable + WebAssembly on Cloudflare Workers。

只需配置一个 Secret：`DEVICE_KEY`，逗号分隔多个设备密钥。支持 iPhone / Apple Watch、批量推送和 Bark 客户端扩展参数。

## 部署

1. Workers & Pages → Create → Workers → Connect to Git，选中本仓库。
2. Build command：`bun run build`；Deploy command：`bunx wrangler deploy`；Root directory：`/`。
3. Settings → Variables and Secrets：添加 Secret `DEVICE_KEY`，例如 `phone-key,watch-key`。
4. 首次部署自动创建 KV 并绑定为 `bark`。自定义域名在 Dashboard 中设置。
5. 在 Bark App 中添加服务器地址 `https://<worker>.workers.dev/<DEVICE_KEY>`，App 会自动注册设备。

构建脚本自动准备 Rust stable 和 `worker-build`，重复构建复用产物。

设备记录存储为 JSON，包含 token、设备类型和更新时间。**从旧版升级后需在 App 中重新注册设备。**

## API

响应为 `{"code":200,"message":"success","timestamp":1792347102}`，需要返回数据时增加 `data`。失败使用相应 HTTP 状态码；非 GET / POST 请求返回 `405`。

### 探测与注册

- `GET /ping`：返回 `pong`。
- `GET /<KEY>/ping`：校验白名单后返回 `pong`，供 App 检查服务器。
- `GET|POST /register`、`GET|POST /<KEY>/register`：注册或更新设备。

注册参数可通过 Query 或 JSON 提供：

| 参数 | 说明 |
| --- | --- |
| `device_key` | 白名单中的密钥，路径里的密钥优先 |
| `device_token` | 必填，非空、偶数长度的十六进制串，最多 160 字符 |
| `device_type` | `ios`（默认）或 `watchos`，决定 APNs topic |

当前 Bark App 使用的 `key` / `devicetoken` 注册字段同样支持。注册响应的 `data` 包含 `key`、`device_key`、`device_token`、`device_type`。

```bash
curl 'https://<worker>.workers.dev/<WATCH_KEY>/register?devicetoken=<TOKEN>&device_type=watchos'
```

不同设备使用不同密钥。设备记录保存于 KV 的 `token:{device_key}`；重新注册会更新该设备记录，未注册设备推送返回 `400`。

### 推送

以下路径支持 GET / POST；POST 请求体使用 JSON：

| 路径 | 用途 |
| --- | --- |
| `/push` | 参数中指定 `device_key` 或 `device_keys` |
| `/<KEY>` | 从 Query / JSON 读取内容 |
| `/<KEY>/<body>` | 正文 |
| `/<KEY>/<title>/<body>` | 标题和正文 |
| `/<KEY>/<title>/<subtitle>/<body>` | 标题、副标题和正文 |

参数优先级：Query → 路径内容 → JSON；路径 `device_key` 最后覆盖。同名字段采用最高优先级的值，路径中的 `+` 保持为加号，空格应编码为 `%20`。

`device_keys` 接受数组或逗号分隔字符串，优先于单个 `device_key`。整批密钥均通过白名单校验后才开始发送，最多 4 个并发，结果按输入顺序返回；任一设备失败不影响其他设备。显式批量请求始终返回 `data` 数组，空列表返回 `400`。

```bash
curl 'https://<worker>.workers.dev/<KEY>/hello'
curl -X POST 'https://<worker>.workers.dev/push' \
  -H 'content-type: application/json' \
  -d '{"device_keys":["phone-key","watch-key"],"title":"告警","body":"磁盘满了","group":"ops"}'
```

### 通知参数

- `title`、`subtitle`、`body`：文本内容。全为空时使用 `Empty Message`，确保仅含密文或 Markdown 的推送能触发通知扩展。
- `sound`：默认 `1107`，自动补齐 `.caf` 后缀。
- `badge`：非负整数，默认 `1`；JSON 使用数字，Query 使用整数字符串。
- `level`：`active`（默认）、`timeSensitive`、`critical`、`passive`。`passive` 使用 APNs 优先级 `5`，其他使用 `10`。
- `group`：同时用于通知分组的 `aps.thread-id`。
- `soundUrl`、`markdown`、`icon`、`image`、`url`、`copy`、`call`、`volume`、`isArchive`、`ttl`、`ciphertext`、`iv` 等扩展字段在 JSON 顶层透传，由 Bark 客户端处理。

`soundUrl` 可使用 HTTP / HTTPS 的 CAF 铃声链接，由客户端下载和缓存；下载失败时回退到 `sound`。具体参数见 [Bark 官方文档](https://github.com/Finb/Bark/blob/master/docs/params.md)。

JSON 请求体最多 64 KiB，APNs 载荷最多 4096 字节，超出返回 `413`。客户端传入的 `aps` 不会覆盖服务端生成的通知结构。

## 本地开发与验证

Node.js 26 LTS（见 `.node-version`），Rust 使用 `rust-toolchain.toml` 中的 stable。

```bash
bun install --frozen-lockfile
bun run dev
bun run test
bun run lint
bun run deploy
```

测试在 Miniflare 中运行，覆盖注册、鉴权、路由、输入限制、混合设备批量推送及 ES256 签名。APNs 使用本地模拟服务，实际投递需用真实设备验证。

## License

MIT
