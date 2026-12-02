# Windows 系统热键按需接管设计规格（Issue #1）

- **日期**：2026-12-03
- **关联 Issue**：[#1 希望可以直接替换win+E快捷键](https://github.com/GXSZone/ClipboardX/issues/1)
- **范围**：增强现有自定义全局热键能力，使 Windows 用户能够在设置页直接录制并绑定被系统占用的 `Win+*` 快捷键（如 `Win+E`、`Win+V`、`Win+D` 等），同时保持普通热键零常驻钩子与零侵入。

---

## 1. 目标与非目标

### 目标
1. **按需无感接管**：所有 3 个全局热键槽位（`toggle` / `compact` / `pause`）优先走原生 `RegisterHotKey`（`global-hotkey`）；仅在 Windows 上原生注册失败 **且** 热键包含 `Win` 修饰键（且不属于安全保留键）时，自动降级至低级键盘钩子（`WH_KEYBOARD_LL`）接管。
2. **默认零额外开销**：默认配置（`Alt+V`、`Ctrl+\`、`Ctrl+Alt+P`）或任意未冲突热键完全不启动钩子线程、不挂载 `WH_KEYBOARD_LL`，保持空闲内存占用不变。
3. **无冲突录制体验**：在设置页点击录制热键期间，Windows 端临时启用短生命周期 `WH_KEYBOARD_LL` 捕获守卫，直接截获 `Win+E` / `Win+V` 等组合键并抑制系统原动作与开始菜单弹出；退出录制、切 Tab、窗口失焦或关窗时立刻摘钩释放。
4. **安全与可逆**：不修改 Windows 注册表，不重启 `explorer.exe`；退出应用或改回其他热键后，系统原生 `Win+E` / `Win+V` 立即恢复。显式拒绝 `Win+L` 与 `Ctrl+Alt+Delete` 等安全保留键。
5. **保持全部现有交互一致**：`SmartHybrid`（短按常驻 / 长按松手隐）、`Toggle`、`HoldToPeek` 以及配置持久化（`AppConfig` 字符串字段）零破坏兼容。

### 非目标与明确边界
- 不对非 `Win` 组合键的第三方软件热键冲突（例如被其他软件占用的 `Ctrl+Alt+A`）执行钩子强抢；这类冲突继续报错提醒用户更换。
- 不绕过 Windows UIPI 安全边界：当 ClipboardX 以普通权限运行且当前前台窗口为管理员权限窗口（如任务管理器、UAC 弹窗）时，系统不会向普通权限进程分发低级键盘钩子事件，在设置页提供低调提示说明即可。
- macOS 与 Linux 继续沿用现有 `global-hotkey` 与 GPUI 窗口录制路径，行为不变。

---

## 2. 架构与模块边界

严格遵循 `AGENTS.md` 六边形 DAG 依赖与 `unsafe` 最小隔离原则（无需新增内部 crate 或外部依赖，直接复用 workspace 现有的 `windows` crate `Win32_UI_Input_KeyboardAndMouse` 与 `Win32_UI_WindowsAndMessaging` 特性）：

```text
crates/clipboardx-platform/src/
├── hotkey.rs                # [#![forbid(unsafe_code)]]
│                            #   - HotkeyModifiers / ParsedHotkey (SSOT 解析与 Win32 VK 映射)
│                            #   - validate_hotkey_policy() (拒绝 Win+L / Ctrl+Alt+Delete)
│                            #   - HookDecisionEngine (纯 Rust 运行时钩子状态机，全平台可单测)
│                            #   - CaptureDecisionEngine (纯 Rust 录制态决策状态机，全平台可单测)
│                            #   - HotkeyService (双通道注册 + 统一 poll_event + is_system_hook_active)
│                            #   - HotkeyCaptureGuard / CapturedHotkeyEvent (公开录制守卫 API)
└── ffi/
    ├── mod.rs               # 原 ffi.rs 迁移而来，保持唯一 unsafe 隔离区职责不变
    └── hotkey_hook.rs       # 仅 Windows 编译；极薄 Win32 WH_KEYBOARD_LL + SendInput 桥接层
                             # 非 Windows 提供零开销空实现桩

crates/clipboardx-app/src/
├── state.rs                 # 暴露 AppRuntime::is_hotkey_hook_active()，复用既有原子替换与回滚
└── settings/mod.rs          # 录制态持有 Option<HotkeyCaptureGuard> + 异步接收 + 失焦/切页自动释放
                             # 快捷键卡片底部按需展示系统接管说明

locales/
├── zh-CN.yml                # 录制提示、安全保留键拒绝提示、系统接管状态说明（中）
└── en-US.yml                # 对应英文文案
```

---

## 3. 核心数据结构与状态机设计

### 3.1 统一热键模型与安全策略（`hotkey.rs`，零 `unsafe`）

- **`HotkeyModifiers`（位掩码，支持 `ctrl` / `alt` / `shift` / `win`）** 与 **`ParsedHotkey { modifiers, code, vk }`**：
  - 统一由 `parse_hotkey_spec(spec: &str) -> Result<ParsedHotkey, PlatformError>` 产出。
  - 同时提供转换为 `global_hotkey::hotkey::HotKey` 的方法，以及标准规范字符串格式化（如 `"Win+E"`、`"Ctrl+Shift+\\"`），消除多处重复解析。
- **策略校验 `validate_hotkey_policy(parsed: &ParsedHotkey) -> Result<(), PlatformError>`**：
  - 禁止 `parsed.modifiers.win && parsed.code == Code::KeyL`（含叠加 `Ctrl`/`Alt`/`Shift` 的 `Win+L` 变体，防止尝试拦截系统锁屏）。
  - 禁止 `parsed.modifiers.ctrl && parsed.modifiers.alt && parsed.code == Code::Delete`（`Ctrl+Alt+Delete` 安全注意序列）。
  - 返回 `PlatformError::Hotkey(...)` 供上层识别并展示友好双语错误。

### 3.2 `HotkeyService` 双通道调度策略

`HotkeyService::register_inner(toggle_spec, compact_spec, pause_spec, strict_all)` 流程：
1. 对 3 个槽位执行 `parse_hotkey_spec` → `validate_hotkey_policy` → 重复键校验（任意两槽位 `HotKey::id()` 相同即拒绝）。
2. 逐槽尝试 `GlobalHotKeyManager::register(hotkey)`：
   - 成功：记入 `registered` 列表（Drop 时统一 `unregister_all`）。
   - 失败：
     - **Windows 且 `parsed.modifiers.win == true`**：记入 `hook_bindings: Vec<HookBinding>`（包含 `HotkeyEventKind`、`modifiers`、`vk`），准备交由 `WinHotkeyHook` 接管。
     - **其他情况**（非 Windows，或不含 `Win` 键的普通热键被第三方软件占用）：
       - `toggle` 槽位或 `strict_all == true` 时：注销已注册热键并立即返回 `Err(PlatformError::Hotkey(...))`。
       - 启动非严格模式下的 `compact`/`pause` 槽位：保持既有宽容策略（跳过该槽位，避免单槽冲突阻断主面板启动）。
3. 若 `hook_bindings` 非空，调用 `ffi::hotkey_hook::WinHotkeyHook::start(hook_bindings)`：
   - 启动成功：保存 `hook: Option<WinHotkeyHook>`，此时 `is_system_hook_active()` 返回 `true`。
   - 启动失败：注销所有已注册热键并返回错误（由 `AppRuntime::update_hotkey` 自动回滚至旧热键）。
4. 若 `hook_bindings` 为空：`hook = None`，不创建后台线程，不挂载 `WH_KEYBOARD_LL`，`is_system_hook_active()` 返回 `false`。
5. `poll_event(&self) -> Option<HotkeyEventKind>`：优先检查 `GlobalHotKeyEvent::receiver().try_recv()`，再检查 `WinHotkeyHook::try_recv()`，返回统一的 `HotkeyEventKind`。

### 3.3 运行时钩子纯状态机 `HookDecisionEngine`

将所有按键判定逻辑放在无 `unsafe` 的 `HookDecisionEngine` 中，接收归一化按键输入 `RawKeyInput { vk, is_key_down, is_injected_self, physical_mods }`，输出 `HookDecision { suppress: bool, send_win_mask: bool, emit: Option<HotkeyEventKind> }`：

1. **自注入放行**：若 `is_injected_self == true`（由 Win32 回调根据 `dwExtraInfo == CLIPBOARDX_MASK_EXTRA_INFO` 判断），立即返回 `suppress = false` 放行。
2. **安全键放行**：若 `physical_mods.win && vk == VK_L` 或 `physical_mods.ctrl && physical_mods.alt && vk == VK_DELETE`，强制放行（`suppress = false`）。
3. **主键 `KEYUP` 配对吞键**：若 `!is_key_down` 且 `vk` 位于 `swallowed_vks` 集合中，移除 `vk` 并返回 `suppress = true, send_win_mask = false, emit = None`（确保前台应用不收到孤立的 `KEYUP`）。
4. **修饰键交叉核验防卡键**：Win32 桥接层在回调中用 `GetAsyncKeyState` 构造当前实时 `physical_mods`（`VK_LWIN|VK_RWIN`、`VK_CONTROL`、`VK_MENU`、`VK_SHIFT`），彻底避免 UAC 弹窗或锁屏丢失 `KEYUP` 导致的假按住卡键。
5. **主键 `KEYDOWN` 命中匹配**：
   - 精确匹配 `binding.vk == vk && binding.modifiers == physical_mods`：
     - 若 `vk` 已在 `swallowed_vks` 中（长按自动重复）：返回 `suppress = true, send_win_mask = false, emit = None`（不重复触发开关）。
     - 首次按下：将 `vk` 加入 `swallowed_vks`，返回 `suppress = true, send_win_mask = true, emit = Some(binding.event)`。
6. **未命中**：放行（`suppress = false`）。

**Win32 桥接层执行顺序（`ffi/hotkey_hook.rs`）**：
- 若 `decision.send_win_mask` 为真，调用 `SendInput` 注入 1 条 `INPUT_KEYBOARD` 记录（`wVk = 0xE8` 微软未分配保留键、`dwFlags = KEYEVENTF_KEYUP`、`dwExtraInfo = CLIPBOARDX_MASK_EXTRA_INFO`），告知 Windows `Win` 键已用于组合快捷键，从而彻底阻止松开 `Win` 键时弹出开始菜单。
- 若 `decision.emit` 有值，执行 `tx.try_send(ev)`（无阻塞，永不卡住钩子）。
- 若 `decision.suppress` 为真，返回 `LRESULT(1)` 吞掉按键；否则调用 `CallNextHookEx`。

### 3.4 录制态纯状态机 `CaptureDecisionEngine` 与瞬时钩子 `HotkeyCaptureGuard`

当用户点击设置页中的某个热键行进入录制态时：
1. **Windows 端**：`SettingsView` 调用 `clipboardx_platform::start_hotkey_capture()`，获得 `HotkeyCaptureGuard`。
   - 后台临时线程挂载 `WH_KEYBOARD_LL`（位于钩子链前端，优先于 `explorer.exe`、旧 `RegisterHotKey` 以及已安装的运行时 `WinHotkeyHook`）。
   - `CaptureDecisionEngine` 处理 `RawKeyInput`：
     - 忽略自注入事件；
     - 放行孤立的已吞 `KEYUP`（与运行时一致，配对吞掉避免泄露）；
     - 仅按修饰键（`Ctrl`/`Alt`/`Shift`/`Win`/`CapsLock`）：直接放行，继续等待主键；
     - 按下 `Esc`（无修饰键）：吞掉并发送 `CapturedHotkeyEvent::Cancelled`；
     - 按下 `Win+L` 或 `Ctrl+Alt+Delete`：**绝不吞键**（放行给系统安全处理），发送 `CapturedHotkeyEvent::ReservedBlocked(spec)`；
     - 按下有效主键：
       - 若为 F1–F12 或包含 `Ctrl`/`Alt`/`Win` 至少一个主修饰键：若含 `Win` 则要求 `send_win_mask = true`，记录 `swallowed_vk`（在 Guard 释放前继续吞掉该键的长按重复与配对 `KEYUP`），吞掉按键并发送 `CapturedHotkeyEvent::Captured(spec)`；
       - 缺少主修饰键（如单独按 `E` 或 `Shift+E`）：记录 `swallowed_vk`、吞掉按键并发送 `CapturedHotkeyEvent::MissingModifier`；
       - 不支持的键码（如多媒体键）：记录 `swallowed_vk`、吞掉按键并发送 `CapturedHotkeyEvent::Unsupported(name)`。
2. **生命周期与失焦收敛**：
   - `SettingsView` 持有 `hotkey_capture_guard: Option<HotkeyCaptureGuard>`，并在开启录制时通过 `cx.spawn` 以 20ms 间隔轻量轮询 `guard.try_recv()`；
   - 当 `hotkey_capture_guard.is_some()` 时，`SettingsView::handle_capture_key_down` 直接跳过录制分支，避免与 Windows 捕获守卫双通道重复处理；
   - 轮询中同时检测窗口是否仍处于焦点（`!window.is_window_active()`）——一旦设置窗口失焦，立刻终止录制并释放 `hotkey_capture_guard`，绝不在后台截获用户在其他窗口的键盘输入；
   - 录制完成、取消、切 Tab、点“恢复默认”或关闭设置窗口时，`hotkey_capture_guard` 置 `None` 或随 `SettingsView` Drop，后台线程收到 `WM_QUIT` 后立即 `UnhookWindowsHookEx` 并 `join()`。
3. **非 Windows 端**：`start_hotkey_capture()` 返回 `None`，`SettingsView` 继续通过现有 `handle_capture_key_down` 录制。

---

## 4. Win32 线程安全与防泄漏保障

- `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` 必须在拥有消息循环的专用线程中调用，且通过 `mpsc::sync_channel(1)` 在 `start()` 返回前确认钩子安装成功或失败（避免“假成功”）。
- 钩子回调的上下文（`HookDecisionEngine` + `Sender`）存放在**钩子线程本地存储（`thread_local!`）**，无需任何跨线程锁（零锁竞争、杜绝死锁、回调耗时微秒级）。
- `WinHotkeyHook` 与 `WinHotkeyCaptureGuard` 均实现 `Drop`：记录钩子线程的 Win32 `thread_id`，`Drop` 时向其发送 `PostThreadMessageW(tid, WM_QUIT, ...)` 并 `join()`，线程退出前执行 `UnhookWindowsHookEx` 并清空 `thread_local!` 状态。
- 生产代码严格遵守零 `unwrap`/`expect`/`panic`，所有 Win32 API 失败路径均转换为 `PlatformError::Hotkey`。

---

## 5. UI 反馈与双语文案

在 `locales/zh-CN.yml` 与 `locales/en-US.yml` 的 `settings.general` 节点下新增/统一以下文案：

| Key | zh-CN | en-US |
| :--- | :--- | :--- |
| `hotkey_err_missing_modifier` | 请搭配 Ctrl / Alt / Win 修饰键或使用 F1–F12 | Combine with Ctrl / Alt / Win, or use F1–F12 |
| `hotkey_err_unsupported` | 不支持的按键：%{key} | Unsupported key: %{key} |
| `hotkey_err_reserved` | %{hotkey} 为 Windows 系统安全保留键，不可替换 | %{hotkey} is reserved by Windows security and cannot be overridden |
| `hotkey_err_conflict` | 快捷键冲突或已被其他软件占用（%{reason}） | Shortcut conflict or already claimed by another app (%{reason}) |
| `hotkey_system_hook_active` | 已按需启用系统级 Win 热键接管（前台为管理员窗口时受系统权限限制） | System-level Win hotkey override active (subject to Windows UIPI on elevated apps) |

**视觉表现（遵循 `AGENTS.md` 零描边色阶规范）**：
- `hotkey_system_hook_active` 仅在 `self.runtime.is_hotkey_hook_active()` 为 `true` 时显示于快捷键卡片底部，字号 `10px`、行高 `13px`、颜色 `palette.text_muted`，无边框、无多余弹窗或额外设置项。

---

## 6. 测试与验收计划

### 自动化单元测试（全平台 `cargo test --workspace`）
1. **解析与策略测试（`clipboardx-platform::hotkey::tests`）**：
   - 覆盖 `Win+E`、`Win+V`、`Win+Shift+E`、`Alt+V`、`Ctrl+\`、`F9`、`Ctrl+PageDown` 的正向解析与 `vk` 映射；
   - 验证 `Win+L`、`Ctrl+Win+L`、`Shift+Win+L`、`Ctrl+Alt+Delete` 被 `validate_hotkey_policy` 拒绝；
   - 验证 `Win+E` / `Win+V` 允许通过策略校验。
2. **运行时钩子状态机测试（`HookDecisionEngine`）**：
   - `Win+E` 首次按下 → `suppress=true, send_win_mask=true, emit=Some(TogglePanelPressed)`；
   - `Win+E` 长按自动重复 → `suppress=true, send_win_mask=false, emit=None`；
   - `E` 抬起 → `suppress=true, send_win_mask=false, emit=None`；
   - 自注入掩码事件 → 直接放行 `suppress=false`；
   - `Win+L` / `Ctrl+Alt+Delete` → 直接放行 `suppress=false`；
   - 非匹配组合键（如 `Win+R` 当仅绑定 `Win+E` 时）→ 放行 `suppress=false`；
   - 模拟 UAC 丢失 `KEYUP` 后再按普通 `E`（此时 `physical_mods` 为空）→ 正常放行，不卡键。
3. **录制状态机测试（`CaptureDecisionEngine`）**：
   - 单按 `Win` 忽略放行；
   - `Win+E` 输出 `Captured("Win+E")` + `suppress=true, send_win_mask=true`；
   - `Esc` 输出 `Cancelled` + `suppress=true`；
   - 裸按 `E` 输出 `MissingModifier` + `suppress=true`；
   - `Win+L` 输出 `ReservedBlocked("Win+L")` + **`suppress=false`**。

### 编译与静态检查门禁
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace`

### Windows 实机验收清单
1. 默认配置（`Alt+V`）启动后，设置页不显示“系统级接管”提示，系统 `Win+E` 正常打开文件资源管理器。
2. 设置页点击“全局唤起 / 隐藏”并按下 `Win+E`：不弹出文件资源管理器、不弹出开始菜单，槽位保存为 `Win+E`，底部出现低调接管提示。
3. 切到任意普通桌面窗口按 `Win+E`：ClipboardX 面板正常唤起/隐藏，不打开资源管理器，不弹开始菜单；SmartHybrid 短按常驻 / 长按松开 `Win` 自动隐藏均生效。
4. 同样测试 `Win+V` 录制与触发；测试 `Win+L` 不被拦截且给出友好提示。
5. 重启 ClipboardX 后 `Win+E` 仍直接生效；点击“恢复默认”改回 `Alt+V` 后，立即按 `Win+E` 恢复打开文件资源管理器。
