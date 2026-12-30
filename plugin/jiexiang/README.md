# jiexiang 插件

从 JSON 资源清单中按片名、别名、标签匹配并返回网盘分享链接。插件优先级为 1，不依赖任何账号或 Cookie，默认读取公开 HTTPS 清单，适合作为 PanSou 的通用“自建资源库”来源。

## 启用

```bash
export ENABLED_PLUGINS=jiexiang,...   # 按项目约定必须显式启用
```

默认资源清单地址：

`https://raw.githubusercontent.com/haonanren118/jiexiang-pansou-data/main/my_resources.json`

插件还内置 jsDelivr、fastly.jsdelivr 两个备用地址，GitHub raw 不可达时会自动尝试下一个。

## 自定义数据源

```bash
# 远程 JSON（推荐，5 分钟内存缓存；请求失败时返回上次成功缓存）
export JIEXIANG_LIB_URL="https://your-domain.example/resources.json"

# 或者本地 JSON（适合 Docker 内挂载文件）
export JIEXIANG_LIB_PATH="/app/data/my_resources.json"
# 兼容旧变量 MYLIB_PATH
```

优先级：`JIEXIANG_LIB_URL` > `JIEXIANG_LIB_PATH` > `MYLIB_PATH` > 默认公开地址。

## 清单格式

支持 `{"resources":[...]}` 或直接数组：

```json
{
  "resources": [
    {
      "id": "example",
      "title": "示例片名 更至10集 [2026][4K]",
      "aliases": ["示例片名", "示例 全集"],
      "content": "示例片名 夸克网盘分享",
      "tags": ["4K", "剧集"],
      "shareurl": "https://pan.quark.cn/s/xxxxxxxx",
      "password": "",
      "updated_at": "2026-12-30"
    }
  ]
}
```

插件只接受 `pan.quark.cn` 分享链接；无链接或标题为空的条目会被跳过。标题完全一致、标题前缀、标题包含、别名/标签命中依次排序，同分按 `updated_at` 降序。
