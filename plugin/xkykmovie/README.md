# xkykmovie（星光影库）

站点：<https://xkykmovie.com>（公开 TG 频道：`@xkykMoviePan`）。直连星光影库公开 MacCMS JSON 接口 `/api/maccms?ac=detail&wd=<关键词>`，提供 4K 电影、电视剧、动漫、综艺的夸克与 UC 网盘分享链接，站内每日自动对夸克与 UC 分享链接进行失效探测并剔除死链。

## 使用

插件名为 `xkykmovie`，优先级为 2。已加入主程序注册与 Docker 默认插件列表，已有部署可在 `ENABLED_PLUGINS` 中加入 `xkykmovie` 启用：

```bash
curl --get 'http://127.0.0.1:8888/api/search' \
  --data-urlencode 'kw=肖申克' \
  --data-urlencode 'src=plugin' \
  --data-urlencode 'plugins=xkykmovie'
```

## 解析方式

- 请求 `https://xkykmovie.com/api/maccms?ac=detail&wd=<关键词>`，无需登录或 Cookie。
- 从每条资源的 `vod_play_url` 中提取 `pan.quark.cn/s/...`（`quark`）与 `drive.uc.cn/s/...`（`uc`）直链并去重，自动过滤仅包含在线 m3u8 播放源而无网盘链接的条目。
- 补全 `WorkTitle`、封面图、分类标签及详情页链接。

## 验证

离线单元测试使用 `httptest.Server` 模拟双网盘解析、纯 m3u8 过滤、空关键词与异常响应场景：

```bash
go test -v ./plugin/xkykmovie/...
```
