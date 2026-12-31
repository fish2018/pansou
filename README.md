<div align="center">

  <img src="docs/images/pansou.svg" alt="PanSou" width="420">

  <p><strong>基于 Rust 的高性能网盘资源搜索 API</strong></p>
  <p>并发搜索 Telegram 频道和插件站点，按网盘类型聚合资源，支持媒体标签和链接有效性筛选。</p>

  <p>
    <a href="#快速开始"><strong>快速开始</strong></a> ·
    <a href="docs/API.md">API 文档</a> ·
    <a href="docs/插件开发指南.md">插件开发</a> ·
    <a href="docs/系统开发设计文档.md">系统设计</a> ·
    <a href="https://github.com/fish2018/pansou/issues">问题反馈</a>
  </p>

  <p>
    <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-1.100-CE422B?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust 1.100"></a>
    <a href="docker-compose.yml"><img src="https://img.shields.io/badge/Docker-Compose-2496ED?style=flat-square&amp;logo=docker&amp;logoColor=white" alt="Docker Compose"></a>
    <a href="LICENSE"><img src="https://img.shields.io/github/license/fish2018/pansou?style=flat-square&amp;color=168263" alt="MIT License"></a>
    <a href="https://github.com/fish2018/pansou/stargazers"><img src="https://img.shields.io/github/stars/fish2018/pansou?style=flat-square&amp;logo=github&amp;color=E3A008" alt="GitHub Stars"></a>
    <a href="https://github.com/fish2018/pansou/forks"><img src="https://img.shields.io/github/forks/fish2018/pansou?style=flat-square&amp;logo=github&amp;color=3464AC" alt="GitHub Forks"></a>
  </p>

  <a href="https://trendshift.io/repositories/15220?utm_source=repository-badge&amp;utm_medium=badge&amp;utm_campaign=badge-repository-15220"><img src="https://trendshift.io/api/badge/repositories/15220" alt="fish2018/pansou | Trendshift" width="250" height="55"></a>
  <a href="https://trendshift.io/repositories/15220?utm_source=trendshift-badge&amp;utm_medium=badge&amp;utm_campaign=badge-trendshift-15220" target="_blank" rel="noopener noreferrer"><img src="https://trendshift.io/api/badge/trendshift/repositories/15220/weekly?language=Go" alt="fish2018/pansou | Trendshift Go 周榜第 1 名" width="250" height="55"></a>

</div>

## 特性

- **高性能搜索**：并发执行多个TG频道及异步插件搜索，通过Tokio调度任务，限制同时发出的请求数
- **网盘类型分类**：自动识别多种网盘链接，按类型归类展示
- **智能排序**：基于插件等级、时间新鲜度和优先关键词的多维度综合排序算法
- **异步插件系统**：支持通过插件扩展搜索来源，采用“尽快响应，持续处理”的异步搜索模式。
- **二级缓存**：搜索结果同时使用内存缓存和分片磁盘缓存，重复搜索可直接复用已有结果
- **媒体标签**：从标题、简介、分享文本中提取4K、杜比视界、原盘、字幕等信息，方便客户端组合筛选
- **链接检测**：支持批量检测网盘链接、查询已有检测结果、按有效性筛选搜索结果，还可以查询磁力链接活跃度

## 开发者文档

- [API文档](docs/API.md)：认证、搜索、链接检测、磁力活跃度、健康检查和账号管理，附请求和响应示例。
- [插件开发指南](docs/插件开发指南.md)：PanSou 插件接口、异步机制、优先级、过滤策略和开发流程。
- [系统开发设计文档](docs/系统开发设计文档.md)：搜索流程、缓存机制、智能排序算法、并发调度和性能优化。

## 支持的网盘类型

