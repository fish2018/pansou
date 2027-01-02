# PanSou API文档

[返回项目首页](../README.md) · [认证API](#认证api) · [搜索API](#搜索api) · [链接检测API](#链接检测api) · [健康检查](#健康检查) · [账号管理](#账号管理) · [错误处理](#错误处理)

## 接口一览

以下示例使用纯后端 API 版的默认地址 `http://localhost:8888`。使用集成版时，将它换成 Web 的访问地址。复制集成版 `env.example` 后，本机示例地址为 `http://127.0.0.1:8080`。自定义端口或启用 HTTPS 时，使用实际的协议、主机和端口。第一次接入可以先调用[健康检查](#健康检查)，查看认证状态、可用的频道及插件。

路径相对服务根地址。POST 使用 `Content-Type: application/json`。下表「用户」表示开启认证时要求 `Authorization: Bearer <token>`。默认请求体上限 1 MiB，管理接口另有限制。跨域预检 OPTIONS 返回 204，支持 GET、POST、Authorization。示例数据为占位值。

| 方法 | 路径 | 权限 | HTTP 成功响应顶层 |
|---|---|---|---|
| GET | `/api/health` | 公开 | 健康对象 |
| POST | `/api/auth/login` | 公开 | token、expires_at、username |
| POST | `/api/auth/verify` | 用户 | valid、username 或 message |
| POST | `/api/auth/logout` | 公开 | message |
| GET、POST | `/api/search` | 用户 | code、message、data |
| POST | `/api/check/status` | 用户 | results，查询已有状态 |
| POST | `/api/check/links` | 用户 | results，按需主动检测 |
| GET | `/api/accounts` | 用户，按配置注册 | 状态数组 |
| POST | `/api/accounts/{plugin}` | 同上 | 状态对象或搜索数据 |
| GET、POST | `/{plugin}/{param}` | 用户，按配置注册 | GET 可能 302，JSON 有 success、data 和可选 message |

## 认证说明

启用认证功能（`AUTH_ENABLED=true`）时，搜索、检测、验证Token和账号管理接口需要提供有效的JWT Token。

**请求头格式**

```http
Authorization: Bearer <your-jwt-token>
```

**获取Token**

1. 调用[用户登录](#用户登录)接口获取Token。
2. 将返回的Token保存到变量 `TOKEN`，在需要认证的请求中添加 `Authorization: Bearer $TOKEN`。
3. Token过期后重新登录获取新Token。

## 认证API

### 用户登录

获取JWT Token用于后续API调用。

**接口地址**：`/api/auth/login`<br>
**请求方法**：`POST`<br>
**Content-Type**：`application/json`<br>
**是否需要认证**：否

**请求参数**：

| 参数名 | 类型 | 必填 | 描述 |
|--------|------|------|------|
| username | string | 是 | 用户名 |
| password | string | 是 | 密码 |

**请求示例**：
```bash
curl -X POST http://localhost:8888/api/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"admin","password":"admin123"}'
```

**成功响应**：
```json
{
  "token": "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9...",
  "expires_at": 1800000000,
  "username": "admin"
}
```

**错误响应**：
```json
{
  "error": "用户名或密码错误"
}
```

`expires_at` 为 Unix 时间戳，单位为秒。参数错误 400，凭据错误 401，认证关闭 403，启用认证但没有可用用户时为 500。失败体为 `{"error":"…"}`。

### 验证Token

验证当前Token是否有效。

**接口地址**：`/api/auth/verify`<br>
**请求方法**：`POST`<br>
**是否需要认证**：取决于`AUTH_ENABLED`配置

**请求示例**：
```bash
curl -X POST http://localhost:8888/api/auth/verify \
  -H "Authorization: Bearer $TOKEN"
```

**成功响应**：
```json
{
  "valid": true,
  "username": "admin"
}
```

验证无需请求体。关闭认证时返回 `{"valid":true,"message":"认证功能未启用"}`。用 health 判断是否需要登录。

### 退出登录

退出当前登录（客户端删除Token即可）。

**接口地址**：`/api/auth/logout`<br>
**请求方法**：`POST`<br>
**是否需要认证**：否

**请求示例**：
```bash
curl -X POST http://localhost:8888/api/auth/logout
```

**成功响应**：
```json
{
  "message": "退出成功"
}
```

退出无需请求体。客户端清除令牌，已签发 JWT 在到期前仍可能通过验证。上游会话另行管理。

## 搜索API

搜索网盘资源。

**接口地址**：`/api/search`<br>
**请求方法**：`POST` 或 `GET`<br>
**Content-Type**：`application/json`（POST方法）<br>
**是否需要认证**：取决于`AUTH_ENABLED`配置

`GET /api/search` 与 `POST /api/search` 共用处理逻辑。GET 列表用逗号分隔，对象序列化为 JSON 后 URL 编码，同名参数取第一次。POST 直接传数组和对象。

**POST请求参数**

| 参数 | POST 类型 | 默认值与行为 |
|---|---|---|
| kw | string，必填 | 去掉首尾空白后须有内容 |
| src | string | `all` 同时搜索，`tg` 只查频道，`plugin` 只查插件 |
| res | string | `merged_by_type` 按盘合并，别名 `merge`。`results` 返回记录，`all` 同时返回两种视图 |
| channels | string[] | 空时用默认频道，最多 512 项，使用频道名 |
| plugins | string[] | 空时使用全部可用插件，指定时与已启用插件取交集，忽略大小写。旧名 `imjiaozi` 映射到 `quarkres`，同时指定只查询一次。单搜和合搜复用同一插件的快照及在途任务 |
| cloud_types | string[] | 空时全部。只限制 merged_by_type，原始记录仍可能含其他盘型 |
| filter | object | include、exclude 均为 string[]。忽略大小写的子串匹配。包含项任一命中即可，排除项任一命中即剔除。合并视图匹配 note，记录视图匹配标题和非空作品名 |
| refresh | boolean | false。true 请求重新采集，追更用 false |
| tags | boolean | false。true 请求链接级标签，GET 使用小写 true 或 false。多标签筛选在客户端执行 |
| validity | string | 默认 `all`，保留全部链接并附带已有状态。`valid_or_unknown` 排除 invalid，`valid` 仅保留 valid。空串、null 或其他值报 400 |
| ext | object | 默认空对象。`title_en` 取去掉首尾空白后的非空字符串。nyaa、thepiratebay 用它替换关键词，ikantv 把它作为额外条件，其余插件按原词查询。仅修改 `referer`、`page` 或请求 ID 时复用缓存 |
| conc | integer | 兼容字段，当前并发由服务端调度，可省略 |

**POST请求示例**

```bash
# 未启用认证，使用默认频道和插件
curl -X POST http://localhost:8888/api/search \
  -H "Content-Type: application/json" \
  -d '{"kw":"凡人修仙传"}'

# 启用认证时，同时获取原始记录、合并结果、媒体标签和已有检测状态
curl -X POST http://localhost:8888/api/search \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"kw":"凡人修仙传","src":"all","res":"all","tags":true,"validity":"all"}'

# 只查指定插件，保留合集或全集，排除预告和花絮
curl -X POST http://localhost:8888/api/search \
  -H "Content-Type: application/json" \
  -d '{
    "kw":"凡人修仙传",
    "src":"plugin",
    "plugins":["duoduo","kkv"],
    "cloud_types":["quark","baidu"],
    "filter":{"include":["合集","全集"],"exclude":["预告","花絮"]}
  }'
```

**GET请求示例**

```bash
curl -G http://localhost:8888/api/search \
  --data-urlencode 'kw=凡人修仙传' \
  --data-urlencode 'cloud_types=quark,baidu' \
  --data-urlencode 'filter={"exclude":["预告"]}' \
  --data 'tags=true'
```

### 响应示例与字段

以下为 `res=all`、`tags=true`、`validity=all` 时的响应示例，保留一条TG结果。

```json
{
  "code": 0,
  "message": "success",
  "data": {
    "total": 1,
    "snapshot_revision": 1,
    "pending_sources": 0,
    "sources": {
      "tg": {
        "generation": 1,
        "revision": 1,
        "state": "cached",
        "pending": 0
      }
    },
    "tags_version": 1,
    "merged_by_type": {
      "quark": [
        {
          "url": "https://pan.quark.cn/s/demo",
          "password": "",
          "note": "凡人修仙传 4K",
          "source": "tg:demo",
          "tags": [
            "4K"
          ],
          "validity": {
            "status": "unknown"
          }
        }
      ]
    },
    "results": [
      {
        "message_id": "123",
        "unique_id": "demo-123",
        "channel": "demo",
        "title": "凡人修仙传 4K",
        "content": "凡人修仙传 4K",
        "links": [
          {
            "type": "quark",
            "url": "https://pan.quark.cn/s/demo",
            "password": "",
            "tags": [
              "4K"
            ],
            "validity": {
              "status": "unknown"
            }
          }
        ]
      }
    ]
  }
}
```

- `total` 为过滤后的数量。合并模式统计链接，`results` 和 `all` 统计记录。空列表或映射可能整个省略，客户端用 `data.results ?? []` 和 `data.merged_by_type ?? {}`。
- `merged_by_type` 按盘型映射到链接数组。链接必有字符串 url、password、note、source 和对象 validity。来源为 `tg:频道`、`plugin:插件` 或 `unknown`。可选日期字符串 datetime、字符串数组 images 和 tags、磁力对象 activity。
- `results[]` 有字符串 message_id、unique_id、channel、title、content，可选 datetime、images 和来源原始 tags。`links[]` 必有字符串 type、url、password 和对象 validity，可选 datetime、work_title 和 tags。一帖多作品优先展示链接自己的 work_title。
- 每次搜索都读取内存中已有的链接状态。缺少有效观测时，`validity.status` 为 `unknown`。搜索响应使用 `Cache-Control: private, no-store`。
- `sources` 中的 `tg` 表示频道批次，`plugin` 汇总插件进度。公共插件和账号插件合搜时，`plugin` 汇总公共插件，各账号插件按 ID 单独报告进度。单搜一个账号插件时读取 `plugin`。
- `generation` 为批次号，`revision` 为修订号，`pending` 为待完成数。合搜可能复用不同批次的插件快照，`plugin` 取最大的 `generation`，分别累加 `revision` 和 `pending`。`snapshot_revision` 和 `pending_sources` 分别是所有进度项的修订号与待完成数之和。
- `state` 为 `running` 时仍有任务运行，全部正常命中时为 `cached`，正常完成时为 `succeeded`。部分失败、命中含缺失项的缓存或合并插件快照时超出结果预算，都可能显示 `partial`。其他常见状态有 `timed_out`、`failed`、`budget_exhausted`、`overloaded`、`unreachable`。用 `pending_sources` 判断是否还有任务待完成。
- 合搜命中有效记录时可复用其他插件的空结果或失败标记。单搜、全空查询和 `refresh=true` 可重试。更改 `validity`、`tags`、`res` 或筛选条件时，服务可复用来源快照并按新条件组装响应。[缓存键与复用矩阵](系统开发设计文档.md#42-缓存键与复用矩阵)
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

## 链接检测API

`POST /api/check/status` 和 `POST /api/check/links` 接受同一请求结构。响应 results 与输入同序，重复项也按下标对应。搜索只复用已有观测。前端可直接展示搜索返回的状态，后续用 status 更新可见行，需要主动检测时调用 links。

**请求参数**

| 字段 | 类型与约束 |
|---|---|
| items | 必填数组，1 至 256 项，超出时拆批 |
| items[].disk_type / url | 必填非空字符串，使用搜索返回的盘型和完整链接 |
| items[].password / source | 可选字符串。提取码参与缓存键，磁力使用搜索返回的 source |
| proxy_url / proxy | 可选批级代理，前者优先。支持 http、https、socks5、socks5h，拒绝本机和内网等地址。查询与检测须保持同一代理范围 |
| view_token | 兼容字符串，当前可省略 |
| items[].magnet_activity / magnet_details / activity_plan | 磁力专用，分别为模式字符串、详情布尔值和计划对象，见[磁力活跃度](#磁力活跃度) |

### 查询检测状态

**接口地址**：`/api/check/status`<br>
**请求方法**：`POST`<br>
**Content-Type**：`application/json`<br>
**是否需要认证**：取决于`AUTH_ENABLED`配置

**查询状态**只读已完成的内存观测。进程重启或内存淘汰后，status 和搜索可能先显示 unknown，调用 links 时可再命中持久化结果。每项直接包含 status，可选 checked_at、expires_at。两个时间均为 Unix 毫秒。无观测时返回 unknown。

**请求示例**

```bash
curl -X POST http://localhost:8888/api/check/status \
  -H "Content-Type: application/json" \
  -d '{"items":[{"disk_type":"quark","url":"https://pan.quark.cn/s/demo","password":""}]}'
```

**成功响应**

```json
{
  "results": [
    {
      "status": "unknown"
    }
  ]
}
```

### 主动检测链接

**接口地址**：`/api/check/links`<br>
**请求方法**：`POST`<br>
**Content-Type**：`application/json`<br>
**是否需要认证**：取决于`AUTH_ENABLED`配置

**主动检测**优先复用缓存。条目包含原盘型、地址、可选规范化地址、详细状态、缓存命中标记、毫秒时间戳、统一状态对象及可选说明。

**请求示例**

```bash
curl -X POST http://localhost:8888/api/check/links \
  -H "Content-Type: application/json" \
  -d '{"items":[{"disk_type":"quark","url":"https://pan.quark.cn/s/demo","password":""}]}'
```

**成功响应**

```json
{
  "results": [
    {
      "disk_type": "quark",
      "url": "https://pan.quark.cn/s/demo",
      "normalized_url": "https://pan.quark.cn/s/demo",
      "state": "ok",
      "cache_hit": false,
      "checked_at": 1800000000000,
      "expires_at": 1800086400000,
      "validity": {
        "status": "valid",
        "checked_at": 1800000000000,
        "expires_at": 1800086400000
      },
      "summary": "链接有效"
    }
  ]
}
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

## 健康检查

**接口地址**：`/api/health`<br>
**请求方法**：`GET`<br>
**是否需要认证**：否

**请求示例**

```bash
curl http://localhost:8888/api/health
```

**成功响应（节选）**

```json
{
  "status": "ok",
  "auth_enabled": false,
  "plugins_enabled": true,
  "channels": [
    "tgsearchers7"
  ],
  "channels_count": 1,
  "plugins": [
    "duoduo",
    "kkv"
  ],
  "plugin_count": 2,
  "resources": {
    "budget": {
      "target_bytes": 1207959552,
      "cgroup_bytes": 2147483648,
      "max_batches": 30
    },
    "tokio_worker_threads": 4,
    "http": {
      "max_connections": 16384,
      "listen_backlog": 8192,
      "read_timeout_seconds": 30,
      "write_timeout_seconds": 60,
      "idle_timeout_seconds": 60
    },
    "source_concurrency": 13,
    "outbound_limit": 160,
    "outbound_per_host": 12,
    "admission_wait_ms": 150,
    "admission_max_waiters": 128,
    "active_batches": 0,
    "admission_waiters": 0,
    "outbound_active": 0
  }
}
```

`GET /api/health` 返回 HTTP 200。示例中容器可用 4 核，内存上限 2 GiB，应用预算 1152 MiB，可分配 30 个快照名额。示例仅配置 1 个频道、2 个插件，自动计算的来源并发上限为 13。镜像默认配置 111 个频道、51 个插件，自动上限为 172。Compose 默认显式设置 `CONCURRENCY=256`。

| 字段 | 类型 | 含义 |
|---|---|---|
| status / auth_enabled / plugins_enabled | string / boolean / boolean | 进程状态 ok、令牌认证开关、插件开关 |
| channels / channels_count | string[] / number | 默认 TG 频道及数量 |
| plugins / plugin_count | string[] / number | 插件开启时返回，含已注册账号插件。上游登录状态单独查询 |
| management_plugins / account_session_plugins | string[] | 分别支持插件专用管理、通用会话管理的 ID，空数组时隐藏对应入口 |
| magnet_activity_version / magnet_activity_mode | number / string，可选 | 支持时为 1 和 public。缺失时跳过磁力检测 |
| tg / resources / liveness | object | TG 可达性、资源及缓存指标、存活信息。按可扩展诊断对象处理 |

`tg` 有 reachable、reason、fail_streak、required_failures 和可空的 checked_seconds_ago。`liveness` 以 plugin_total、channel_total 和 plugin_status、channel_status 汇总，异常列表 failing_plugins、zero_yield_plugins、degraded_plugins、failing_channels、zero_yield_channels 可能省略。

### 资源诊断

| `resources` 下的字段 | 如何解读 |
|---|---|
| `budget.target_bytes` / `budget.cgroup_bytes` | 服务预算目标和可见的容器内存上限，单位为字节。未读到有效上限时后者为 null |
| `tokio_worker_threads` | Tokio 运行时实际工作线程数。自动选择时取可用 CPU 并行度，最多 16 个 |
| `http.max_connections` / `http.listen_backlog` | Rust 服务已接入连接数上限和申请的监听队列长度。Linux 实际队列长度还受 `net.core.somaxconn` 限制 |
| `http.read_timeout_seconds` / `http.write_timeout_seconds` / `http.idle_timeout_seconds` | Rust 服务生效的读、写和空闲连接超时，单位为秒 |
| `active_batches` / `budget.max_batches` | 当前占用的快照名额和上限。同键查询可共享在途任务，多个待采集插件可同批调度。名额用尽时，同一请求新建的多个批次可共用已取得的名额和字节上限 |
| `admission_waiters` / `admission_max_waiters` / `admission_wait_ms` | 当前等待批次准入的数量、等待名额上限（默认 128）和等待时长上限（默认 150 毫秒）。0 毫秒表示额度耗尽时立即拒绝 |
| `source_concurrency` / `plugin_adaptive` | 全实例的来源任务并发上限，以及插件自适应并发的开关、限制和调整记录 |
| `outbound_limit` / `outbound_per_host` | 全局和单主机的出站并发上限。所有 TG 批次共享与单主机上限等量的频道派发名额 |
| `outbound_active` / `outbound_attempts` | 当前占用的出站许可数和进程启动以来的累计出站尝试次数，含搜索、探测和验链 |
| `response_reserved_bytes` / `parser_reserved_bytes` | 当前预留的响应与解析字节数，分别与 `budget.response_bytes`、`budget.parser_bytes` 对照 |
| `cache` / `check_disk` | 搜索和验链的持久化状态。看 `shard_count`、`queue_bytes` 和累计 `dropped_writes`。验链磁盘缓存关闭或不可用时 `check_disk` 为 null |
| `plugin_combinations` | 公共插件组合主缓存。普通合搜的命中和未命中次数分别为 `hits` 和 `misses`，单搜与强刷跳过计数。`weight` 为估算用量，`capacity` 为预算上限，单位均为字节。未启用时为 null |
| `check_cache_weight` / `proxy_clients` | 验链缓存权重和当前缓存的代理客户端数，客户端上限见 `budget.proxy_clients` |

某个分支整体过载时，对应的 `state` 为 `overloaded`。插件中有部分过载、部分命中时，汇总状态可显示 `partial`。全部活跃分支过载时，搜索返回 HTTP 503，日志记录 `search capacity exhausted`。连续采样 `active_batches`、`admission_waiters` 和 `outbound_active`，分别与批次、等待和出站上限对照。若连接在收到 HTTP 响应前超时，检查代理与后端监听队列、进程文件描述符余量。累计计数在服务重启后重新开始。[资源预算与容量规划](系统开发设计文档.md#10-部署参数与容量规划)

## 账号管理

启用插件搜索后，`ENABLED_PLUGINS` 决定加载哪些账号插件。根据 `/api/health` 返回的列表选择管理接口。关闭认证时可直接调用，开启认证时任何已登录的 PanSou 用户均可调用。上游会话由同一实例的用户共享，配置有效会话后对应插件才能参与搜索。账号搜索结果只在内存缓存，切换会话后重新采集并覆盖同键快照。管理响应使用 `Cache-Control: no-store`。

### 通用会话接口

`GET /api/accounts` 直接返回数组，例如 `[{"plugin":"weibo","state":"configured"}]`。state 可取 unconfigured、configured、expired。仅适用于 account_session_plugins，请求体上限 128 KiB。

`POST /api/accounts/{plugin}` 按 action 区分操作。

| 请求示例 | 成功响应 |
|---|---|
| `{"action":"save","cookie":"<会话>","mobile_cookie":"<可选>","targets":"<逗号分隔的目标>"}` | `{plugin,state}`。cookie 必填，微博可传 mobile_cookie，qqpd 和 weibo 分别配置频道与用户 ID |
| `{"action":"logout"}` | 更新后的 `{plugin,state}` |
| `{"action":"test_search","keyword":"仙逆"}` | 直接返回搜索 data 对象，强制刷新该会话。会话缺失、过期或变更时返回 409 |

**请求示例**

```bash
# 查看已启用的账号会话
curl http://localhost:8888/api/accounts -H "Authorization: Bearer $TOKEN"

# 测试微博搜索
curl -X POST http://localhost:8888/api/accounts/weibo \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action":"test_search","keyword":"仙逆"}'
```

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

**请求示例**

```bash
# 先获取管理地址，查看响应头中的 Location
curl -i http://localhost:8888/qqpd/my-client -H "Authorization: Bearer $TOKEN"

# 把上一步返回的64位标识填入 HASH，查询登录状态
curl -X POST "http://localhost:8888/qqpd/$HASH" \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"action":"get_status","summary_only":true}'
```

#### QQ频道搜索插件

使用 `qqpd`。先通过 `refresh_qrcode` 获取二维码，扫码后调用 `check_login`。登录成功后通过 `set_channels` 保存频道，例如 `{"action":"set_channels","channels":["频道ID"]}`。

#### 观影搜索插件

使用 `gying`。调用 `get_config` 确认站点，再调用 `login`。若返回 `captcha_required`，展示验证码，用户点选后提交 `captcha_id` 和 `info`。刷新验证码后使用最新的挑战ID。

#### 微博搜索插件

使用 `weibo`。扫码登录后，通过 `set_user_ids` 设置搜索范围，例如 `{"action":"set_user_ids","user_ids":["用户UID"]}`。调用 `test_search` 确认目标用户的公开内容可以检索。

#### 蜗牛 I 4K 搜索插件

使用 `woniu`。先调用 `get_config` 检查站点地址，必要时通过 `update_config` 保存 `base_url`。调用 `login` 登录后，用 `get_status` 确认会话状态。

## 错误处理

优先读取 HTTP 状态，再按接口解包。常规错误为 `{"code":400,"message":"无效的 kw、src 或 res"}`。客户端需兼容空响应和非 JSON 响应。

| HTTP | 客户端处理 |
|---|---|
| 400 | 检查必填字段、枚举、代理、数量和 JSON |
| 401 | 登录失败读取 error。受保护接口返回字符串 code 和 error，code 为 AUTH_TOKEN_MISSING、AUTH_TOKEN_INVALID_FORMAT 或 AUTH_TOKEN_INVALID，重新获取令牌 |
| 403 | 检查登录接口是否启用了认证 |
| 404、405 | 核对插件注册情况、路径与方法 |
| 409 | 上游会话不可用，刷新账号状态 |
| 413、415、422 | 减小请求体、检查 Content-Type 或管理动作字段类型 |
| 500、503 | 服务内部错误、资源繁忙或上游会话失效。读取 message，检查 health，限制重试次数 |

接口实现见 [HTTP 路由](../crates/pansou-server/src/main.rs)、[认证](../crates/pansou-server/src/auth.rs)、[管理](../crates/pansou-server/src/management.rs)、[序列化模型](../crates/pansou-core/src/lib.rs)和[契约测试](../tests/http_contract.py)。
