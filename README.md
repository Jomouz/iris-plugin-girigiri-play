# GiriGiri 播放 · Iris 插件

把 GiriGiri 番剧**播放页链接**解析成真实 m3u8 流，交给 Iris 的 mpv 内核播放。

支持链接形如：

```
https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7
```

插件会调用 GiriGiri 网页端自己的 `Vod/get_detail` 接口，按 `sourceIndex`（播放源下标，
0 起，如 `cht` / `chs`）和 `episodeIndex`（剧集下标，0 起，7 = 第 08 集）取出真实
`playlist.m3u8` 地址，再以 `ResolveStream` 交还给 Iris 播放。

## 安装（Iris ≥ 0.0.43）

### 方式一：GitHub 仓库（推荐，自动更新）

Iris → **设置 → 插件 → 发现 → 手动安装 → GitHub 仓库…**，输入：

```
Jomouz/iris-plugin-girigiri-play
```

审核权限后即可安装；之后每次发版会自动收到更新通知。

### 方式二：本地安装包

1. 从 [Releases](https://github.com/Jomouz/iris-plugin-girigiri-play/releases) 下载
   `.irisplugin`，或自行 `python3 pack.py` 构建
2. Iris → **设置 → 插件 → 发现 → 手动安装 → 本地安装包…**
3. 选择 `dist/girigiri.player-v0.1.0.irisplugin`
4. 审核权限：`url_resolver`（链接解析）、`net_http`（请求详情接口）、`notifications`（提示）
   - 网络声明仅限 `m3u8.girigirilove.com` 与 `*.girigirilove.com` 的 HTTPS/443

安装后打开链接即可，两种方式：

- **Ctrl+U**（“打开网络流…”对话框）→ 粘贴播放页链接 → **打开播放**
- 命令面板（Ctrl+P）搜索「打开网络流」

“打开方式”为**自动匹配解析插件**（默认）即可，插件会认领 `*.girigirilove.com/play/*`
的链接；若列表出现多个插件，选择「GiriGiri 播放」。

## 解析逻辑（与播放源一致）

| 参数 | 含义 |
|---|---|
| `vod_id` | 路径 `/play/<id>`，如 `27221` |
| `sourceIndex` | `vod_play_from` 按 `$$$` 分隔的第 N 个源，0 起（0=cht 繁体，1=chs 简体） |
| `episodeIndex` | 该源内剧集按 `#` 分隔的第 N 集，0 起（7 = 第 08 集） |

请求地址：`https://m3u8.girigirilove.com/api.php/vod/get_detail?vod_id=<id>`
（带 `Referer: https://ani.girigirilove.com/`）。解析失败（越界、接口非 200、站点改版）
会通过 `SourceError` 提示原因，不会静默失败。

## 开发

```bash
cargo test                 # 13 个单测：URL 解析、流提取、完整 HTTP 往返、事件路由
python3 pack.py            # 构建 wasm32 release 并打包 dist/*.irisplugin
```

依赖：rustup（wasm32-unknown-unknown）、Python 3.9+。

离线校验安装包（与 Iris 自带校验器一致）：

```powershell
& "Iris安装目录\iris.exe" --check-plugin-archive dist\girigiri.player-v0.1.0.irisplugin
# => {"ok":true,"api_version":"0.0.3",...}
```

### 关键实现笔记（对宿主协议的核对）

- **事件路由**：`ResolveUrl` / `Completed` 等作用域事件会被宿主包进
  `HostEvent::Window{ body }` 投递；`Command` 直接投递。插件对 `Window` 解包后再分发。
- **`ResolveStream.request_id` 必须原样回填宿主 `ResolveUrl.request_id`**，否则宿主
  `take()` 请求票失败（`ErrorCode::Denied`）。命令面板不提供请求 ID，所以命令只做
  提示引导 `Ctrl+U`，实际解析始终由 `ResolveUrl` 驱动。
- **安装记录的 `object` 文件名必须等于** `{installation_id}-{hex(包内容digest)}.irisplugin`，
  其中 digest 是包内文件的内容摘要（非 zip 文件自身 SHA256），不匹配 `record()` 校验失败，
  插件会被标为不可用。`--check-plugin-archive` 输出的 `content_digest` 即此值。
- **API 版本**：本插件 `api_version: 0.0.3`。宿主 `contract_floor` 将 0.1.x 视作
  0.0.3 契约的延续，故 Iris 0.0.56（API 0.1.1）同样接受 0.0.3 插件（见 `iris-api`
  测试 `compatibility_respects_contract_boundaries`）。

## 端到端验证记录

隔离 profile（`IRIS_SETTINGS` 重定向）+ Iris 0.0.43 实测，日志证据：

```
media_open  source=plugin_scoped profile=hls
media_loaded width=1920 height=1080 duration_s=1425.09 video=H.264 audio=aac
window title: 你好、我是受心上人所托来做恋爱药的魔女。 · 第 08 集 — Iris
```

插件接管（`plugin_scoped`）而非直连网页（此前对照组为 `remote` + 502）。

## 已知限制

- 仅匹配 `*.girigirilove.com/play/*`；其他站点需要另写解析规则。
- 若站点接口改版（字段更名），插件会给出明确 `SourceError`，需更新 `resolve.rs`。
- 站点对部分海外 IP 有 502 跳转策略，与插件无关；国内网络直连即可。