百度网盘 (`baidu`)、阿里云盘 (`aliyun`)、夸克网盘 (`quark`)、光鸭云盘 (`guangya`)、天翼云盘 (`tianyi`)、UC网盘 (`uc`)、移动云盘 (`mobile`)、115网盘 (`115`)、PikPak (`pikpak`)、迅雷网盘 (`xunlei`)、123网盘 (`123`)、磁力链接 (`magnet`)、电驴链接 (`ed2k`)、其他 (`others`)

## 快速开始

在 Github 上先[![Fork me on GitHub](https://raw.githubusercontent.com/fishforks/fish2018/refs/heads/main/forkme.png)](https://github.com/fish2018/pansou/fork)
本项目，并点上 Star !!!

### 使用Docker部署

[QQ频道搜索插件](docs/API.md#qq频道搜索插件) · [观影搜索插件](docs/API.md#观影搜索插件) · [微博搜索插件](docs/API.md#微博搜索插件) · [蜗牛 I 4K 搜索插件](docs/API.md#蜗牛-i-4k-搜索插件)

[常见问题总结](https://github.com/fish2018/pansou/issues/46) · [TG/QQ频道/插件/微博](https://github.com/fish2018/pansou/issues/4)

GitHub Actions 自动发布 Linux AMD64 和 ARM64 的 Rust 后端镜像。`main` 推送更新 `ghcr.io/fish2018/pansou:latest`，也可按版本标签拉取。使用下方 Compose 方案从源码构建时，请先克隆仓库。

```bash
git clone https://github.com/fish2018/pansou.git
cd pansou
```

已部署的实例升级前请核对 `/app/cache` 对应的卷名，尤其是账号数据。详见[更换部署目录或 Compose 卷名](docs/系统开发设计文档.md#103-更换部署目录或-compose-卷名)。

#### **1、使用Docker Compose（推荐）**

```bash
# 启动服务，首次运行会自动编译
docker compose up -d --build

# 查看日志
docker compose logs -f pansou
```

默认启用的TG频道和插件见 [docker-compose.yml](docker-compose.yml)。在同目录创建 `.env` 即可覆盖文件中引用的变量，修改后执行 `docker compose up -d`。缓存保存在挂载到 `/app/cache` 的命名卷中。

#### **2、直接使用Docker命令**

```bash
# 拉取镜像
docker pull ghcr.io/fish2018/pansou:latest

# 启动服务
docker run -d --name pansou -p 8888:8888 \
  -v pansou-cache:/app/cache \
  -e CHANNELS=tgsearchers7 \
  -e ENABLED_PLUGINS=kkv \
  ghcr.io/fish2018/pansou:latest
```

#### Windows + WSL2 下使用 SOCKS5 代理

在 WSL2 中运行 Docker 时，将 `PROXY` 设为容器可达的 SOCKS5 代理或中继地址，并限制允许访问的来源。

- 自建中继时，复用常驻的 Windows 辅助进程，避免每个连接都启动新进程。限制并发连接数和缓冲区大小，设置连接和空闲超时，异常退出时也要关闭连接并回收子进程。
- 搜索参数 `conc` 仅用于兼容。`OUTBOUND_MAX_CONCURRENCY` 限制 PanSou 的出站请求并发数。要限制 TCP 连接数，请在中继端单独设置上限。
- 先检查 `GET /api/health`，再用 `src=tg` 和 `src=plugin` 分别搜索，观察强制刷新（`refresh=true`）时的连接数和进程数。停止容器后检查连接是否释放，停止中继后确认没有残留的辅助进程。

### 从源码安装

#### 环境要求

- Rust 1.100、Cargo
- C/C++ 编译工具链、CMake 和系统CA证书

```bash
# 在项目根目录编译
cargo build --locked --release --bin pansou

# 启动服务
CHANNELS=tgsearchers7 ENABLED_PLUGINS=kkv ./target/release/pansou
```

已经从 [GitHub Actions](https://github.com/fish2018/pansou/actions/workflows/rust-binaries.yml) 下载对应平台二进制包的朋友，解压后直接运行 `./pansou` 即可。

#### 访问服务

```bash
# 查看已启用的频道和插件
curl http://localhost:8888/api/health

# 搜索「凡人修仙传」并返回媒体标签
curl -G http://localhost:8888/api/search --data-urlencode 'kw=凡人修仙传' --data 'tags=true'
```

更多用法请看 [搜索API](docs/API.md#搜索api) 和 [链接检测API](docs/API.md#链接检测api)。

#### 基础配置

| 环境变量 | 描述 | 默认值 | 说明 |
|----------|------|--------|------|
| **PORT** | 服务端口 | `8888` | 修改服务监听端口 |
| **PROXY** | 出站代理 | 无 | 如：`PROXY=socks5://127.0.0.1:7897` |
| **HTTPS_PROXY/HTTP_PROXY** | HTTPS/HTTP代理 | 无 | 如：`HTTPS_PROXY=http://127.0.0.1:1080`,`HTTP_PROXY=http://127.0.0.1:1080` |
| **CHANNELS** | 默认搜索的TG频道 | `tgsearchers7` | 多个频道用逗号分隔 |
| **ENABLED_PLUGINS** | 指定启用插件，多个插件用逗号分隔 | 无 | 必须显式指定 |
| **ASYNC_PLUGIN_ENABLED** | 是否启用插件搜索 | `true` | 关闭后只使用TG来源 |
| **NO_PROXY** | 跳过代理的地址 | 无 | 多个地址用逗号分隔 |

以上为直接运行二进制时的默认值。Docker容器内的 `127.0.0.1` 指向容器自身。使用Compose配置代理时，记得将 `PROXY` 加入服务的 `environment`。

#### 认证配置（可选）

PanSou支持可选的安全认证功能，默认关闭。开启后，搜索和链接检测需要提供有效的JWT Token。详见[认证说明](docs/API.md#认证说明)。

| 环境变量 | 描述 | 默认值 | 说明 |
|----------|------|--------|------|
| **AUTH_ENABLED** | 是否启用认证 | `false` | 设置为`true`启用认证功能 |
| **AUTH_USERS** | 用户账号配置 | 无 | 格式：`user1:pass1,user2:pass2` |
| **AUTH_TOKEN_EXPIRY** | Token有效期（小时） | `24` | JWT Token的有效时长 |
| **AUTH_JWT_SECRET** | JWT签名密钥 | 自动生成 | 用于签名Token，建议手动设置 |
| **PANSOU_PLUGIN_ADMINS** | 插件管理员 | 无 | 填写AUTH_USERS中的用户名，多个用逗号分隔 |

**认证配置示例**

在Docker Compose的 `.env` 文件中填写以下内容，示例密码请自行替换。

```dotenv
AUTH_ENABLED=true
AUTH_USERS=admin:admin123,user1:pass456
AUTH_TOKEN_EXPIRY=24
PANSOU_PLUGIN_ADMINS=admin
```

多实例部署或需要重启后继续使用原Token时，请为各实例配置相同的 `AUTH_JWT_SECRET`。

**认证API接口：**

- `POST /api/auth/login` - 用户登录，获取Token
- `POST /api/auth/verify` - 验证Token有效性
- `POST /api/auth/logout` - 退出登录（客户端删除Token）

**使用Token调用API：**

```bash
# 1. 登录获取Token
curl -X POST http://localhost:8888/api/auth/login \
  -H "Content-Type: application/json" \
  -d '{"username":"admin","password":"admin123"}'

# 响应：{"token":"eyJhbGc...","expires_at":1234567890,"username":"admin"}

# 2. 将上一步返回的完整Token填入TOKEN变量，再调用搜索API
TOKEN="eyJhbGc..."
curl -X POST http://localhost:8888/api/search \
  -H "Authorization: Bearer $TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"kw":"速度与激情"}'
```

#### 高级配置（默认值即可）

<details>
<summary>点击展开高级配置选项（通常不需要修改）</summary>

| 环境变量 | 描述 | 默认值 |
|----------|------|--------|
| CONCURRENCY | 并发搜索数 | 自动计算 |
| CACHE_ENABLED | 是否启用搜索缓存 | `true` |
| CACHE_PATH | 缓存目录 | `cache` |
| CACHE_TTL | 缓存有效期（分钟） | `60` |
| CACHE_MAX_SIZE | 缓存容量（MiB） | `100` |
| CACHE_SHARDS | 磁盘缓存分片数 | `4` |
| ASYNC_RESPONSE_TIMEOUT | 首次响应等待时间（秒） | `4` |
| PLUGIN_TIMEOUT | 单个插件超时时间（秒） | `10` |
| TG_CHANNEL_REQUEST_TIMEOUT_SECONDS | 单个频道请求超时时间（秒） | `10` |
| PLUGIN_BACKFILL_ENABLED | 插件后台补齐 | `true` |
| TG_BACKFILL_ENABLED | TG后台补齐 | `true` |
| PANSOU_MEMORY_MIB | 服务内存预算（MiB） | `256` |

更多参数请参考[部署参数与容量规划](docs/系统开发设计文档.md#10-部署参数与容量规划)。

</details>

### 其他配置参考

<details>
<summary>点击展开 supervisor 配置参考</summary>

```ini
[program:pansou]
environment=PORT=8888,CHANNELS="tgsearchers7",ENABLED_PLUGINS="kkv"
command=/home/work/pansou/pansou
directory=/home/work/pansou
autostart=true
autorestart=true
startsecs=5
startretries=3
exitcodes=0
stopwaitsecs=10
stopasgroup=true
killasgroup=true
```

</details>

<details>
<summary>点击展开 nginx 配置参考</summary>

```nginx
server {
    listen 80;
    server_name pansou.example.com;

    # 将 HTTP 重定向到 HTTPS
    return 301 https://$host$request_uri;
}

limit_req_zone $binary_remote_addr zone=api_limit:10m rate=60r/m;

server {
    listen 443 ssl http2;
    server_name pansou.example.com;

    access_log /home/work/logs/pansou.log;

    # 证书和密钥路径
    ssl_certificate /etc/letsencrypt/live/pansou.example.com/fullchain.pem;
    ssl_certificate_key /etc/letsencrypt/live/pansou.example.com/privkey.pem;

    # 增强 SSL 安全性
    ssl_protocols TLSv1.2 TLSv1.3;
    ssl_ciphers EECDH+AESGCM:EDH+AESGCM:AES256+EECDH:AES256+EDH;
    ssl_prefer_server_ciphers on;

    # 后端代理，应用限流
    location / {
        # 应用限流规则
        limit_req zone=api_limit burst=10 nodelay;
        # 当超过限制时返回 429 状态码
        limit_req_status 429;

        proxy_pass http://127.0.0.1:8888;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

</details>

## API文档

完整的接口参数、调用示例和返回结果请查看 [PanSou API文档](docs/API.md)。

- [认证API](docs/API.md#认证api)
- [搜索API](docs/API.md#搜索api)（[媒体标签](docs/API.md#盘型与媒体标签)）
- [链接检测API](docs/API.md#链接检测api)（[查询状态](docs/API.md#查询检测状态)、[主动检测](docs/API.md#主动检测链接)、[磁力活跃度](docs/API.md#磁力活跃度)）
- [健康检查](docs/API.md#健康检查)
- [账号管理](docs/API.md#账号管理)

## 许可证

本项目采用 MIT 许可证。详情请见 [LICENSE](LICENSE) 文件。

## ⭐ Star 历史

[![Star History Chart](https://star-history.dera.page/svg?repos=fish2018/pansou&type=Date)](https://star-history.dera.page/#fish2018/pansou&Date)
