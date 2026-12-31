# GiriGiri 播放 · Iris 插件

把 GiriGiri 番剧**播放页链接**解析成真实 m3u8 流，交给 Iris 的 mpv 内核播放，并提供原生选集列表、自动连播以及 OP/ED 标记与自动跳过。

支持链接形如：

```
https://ani.girigirilove.com/play/27221?sourceIndex=0&episodeIndex=7
```

插件会调用 GiriGiri 网页端自己的 `Vod/get_detail` 接口，按 `sourceIndex`（播放源下标，
0 起，如 `cht` / `chs`）和 `episodeIndex`（剧集下标，0 起，7 = 第 08 集）取出真实
`playlist.m3u8` 地址，再以 `ResolveStream` 交还给 Iris 播放，同时把当前播放源的所有剧集作为 `ResolvedMedia.playlist` 交给 Iris。选集切换通过 `SourceResolve` 重新解析对应剧集；播放列表由 Iris 原生播放队列管理；插件同时提供“GiriGiri 连播”预设，将 Iris 的播放结束行为设为“下一项”。在 Iris 的预设管理中启用该预设后即可自动连续播放。

## OP/ED 标记与自动跳过

解析每一集时，插件会尽力查询该集的 OP/ED 时间点，并按下列方式交给 Iris：

- **时间轴标记**：写入 `ResolvedMedia.skip`，Iris 在进度条上画出可点击的跳过区，点击即跳到区间末尾（Iris 原生能力，无需额外权限）。
- **自动跳过**：插件获得 `control_playback` 与 `read_state` 后，在播放进入区间时发送 `SeekAbsolute` 跳到区间末尾，并在 `notifications` 已授权时显示“已跳过 OP/ED”OSD。默认开启；可点击播放器控制栏的 OP/ED 按钮切换，也可在命令面板（Ctrl+P）搜索「GiriGiri：切换 OP/ED 自动跳过」。按钮高亮表示开启，悬停可查看状态。控制栏位置由 Iris 主程序决定。关闭后保留时间轴标记，手动点击跳过。开关在插件运行期间有效，重启插件后恢复默认开启。拖动进度条后重新启用区间检测，进入 OP/ED 区间仍可自动跳过。
- 未授予 `control_playback` 时只保留时间轴标记，不会自动跳转。

时间点查询链路（全部为公开接口）：

1. **标题匹配**：用详情接口里的日文原名 `vod_sub`（缺省时退回 `vod_name`）在 AniList GraphQL 搜索，要求标题确实匹配，得到 `idMal` / `id`。
2. **AniSkip**（`api.aniskip.com`，按 MAL ID + 集数）：优先使用其 `op` / `ed`（含 `mixed-op` / `mixed-ed`）时间。
3. **TheIntroDB v4**（`api.theintrodb.org`，按 MAL ID 或 AniList ID + 集数）：作为回退；其 `intro` 补 OP、`credits` 补 ED，`credits` 的开放式结尾（`end_ms: null`）会在播放时截断到实际片长。

按 OP、ED 分别回退：AniSkip 有 OP 就用 AniSkip 的 OP，缺 ED 才用 TheIntroDB 的 credits。同一番剧的 AniList 映射和同一集的合并结果在插件运行期间缓存。跳过数据是尽力而为的：查询失败、超时（5 秒）或无匹配时照常播放，只是不带标记。

> **权限变化（升级提示）**：0.3.0 新增 `control_playback`、`read_state` 权限，以及 `graphql.anilist.co`、`api.aniskip.com`、`api.theintrodb.org` 三个 HTTPS/443 域名声明。从旧版升级时 Iris 会要求重新审核授权。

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
3. 选择 `dist/girigiri.player-v0.3.0.irisplugin`
4. 审核权限：`url_resolver`（链接解析）、`net_http`（请求详情与跳过时间接口）、`notifications`（提示与 OSD）、`ui_toolbar`（控制栏开关）、`media_source`（原生剧集列表与选集解析）、`control_playback`（自动跳过）、`read_state`（接收播放进度）
   - 网络声明仅限 `m3u8.girigirilove.com`、`*.girigirilove.com`、`graphql.anilist.co`、`api.aniskip.com`、`api.theintrodb.org` 的 HTTPS/443

安装后打开链接即可，两种方式：

- **Ctrl+U**（“打开网络流…”对话框）→ 粘贴播放页链接 → **打开播放**
- 命令面板（Ctrl+P）搜索「打开网络流」

“打开方式”为**自动匹配解析插件**（默认）即可，插件会认领 `*.girigirilove.com/play/*`
的链接；若列表出现多个插件，选择「GiriGiri 播放」。

## 选集与自动连播

- 解析时将当前 `sourceIndex` 对应的全部剧集生成 Iris 原生 `ResolvedMedia.playlist`。
- 播放列表每一项使用稳定条目 ID：`<vod_id>:<sourceIndex>:<episodeIndex>`。
- 在 Iris 播放列表中点击其他集时，插件接收 `SourceResolve`，重新请求详情接口并解析该集的真实 m3u8。
- 下一集由 Iris 原生播放列表/队列推进；启用插件提供的“GiriGiri 连播”预设后，Iris 的播放结束行为会设为“下一项”。插件不另起后台轮询，也不会重复触发第二次播放。
- 自动跳过只绑定到宿主通过 `MediaOpened` 确认的那一集，切换剧集后旧的时间点会被丢弃。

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
cargo test                 # 单测：URL 解析、流提取、剧集列表、跳过时间解析/合并/自动跳过、完整 HTTP 往返、事件路由
python3 pack.py            # 构建 wasm32 release 并打包 dist/*.irisplugin
```

依赖：rustup（wasm32-unknown-unknown）、Python 3.9+。

离线校验安装包（与 Iris 自带校验器一致）：

```powershell
& "Iris安装目录\iris.exe" --check-plugin-archive dist\girigiri.player-v0.3.0.irisplugin
# => {"ok":true,"api_version":"0.0.3",...}
```

### 关键实现笔记（对宿主协议的核对）

- **事件路由**：`ResolveUrl` / `Completed` 等作用域事件会被宿主包进
  `HostEvent::Window{ body }` 投递；`Command` 直接投递。插件对 `Window` 解包后再分发。
- **`ResolveStream.request_id` 必须原样回填宿主 `ResolveUrl.request_id`**，否则宿主
  `take()` 请求票失败（`ErrorCode::Denied`）。命令面板不提供请求 ID，所以命令只做
  提示引导 `Ctrl+U`，实际解析始终由 `ResolveUrl` 驱动。
- **跳过时间**：`ResolvedMedia.skip` 的 `SkipRange` 上限 64 个、按 `start_ms` 升序且不能重叠、区间最长 7 天；插件在合并时已排序、裁剪并限制数量。`Tick` 由宿主持有 `read_state` 或 `media_enhance` 时以最高 5Hz 广播；`SeekAbsolute` 需要 `control_playback`。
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
- OP/ED 时间依赖外部数据库：AniList 标题匹配失败、或 AniSkip/TheIntroDB 均无该集数据时，该集不会带跳过标记；TheIntroDB 在部分新番上只收录了第 1 集。
- 自动跳过需要 `control_playback` 与 `read_state`；仅授予前者之前的旧授权时只有时间轴标记可用。
