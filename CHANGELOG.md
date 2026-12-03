# Changelog

所有面向用户的重要功能更新、体验优化与问题修复均记录于此。

发版时，[`.github/workflows/release.yml`](.github/workflows/release.yml) 会优先提取本文件中对应版本标签（如 `## [v0.3.2]`）下的内容作为 GitHub Release 正文与应用内更新说明；若未手动编写，则自动基于两次标签之间的提交历史按类别生成变更列表。

## [v0.6.0] - 2026-12-04

### ✨ 新功能与交互升级
- **三端原生拖拽投放（Drag-Out）与置顶条目独立拖拽排序**：按住任意历史条目的左侧图标/缩略图即可直接向微信、资源管理器、编辑器、浏览器等外部应用原生拖放投放（Windows OLE `CF_UNICODETEXT`/`CF_TEXT`/`CF_OEMTEXT`/`UniformResourceLocator`/`CF_HDROP`，macOS Cocoa `NSDraggingSession`，Linux X11 `XDND v5` 含 `XdndProxy` 双向探测与 Wayland 优雅降级）；置顶条目在悬停或按住时切换为蓝色 6 点抓手（`⋮⋮`），支持列表内上下丝滑调整独立 `pin_order` 顺序（支持 `.cbx` 归档持久化），横向拉出或拖出面板边界即无缝切换为原生投放。
- **三边磁吸停靠（左 / 右 / 顶部 `58×38` 灵动胶囊）与物理动效升级**：新增顶部停靠横向灵动胶囊、二阶临界阻尼弹簧动画、速度投影甩动吸附、物理像素对齐、连续流体抽屉展开/收起过渡与安全三角悬停走廊，解决靠边展开/收起跳闪与斜向移动误切行问题。
- **跟随输入光标弹出（`FollowCaret`）与多屏热插拔保护**：新增「跟随输入光标」唤起位置（基于 Win32 `GetGUIThreadInfo` / macOS Accessibility / Linux X11，不可用时平滑回退跟随鼠标），并在记住位置模式加入多显示器热插拔自动归位保护。
- **智能融合检索与离线语义洞察**：检索排序融合 Frecency 频次衰减、字段权重与前台应用上下文加权，并引入剪贴板快速连复制去抖合并（`ClipboardCoalescer`）；内置纯离线 Cron 表达式解析、URL 追踪参数一键清理、SQL / cURL / IP / Email 识别、高熵凭据自动脱敏预览（可单条切换明文）与 OTP 验证码超时自动清理。

### ⚡ 性能、内存、磁盘与包体积深度优化
- **Release 体积与依赖瘦身**：启用 `lto = "fat"`、`panic = "abort"` 与分级优化（默认 `opt-level = "z"` + 7 个加解密/图片核心 crate `opt-level = 3`），用 `ureq 3.5` 替换 `reqwest`（Windows 依赖树移除 `tokio`/`hyper`/`h2`），对内嵌 `FiraCode` 字体进行子集化压缩（`-59%`），完整保留代码语法高亮，Windows Release 单文件仅约 `18.4 MiB`。
- **内存与显存分级回收**：全平台接入 `mimalloc` 全局分配器，引入带 `24 条 / 16 MiB` 字节预算与 `window.drop_image` GPU 显存释放的 `BoundedImageLruCache`、64 KB 大文本预览安全切片、以及 `10s / 60s` 分级闲置休眠自动销毁隐藏悬浮窗与待机降频。
- **磁盘空间透明瘦身**：启用 `PRAGMA auto_vacuum = INCREMENTAL` 与设置页一键回收磁盘空间（及存储目录一键打开），新增纯 Rust LZ77 `CXB2` 透明压缩（向后兼容 `CXB1`）与 `> 256 KB` PNG 自动无损 WebP 瘦身。

