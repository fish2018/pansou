# PanSou · Rust 网盘搜索 API

聚合 Telegram 频道和站点插件，按网盘去重或保留原帖上下文。支持异步补齐、媒体标签、按需验链、磁力活跃度和上游账号管理。此分支提供 HTTP 后端。

[快速开始](#快速开始) · [API 文档](#api-文档) · [搜索](#搜索) · [验链](#验链) · [账号管理](#账号管理) · [系统开发设计文档](docs/系统开发设计文档.md) · [插件开发指南](docs/插件开发指南.md)

## 快速开始

在 `rust` 分支根目录任选一种方式启动。默认端口 8888。

### Docker Compose

```sh
docker compose up -d --build
docker compose logs -f pansou
```

Compose 构建本地源码，挂载命名卷到 `/app/cache`。默认频道和插件见 [docker-compose.yml](docker-compose.yml)。调整已有环境变量后运行 `docker compose up -d`。新增变量需在服务的 environment 显式传入。容器内 127.0.0.1 指向容器自身。

### 源码或二进制

安装 Rust 1.100、C/C++ 工具链、CMake 和系统 CA 证书。在 Actions 的 Rust binaries 任务中也可下载对应架构的归档，解压后直接运行其中的 pansou-server。

```sh
cargo build --locked --release -p pansou-server
CHANNELS=tgsearchers7,xkykMoviePan ENABLED_PLUGINS=duoduo,kkv ./target/release/pansou-server
```

另开终端验证服务：

```sh
curl -sS http://127.0.0.1:8888/api/health
curl -sS http://127.0.0.1:8888/api/search -H 'Content-Type: application/json' -d '{"kw":"仙逆"}'
```

| 环境变量 | 二进制默认值及用途 |
|---|---|
| PORT / CHANNELS / ENABLED_PLUGINS | 8888 / tgsearchers7 / 空。列表用逗号分隔 |
| ASYNC_PLUGIN_ENABLED | true，控制插件搜索 |
| PROXY / NO_PROXY | 出站代理和例外，本机进程例如 `socks5://127.0.0.1:7897` |
| CACHE_ENABLED / CACHE_PATH / CACHE_TTL | true / cache / 60 分钟，目录须可写 |
| AUTH_ENABLED / AUTH_USERS | false / 空。启用时配置 `用户名:密码,用户名:密码` |
| AUTH_TOKEN_EXPIRY / AUTH_JWT_SECRET | 24 小时 / 随机密钥。跨重启或实例验证需固定密钥 |
| PANSOU_PLUGIN_ADMINS | 逗号分隔的插件管理员名单，均须存在于 AUTH_USERS |

并发、超时、缓存、资源预算、规则热加载与构建见[系统开发设计文档](docs/系统开发设计文档.md)。

## API 文档

路径相对服务根地址。POST 使用 `Content-Type: application/json`。下表「用户」表示开启认证时要求 `Authorization: Bearer <token>`。管理员还须在插件管理员名单中。默认请求体上限 1 MiB，管理接口另有限制。跨域预检 OPTIONS 返回 204，支持 GET、POST、Authorization。示例数据为占位值。

| 方法 | 路径 | 权限 | HTTP 成功响应顶层 |
|---|---|---|---|
| GET | `/api/health` | 公开 | 健康对象 |
| POST | `/api/auth/login` | 公开 | token、expires_at、username |
| POST | `/api/auth/verify` | 用户 | valid、username 或 message |
| POST | `/api/auth/logout` | 公开 | message |
| GET、POST | `/api/search` | 用户 | code、message、data |
| POST | `/api/check/status` | 用户 | results，查询已有状态 |
| POST | `/api/check/links` | 用户 | results，按需主动检测 |
| GET | `/api/accounts` | 管理员，按配置注册 | 状态数组 |
| POST | `/api/accounts/{plugin}` | 同上 | 状态对象或搜索数据 |
| GET、POST | `/{plugin}/{param}` | 管理员，按配置注册 | GET 可能 302，JSON 有 success、data 和可选 message |

### 服务发现

`GET /api/health` 返回 HTTP 200。前端按以下字段渲染配置和能力入口。

| 字段 | 类型 | 含义 |
|---|---|---|
| status / auth_enabled / plugins_enabled | string / boolean / boolean | 进程状态 ok、令牌认证开关、插件开关 |
| channels / channels_count | string[] / number | 默认 TG 频道及数量 |
| plugins / plugin_count | string[] / number | 插件开启时返回，含已注册账号插件。上游登录状态单独查询 |
| management_plugins / account_session_plugins | string[] | 分别支持插件专用管理、通用会话管理的 ID，空数组时隐藏对应入口 |
| magnet_activity_version / magnet_activity_mode | number / string，可选 | 支持时为 1 和 public。缺失时跳过磁力检测 |
| tg / resources / liveness | object | TG 可达性、资源及缓存指标、存活信息。按可扩展诊断对象处理 |

诊断字段可按需展开。tg 有 reachable、reason、fail_streak、required_failures 和可空的 checked_seconds_ago。resources 中的 budget、cache、check_disk 描述容量和分片状态，view_cache_hits 表示编码缓存命中数，outbound_active 和 active_batches 表示在途请求和批次。liveness 以 plugin_total、channel_total 和 plugin_status、channel_status 汇总，异常列表 failing_plugins、zero_yield_plugins、degraded_plugins、failing_channels、zero_yield_channels 可能省略。

### 登录与退出

```sh
curl -sS http://127.0.0.1:8888/api/auth/login -H 'Content-Type: application/json' -d '{"username":"demo","password":"example"}'
curl -sS -X POST http://127.0.0.1:8888/api/auth/verify -H "Authorization: Bearer $TOKEN"
curl -sS -X POST http://127.0.0.1:8888/api/auth/logout
```

- 登录必填非空字符串 username、password。成功返回 `{"token":"<JWT>","expires_at":1800000000,"username":"demo"}`，expires_at 为 Unix **秒**。参数错误 400，凭据错误 401，认证关闭 403，启用认证但没有可用用户时为 500。失败体为 `{"error":"…"}`。
- 验证无需请求体。成功返回 `{"valid":true,"username":"demo"}`。关闭认证时返回 `{"valid":true,"message":"认证功能未启用"}`。用 health 判断是否需要登录。
- 退出无需请求体，返回 `{"message":"退出成功"}`。客户端清除令牌，已签发 JWT 在到期前仍可能通过验证。上游会话另行管理。

## 搜索

`GET /api/search` 与 `POST /api/search` 共用处理逻辑。GET 列表用逗号分隔，对象序列化为 JSON 后 URL 编码，同名参数取第一次。POST 直接传数组和对象。

```sh
curl -sSG http://127.0.0.1:8888/api/search --data-urlencode 'kw=凡人修仙传' --data-urlencode 'cloud_types=quark,baidu' --data-urlencode 'filter={"exclude":["预告"]}' --data 'tags=true'
curl -sS http://127.0.0.1:8888/api/search -H 'Content-Type: application/json' -d '{"kw":"凡人修仙传","src":"all","res":"all","tags":true,"validity":"all"}'
```

| 参数 | POST 类型 | 默认值与行为 |
|---|---|---|
| kw | string，必填 | 去掉首尾空白后须有内容 |
| src | string | `all` 同时搜索，`tg` 只查频道，`plugin` 只查插件 |
| res | string | `merged_by_type` 按盘合并，别名 `merge`。`results` 返回记录，`all` 同时返回两种视图 |
| channels | string[] | 空时用默认频道，最多 512 项，使用频道名 |
| plugins | string[] | 空时使用全部可用插件，指定时与已启用插件取交集，忽略大小写 |
| cloud_types | string[] | 空时全部。只限制 merged_by_type，原始记录仍可能含其他盘型 |
| filter | object | include、exclude 均为 string[]。忽略大小写的子串匹配。包含项任一命中即可，排除项任一命中即剔除。合并视图匹配 note，记录视图匹配标题和非空作品名 |
| refresh | boolean | false。true 请求重新采集，追更用 false |
| tags | boolean | false。true 请求链接级标签，GET 使用小写 true 或 false。多标签筛选在客户端执行 |
| validity | string | 省略时跳过状态组合。`all` 附带全部状态，`valid_or_unknown` 排除 invalid，`valid` 仅保留 valid。空串、null 或其他值报 400 |
| ext | object | 默认空对象。插件扩展参数，参与插件缓存键。ikantv、nyaa、thepiratebay 可传字符串 title_en |
| conc | integer | 兼容字段，当前并发由服务端调度，可省略 |

### 响应示例与字段

```json
{
  "code": 0, "message": "success",
  "data": {
    "total": 1, "snapshot_revision": 1, "pending_sources": 0,
    "sources": {"tg":{"generation":1,"revision":1,"state":"cached","pending":0}},
    "tags_version": 1,
    "merged_by_type": {
      "quark": [{"url":"https://pan.quark.cn/s/demo","password":"","note":"凡人修仙传 4K","source":"tg:demo","tags":["4K"],"validity":{"status":"unknown"}}]
    },
    "results": [{
      "message_id":"123","unique_id":"demo-123","channel":"demo","title":"凡人修仙传 4K","content":"凡人修仙传 4K",
      "links":[{"type":"quark","url":"https://pan.quark.cn/s/demo","password":"","tags":["4K"],"validity":{"status":"unknown"}}]
    }]
  }
}
```

- `total` 为过滤后的数量。合并模式统计链接，`results` 和 `all` 统计记录。空列表或映射可能整个省略，客户端用 `data.results ?? []` 和 `data.merged_by_type ?? {}`。
- `merged_by_type` 按盘型映射到链接数组。链接必有字符串 url、password、note、source。来源为 `tg:频道`、`plugin:插件` 或 `unknown`。可选日期字符串 datetime、字符串数组 images 和 tags、对象 validity 和磁力 activity。
- `results[]` 有字符串 message_id、unique_id、channel、title、content，可选 datetime、images 和来源原始 tags。`links[]` 必有字符串 type、url、password，可选 datetime、work_title、tags 和 validity。一帖多作品优先展示链接自己的 work_title。
- `sources` 按 tg、plugin 或独立来源映射进度。generation 为批次号，revision 为修订号，pending 为待完成数。state 常见值有 running、cached、succeeded、partial、timed_out、failed、overloaded、unreachable。snapshot_revision 和 pending_sources 分别是 revision 和 pending 之和。
- 可并发发起 tg 和 all，先展示快照，避免迟到的 tg 覆盖完整结果。仍有任务时可间隔约 2 秒按原参数追更，限制次数，切换关键词时取消旧请求。按快照替换结果，避免重复累加。

### 盘型与媒体标签

内置主动验链盘型为 baidu、quark、aliyun、uc、tianyi、xunlei、115、mobile、123、guangya。搜索还可出现 pikpak、magnet、ed2k、others、unknown 等。保留未知键以兼容新增来源。

`tags_version: 1` 表明本批有经过标签处理的链接。链接 tags 缺省时按空数组处理，旧缓存可能缺少版本。标签来自分享文本，无法验证实际文件规格。建议同组任选、跨组取交集，例如 (4K 或 1080p) 且 DV。v1 短名如下。

| 类别 | 标签 |
|---|---|
| 分辨率 | 8K、4K、1080p、1080i、720p |
| 来源与形态 | BluRay、WEB-DL、WEBRip、原盘、REMUX |
| 动态范围与平台标记 | SDR、HDR、HDR10、HDR10+、HLG、HDR Vivid、DV、DV P5、DV P7、DV P8、DV P8.1、臻彩、臻彩MAX、臻彩MAX+ |
| 编码与帧率 | AVC、HEVC、AV1、59.94fps、60fps、120fps |
| 音频与语言 | Atmos、TrueHD、DTS-HD MA、DTS:X、AAC、AC-3、E-AC-3、国语、粤语、双音轨 |
| 字幕 | 中字、简中、繁中、内封、外挂、硬字幕、特效字幕 |
| 版本与进度 | 导演剪辑版、未删减、合集、多版本、全集、完结、更新 |

## 验链

`POST /api/check/status` 和 `POST /api/check/links` 接受同一请求结构。响应 results 与输入同序，重复项也按下标对应。搜索传 validity 只复用已有观测。前端可以先展示普通搜索，再仅为可见行查询状态，需要主动检测时调用 links。

```json
{"items":[{"disk_type":"quark","url":"https://pan.quark.cn/s/demo","password":""}]}
```

| 字段 | 类型与约束 |
|---|---|
| items | 必填数组，1 至 256 项，超出时拆批 |
| items[].disk_type / url | 必填非空字符串，使用搜索返回的盘型和完整链接 |
| items[].password / source | 可选字符串。提取码参与缓存键，磁力使用搜索返回的 source |
| proxy_url / proxy | 可选批级代理，前者优先。支持 http、https、socks5、socks5h，拒绝本机和内网等地址。查询与检测须保持同一代理范围 |
| view_token | 兼容字符串，当前可省略 |
| items[].magnet_activity / magnet_details / activity_plan | 磁力专用，分别为模式字符串、详情布尔值和计划对象，见下节 |

**查询状态**只读已完成的内存观测。进程重启或内存淘汰后，status 和搜索可能先显示 unknown，调用 links 时可再命中持久化结果。每项直接包含 status，可选 checked_at、expires_at。两个时间均为 Unix 毫秒。无观测时返回 unknown。

```json
{"results":[{"status":"unknown"}]}
```

**主动检测**优先复用缓存。条目包含原盘型、地址、可选规范化地址、详细状态、缓存命中标记、毫秒时间戳、统一状态对象及可选说明。

```json
{"results":[{"disk_type":"quark","url":"https://pan.quark.cn/s/demo","normalized_url":"https://pan.quark.cn/s/demo","state":"ok","cache_hit":false,"checked_at":1800000000000,"expires_at":1800086400000,"validity":{"status":"valid","checked_at":1800000000000,"expires_at":1800086400000},"summary":"链接有效"}]}
```

| links 的 state | validity.status | 普通分享的复用期限 |
|---|---|---|
| ok | valid | 24 小时 |
| bad | invalid | 6 小时 |
| locked | unknown | 12 小时，检查提取码 |
| unsupported | unknown | 24 小时 |
| uncertain | unknown | 服务端仅合并在途请求，客户端按返回期限复用，通常 30 分钟 |

### 磁力活跃度

1. 检查 health 能力。用 `res=merge&validity=valid_or_unknown` 搜索，建立约 30 分钟的同用户观测资格。保留返回的 URL 和 source。
2. 向 status 发送 `{"items":[{"disk_type":"magnet","url":"<原始磁力链接>","source":"plugin:nyaa","magnet_activity":"public","magnet_details":true}]}`。`listed` 仅使用链接列出且在允许池内的目标，`public` 可用公共池补充。省略批级代理。
3. 取同下标的 `activity_plan`，含 revision、route 字符串和 `targets: [{id,operator,transport}]`。把完整计划原样加到同一 item 再调用 links。无计划时依据状态和 retry_at 决定是否稍后重新查 status。策略改变后重新获取计划。
4. 两个接口均可返回 activity。必有 status、数字 reports 和 consulted、布尔 partial 和 budget_limited。`seeded` 表示有做种，`peers_only` 仅有下载者，`none_reported` 报告为零，`unknown` 缺少确认。仅新鲜的 seeded 映射为 valid，其余为 unknown。

可选字段为 reason、grade、scope、source、reported_by 字符串，seeders、leechers 数字，observed_at、expires_at、retry_at 毫秒时间。等级 S/A/B/C 分别从 50/10/3/1 个做种起，D 仅有下载者，E 双零。`tracker_reports[]` 含 id、operator、transport、embedded 和可选 reason、seeders、leechers。多站统计可能重叠，直接使用聚合值。

## 账号管理

服务登录和上游登录是两个独立操作。管理员使用 health 列出的对应路由。账号插件需同时启用插件、认证和有效管理员。管理响应使用 no-store。

### 通用会话接口

`GET /api/accounts` 直接返回数组，例如 `[{"plugin":"weibo","state":"configured"}]`。state 可取 unconfigured、configured、expired。仅适用于 account_session_plugins，请求体上限 128 KiB。

`POST /api/accounts/{plugin}` 按 action 区分操作。

| 请求示例 | 成功响应 |
|---|---|
| `{"action":"save","cookie":"<会话>","mobile_cookie":"<可选>","targets":"<逗号分隔的目标>"}` | `{plugin,state}`。cookie 必填，微博可传 mobile_cookie，qqpd 和 weibo 分别配置频道与用户 ID |
| `{"action":"logout"}` | 更新后的 `{plugin,state}` |
| `{"action":"test_search","keyword":"仙逆"}` | 直接返回搜索 data 对象，强制刷新该会话。会话缺失、过期或变更时返回 409 |

### 插件专用管理

`GET /{plugin}/{param}` 的 plugin 从 management_plugins 选择。首次用站内稳定标识作 param，服务端 302 到同插件的 64 位十六进制 hash 路径。后续使用最终地址 `POST /{plugin}/{hash}`，例如 `{"action":"get_status","summary_only":true}`。请求上限 woniu 为 8 KiB，其余当前为 128 KiB。按 success 判断业务成功，失败可能为 HTTP 200 和 `{"success":false,"message":"…","data":null}`。

| 插件 | action 与附加参数 | 返回 data 与交互 |
|---|---|---|
| 全部 | get_status，可选 summary_only 布尔值 | hash、logged_in、status、login_time、expire_time、expires_in_days 等。概览传 true，避免触发扫码准备 |
| 全部 | logout | 清除对应上游会话，重新读取状态 |
| 全部 | test_search，keyword 字符串 | keyword、total_results、results 等。除 woniu 外可传 max_results，默认 10，限制 1–100 |
| qqpd、weibo | refresh_qrcode，随后 check_login | qrcode_base64。轮询 login_status 为 waiting、expired 或 success。二维码约 120 秒过期 |
| qqpd | set_channels，channels 字符串数组 | 登录后保存目标频道，再用 get_status 确认 |
| weibo | set_user_ids，user_ids 字符串数组 | 登录后保存目标用户，再用 get_status 确认 |
| gying、woniu | get_config 或 update_config，更新时传 base_url | 站点 base_url。gying 仅接受支持的固定站点 |
| gying、woniu | login，username 和 password 字符串 | 成功后重读状态。gying 可能返回 captcha_required、captcha_id、captcha |
| gying | captcha_refresh、captcha_submit、captcha_cancel | 回传当前 captcha_id。提交另带人工点选产生的 info 字符串。返回新挑战时替换旧图，成功或取消后清除挑战 |

## 错误处理

优先读取 HTTP 状态，再按接口解包。常规错误为 `{"code":400,"message":"无效的 kw、src 或 res"}`。客户端需兼容空响应和非 JSON 响应。

| HTTP | 客户端处理 |
|---|---|
| 400 | 检查必填字段、枚举、代理、数量和 JSON |
| 401 | 登录失败读取 error。受保护接口返回字符串 code 和 error，code 为 AUTH_TOKEN_MISSING、AUTH_TOKEN_INVALID_FORMAT 或 AUTH_TOKEN_INVALID，重新获取令牌 |
| 403 | 检查认证开关及管理员权限 |
| 404、405 | 核对插件注册情况、路径与方法 |
| 409 | 上游会话不可用，刷新账号状态 |
| 413、415、422 | 减小请求体、检查 Content-Type 或管理动作字段类型 |
| 500、503 | 服务内部错误、资源繁忙或上游会话失效。读取 message，检查 health，限制重试次数 |

接口实现见 [HTTP 路由](crates/pansou-server/src/main.rs)、[认证](crates/pansou-server/src/auth.rs)、[管理](crates/pansou-server/src/management.rs)、[序列化模型](crates/pansou-core/src/lib.rs)和[契约测试](tests/http_contract.py)。项目采用 [MIT](LICENSE) 许可证。