### 🐛 三端稳定性与细节打磨
- **根治悬浮预览卡片首次选字失效与弹窗外点关闭**：在悬停卡片滑入时原地预激活并聚焦只读文本框、离开回到主面板或隐藏时无感交还焦点，彻底修复 GPUI 异步激活导致首次拖选失效的问题；右键菜单与分组弹窗现支持点击屏幕任意面板外区域立即关闭（即使主窗钉住置顶）；移除大量 `#[cfg(target_os = "windows")]` 平台限制，使 macOS 与 Linux X11 全面共享悬浮预览池化复用、预激活与外点关闭能力。
- **三端平台桥深度加固**：引入 5 角色互斥的 `WindowRoleRegistry` 彻底隔离定格幕布窗与悬浮预览窗；macOS 修复异构多屏（Retina + 外接 1x）缩放偏差与 `NSDraggingSession` 生命周期保护；Linux X11 安装 `XSetErrorHandler` 防已关闭窗口崩溃、持久复用 X11 连接消除高频轮询握手开销、修复保密剪贴板无所有者时的阻塞，并为悬浮/托盘/贴纸窗补齐 `SKIP_TASKBAR` / `SKIP_PAGER`。

---

### ✨ What's New & Interaction Upgrades (English)
- **Cross-Platform Native Drag-Out & Independent Pinned Drag Reordering**: Grab any clip row's leading icon/thumbnail to drag text, images, or files directly into external apps (Windows OLE `CF_UNICODETEXT`/`CF_TEXT`/`CF_OEMTEXT`/`UniformResourceLocator`/`CF_HDROP`, macOS Cocoa `NSDraggingSession`, Linux X11 `XDND v5` with `XdndProxy` negotiation and Wayland fallback). Pinned rows switch to a 6-dot drag grip on hover/hold for vertical `pin_order` reordering (preserved in `.cbx` archives) and seamlessly hand off to native OS drag-out when pulled horizontally or past the panel edge.
- **3-Edge Docking (Left / Right / Top `58×38` Capsule) & Physics Motion**: Added top-edge horizontal docking capsule, critically damped spring transitions, velocity-projected edge flicking, physical-pixel snapping, fluid drawer transitions, and hover-aim safe triangle corridors.
- **Caret-Following Popup (`FollowCaret`) & Multi-Monitor Hot-Unplug Guard**: Added text-caret popup positioning with graceful pointer fallback, plus automatic recentering when a remembered monitor is disconnected.
- **Hybrid Frecency Ranking & Offline Semantic Insights**: Blended frecency decay, field weighting, and foreground-app context boosting with rapid clipboard coalescing; added offline Cron explanations, URL tracker stripping, SQL/cURL/IP/Email insights, Shannon-entropy secret masking with per-item reveal, and OTP auto-expiration.

### ⚡ Performance, Memory, Disk & Binary Size Optimization (English)
- **Lean Release Builds**: Configured `lto = "fat"`, `panic = "abort"`, tiered optimization (`opt-level = "z"` with `opt-level = 3` on crypto/image hot crates), replaced `reqwest` with `ureq 3.5`, and subsetted embedded `FiraCode` fonts (`-59%`) while preserving full `syntect` code highlighting (~`18.4 MiB` Windows release binary).
- **Bounded Memory/VRAM & Tiered Idle Standby**: Enabled `mimalloc`, added `BoundedImageLruCache` (`24` entries / `16 MiB` budget with explicit `window.drop_image` VRAM release), `64 KB` UTF-8-safe preview slicing, and `10s / 60s` tiered idle hibernation.
- **Transparent Disk Slimming**: Enabled SQLite incremental auto-vacuum with one-click disk reclaim and storage-folder reveal, pure-Rust LZ77 `CXB2` blob compression (backward compatible with `CXB1`), and lossless WebP slimming for `> 256 KB` PNGs.

### 🐛 Cross-Platform Stability & Polish (English)
- **Fixed First-Drag Text Selection in Hover Preview & Outside-Click Dismissal**: Pre-activates the hover preview popup in-place on pointer entry and smoothly restores main-panel focus on return/hide, eliminating GPUI's first-drag selection cancellation; context menus and group popovers now dismiss immediately on any outside click even when pinned; replaced Windows-only gating with runtime capability checks so macOS and Linux X11 share hover pooling, pre-activation, and outside-click dismissal.
- **Hardened Windows / macOS / Linux Native Bridges**: Added 5-role `WindowRoleRegistry` isolation, macOS mixed-DPI multi-monitor scaling & safe `NSDraggingSession` lifetime handling, and Linux X11 `XSetErrorHandler`, persistent shared X11 connection pooling, non-blocking confidential marker checks, and `SKIP_TASKBAR`/`SKIP_PAGER` window hints.

## [v0.5.0] - 2026-12-03

### ✨ 新功能与架构升级
- **自由选择复制（静默不入历史）& 悬停预览窗自由调高记忆**：简洁模式悬停预览、双栏右侧预览、图片 OCR 结果区与桌面便签均支持像浏览器一样鼠标拖选局部文字（配备清晰蓝色选区高亮），点击「复制选中」或按 `Ctrl/Cmd+C` 静默写入系统剪贴板供直接粘贴，绝不污染历史记录或触发列表跳动；悬停预览窗新增底部拖拽调高把手（`160–560px`），松手自动持久化记忆、双击一键恢复自适应高度。
- **主面板单/双栏宽高独立记忆**：自由拖拽调整主面板高度以及单栏/双栏各自的宽度后自动静默落盘记忆，重启、收起再唤起、胶囊展开/折叠与单双栏切换下均保持自定义尺寸。
- **聊天软件图片智能归类、自动 OCR 与 5 重防 OOM 护栏**：在微信、QQ、飞书、钉钉、Telegram 等聊天软件中复制的单张图片路径自动归类为「图片」入库（展示真实缩略图、大图预览、缓存清理不失效、以图片形态直贴并自动离线 OCR），同时自动过滤系统资源管理器（`Explorer` / `Finder`）的大批量文件复制搬运操作以防污染历史；内置 `16 MiB` 体积上限、解码前 `25 MP` / `128 MiB` 压缩炸弹拦截、非 PNG 超大图 `2560px` 智能等比瘦身、Windows WinRT 长图缩放 + EXIF 旋正与主动工作集内存回收。
- **启动 + 每 6 小时自动周期更新检测 & macOS Intel (`x86_64`) 签名发版**：后台更新升级为启动 15 秒首查（开机网络未就绪 3 分钟重试）+ 每 6 小时周期复查；GitHub Release 同步产出 Apple Silicon (`macos-aarch64`) 与 Intel 64 位 (`macos-x86_64`) 双架构 `.zip` / `.dmg` 及完整 Ed25519 签名清单。
- **MIT 公理设计架构重构与自动化契约门禁**：将三端平台 FFI 拆分为正交 `windows.rs` / `macos.rs` / `linux.rs` + 编译期 `PlatformFfi` 契约层，将 5,084 行设置中心拆分为 8 个高内聚子模块，建立唯一真源显式输入仲裁状态机 `WindowInputArbiter` 与数据驱动右键菜单；新增自动化架构公理测试、中英 i18n 100% 键对称性测试与 `Ditto.db` `REAL` 浮点列回归测试。

### 🐛 桌面贴纸与深度稳定性根治
- **全面打磨桌面贴纸（Pin to Screen）体验**：新增 `configure_pin_sticker_window()` 去除 Win11 DWM 外围矩形灰框，同时为便签卡片配上紧凑 `16px` 柔和双层环境投影与图片便签全圆角裁切（白底贴在白背景上清晰分层）；改用原生 `WindowControlArea::Drag` 恢复任意贴纸丝滑拖移；移除文本便签嵌套滚动容器彻底修复点击划选乱滚问题，并升级紧凑零描边可点击操作栏。
- **根治图片直贴自回环重复、偶发跳动与白框闪现**：针对 Windows `CF_DIB` / HTML 写回重编码启用短时通配自抑制，彻底消除直贴图片二次录成重复条目的问题；建窗前直接按目标坐标构造 `WindowBounds::Windowed` 消除唤起居中白框闪现；引入 `geom_gen` 代次令牌根治悬停胶囊死锁与动画踩踏；新增受管贴纸 HWND 隔离、实时 DPI 换算、设置页/菜单/文件框/IME 失焦豁免、原生 `SendInput` 原子 `Ctrl+V` + 剪贴板 6 次退避重试、热键 TTL 自愈与剪贴板监听指数退避自恢复。

---

### ✨ What's New & Architectural Overhaul (English)
- **Browser-Like Partial Text Selection Copy (Silent) & Resizable Hover Preview**: Hover previews (including image OCR panes), dual-pane previews, and desktop sticky notes now support mouse drag-selection with clear selection highlights and `Copy Selected` / `Ctrl/Cmd+C` that writes silently without polluting history or jumping the list; added a bottom drag handle (`160–560px`) on hover previews with persistent height memory and double-click auto-reset.
- **Persistent Main Panel Height & Independent Slim/Dual Widths**: Manually resized main panel height as well as separate slim-mode and dual-pane widths are now persisted silently across restarts, hide/show cycles, capsule transitions, and mode switches.
- **Smart IM Image Promotion, Hardened OCR & 5-Layer OOM Protection**: Single local image files copied from WeChat, QQ, Feishu/Lark, DingTalk, Telegram, etc. are automatically promoted into encrypted `Image` clips with thumbnails, image-native pasting, and offline OCR, while OS file manager (`Explorer` / `Finder`) bulk file transfers are skipped to keep history clean. Added `16 MiB` file cap, pre-decode `25 MP` / `128 MiB` decompression-bomb guards, `2560px` smart downscaling for oversized non-PNG photos, WinRT tall-image downscaling + EXIF auto-orientation, and working-set trimming.
- **Startup + 6-Hour Periodic Update Checks & macOS Intel (`x86_64`) Signed Releases**: Upgraded background updates to an initial 15s check (3-minute retry on boot failure) plus 6-hour periodic checks; CI now builds and Ed25519-signs both Apple Silicon (`macos-aarch64`) and Intel 64-bit (`macos-x86_64`) macOS packages.
- **MIT Axiomatic Design Refactor & Automated Contract Gates**: Split platform FFI into orthogonal `windows.rs` / `macos.rs` / `linux.rs` behind `PlatformFfi`, modularized the 5,084-line settings view into 8 cohesive submodules, introduced an SSOT `WindowInputArbiter` state machine and data-driven context menu, and added automated CI contract tests for DAG dependencies, `unsafe` isolation, brand asset SSOT, 100% i18n key/placeholder symmetry, and `Ditto.db` `REAL` regressions.

### 🐛 Pin Sticker & Deep Stability Fixes (English)
- **Polished Pin-to-Screen Desktop Stickers**: Eliminated the Win11 outer grey border via `configure_pin_sticker_window()` while adding soft dual-layer ambient shadows (`16px` margin) and rounded image sticker corners for clear separation over light backgrounds; restored smooth native dragging via `WindowControlArea::Drag`, removed nested scroll containers that caused note selection jumps, and upgraded interactive borderless action controls.
- **Eliminated Image Self-Recapture Duplicates, Window Jumps & White Flashes**: Added wildcard self-write suppression for re-encoded OS bitmap/HTML writebacks; constructed `WindowBounds::Windowed` at target coordinates before showing to eliminate first-frame white flashes; added monotonic `geom_gen` tokens, managed sticker HWND isolation, live per-monitor DPI conversion, blur exemptions for settings/menus/dialogs/IME, atomic Windows `SendInput` `Ctrl+V` with 6x clipboard retry, hotkey TTL self-healing, and exponential-backoff watcher supervision.

## [v0.4.0] - 2026-12-03

### ✨ 新功能与视觉升级
- **桌面贴纸（贴到屏幕 / Pin to Screen）**：支持通过预览底栏「贴到屏幕」、右键菜单或 `Ctrl+T` / `Cmd+T` 将任意图片、文本、代码、文件路径与色卡贴成独立无边框置顶贴纸悬浮在桌面上；支持多张并存、左键盲拖、滚轮缩放（`50%–250%`）、`Ctrl/Cmd+滚轮` 调不透明度（`30%–100%`）、`Ctrl/Cmd+0` 还原、图片悬停底部磨砂胶囊（含一键 OCR 与复制）及双击/`Esc` 关闭，并在常规页开放默认不透明度与关闭行为设置。
- **唤起弹出位置三选一（多屏防越界）**：在「常规与快捷键」新增 **自动贴边 / 跟随鼠标 / 记住上次位置** 三选一卡片，自动感知鼠标所在显示器工作区并防越界裁剪，拖动主面板后自动记住上次坐标。
- **全局等比界面缩放（`90%–150%`）与自定义主题配色**：在「外观与双主题」新增 `5%` 步进全局等比窗口与控件缩放；新增自定义面板底色与主题强调色（支持精选护眼低饱和圆点与 `#HEX` 输入），内置 WCAG 自动对比度保护与 4 级零描边色阶派生。
- **全新高光蓝宝石品牌图标 & 无底框玻璃嵌入悬浮胶囊**：全平台统一升级为高光蓝宝石四叶交叉 X 剪贴板矢量图标（Windows 多尺寸 `.ico` / macOS HIG `.icns` / Linux SVG / 系统托盘 / 应用内 UI），桌面悬浮胶囊同步升级为无底框玻璃封铸嵌入式深浅双色图标。

### 🐛 问题修复与打磨
- **根治长按 `Alt + V` 面板闪烁与 `vvvvvvvv` 漏入搜索框**：重构全局热键状态机抑制 OS `WM_HOTKEY` 自动连发，并在主面板新增热键物理释放守卫，确保主键完全松开后再移交搜索框焦点。
- **精简 Windows 任务管理器进程显示名与设置页排版打磨**：将 Windows 可执行文件描述精简为纯净的 `ClipboardX`；优化「常规与快捷键」三选一卡片与按钮对齐，并同步更新中英双语 README。

---

### ✨ What's New & Visual Polish (English)
- **Pin to Screen (Floating Desktop Stickers)**: Pin any image, text, code snippet, file list, or color swatch as an independent borderless always-on-top desktop sticker via the preview bar, context menu, or `Ctrl+T` / `Cmd+T`. Supports cascading multi-stickers, blind drag, wheel zoom (`50%–250%`), `Ctrl/Cmd+wheel` opacity (`30%–100%`), `Ctrl/Cmd+0` reset, hover frosted toolbar (with one-click OCR & copy), and configurable defaults in General settings.
- **3-Mode Popup Positioning (Multi-Monitor Aware)**: Added **Auto Edge / Follow Cursor / Remember Last** under General & Shortcuts, clamping gracefully inside the active cursor monitor's work area and persisting manual window drags.
- **Global Proportional UI Zoom (`90%–150%`) & Custom Theme Colors**: Added `5%`-step proportional UI/window scaling alongside custom panel background & accent colors (curated eye-care low-saturation presets + `#HEX` input) with automatic WCAG contrast protection and 4-level borderless tonal derivation.
- **Refreshed Sapphire-X Brand Icon & Frameless Glass-Embedded Capsule**: Unified the new high-gloss sapphire-X clipboard icon across Windows multi-size `.ico`, macOS Apple HIG `.icns`, Linux SVG, system tray, and in-app UI, with a frameless glass-embedded icon for the floating desktop capsule.

### 🐛 Bug Fixes & Refinements (English)
- **Fixed Long-Press `Alt + V` Flicker & `vvvvvvvv` Leaking into Search**: Suppressed OS `WM_HOTKEY` auto-repeat during hold sessions and added a physical key-release focus guard so held shortcut keys never leak into the search box.
- **Cleaner Windows Task Manager Process Name & UI Polish**: Simplified the Windows executable `FileDescription` to `ClipboardX`, refined General & Shortcuts card alignment, and updated bilingual README documentation.

## [v0.3.6] - 2026-12-03

### 🐛 问题修复
- **修复 Ditto 迁移读取 `REAL` 浮点列报错**：兼容真实 `Ditto.db` 中 `stickyClipOrder` / `stickyClipGroupOrder` 的 SQLite `REAL` 类型及其他列的动态类型转换（支持 `REAL / INTEGER / TEXT / BLOB / NULL`），并同步识别分组内置顶为收藏；存储页失败状态提示改为红色清晰展示。
- **修复修改快捷键时被无关槽位冲突连坐回滚**：设置快捷键（例如把「全局唤起」改为 `Win + V`）时，仅对当前编辑的槽位做严格冲突校验，不再因其他未修改默认快捷键（如 `Ctrl + Alt + P`）被第三方软件占用而导致保存失败。

---

### 🐛 Bug Fixes (English)
- **Fixed Ditto Migration `Invalid column type Real` Error**: Dynamically read `Main` and `Data` columns via SQLite `ValueRef` (supporting `REAL / INTEGER / TEXT / BLOB / NULL`) to support real-world `Ditto.db` schemas where `stickyClipOrder` and `stickyClipGroupOrder` are `REAL`, and highlighted storage error messages in red.
- **Fixed Unrelated Hotkey Slot Conflicts Blocking `Win + V` Edits**: Strictly validate only the hotkey slot currently being edited so an occupied secondary shortcut (such as `Ctrl + Alt + P`) no longer rolls back saving `Win + V`.

## [v0.3.5] - 2026-12-03

### 🐛 问题修复
- **修复 Linux Wayland（Niri / Hyprland / Sway 等）无法记录剪贴板与连续图片漏录问题**：开启 `clipboard-rs` 的 `wayland` 原生特性，并为 Linux Wayland 会话实现基于原始二进制字节 SHA-256 的变更指纹监听，确保文字、文件与连续复制多张不同 `image/png` 图片均可稳定捕获（Refs #3）。
- **修复底部条目右键菜单「删除条目」被窗口裁切**：改为按实际菜单项数量精确计算高度，并在靠近窗口底部右键时自动向上翻转展开，避免最底部选项被遮挡。
- **修复 macOS `.app` 应用图标缩在左上角异常**：移除 `qlmanage` 缩略图转换，改用符合 Apple HIG 规范居中留白的 `1024×1024` 高清透明 PNG 生成 `.icns` 图标包。
- **修复 Rust 1.100 CI Clippy 门禁**：将 `chunks_exact(2)` 升级为 `as_chunks::<2>().0`，确保全平台零警告通过。

---

### 🐛 Bug Fixes (English)
- **Fixed Linux Wayland Clipboard Capture & Consecutive PNG Detection**: Enabled the `wayland` feature on `clipboard-rs` (`wl-clipboard-rs`) and added a raw-byte SHA-256 fingerprint watcher for Linux Wayland sessions so text, files, and consecutive different `image/png` screenshots are all captured reliably (Refs #3).
- **Fixed Context Menu Clipping on Bottom Rows**: Computed exact menu height from rendered item count and flipped the menu upward automatically near the bottom edge so the "Delete" action is never clipped.
- **Fixed macOS `.app` Icon Scaling & Alignment**: Replaced `qlmanage` SVG rasterization with a centered `1024×1024` transparent PNG following Apple HIG icon padding to generate `AppIcon.icns`.
- **Fixed Rust 1.100 Clippy Gate**: Updated `chunks_exact(2)` calls to `as_chunks::<2>().0` for clean cross-platform CI builds.

## [v0.3.4] - 2026-12-03

### ✨ 新功能与体验优化
- **3 档界面字号设置**：在「外观与双主题」新增 `紧凑 (100%)` / `标准 (112%)` / `舒适大字 (125%)` 预设，联动调整列表行高、正文字号与代码预览区排版，高分屏阅读更轻松。
- **「全部」列表收藏可见性开关**：在「常规」新增「全部列表隐藏已收藏条目」开关（默认开启，关闭后收藏项以金色星标显示在「全部」中），同时满足纯净时间流与全集浏览两种习惯。
- **永不清理策略与加密数据目录入口**：保留天数与最大条数新增「永不清理 / 不限条数」选项；存储页直接展示本地加密数据路径并提供一键「打开目录 / 复制路径」。
- **Ditto 数据库一键迁移 (`Ditto.db`)**：支持自动探测本机 Windows / Microsoft Store 版 Ditto 数据库路径（也支持手动选择 `.db`），以只读方式安全导入文本、富文本、PNG/`CF_DIB` 图片、自定义分组、置顶（收藏）与备注，自动加密并按 SHA-256 幂等去重。
- **浅色主题色阶与阴影精细对齐**：全量对齐 Minimal Light 主题表面色阶与双层环境投影 Token。

### 🐛 问题修复
- **修复 macOS 启动崩溃 (`platform ivar is missing`)**：将系统托盘与全局热键初始化延后至 GPUI 应用事件循环就绪之后执行，避免 `NSStatusBar` 抢先创建普通 `NSApplication` 单例导致 `GPUIApplication` 缺少 `platform` ivar 崩溃退出（Fixes #2）。
- **完善 macOS `.app` 打包签名与系统版本声明**：发布流程新增 `codesign --force --deep --sign -` 整包 ad-hoc 签名与 `LSMinimumSystemVersion (13.0)`，改善 macOS Gatekeeper 首次打开体验。

---

### ✨ What's New & Improvements (English)
- **3-Tier Interface Font Scale**: Added `Compact (100%)` / `Standard (112%)` / `Comfortable (125%)` presets under Appearance, scaling list row heights, titles, preview body, and code blocks together for comfortable HiDPI reading.
- **Configurable Favorites Visibility in "All" Tab**: Added a toggle in General settings to hide or show starred favorites inside the default "All" timeline (enabled by default).
- **Never Auto-Prune & Data Directory Controls**: Added `Never` / `Unlimited` retention options; Storage settings now display the encrypted data directory path with one-click `Open Folder` and `Copy Path` actions.
- **One-Click Ditto Database Migration (`Ditto.db`)**: Automatically detects local Windows / Microsoft Store Ditto databases (or pick any `.db` manually) and performs read-only, SHA-256 deduplicated migration of text, rich text, PNG/`CF_DIB` images, groups, sticky favorites, and quick-paste aliases.
- **Refined Minimal Light Tokens**: Aligned Minimal Light tonal surface palette and ambient shadow tokens across the desktop UI.

### 🐛 Bug Fixes (English)
- **Fixed macOS Launch Crash (`platform ivar is missing`)**: Deferred system tray and global hotkey initialization until after GPUI's native `Application::run` finishes initializing `GPUIApplication`, preventing `tray-icon` from prematurely instantiating a plain `NSApplication` singleton (Fixes #2).
- **Improved macOS App Packaging**: Added ad-hoc deep code signing (`codesign --force --deep --sign -`) and `LSMinimumSystemVersion (13.0)` in `Info.plist` during release builds.

## [v0.3.3] - 2026-12-03

### ✨ 新功能与体验优化
- **软件内更新提示与更新内容展示**：主面板顶栏设置齿轮新增绿色更新提醒点，筛选条下方新增零描边可关闭更新轻提示条；设置中心「关于与更新」旁新增 `NEW` 徽章并展示版本跃迁、发布日期、本次更新内容清单、GitHub Release 外链与「忽略此版本」操作。

### 🐛 问题修复
- **修复更新状态流转与 CI 格式门禁**：下载与验签就绪阶段全程保留更新内容并在清单缺少说明时自动回退读取 GitHub Release 正文；同步修复 `rustfmt` 格式检查。

## [v0.3.2] - 2026-12-03

### ✨ 新功能与体验优化
- **「置顶」全面升级为「收藏」**：筛选标签、右键菜单、预览底栏及设置说明统一调整为「收藏 / 已收藏 / 取消收藏」，条目图标由图钉改为金色星标，与顶栏「窗口置顶」彻底区分。
- **「全部」分类回归纯粹时间流**：「全部」在默认列表（无搜索、无分组）下隐藏已收藏条目，新复制内容始终排在最上方；已收藏条目统一在「收藏」分类中管理。
- **搜索 / 分类 / 分组无缝召回**：在「全部」输入关键词、正则或 `app:` 筛选时仍会召回已收藏条目；切换至文本/图片/代码/颜色/文件分类或自定义分组时保留显示收藏项并统一按时间顺序排列；支持 `type:favorites` / `type:fav` / `type:star` 搜索前缀。
- **自动化 Release Notes**：发布工作流优先读取 `CHANGELOG.md`（缺失时自动按提交分类生成）写入 GitHub Release 与签名更新清单。

## [v0.3.1] - 2026-12-03

### ✨ 新功能
- **Windows 系统快捷键按需覆盖**：支持在设置中心捕获并覆盖 Windows `Win+*` 系统组合键（如 `Win+E` 等），满足自定义呼出习惯。

### 📝 文档
- 补充 Windows 系统快捷键覆盖设计文档与 README 社区链接。

## [v0.3.0] - 2026-11-30

### ✨ 新功能与体验优化
- **智能悬停预览**：简洁模式下支持滑过条目即时悬浮预览，支持滚轮翻阅与快速复制。
- **吸附胶囊与触发模式**：新增右侧贴边胶囊形态、吸附触发切换以及零跳动平滑展开/收起动效。

### 🐛 问题修复
- 修复跨平台 Clippy 检查，将 `set_opened_on_left` 正确限定在 Windows 平台。

## [v0.2.0] - 2026-11-24

### ⚡ 性能优化
- **极致低内存占用**：优化后台常驻内存至约 2.2 MB。

### 🐛 问题修复与体验优化
- 修复离线/在线更新器的代理兼容与回退逻辑。
- 刷新浅色主题与双语 README 宣传视觉展示。

## [v0.1.0] - 2026-11-24

### ✨ 首次发布
- 跨平台离线剪贴板管理工具 ClipboardX 首个开源版本（Windows / macOS / Linux），支持双库全量 SQLCipher 加密、账号保险箱一键连填、拼音/正则/FTS5 多维极速检索、系统原生与离线插件 OCR 以及 `.cbx` 加密归档迁移。
