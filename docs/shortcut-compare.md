# 终端快捷键系统一手源码对比：dorat vs Ghostty vs iTerm2

本文基于仓库内三份一手源码，系统对比 **dorat**、**Ghostty** 与 **iTerm2** 的快捷键架构、配置模型、事件分发链路、终端按键协议、11 项高优核心能力、全量默认键位及平台差异，并结合 dorat 的产品定位给出分级演进建议。

所有结论、动作计数、默认键位、平台差异与源码行号均核对自一手源码文件，不依赖二手记忆或过期文档；核验过程中发现的源码小缺陷、重复绑定、迁移变更与注释滞后均集中标注。

---

## 目录

- [1. 调研基线与范围说明](#1-调研基线与范围说明)
- [2. 核心结论与设计哲学总览](#2-核心结论与设计哲学总览)
- [3. 11 项高优核心能力专项深度对比](#3-11-项高优核心能力专项深度对比)
- [4. 快捷键系统架构深度对比](#4-快捷键系统架构深度对比)
- [5. 全量功能与默认快捷键分域对比](#5-全量功能与默认快捷键分域对比)
- [6. 差异分析与 dorat 演进建议](#6-差异分析与-dorat-演进建议)
- [7. 核心源码参考索引](#7-核心源码参考索引)

---

## 1. 调研基线与范围说明

| 维度 | dorat | Ghostty | iTerm2 |
| --- | --- | --- | --- |
| 源码路径 | 仓库根目录（`crates/`、`web/`） | `3rd/ghostty/` | `3rd/iTerm2-master/` |
| 版本基线 | `v0.1.13`（`Cargo.toml:16`） | `1.4.1-dev`（`build.zig.zon:3`，`.minimum_zig_version = "0.17.0"`） | `3.7-dev`（`version.txt:1` 为 `3.7.%(extra)s`） |
| Git HEAD | `8752669` | `90c60853d`（tag `tip`，`prep for libghostty dev branch`） | 无独立 Git 元信息（源码快照目录） |
| 实现语言与 GUI 壳 | Rust + Metal / DirectX 11 + Web (`xterm.js`) | Zig Core + Swift/AppKit (macOS) / GTK + libadwaita (Linux) | Objective-C / Swift + AppKit (macOS) |
| 覆盖平台范围 | **macOS / Windows / Web** | **macOS / Linux**（含 Wayland / X11 协议差异） | **macOS** |
| 底层 VT / 键码引擎 | `libghostty-vt`（`vt-1.1.0`） | 内置 Zig `src/input/` | 内置 `VT100Terminal` + 多套 `iTerm*KeyMapper` |

### 状态与符号图例

本文表格统一使用以下状态标签，明确区分能力边界：

- **默认绑定**：开箱即有默认快捷键（或默认鼠标/菜单键位）。
- **可配置但默认未绑**：代码或动作枚举已支持，但默认配置未绑定键位。
- **仅菜单或 UI**：功能存在，但仅可通过菜单点击、右键菜单、Popover 或工具栏按钮触发，无快捷键。
- **未实现**：当前源码基线无对应功能或动作定义。
- **`[P]`**（Ghostty 专有）：默认绑定带有 `performable:` 标志（动作实际执行成功才消费输入，且不会写入 `reverse` 菜单标签映射表）。
- **`[ALT]`**（iTerm2 菜单专有）：`MainMenu.xib` 中按住 `Option` 展开的备选菜单项（alternate menu item）。

---

## 2. 核心结论与设计哲学总览

### 产品定位一句话对比

- **dorat**：专为 Coding Agent 与远程开发打造的 `< 6 MB` Rust 原生 GPU 终端（无 Electron / Chromium），以 **27 个固定高频动作 + 单锁 7 层状态机 + `libghostty-vt`** 实现极简低干扰输入体验，将核心复杂度让渡给 Agent 状态感知、Workspace 与 SSH/Tunnel 远程工作流。
- **Ghostty**：以 **Zig 统一 Core + 声明式 `keybind` DSL（89 动作）** 为核心的现代跨平台原生终端，通过正交前缀标志（`all:` / `global:` / `unconsumed:` / `performable:`）、多键序列、`chain=` 链式动作与 Key Table 模态栈提供极强的可组合性，但刻意不内置图形化快捷键编辑器。
- **iTerm2**：macOS 生态历史最深厚的功能集大成终端，依赖 **四层异构配置存储 + 79 个 `KEY_ACTION` + `sendEvent:` 9 层分发** 支撑极高定制自由度、Vim Copy Mode、Pointer Actions、Python API 按键拦截与内置 AI 套件，同时背负可观的历史包袱与维护复杂度。

### 核心架构维度全景总表

| 架构维度 | dorat（v0.1.13） | Ghostty（1.4.1-dev） | iTerm2（3.7-dev） |
| --- | --- | --- | --- |
| 可配置动作总数 | **27** 个（`KeyActionId::ALL`，`keybindings.rs:51`） | **89** 个（`Binding.Action`，`Binding.zig:303-1007`） | **79** 个有效编号 `0..78`（`KEY_ACTION`，`iTermKeyBindingAction.h:39-119`，另含 `INVALID = -1`） |
| 配置形态 | 单一 `config.toml` `[keybindings]` + Settings UI 录制器 | 纯文本 `keybind = ...` DSL（支持 `clear` 清空与空值复位） | 四套异构存储：plist（全局/预设/弃用）、`.dict`（Copy Mode）、`.xib`（`MainMenu` 140+ 项）、`UserDefaults`（Leader/重映射/切换修饰） |
| DSL / 分层覆盖 | 扁平键值表（无预设、无 Profile 级覆盖、无条件规则） | 统一 `Set` 树 + 4 个触发前缀 + `chain=` + 命名表（可覆写菜单） | Global Key Map < Profile Key Map；`sendEvent:` 层在菜单之前，天然覆写 `keyEquivalent` |
| 多键序列与模态 | 均未实现（仅单和弦 `{mods, key}`；UI 模态为硬编码状态机） | 树状多键序列（`>`）+ `chain=` + 嵌套/一次性 Key Table 栈（上限 8） | 单级 `Leader` 前缀键（`1 << 24`）+ `KEY_ACTION_SEQUENCE` + 69 条 Vim Copy Mode + Hint 跳转模式 |
| 全局热键 / 下拉终端 | 未实现（无 `RegisterHotKey` / Quick Terminal） | `global:`（macOS `CGEventTap` / Linux Wayland `vicinae-hotkey-v1` 或 XDG Portal）+ Quick Terminal（仅 Wayland） | `iTermAppHotKey` + 独立 Profile Hotkey Window + Double-tap Modifier（默认全部关闭） |
| 终端按键编码协议 | `libghostty-vt` 支持 Kitty CSI u、`modifyOtherKeys`、DEC 2004；**强制关闭 `WIN32_INPUT`** | 内置编码器：Kitty > `win32-input-mode`（9001）> `modifyOtherKeys` mode 2 / `fixterms` | Kitty 5-flag 最高优先级 > `Standard` / `CSI u` / `modifyOtherKeys 1 & 2` / `Raw` + tmux `-CC` 委托 |
| 跨平台与远程/Web | macOS + Windows 共享 27 动作机制；**Web 独立**（仅硬编码 `Alt+Shift+T` + 移动虚拟键盘） | macOS + Linux（GTK/libadwaita）共享 Core，但菜单同步与平台特有动作差异明显 | 仅 macOS（支持 Remote Preferences 同步与 tmux `-CC` 集成） |
| AI / Agent 协同 | 聚焦 **OSC 7501 / 9;4 / 133** 实时识别 9 大 Agent 状态与图标动画；无专有 AI 聊天/热键 | 未内置 AI 聊天或 Agent 热键 | 内置 AI 聊天、Inline Chat、输出解释与命令补全等 6 项默认快捷键 |
| 物理键 vs 逻辑键 | macOS 物理 `keyCode` 优先、回退字符；Windows 仅映射 `VK_*`；Web 走 `xterm.js` | `Binding.Set.getEvent` 物理键永远优先于 UTF-8 / 未移位码点 | 默认按字符/逻辑键匹配；开启 `LanguageAgnosticKeyBindings` 后优先 `virtualKeyCode` |
| 代码与维护负担 | 极轻（单文件 `< 6 MB`；无脚本引擎、无分屏） | 适中（核心集中于 Zig，双平台原生壳轻量同步） | 极重（仅 Keyboard / CopyMode / Hotkey 核心文件即 `> 15,000` 行） |

---

## 3. 11 项高优核心能力专项深度对比

本节针对终端快捷键决策中最关键的 11 项能力，先给出全景对比矩阵，再逐项展开三端一手源码证据与行为边界。

### 11 项核心能力总对比矩阵

| # | 能力项 | dorat（v0.1.13） | Ghostty（1.4.1-dev） | iTerm2（3.7-dev） |
| --- | --- | --- | --- | --- |
| 1 | **任意组合键映射** | **受限支持**：仅可映射至 27 个固定动作；不支持 `key-remap`、自定义动作 | **完整支持**：自由修饰组合 + `key-remap` 单向修饰重映射 + 覆写系统菜单（不支持 `fn`/Globe） | **完整支持**：自由修饰组合 + 7 键全局重映射（含 `Fn`）+ 覆写菜单 |
| 2 | **发送自定义控制字符** | **未实现** | **完整支持**：`text:` / `csi:` / `esc:` / `cursor_key:` | **完整支持**：`TEXT` / `HEX_CODE` / `ESCAPE_SEQUENCE` / `VIM_TEXT` / 5 档 Escaping |
| 3 | **多级组合键** | **未实现**（仅单和弦） | **完整支持**：树状嵌套 `trigger>trigger`，无长度/超时硬限 | **部分支持**：仅单级 `Leader` 前缀键（非任意树状多级序列） |
| 4 | **模态键盘映射** | **未实现**（仅 UI 录制/菜单/弹窗状态机） | **完整支持**：命名 Key Table 栈（上限 8，支持 `_once` 与出栈控制） | **内置固定模态**：Vim Copy Mode（69 条 `.dict`）+ Hint 跳转模式（无通用自定义表栈） |
| 5 | **单键执行多个动作** | **未实现** | **完整支持**：`chain=<action>`（1.3.0+，可跨表挂载最近绑定） | **完整支持**：`KEY_ACTION_SEQUENCE = 66` |
| 6 | **按应用或会话动态映射** | **未实现**（仅前景模态/Popover 拦截，无会话/Profile 级映射） | **有限条件支持**：`performable:` / `unconsumed:` / Key Table；无 per-app 或 per-profile 规则 | **完整支持**：Profile Key Map + Automatic Profile Switching + 6 档 `ApplyMode` + `MainMenuMangler` |
| 7 | **自定义程序逻辑** | **未实现** | **未实现**（89 动作不含 `exec` / 脚本动作；macOS 仅被动暴露 App Intents） | **完整支持**：`INVOKE_SCRIPT_FUNCTION` + Python API `KeystrokeMonitor` / `KeystrokeFilter` + Coprocess |
| 8 | **物理键位映射** | **部分实现**：macOS `keyCode` 优先、回退字符；Windows 映射 `VK_*` 非扫描码 | **完整支持**：`event.key`（W3C 物理键）永远优先于 Unicode / 未移位码点 | **可选支持**：默认关闭；开启 `LanguageAgnosticKeyBindings` 后优先 `virtualKeyCode` |
| 9 | **鼠标功能映射** | **固定行为**：`url_click_mode`、`Shift` 绕过 TUI、拖拽自动复制、右键菜单（无自定义绑定表） | **配置枚举**：`copy-on-select`、`right-click-action`、`middle-click-action`、`mouse-shift-capture` 等 | **完整自定义**：`DefaultPointerActions.plist` + 按键/手势自定义表 + Semantic History + Smart Selection |
| 10 | **GUI 快捷键配置** | **内置轻量 UI**：录制器、冲突替换弹窗、单键/全量重置；无搜索与导入导出 | **无内置 GUI 编辑器**：仅 `open_config` 打开配置文件 + 命令面板展示标签 | **完整 GUI**：可视化增删改、Presets、JSON 导入/导出、Settings 搜索索引、迁移弹窗 |
| 11 | **macOS 原生操作习惯** | **基础原生**：动态 `NSMenu`、禁 `ApplePressAndHoldEnabled`、禁自动全屏；缺 `Cmd+H`/`Cmd+~`/手势/Option-as-Alt | **深度原生**：动态同步菜单 + `macos-option-as-alt` 自动判断 + Natural Text Editing + Secure Input + `macos-shortcuts` | **最深原生**：完整 `MainMenu.xib`（140+ 项）+ Secure Input 本地兜底 + 三指手势 + 可选重音菜单 |

---

### 3.1 任意组合键映射

- **dorat**
  - **可配置边界**：`KeyBinding` 为固定单和弦结构 `{ mods: KeyMods, key: KeyCode }`（`crates/dorat-core/src/keybindings.rs:521-525`），仅允许绑定到 **27** 个硬编码 `KeyActionId`（`keybindings.rs:10-80`）。支持 TOML 设为 `""` 永久解绑并跨重载保留（`keybindings.rs:536-539, 703-706`；`crates/dorat-core/src/config.rs:1364-1365, 1722-1725`）。
  - **别名与等价回退**：解析支持 `cmd/command/super/meta/win/⌘`、`ctrl/control/⌃`、`alt/option/opt/⌥`、`shift/⇧` 及常见键名别名（`keybindings.rs:451-509, 656-688`）。`match_binding` 与 `find_conflict` 通过 `canonical_equiv()` 处理等价键（`Cmd/Ctrl++` 或 `Shift+=` ↔ `=`、`NumpadAdd` ↔ `=`/`+`、`NumpadSubtract` ↔ `-`、`Numpad0` ↔ `0`，`keybindings.rs:510-517, 845-929`）。
  - **覆盖与重映射能力**：macOS 通过 `performKeyEquivalent:` 拦截含 `Cmd/Ctrl/Alt` 的键位并覆盖自身动态菜单；Windows 无菜单表，仅显式保留 `Alt+F4` 走 `WM_CLOSE`（`crates/dorat-gui/src/windows/window.rs:2140-2144, 2198-2206`）。**不支持**修饰键互换重映射（如 `ctrl=super`），也无法在 `config.toml` 控制 Web 客户端。
- **Ghostty**
  - **自由组合与特殊键**：DSL 为 `[flag:...]trigger[>trigger...]=action[:param]`（`3rd/ghostty/src/input/Binding.zig:74-213`），修饰键别名 `shift`、`ctrl`(`control`)、`alt`(`opt`/`option`)、`super`(`cmd`/`command`)，顺序无关但禁止重复；**不支持 `fn`/Globe**（`3rd/ghostty/src/config/Config.zig:1650-1665`）。`=` 本身可作触发键（如 `==action`、`=+ctrl`，`Binding.zig:101-125`）；`+` 通过空分段解析为 Unicode `'+'`（`Binding.zig:1808-1812`）。
  - **覆盖系统/保留键与重映射**：`MenuShortcutManager.performGhosttyBindingMenuKeyEquivalent` 通过 `menuItemsByShortcut` 索引，允许用户绑定覆盖 `MainMenu.xib` 硬编码的 `Cmd+H` 等系统菜单键（`3rd/ghostty/macos/Sources/Ghostty/Ghostty.MenuShortcutManager.swift:38-51`）。`key-remap = from=to` 支持应用级单向修饰键重映射，含左右侧区分（如 `left_control=right_alt`，`Config.zig:1943-1987`）。
- **iTerm2**
  - **自由组合与覆盖菜单**：`sendEvent:` 分发顺序中，用户 **Profile Key Map / Global Key Map**（`iTermApplication.m:562-580`）严格早于 AppKit 菜单 `keyEquivalent`（`iTermApplication.m:970`），天然可覆盖菜单键位（`iTermUndoCloseShortcutChangeWarning.swift:9-11` 亦明示）。
  - **全局修饰键重映射**：支持 `Left/Right Control`、`Left/Right Option`、`Left/Right Command`、`Fn` 共 **7 键互换**（`iTermModifierRemapper.h:12-18`、`KeysPages.swift:89-151`）；默认全局启用 `kPreferenceKeyRemapModifiersGlobally = @YES`（`iTermPreferences.m:904`），非 Secure Input 走 `CGEventTap` 预重映射，Secure Input 下回退至 `eventByRemappingForSecureInput:`（`iTermApplication.m:856-872, 907`）。

### 3.2 发送自定义控制字符

- **dorat**：**未实现**。`KeyActionId` 与 `config.toml` 不提供发送任意文本、十六进制字节、ESC 或 CSI 序列的动作（无 `text:` / `csi:` / `esc:`）。
- **Ghostty**：**完整支持**（`3rd/ghostty/src/input/Binding.zig:322-337`）。
  - `text:<str>`：使用 Zig 字符串字面量语法（如 `text:\x15` 发送 `Ctrl+U`、`text:\x01` 发送行首）。
  - `csi:<str>`：发送 CSI 序列（不含前缀 `ESC [`，如 `csi:A`、`csi:0m`）。
  - `esc:<str>`：发送转义序列（不含前缀 `ESC`，如 `esc:b`、`esc:f`）。
  - `cursor_key:<normal|application>`：按当前终端 cursor key mode 分派不同转义序列。
- **iTerm2**：**完整支持**（`sources/Keyboard/iTermKeyBindingAction.h:20-26, 50-52, 78, 103, 116`；`iTermKeyBindingAction.m:268-295`）。
  - 提供 `KEY_ACTION_ESCAPE_SEQUENCE(10)`、`KEY_ACTION_HEX_CODE(11)`、`KEY_ACTION_TEXT(12)`、`KEY_ACTION_SEND_C_H_BACKSPACE(16)`、`KEY_ACTION_SEND_C_QM_BACKSPACE(17)`、`KEY_ACTION_VIM_TEXT(38)`、`KEY_ACTION_VIM_TEXT_NO_BROADCAST(76)`、`KEY_ACTION_SEND_SNIPPET(63)`、`KEY_ACTION_COMPOSE(64)`、`KEY_ACTION_SEND_TMUX_COMMAND(65)`。
  - 配套 **5 档转义模式** `iTermSendTextEscaping`：`None` / `Compatibility` / `Common` / `Vim` / `VimAndCompatibility`（`iTermKeyBindingAction.h:20-26`）。

### 3.3 多级组合键（Chords / Key Sequences / Leader 键）

- **dorat**：**未实现**。`KeyBinding` 仅能描述单次修饰键 + 主键的和弦（`keybindings.rs:521-525`），无序列缓冲、无超时状态机、无 Leader 键。
- **Ghostty**：**完整树状多级序列**。
  - 语法 `ctrl+a>n=new_window`，内部以树状嵌套 `Binding.Set`（`.leader: *Set` 节点，`Binding.zig:2161-2167`）存储，**无硬编码长度或超时限制**（`Config.zig:1680-1686`）。
  - 匹配失败时：若当前层存在 `catch_all=ignore` 则丢弃整个序列，否则将暂存的前缀按键编码全部 flush 给 PTY（`3rd/ghostty/src/Surface.zig:3062-3074`）。
  - `end_key_sequence` 动作可仅 flush 前缀键而不发送触发结束的末键（`Binding.zig:941-948`）。
  - 限制：`global:` 与 `all:` 禁止用于多键序列（`Binding.zig:195`），且多键序列不会写入 `reverse` 菜单映射表（`Binding.zig:2126-2130`）。
- **iTerm2**：**仅支持单级 `Leader` 前缀键**。
  - 读取 `UserDefaults[@"Leader"]`（默认 `nil`，`iTermKeyMappings.m:123-139`）；`handleLeader:`（`iTermApplication.m:583-616, 783`）命中时翻转 `_leader` 状态，为下一按键附加 `iTermLeaderModifierFlag = 1 << 24`（`iTermKeystroke.h:13`）后重新 `sendEvent:`。
  - 本质是单个修饰位切换而非任意深度序列树，无法表达 `a>b>c` 三级及以上前缀链。

### 3.4 模态键盘映射（Modal Keymaps）

- **dorat**：**未实现自定义模态键表**。仅在 `WindowSessionView::handle_key_down_at`（`crates/dorat-client/src/view_input.rs:795-1105`）中硬编码了 UI 状态拦截层（快捷键录制器、内联重命名/文本框、前景模态窗、右键菜单、Popover），面向终端本身的模态映射（如 Copy Mode / Resize Mode）均不存在。
- **Ghostty**：**完整自定义 Key Tables（1.3.0+）**。
  - 配置语法 `<table>/<binding>`（`<name>/` 清空该表），运行时维护 `keyboard.table_stack`，硬上限 `max_active_key_tables = 8`（`3rd/ghostty/src/Surface.zig:62`）。
  - 查找顺序（`Surface.zig:3050-3099`）：**活动 Key Sequence → 内层到外层 Key Table 栈 → 默认根 Set**。
  - 控制动作（5 个）：`activate_key_table:<name>`、`activate_key_table_once:<name>`（触发任一非 `catch_all` 绑定即自动出栈）、`deactivate_key_table`、`deactivate_all_key_tables`、`end_key_sequence`。禁止将已位于栈顶的同名表重复入栈，但允许 `A -> B -> A` 交替嵌套（`Config.zig:1918-1922`）。
  - 虽无内置硬编码 Copy Mode，但可借助 Key Table 原生组装 Vim-style Copy Mode 或 tmux 前缀模式。
- **iTerm2**：**内置固定模态，无通用自定义表栈**。
  - **Vim-style Copy Mode**：`Cmd+Shift+C`（`MainMenu.xib:587`）或配置 `Shift + 方向/PageUp/Down/Home/End` 自动进入（`iTermCopyModeHandler.m:213-267`）。键位优先读 `Application Support/CopyModeKeyBindings.dict`，否则加载内置 `OtherResources/iTermCopyModeKeyBindings.dict`（**69 条绑定**），支持数字 count 前缀（`1-9` 与 `0`）且保留全部含 `Cmd` 的键不拦截（`iTermCopyModeHandler.m:203-211`）。
  - **Hint 跳转模式**：`iTermShortcutNavigationModeHandler`（`iTermCopyModeHandler.m:615-645`），由 `Opt+Cmd+Shift+O`（Pick Result to Open，`MainMenu.xib:929`）触发。

### 3.5 单键执行多个动作

- **dorat**：**未实现**。`match_binding` 返回单个 `Option<KeyActionId>`（`keybindings.rs:845-907`），无组合动作或宏机制。
- **Ghostty**：**完整支持 `chain=<action>`（1.3.0+）**。
  - 通过 `Binding.Set.LeafChained` 将追加动作挂载到最近一次定义的绑定（根表或命名表均可，由 `Keybinds.chain_target` 跨表跟踪，`Config.zig:6718-6722, 7577-7592`；测试见 `Binding.zig:3905-3906, 4927-4943`）。
  - 限制：`chain=` 行禁止携带 flag 前缀（`Binding.zig:128-129`），且不写入 `reverse` 菜单映射表。
- **iTerm2**：**完整支持 `KEY_ACTION_SEQUENCE = 66`**。
  - 见 `sources/Keyboard/iTermKeyBindingAction.h:106`；参数保存子动作序列化列表，在 `iTermKeyBindingAction.m:478-484` 通过 `keyBindingActionsFromSequenceParameter` 还原为多条 `iTermKeyBindingAction` 并以 `", then "` 拼接显示名称。

### 3.6 按应用或会话动态映射

- **dorat**：**未实现会话/Profile/应用级键位映射**。`keybindings` 是全局单一本地表，既不在远程同步协议 `RemoteHostConfigPatch` 中，也不随 SSH 主机或当前前景 TUI 切换（唯一动态语义是 `Copy` 绑在裸 `Ctrl+C` 且无选区时回退发 SIGINT，`view_input.rs:1072-1086`；以及前景 UI 模态/Popover 临时吞键，`view_input.rs:970-1062`）。
- **Ghostty**：**有限条件动态，无 per-app / per-profile 键表**。
  - `src/config/conditional.zig:9-60` 的条件配置键 `Conditional.Key` 当前仅面向枚举状态（如 `theme` 的 `light`/`dark`），不支持按前景进程名、SSH 主机或会话切换 `keybind`。
  - 通过运行期条件机制部分缓解冲突：`performable:` 依据目标动作是否实际可执行（如当前是否有选区、是否处于查找态）决定是否消费按键（`Surface.zig:3212-3220`）；`unconsumed:` 同时执行动作并转发按键至 PTY（`Surface.zig:3137-3146`）；`key_table` 可手动切模态。
- **iTerm2**：**完整会话与上下文动态映射**。
  - **Profile 级 Key Map 覆盖 Global Key Map**：`remapEvent:` 先查当前会话 Profile Key Map，未命中再查 Global Key Map（`iTermKeyMappings.m:40-57`）。
  - **Automatic Profile Switching**：可根据 hostname、路径或自定义表达式自动切换 Profile（`AutomaticProfileSwitchingSession.swift:12, 67`；`PTYSession.m:9184, 20757, 21092, 21118`），从而间接实现按 SSH 主机/目录动态切换键位表。
  - **6 档作用范围 `iTermActionApplyMode`**：`Current` / `All` / `Unfocused` / `AllInWindow` / `AllInTab` / `Broadcasting`（`iTermKeyBindingAction.h:28-35`）；文本框聚焦时自动禁用发文本型与导航键映射（`iTermApplication.m:562-580`）。
  - **按会话类型动态切换菜单**：`MainMenuMangler.swift:245-356` 在活跃会话为 Web 浏览器会话且插件启用时，插入 `Web` 菜单并临时清空冲突的终端键位（`Cmd+L`/`[`/`]`/`R`/`Y`），切回终端时恢复。

### 3.7 自定义程序逻辑

- **dorat**：**未实现**。无脚本引擎、无自定义 Shell 命令绑定动作、无按键钩子或 Coprocess。
- **Ghostty**：**未实现按键触发外部脚本/命令**。
  - 检索 `src/input/Binding.zig` 全部 89 个动作，`Binding.Action` 中**不存在** `exec`、`shell`、`subprocess` 或 `script` 类动作（仅能通过 `text:`/`csi:`/`esc:` 向当前 PTY 写入输入）。
  - macOS 端提供 `KeybindIntent`（Apple Shortcuts App Intents，`macos/Sources/Features/App Intents/KeybindIntent.swift:4-15`），允许**外部** Shortcuts 调用任意内置 `keybind` 动作，权限由 `macos-shortcuts`（默认 `.ask`，`Config.zig:3716`）控制；但这不是按键触发任意外部程序。
- **iTerm2**：**完整可编程按键逻辑**。
  - **`KEY_ACTION_INVOKE_SCRIPT_FUNCTION = 60`**：直接调用已注册的脚本函数表达式（`iTermKeyBindingAction.h:100`；`iTermKeyBindingAction.m:472-474`）。
  - **Python API `KeystrokeMonitor` / `KeystrokeFilter`**：`ITMNotificationType_KeystrokeFilter = 14`（`sources/proto/Api.pbobjc.h:237, 3674-3700`；`PTYSession.m:27586`），外部 Python 脚本可监听甚至**拦截过滤**按键（注：`KeystrokeMonitorRequest.patterns_to_ignore` 已标记弃用，拆分出了独立的 `KeystrokeFilterRequest`）。
  - **Coprocess**：`KEY_ACTION_RUN_COPROCESS = 35`（`iTermKeyBindingAction.h:75`），支持将外部进程的标准输入输出接到当前会话（菜单默认 `Opt+Cmd+R` / `Opt+Cmd+Shift+R`，`MainMenu.xib:1390, 1397`）。

### 3.8 物理键位映射（Physical Key / Scancode vs Logical Key）

- **dorat**
  - **macOS**：`macos_event_to_key_code`（`crates/dorat-gui/src/macos/window.rs:4500-4519`）**先查** `macos_keycode_to_ghostty_key(event.keyCode())`（硬件键位码，`macos/window.rs:4582`）并经 `KeyCode::from_ghostty_key` 转换；未命中时才回退到 `event.charactersIgnoringModifiers()` 的 ASCII 小写字符。
  - **Windows**：`handle_key_down`（`crates/dorat-gui/src/windows/window.rs:2138-2147`）使用虚拟键码 `VK_*`（经 `win32_vk_to_key_code`，`crates/dorat-gui/src/win_chrome.rs:267`）而非原始硬件扫描码（`lparam` bits 16–23）；同时 `vk_to_ghostty_key(vk, extended)` 生成发送给 `libghostty-vt` 的键标识。**AltGr（`Ctrl+Alt`）** 被显式排除在直编之外以保留 `WM_CHAR` 文本（`windows/window.rs:2157-2159`）。
  - **Web**：无自定义物理键映射层，直接依赖 `xterm.js`；唯一硬编码热键 `Alt+Shift+T` 同时检查 `e.key === "T" || e.key === "t" || e.code === "KeyT"`（`web/js/app.js:2604`）。
- **Ghostty**
  - `Binding.Set.getEvent`（`3rd/ghostty/src/input/Binding.zig:2720-2757`）明确锁定匹配顺序：**1. 物理键 `event.key`（W3C key code，支持 snake_case 如 `key_a`）→ 2. 单码点 `event.utf8` → 3. `event.unshifted_codepoint` → 4. `catch_all`（先带修饰键，再不带修饰键）**。物理键永远优先于 Unicode 码点（`Config.zig:1639-1641`）。
  - 默认 `goto_tab:1..8` 同时注册 `digit_N` 与 `'N'` 以照顾 AZERTY 等非 QWERTY 布局（`Config.zig:7115-7170`）。
  - 注意：`physical:` flag 前缀在 `Binding.Parser.parseFlags`（`Binding.zig:173-178`）已不再作为独立前缀解析，仅在 `backwards_compatible_keys`（`Binding.zig:1872-1986`）保留 Ghostty 1.1.x 旧格式兼容映射（如 `physical:zero` → `digit_0`）。
- **iTerm2**
  - `kPreferenceKeyLanguageAgnosticKeyBindings` 默认为 `@NO`（`iTermPreferences.m:920`），即默认按逻辑字符/序列化字符串匹配。
  - 开启后，`keyInBindingDictionary:`（`sources/Keyboard/iTermKeystroke.m:399-424`）按顺序查：`modifiedSerialized`（保活无 keycode 的 tmux 快捷键）→ `keyMatchingPhysicalIdentityInDictionary:`（物理键身份）→ `legacySerialized`（兼容旧格式/出厂默认）→ 不可信 keycode 的字符回退。
  - 未被任何绑定认领的 `keyDown` 会触发 `maybeSuggestPhysicalKeyBindingsForUnclaimedKeyDown:`（`iTermApplication.m:818-827`），在会话内弹窗建议用户启用物理键绑定。

### 3.9 鼠标功能映射

- **dorat**：**固定行为，无自定义 Pointer Actions 绑定表**。
  - `content.url_click_mode` 支持三档：`smart`（默认：显式下划线直点，普通 URL 需修饰键）、`direct`、`modifier`（`crates/dorat-core/src/config.rs:375-413`）；修饰键 macOS 为 `Cmd`、Windows 为 `Ctrl`（`crates/dorat-client/src/session_view.rs:4034-4040, 6294-6300`）。
  - **TUI 鼠标上报绕过**：按住 `Shift` 可强制绕过 `?1000h` 等鼠标跟踪执行本地选区或右键菜单（`session_view.rs:3712, 3738-3743, 3805`；Web 支持 `Shift+右键`，`web/js/app.js:2229`）。
  - 拖拽选区松开自动复制（三端一致）、双击选词/完整 URL、三击选行（桌面端）、`Shift+滚轮` 在 macOS 恢复竖向滚动（`macos/window.rs:3786-3895`）。
- **Ghostty**：**有限枚举配置，无通用鼠标按键映射 DSL**。
  - `copy-on-select`：macOS/Linux 默认 `.primary`（选区剪贴板），其余默认 `.none`（`Config.zig:2569-2572`；1.4 保留 `true`/`false` 兼容处理，`Config.zig:102-106`）。
  - `right-click-action`：默认 `.@"context-menu"`，可选 `paste` / `copy` / `copy-or-paste` / `ignore`（`Config.zig:2585`）。
  - `middle-click-action`：默认 `.@"primary-paste"`（Linux 选区粘贴，macOS 无动作），可选 `clipboard-paste` / `ignore`（`Config.zig:2596`）。
  - 其余开关：`mouse-hide-while-typing = false`（`930`）、`mouse-shift-capture = .false`（`973`）、`mouse-reporting = true`（`985`，可由 `toggle_mouse_reporting` 动态切换）、`mouse-scroll-multiplier`（`1000`，默认 discrete `3` / precision `1`）、`link-url = true`（`1474`）、`click-repeat-interval = 0`（`2602`）。
- **iTerm2**：**最完整的自定义 Pointer Actions 体系**。
  - 默认表 `plists/DefaultPointerActions.plist:1-36`（由 `PointerPrefsController.m:595` 读取）定义 **6 项默认映射**：右键 `kContextMenuPointerAction`、中键 `kPasteFromClipboardPointerAction`、三指右/左滑切 Next/Prev Tab、三指上/下滑切 Next/Prev Window；用户可自由组合按键+修饰键+触控板手势绑定任意动作。
  - 支持 **Semantic History**（`Cmd+Click` 打开 URL/文件/自定义命令）、**Smart Selection**（正则规则 + 右键/查找 `Opt+Cmd+Shift+U`）、**`Opt+Click` 移动光标**（`iTermPreferences.m:922, 931`）。

### 3.10 GUI 快捷键配置

- **dorat**：**内置轻量可视化编辑器（仅桌面端）**。
  - 位于 Settings → Keybindings（`crates/dorat-client/src/settings_panes/keybindings.rs:19-286`），支持：**逐项可视化录制**（`Esc` 取消、裸 `Backspace/Delete` 解绑，`view_input.rs:808-873`）、**冲突检测与确认替换弹窗**（`pending_conflict`，`keybindings.rs:31-45, 256-282`）、**单键重置**与**全量重置**。
  - **缺失项**：无列表搜索/过滤、无 JSON/TOML 导入导出按钮、无预设模板选择、无 Web 端配置入口。
- **Ghostty**：**无内置 GUI 快捷键编辑器**。
  - macOS/GTK 源码中均无快捷键录制器或可视化绑定表格（仅提供 `open_config` 默认 `Cmd+,`/`Ctrl+,` 打开纯文本配置文件 + `reload_config` 默认 `Cmd+Shift+,`/`Ctrl+Shift+,`）。
  - 通过 `toggle_command_palette`（`Cmd+Shift+P` / `Ctrl+Shift+P`）展示命令面板及当前快捷键符号标签（`macos/Sources/Features/Command Palette/CommandPalette.swift:12, 416`）。
- **iTerm2**：**最完备的 GUI 快捷键管理界面**。
  - Keys 与 Profile Keys 分页（`iTermKeyMappingViewController.m:39-156, 424-585`）：可视化表格增删改、**Presets 预设下拉菜单**（全局含 Factory Defaults；Profile 含 3 套内置预设，见 4.1）、**`Import…` / `Export…` JSON 导入导出**（`iTermKeyMappingViewController.m:133-142, 455-468, 573-585`）、接入 **Settings 全局搜索索引**（`L155-156`）、Hotkey 冲突实时提示（`ProfilesKeysPages.swift:251-299`）以及重大键位变更的**一次性迁移回滚提示弹窗**（`iTermUndoCloseMigrationWarning.swift`、`iTermUndoCloseShortcutChangeWarning.swift`）。

### 3.11 macOS 原生操作习惯

| macOS 原生习惯项 | dorat | Ghostty | iTerm2 |
| --- | --- | --- | --- |
| 动态 `NSMenu` 结构 | 5 组菜单（App/Workspace/Edit/View/Window），随配置/语言/Workspace 签名重建（`macos/window.rs:440-709`） | `AppDelegate.syncMenuShortcuts` 动态同步 48+ 动作；`MainMenu.xib` 仅硬编码 6 项（`Cmd+,`/`Cmd+H`/`Cmd+Opt+H`/`Cmd+M`/`Ctrl+Cmd+F`/`Cmd+?`） | `MainMenu.xib` 140+ 条静态绑定，动态由 `MainMenuMangler` 按终端/Web 切换；无通用菜单重映射器 |
| `Cmd+H` / `Cmd+Opt+H`（隐藏） | **未添加菜单项**（无 `hide:`，仅依赖系统或未暴露） | `MainMenu.xib` 默认保留，可被用户绑定覆盖（`MenuShortcutManager.swift:38-51`） | `MainMenu.xib:107, 113` 默认绑定 |
| `Cmd+M` / `Cmd+Q` / `Cmd+W` | `Cmd+M` 最小化（`keybindings.rs:746`）、`Cmd+Q` 退 GUI（`743`）、`Cmd+W` 关 Tab（`748`） | `MainMenu.xib` `Cmd+M`；`super+q` 退出；`super+w` 关 surface、`super+shift+w` 关窗 | `Cmd+M`（`1945`）、`Cmd+Q`（`185`）、`Cmd+W`（`300`）、`Cmd+Shift+W`（`306`） |
| `Cmd+\`` / `Cmd+~` 切窗 | 源码未自定义，依赖 macOS 系统窗口循环行为 | 源码未自定义，依赖 macOS 系统行为 | 源码未自定义，依赖 macOS 系统行为 |
| `Cmd+C/V/A/Z` 标准编辑 | `Cmd+C/V` 终端可用；**终端无 `Cmd+A` / `Cmd+Z`**（仅自绘输入框支持 `Cmd+A/C/V/X`） | `[P] super+c/v`、`super+a`、`[P] super+z`（及 `[P] super+shift+t` undo、`[P] super+shift+z` redo） | `Cmd+X/C/V/A/Z`、`Cmd+Shift+Z` 全部默认绑定（`MainMenu.xib:562-833`） |
| **Natural Text Editing**（`Opt+←/→`、`Cmd+←/→`、`Cmd+BS` 等） | **未实现**（无内置映射，依赖 PTY / shell 自身配置） | **默认启用**（仅 Darwin，`Config.zig:7468-7491`：`super+left/right/backspace`、`alt+left/right`） | **内置预设**（`Natural Text Editing`，8 条，需手动加载，`PresetKeyMappings.plist`） |
| **Option-as-Alt** | **无开关**，直接透传为 `Mods::ALT` 交由 `libghostty-vt` | `macos-option-as-alt = null` 自动判断（US/US Intl 为 `true`，其余 `false`），可设 `true/false/left/right`（`Config.zig:3520-3553`）；相等时复用原 `NSEvent` 保活韩文 IME | 左右 Option 独立设置 `OPT_NORMAL(0)` / `OPT_META(1)` / `OPT_ESC(2)`，默认均为 `0`（Normal，`DefaultBookmark.plist`） |
| **`ApplePressAndHoldEnabled`**（长按重音气泡） | **默认关闭**（`macos/window.rs:331`） | **默认关闭**（`AppDelegate.swift:241`） | **默认关闭**（`iTermPreferences.m:583`），但可通过高级设置 `enableCharacterAccentMenu` 重新开启（`L727-730`） |
| **IME `markedText` 预编辑保护** | 无 preedit 才匹配全局键；其余经 `interpretKeyEvents:` 走 `NSTextInputClient`（`macos/window.rs:3260-3416`） | `interpretKeyEvents` + `markedTextBefore` + `KeyboardLayout.id` 变化检测，防止日语取消组合误删前置字符（`SurfaceView_AppKit.swift:1177-1219`） | `handleKeypressInTerminalWindow:` 优先保护 `markedText`（`iTermApplication.m:641-646`） |
| **Secure Keyboard Entry** | **未实现**（`enableSecureEventInput` 零匹配） | **已实现**（`toggle_secure_input` + `autoSecureInput` + `SecureInputOverlay`，`SecureInput.swift:15`、`AppDelegate.swift:1023-1079`） | **已实现**（`Opt+Cmd+S`，`MainMenu.xib:129`；开启后本地 `dispatchHotkeyLocally:` 兜底热键并切 `eventByRemappingForSecureInput:`） |
| **原生全屏与触控板手势** | 显式禁用 `NSFullScreenMenuItemEverywhere=false`（`macos/window.rs:330`）；无 Pinch/Swipe 手势 | `super+enter` & `super+ctrl+f` 全屏（故意不同步菜单防禁用全局全屏，`AppDelegate.swift:1304-1308`）；无内置三指切 Tab 手势 | `Ctrl+Cmd+F` 全屏 + `Cmd+Shift+U` 全屏显 Tab；默认启用三指左右滑切 Tab、三指上下滑切窗（`DefaultPointerActions.plist`） |

---

## 4. 快捷键系统架构深度对比

### 4.1 配置模型与自定义能力

#### dorat：27 动作单表 + TOML + 可视化录制

`KeyActionId::ALL`（`crates/dorat-core/src/keybindings.rs:51-80`）集中定义全部 **27** 个可配置动作（映射至 `config_dir()/config.toml` `[keybindings]`）：

- **窗口与退出（4）**：`quit_gui`、`quit_stop_server`、`new_window`、`minimize_window`
- **Tab / Workspace（13）**：`new_tab`、`close_tab`、`reopen_closed_tab`、`toggle_workspace`、`select_tab_1`..`select_tab_9`
- **面板 / 远程（2）**：`open_settings`、`open_ssh_menu`
- **剪贴板（2）**：`copy`、`paste`
- **字体缩放（3）**：`font_size_increase`、`font_size_decrease`、`font_size_reset`
- **滚动 / 重置（3）**：`scroll_page_up`、`scroll_page_down`、`reset_terminal`
- *校验合计*：`4+13+2+2+3+3 = 27`。
- **边界与热重载**：解析容错（未知动作或非法字符串仅发 warning 不阻塞启动，`config.rs:1273-1299`）；无独立文件监听热重载快捷键，仅在 Settings 提交触发 `ConfigChanged` 后重建 macOS `NSMenu`（`runtime.rs:3205, 3218`）；**仅桌面端生效**，不同步至 `RemoteHostConfigPatch` 或 Web 客户端。

#### Ghostty：`keybind` DSL + 89 动作全量分类

`Config.zig:1941`（`keybind: Keybinds = .{}`）与流式无分配 `Binding.Parser`（`Binding.zig:74-213`）统一驱动。支持 `keybind = clear`（全清含表，`Config.zig:7518-7527`）与 `keybind =`（空值恢复默认，`Config.zig:7512-7516`）。

`Binding.Action` 共 **89** 个枚举动作（`3rd/ghostty/src/input/Binding.zig:303-1007`）：

- **核心控制与原始序列（7）**：`ignore`, `unbind`, `csi`, `esc`, `text`, `cursor_key`, `reset`
- **剪贴板（5）**：`copy_to_clipboard`, `paste_from_clipboard`, `paste_from_selection`, `copy_url_to_clipboard`, `copy_title_to_clipboard`
- **字体缩放（4）**：`increase_font_size`, `decrease_font_size`, `reset_font_size`, `set_font_size`
- **搜索（5）**：`search`, `search_selection`, `navigate_search`, `start_search`, `end_search`
- **清屏/选区/滚动（12）**：`clear_screen`, `select_all`, `scroll_to_top`, `scroll_to_bottom`, `scroll_to_selection`, `scroll_to_row`, `scroll_page_up`, `scroll_page_down`, `scroll_page_fractional`, `scroll_page_lines`, `adjust_selection`, `jump_to_prompt`
- **导出文件（3）**：`write_scrollback_file`, `write_screen_file`, `write_selection_file`
- **窗口管理（11）**：`new_window`, `goto_window`, `reset_window_size`, `close_surface`, `close_window`, `close_all_windows`, `toggle_maximize`, `toggle_fullscreen`, `toggle_window_decorations`, `toggle_window_float_on_top`, `toggle_visibility`
- **Tab 管理（9）**：`new_tab`, `previous_tab`, `next_tab`, `last_tab`, `goto_tab`, `move_tab`, `move_tab_to_new_window`, `toggle_tab_overview`, `close_tab`
- **标题（6）**：`prompt_surface_title`, `prompt_tab_title`, `prompt_window_title`, `set_surface_title`, `set_tab_title`, `set_window_title`
- **Split 管理（5）**：`new_split`, `goto_split`, `toggle_split_zoom`, `resize_split`, `equalize_splits`
- **配置/主题/检查器/辅助（12）**：`toggle_readonly`, `inspector`, `show_gtk_inspector`, `show_on_screen_keyboard`, `open_config`, `reload_config`, `set_window_theme`, `toggle_secure_input`, `toggle_mouse_reporting`, `toggle_command_palette`, `toggle_quick_terminal`, `toggle_background_opacity`
- **更新/撤销重做/退出/调试（5）**：`check_for_updates`, `undo`, `redo`, `quit`, `crash`
- **序列与键表控制（5）**：`end_key_sequence`, `activate_key_table`, `activate_key_table_once`, `deactivate_key_table`, `deactivate_all_key_tables`
- *校验合计*：`7+5+4+5+12+3+11+9+6+5+12+5+5 = 89`。

#### iTerm2：四层存储 + 79 `KEY_ACTION` + 3 套 Presets

`KEY_ACTION`（`sources/Keyboard/iTermKeyBindingAction.h:39-119`）共定义 `INVALID = -1` 加 **79** 个编号 `0..78`：

- **会话/Tab/Window 导航与操作（18）**：`NEXT/PREVIOUS_SESSION(0,2)`, `NEXT/PREVIOUS_WINDOW(1,3)`, `TOGGLE_FULLSCREEN(23)`, `NEW_WINDOW_WITH_PROFILE(26)`, `NEW_TAB_WITH_PROFILE(27)`, `SPLIT_HORIZONTALLY/VERTICALLY_WITH_PROFILE(28,29)`, `NEXT/PREVIOUS_PANE(30,31)`, `NEXT/PREVIOUS_MRU_TAB(32,39)`, `MOVE_TAB_LEFT/RIGHT(33,34)`, `DUPLICATE_TAB(61)`, `MOVE_TO_SPLIT_PANE(62)`, `NEW_FLOATING_PANE_WITH_PROFILE(77)`
- **Pane 选择/尺寸/交换（14）**：`SELECT_PANE_LEFT/RIGHT/ABOVE/BELOW(18..21)`, `DECREASE/INCREASE_HEIGHT/WIDTH(49..52)`, `SWAP_PANE_LEFT/RIGHT/ABOVE/BELOW(53..56)`, `SWAP_WITH_NEXT/PREVIOUS_PANE(67,68)`
- **滚动与回放（8）**：`SCROLL_END/HOME/LINE_DOWN/LINE_UP/PAGE_DOWN/PAGE_UP(4..9)`, `IR_FORWARD(14, Deprecated)`, `IR_BACKWARD(15)`
- **发送文本/转义/Snippets/Tmux（10）**：`ESCAPE_SEQUENCE(10)`, `HEX_CODE(11)`, `TEXT(12)`, `SEND_C_H_BACKSPACE(16)`, `SEND_C_QM_BACKSPACE(17)`, `VIM_TEXT(38)`, `SEND_SNIPPET(63)`, `SEND_TMUX_COMMAND(65)`, `VIM_TEXT_NO_BROADCAST(76)`, `COPY_INTERPOLATED_STRING(72)`
- **剪贴板与选区（9）**：`UNDO(44)`, `PASTE_SPECIAL(41)`, `PASTE_SPECIAL_FROM_SELECTION(42)`, `MOVE_END/START_OF_SELECTION_LEFT/RIGHT(45..48)`, `COPY_OR_SEND(69)`, `PASTE_OR_SEND(70)`
- **查找/标记/模式（6）**：`FIND_REGEX(36)`, `FIND_AGAIN_DOWN/UP(57,58)`, `ALERT_ON_NEXT_MARK(71)`, `COPY_MODE(73)`, `COMPOSE(64)`
- **控制/系统/脚本/组合（14）**：`IGNORE(13)`, `DO_NOT_REMAP_MODIFIERS(22)`, `REMAP_LOCALLY(24)`, `SELECT_MENU_ITEM(25)`, `RUN_COPROCESS(35)`, `SET_PROFILE(37)`, `LOAD_COLOR_PRESET(40)`, `TOGGLE_HOTKEY_WINDOW_PINNING(43)`, `TOGGLE_MOUSE_REPORTING(59)`, `INVOKE_SCRIPT_FUNCTION(60)`, `SEQUENCE(66)`, `BYPASS(74)`, `TOGGLE_SETTING(75)`, `SET_CHARACTER_ENCODING(78)`
- *校验合计*：`18+14+8+10+9+6+14 = 79`。

**内置默认值与 Presets**（实测 plist）：

- `plists/DefaultGlobalKeyMap.plist`：**14 条**默认全局映射（含 `Ctrl+Tab`/`Ctrl+Shift+BackTab` MRU 切换、`Cmd+NumPad+*` 会话/Tab/滚行、`Cmd+Home/End`、`Cmd+PageUp/Down`、`Shift+PageUp/Down`）。
- `plists/DefaultBookmark.plist`：**0 条**（Profile 默认键盘映射为空）。
- `plists/PresetKeyMappings.plist`：**仅 3 套**内置 Profile Presets：
  - `Natural Text Editing`（**8 条**）：`Cmd+BS`=`0x15`、`Opt+BS`=`0x1b 0x7f`、`Opt+Left/Right`=`ESC b`/`ESC f`、`Cmd+Left/Right`=`0x1`/`0x5`、`FwdDel`=`0x4`、`Opt+FwdDel`=`ESC d`。
  - `Simulate Numlock`（**17 条**）：小键盘 `0-9, +-*/., Enter(0xd)` 及 `0xf739`（Clear → IGNORE）。
  - `Terminal.app Compatibility`（**23 条**）：`Ctrl+Shift+^`=`0x1e`、修饰方向键、`Shift+F5..F8`、`Shift/Ctrl+Home/End` 等。
- `plists/DeprecatedProfileKeyMappings.plist`：留存 **55 条**已弃用旧映射。

### 4.2 事件分发链路与优先级仲裁

```mermaid
flowchart TD
    subgraph dorat["dorat: 单锁 7 层状态机 (view_input.rs:795-1105)"]
        D1["1. 快捷键录制器"] --> D2["2. 文本输入捕获"]
        D2 --> D3["3. 前景模态窗"]
        D3 --> D4["4. 右键上下文菜单"]
        D4 --> D5["5. Popover 弹窗"]
        D5 --> D6["6. 27 全局可配置键位"]
        D6 --> D7["7. encode_key_at 透传 PTY"]
    end

    subgraph ghostty["Ghostty: Core + 4 前缀 + 反向菜单同步"]
        G0["global: 系统级 CGEventTap / Wayland Portal"] --> G1["1. 活动 Key Sequence"]
        G1 --> G2["2. Key Table 栈 (内→外, 上限 8)"]
        G2 --> G3["3. 默认根 Binding.Set"]
        G3 --> G4["4. performable / unconsumed 仲裁"]
        G4 --> G5["5. PTY 编码或 reverse 同步菜单"]
    end

    subgraph iterm2["iTerm2: sendEvent 9 层分发 (iTermApplication.m:875-970)"]
        I1["1. Secure Input 修饰重映射"] --> I2["2. Leader 前缀态 (1<<24)"]
        I2 --> I3["3. Secure Input 本地热键兜底"]
        I3 --> I4["4. 快捷键录入控件"]
        I4 --> I5["5. 按编号切窗 (Cmd+Opt+1..9)"]
        I5 --> I6["6. 终端窗口内 (IME / Pane / Tab / Profile→Global / Peer / Toolbar)"]
        I6 --> I7["7. 非终端焦点全局动作"]
        I7 --> I8["8. 迁移提醒 / 物理键建议 / API 通知"]
        I8 --> I9["9. AppKit 菜单栏 (MainMenuMangler 动态交换)"]
    end
```

- **dorat 关键仲裁细节**：7 层收敛为无 I/O 副作用的单锁纯状态机；模态窗吞掉全部按键防泄漏 PTY，仅放行 `QuitGui`、`QuitStopServer` 及 `ConfirmCloseTab` 下的 `CloseTab`（`view_input.rs:970-1007`）；`Copy` 绑在裸 `Ctrl+C` 且无选区时特例透传 SIGINT（`view_input.rs:1072-1086`）。Web 端**不走此状态机**，`document` `keydown` 仅处理模态窗 `Enter`/`Esc` 与 `Alt+Shift+T`（`web/js/app.js:2554-2617`）。
- **Ghostty 关键仲裁细节**：`Set.reverse` 仅保留**最后添加、非序列、非 chained、非 `performable:`** 的动作→键位映射（`Binding.zig:2126-2136, 2582`）。macOS `syncMenuShortcuts` 同步 48+ 动作（`AppDelegate.swift:1244-1310`）；GTK `syncActionAccelerators` 同步 25 个动作（`src/apprt/gtk/class/application.zig:1184-1226`）。
- **iTerm2 关键仲裁细节**：Workgroup Peer 固定快捷键 `Opt+Shift+Cmd+1..9` 与自定义 Toolbar 快捷键刻意排在用户 Key Mappings **之后**（`iTermApplication.m:432-472`），保证用户可覆盖默认；`MainMenuMangler.swift:245-356` 在 Web 会话激活时临时清空终端冲突菜单键位。

### 4.3 高级触发机制：前缀标志、序列、模态与全局热键

- **Ghostty 4 个触发前缀（`Binding.Flags`，`Binding.zig:31-70, 148-185`）**：
  - `all:`（`1.0.0+`）：将表面级动作广播到所有终端 surface，隐式强制消费输入。
  - `global:`（macOS `1.0.0+` / GTK `1.2.0+`）：系统级全局热键，隐含 `all:` 且强制消费；macOS 走 `CGEvent.tapCreate(.cgSessionEventTap, .headInsertEventTap, ...)`（`GlobalEventTap.swift:90-92`，需 Accessibility 权限）；Linux 优先 Wayland `vicinae-hotkey-v1`（`wayland.zig:75`，Hyprland ≥0.56.0），回退 XDG Global Shortcuts D-Bus Portal（`global_shortcuts.zig:194-229`）；Sway/COSMIC 不支持（`Config.zig:1847-1850`）。
  - `unconsumed:`（`1.0.0+`）：执行动作但不消费输入，按键继续送往 PTY（`Surface.zig:3137-3146`）；对 `global:`/`all:` 无效。
  - `performable:`（`1.1.0+`）：仅在动作成功执行（`performed == true`）时消费输入；失败则视为未绑定（序列态 flush 前缀并重置，`Surface.zig:3212-3220`）。
  - 同一触发键跨不同前缀**不共存**，后定义覆盖前定义（`Config.zig:1802-1804`）。
- **全局热键与下拉窗口（Hotkey Window / Quick Terminal）**：
  - **dorat**：未实现。
  - **Ghostty**：`toggle_quick_terminal` 无默认键位（`Config.zig:2776`）；Linux 仅支持实现 `wlr-layer-shell-v1` 的 Wayland 合成器（不支持 X11）。
  - **iTerm2**：双体系 `iTermAppHotKey` 与 `iTermProfileHotKey`（支持 pinning、auto-hide、reopen、floating、animate，`ProfilesKeysPages.swift:250-330`），外加 `OpenQuicklyHotKeyProvider.swift:10-54`；支持 **Double-tap Modifier** 触发（`DoubleTapHotkeyStateMachine.swift:10-90`，可选 Control/Shift/Option/Command），全部默认关闭（`iTermPreferences.m:903-913`）。

### 4.4 修饰键、键盘布局与终端按键协议

| 协议 / 机制 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| **编码优先级** | `libghostty-vt`（Kitty / `modifyOtherKeys`），**显式禁用 `WIN32_INPUT = false`**（`dorat-vt/src/input.rs:64-89`） | Kitty（`kitty_flags != 0`）> `win32-input-mode`（9001）> `modifyOtherKeys` mode 2 / `fixterms`（`key_encode.zig:98-120`） | Kitty 5-flag（最高，覆盖 `modifyOtherKeys`，`VT100Terminal.m:3253-3256`）> `Standard` / `CSI u` / `ModifyOtherKeys 1/2` / `Raw`（`PTYSession.m:7591-7627`） |
| **Kitty Keyboard 标志位** | 经 `libghostty-vt` 完整支持（如 `\x1b[>1u`、`Ctrl+A` → `\x1b[97;5u`，含嵌套栈与 WAL 恢复测试，`vt_tests.rs:190-230`） | 完整支持（`src/input/kitty.zig` 维护完整功能键码表）；`term = "xterm-ghostty"`（`Config.zig:3960`）让 Vim 自动启用 `modifyOtherKeys` | 完整 5 个 flag：`DisambiguateEscape(1<<0)`、`ReportAllEventTypes(1<<1)`、`ReportAlternateKeys(1<<2)`、`ReportAllKeysAsEscapeCodes(1<<3)`、`ReportAssociatedText(1<<4)`（`VT100Terminal.h:20-27`） |
| **Bracketed Paste (`?2004h`)** | 原生端 `encode_paste` 自动查询 DEC mode 2004（`dorat-vt/src/input.rs:334-366`）；Web 端 `xterm.js` `terminal.paste()` 保留 `?2004h` | 原生支持 | 原生支持 |
| **Bucky Bits / tmux `-CC`** | 未实现 | 未实现 Bucky Bits / tmux `-CC` | 支持 `Regular/Hyper/Meta/Super`（`iTermModernKeyMapper.swift:20-30`）；tmux `-CC` 下允许直接委托 tmux 键名（`iTermKeyboardHandler.h:61-65`） |
| **端间 IME 与特殊键** | macOS 走 `NSTextInputClient`；Windows 放行 `VK_PROCESSKEY (0xE5)`、排除 `AltGr`、忽略 `<0x20`/`0x7F` 控制字符与 UTF-16 代理对（`windows/window.rs:2125-2307`）；Web 不拦截 `onData` | macOS `interpretKeyEvents` + `KeyboardLayout.id` 检测保活 IME；`macos-option-as-alt` 相等时复用原 `NSEvent` | `handleKeypressInTerminalWindow:` 优先保护 `markedText`（`iTermApplication.m:641-646`） |

### 4.5 一手源码核验发现的 Quirks 与常见误区纠正

#### dorat Quirks 与澄清
1. **3 处过时动作数注释**：实际 `KeyActionId::ALL` 长度为 **27**（`crates/dorat-core/src/keybindings.rs:51`），但 `keybindings.rs:703` 注释仍写 `"25"`，`crates/dorat-client/src/runtime.rs:869` 与 `crates/dorat-gui/src/macos/window.rs:437` 注释仍写 `"24"`。
2. **`-nokitty` 构建后缀不是禁用 Kitty 键盘协议**：`crates/ghostty-vt-sys/build.rs:10` 的 `-nokitty` 仅表示禁用 Kitty **图形**协议（`-Dvt-features=-kitty-graphics`，`scripts/build-libghostty-vt.sh:179`），Kitty 键盘协议（CSI u）完整启用。
3. **Web `Alt+Shift+T` 未排除 `e.ctrlKey`**：`web/js/app.js:2604` 条件为 `e.altKey && e.shiftKey && !e.metaKey`，因此 `Ctrl+Alt+Shift+T` 也会误触发重开关闭 Tab。
4. **Windows `MinimizeWindow` 默认解绑**：macOS 默认 `Cmd+M`，Windows 默认 `None`（`keybindings.rs:746, 780`）。

#### Ghostty Quirks 与澄清
1. **非 Darwin/Linux 默认绑定存在 3 组覆盖**：
   - `Config.zig:6913` 先将 `ctrl+shift+w` 绑到 `close_surface`，`6933` 又被 `close_tab:this` 覆盖。
   - `Config.zig:6772` 先将 `shift+insert` 绑到 `paste_from_clipboard`，`7112` 又被 `paste_from_selection` 覆盖。
   - `Config.zig:6869-6887` 先将 `shift+page_up/page_down/home/end` 绑到 `[P] adjust_selection`，`7036-7050` 又被滚屏动作覆盖。
2. **`local:` 前缀不存在**：`3rd/ghostty/src/input/Binding.zig` 中仅支持 `all:` / `global:` / `unconsumed:` / `performable:` 4 个 flag，无 `local:`。
3. **`physical:` 文档滞后**：`Config.zig:1716` 注释仍提及 `physical:` 前缀，但 `Binding.Parser.parseFlags`（`Binding.zig:173-178`）已不再将其作为 flag 解析，仅保留 1.1.x 旧键名映射兼容（`Binding.zig:1872-1986`）。
4. **已废弃动作仍保留默认绑定**：`close_all_windows` 已废弃为空操作（官方建议改用 `all:close_window`，`Binding.zig:770-776`），但 macOS 仍默认绑定 `super+shift+alt+w`（`Config.zig:7308`）。
5. **菜单标签无法完整反映复杂绑定**：`reverse` 映射主动排除 `performable:`、序列与 `chain=`，且同动作多键位仅显示最后一个。

#### iTerm2 Quirks 与常见传言纠正
1. **`Undo Close` 与 `Show Tabs in Fullscreen` 已迁移**：3.7 中 `Cmd+Z` 恢复为文本 Undo，`Undo Close` 迁至 **`Cmd+Shift+T`**（`iTermUndoCloseMigrationWarning.swift:5-9`），原 `Cmd+Shift+T` 的 `Show Tabs in Fullscreen` 迁至 **`Cmd+Shift+U`**（`iTermUndoCloseShortcutChangeWarning.swift:5-8`）。
2. **`Find Globally…` 与 `Filter` 容易混淆**：`Cmd+Shift+F` 是 `Find Globally…`（`MainMenu.xib:896`），**`Opt+Cmd+Shift+F`** 才是 `Filter`（`L939`）。
3. **内置 Profile Presets 仅 3 套**：当前 3.7 主干中**不存在** `xterm Defaults` 或 `Word Jumps` 预设。
4. **`Exposé All Tabs` 已移除**：源码无 `exposeTabs` / `iTermExpose`。
5. **`MainMenu.xib` 真实重复绑定**：
   - `Opt+Cmd+Up` 同时绑定 `Select Pane Above`（`MainMenu.xib:2128`）与 `Resize Window > Decrease Height`（`L2467`）。
   - `Opt+Cmd+Down` 同时绑定 `Select Pane Below`（`L2135`）与 `Resize Window > Increase Height`（`L2474`）。
   - `Web` 菜单（`L2638-2664`）与 `Cmd+L`/`[`/`]`/`R`/`Y` 故意重复，由 `MainMenuMangler.swift` 按会话类型动态切换。

---

## 5. 全量功能与默认快捷键分域对比

### 5.1 窗口管理

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 新建窗口 | **默认绑定**：`Cmd+N` / `Ctrl+Shift+N` / — | **默认绑定**：`super+n` / `ctrl+shift+n` | **默认绑定**：`Cmd+N`（`Opt+Cmd+Shift+N` 随当前 Profile） |
| 关闭单窗口 | **默认绑定**（仅 Win 硬编码）：— / `Alt+F4` / — | **默认绑定**：`super+shift+w` / `alt+f4` | **默认绑定**：`Cmd+Shift+W`（`Cmd+W` 关当前 Pane/会话） |
| 关闭全部窗口 | **未实现** | `close_all_windows` 已废弃，macOS 仍绑 `super+shift+alt+w` | **未实现**（无独立菜单键） |
| 退出应用 / 停止服务 | **默认绑定**：`Cmd+Q` 退 GUI、`Cmd+Shift+Q` 停服务 / `Ctrl+Shift+Q`、`Ctrl+Alt+Shift+Q` / — | **默认绑定**：`super+q` / `ctrl+shift+q` | **默认绑定**：`Cmd+Q` |
| 最小化窗口 | **默认绑定**（macOS）/ **可配置但默认未绑**（Win）：`Cmd+M` / `None` / — | `MainMenu.xib` `Cmd+M`（macOS） | **默认绑定**：`Cmd+M` |
| 最大化 / Zoom | **仅菜单或 UI**（双击标题栏 / macOS Zoom 无键位） | **可配置但默认未绑**：`toggle_maximize` | **默认绑定**：`Cmd+Shift+0`（Zoom） |
| 全屏切换 | **未实现**（`NSFullScreenMenuItemEverywhere=false`） | **默认绑定**：`super+enter` & `super+ctrl+f` / `ctrl+enter` | **默认绑定**：`Ctrl+Cmd+F`（全屏显 Tab：`Cmd+Shift+U`） |
| Quick Terminal / Hotkey Window | **未实现** | **可配置但默认未绑**：`toggle_quick_terminal`（仅 Wayland `wlr-layer-shell-v1`） | **可配置但默认未绑**：独立 Profile Hotkey Window + Double-tap Modifier；Pin 绑 `Cmd+Shift+-` |
| 窗口置顶（Float on Top） | **未实现** | **可配置但默认未绑**：`toggle_window_float_on_top`（仅 macOS） | 仅 Hotkey Window 支持 floating（无独立键位） |
| 透明度 / 背景透明切换 | **仅菜单或 UI**（Popover 按钮） | **可配置但默认未绑**：`toggle_background_opacity` | **默认绑定**：`Cmd+U`（Use Transparency） |
| 按编号切窗 | **未实现** | **可配置但默认未绑**：`goto_window:<previous\|next>` | **默认绑定**：`Cmd+Opt+1..9` |
| 窗口排列 / 保存布局 | **未实现** | **可配置但默认未绑**：`reset_window_size`（仅 macOS）、`toggle_window_decorations`（仅 Linux）、`toggle_visibility`（仅 macOS） | **默认绑定**：`Cmd+Shift+S`（保存排列）、`Opt+Cmd+Shift+S`（存当前窗）[ALT]；Duplicate/Arrange/Restore **仅菜单或 UI** |
| 隐藏应用 / 隐藏其他 | **未实现**（未添加 `hide:`） | `MainMenu.xib` 硬编码 `Cmd+H` / `Cmd+Opt+H` | **默认绑定**：`Cmd+H` / `Opt+Cmd+H` |
| Bury Session（隐藏会话） | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+Shift+B` |

### 5.2 Workspace 与 Tab 管理

> **模型差异**：**dorat** 以「**Workspace（工作区，64 图标）→ Tab 组**」为一级组织单元（`Cmd/Ctrl+Shift+O` 打开弹窗切换），弱化多窗口与 Split；**Ghostty** 与 **iTerm2** 以「**Window → Tab → Split Pane**」为核心模型。

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 新建 Tab | **默认绑定**：`Cmd+T` / `Ctrl+Shift+T` / — | **默认绑定**：`super+t` / `ctrl+shift+t` | **默认绑定**：`Cmd+T`；`Opt+Cmd+T` 插右侧 [ALT]；`Opt+Cmd+Shift+T` 当前 Profile |
| 关闭 Tab | **默认绑定**：`Cmd+W` / `Ctrl+Shift+W` / — | **默认绑定**：`super+alt+w` / `ctrl+shift+w`（覆盖 `close_surface`）；`close_tab:<other\|right>` **可配置但默认未绑** | **默认绑定**：`Opt+Cmd+W`（Close All Panes in Tab） |
| 重开已关闭 Tab | **默认绑定**：`Cmd+Shift+T` / `Ctrl+Alt+Shift+T` / **`Alt+Shift+T`**（Web 硬编码） | **默认绑定**（仅 macOS）：`[P] super+shift+t`（复用 `undo`）；Linux **未实现** | **默认绑定**：`Cmd+Shift+T`（3.7 从 `Cmd+Z` 迁入） |
| 按编号切 Tab (`1..9`) | **默认绑定**：`Cmd+1..9` / `Ctrl+1..9` / — | **默认绑定**：`super+1..8` & `super+9` (`last_tab`) / `[P] alt+1..8` & `[P] alt+9`（物理+Unicode 双注册） | **默认绑定**：`Cmd+1..9`（`9` 跳末 Tab） |
| 前 / 后切换 Tab | **未实现** | **默认绑定**：共通 `ctrl+shift+tab` / `ctrl+tab`；macOS `super+shift+[/]`；Linux `[P] ctrl+shift+left/right` & `[P] ctrl+page_up/page_down` | **默认绑定**：`Cmd+Shift+[/]`、`Cmd+NumPad+Left/Right`（Next/Prev Session） |
| MRU 最近使用 Tab 切换 | **未实现** | **可配置但默认未绑**：仅 `last_tab` 可绑 | **默认绑定**：`Ctrl+Tab` / `Ctrl+Shift+BackTab`（`DefaultGlobalKeyMap.plist`） |
| 移动 Tab 顺序 | **仅菜单或 UI**（桌面拖拽排序） | **默认绑定**（仅 Linux）：`[P] ctrl+shift+page_up/page_down`；macOS **可配置但默认未绑** | **默认绑定**：`Opt+Cmd+Shift+[/]` & `Shift+Cmd+NumPad+Left/Right` |
| 移至新窗口 / 复制 Tab | **未实现** | **可配置但默认未绑**：`move_tab_to_new_window` | Duplicate Tab **仅菜单或 UI**（`KEY_ACTION_DUPLICATE_TAB` 可配） |
| 重命名 Tab / 标题 | **仅菜单或 UI**（双击内联重命名 + `Enter`/`Esc`，三端一致） | **可配置但默认未绑**：`prompt_tab_title` / `set_tab_title` 等 6 个标题动作 | 仅 Edit Session（`Cmd+I`）修改 |
| Workspace 弹窗 / Tab Group / Overview | **默认绑定**：`Cmd+Shift+O` / `Ctrl+Shift+O` / —（新建/直切 Workspace 无键位） | **可配置但默认未绑**：`toggle_tab_overview`（仅 Linux/libadwaita ≥1.4） | **默认绑定**：`Ctrl+Cmd+Shift+[/]` 切 Tab Group；**Exposé All Tabs 已移除** |

### 5.3 分屏（Split Pane）与广播输入（Broadcast Input）

> **模型取舍**：**dorat** 刻意未实现 Split Pane 与 Broadcast Input（建议搭配 tmux / zellij），本表所有分屏项对 dorat 均为 **未实现**。

| 功能 | dorat | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 新建分屏（右 / 下） | **未实现** | **默认绑定**：`super+d` / `ctrl+shift+o`（右）；`super+shift+d` / `ctrl+shift+e`（下）；`left/up/auto` **可配置但默认未绑** | **默认绑定**：`Cmd+D`（垂分）、`Cmd+Shift+D`（横分）；`Opt+Cmd+Shift+V/H` 选 Profile |
| 关闭当前 Pane / Surface | **未实现** | **默认绑定**（macOS）：`super+w`；Linux `ctrl+shift+w` 被 `close_tab:this` 覆盖 | **默认绑定**：`Cmd+W` |
| Floating Pane | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+N` 新建；移动/停靠菜单 **仅菜单或 UI** |
| 切换 Pane（前/后 & 方向） | **未实现** | **默认绑定**：`super+[/]` / `[P] ctrl+super+[/]`；`super+alt+arrow` / `[P] ctrl+alt+arrow` | **默认绑定**：`Cmd+[/]`、`Opt+Cmd+arrow`（注：Up/Down 与 Resize Window 冲突） |
| Workgroup Peer 切换 | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+[/]`、`Opt+Cmd+Shift+1..9` |
| 调整分屏大小 / 均分 | **未实现** | **默认绑定**：`super+ctrl+arrow` / `[P] super+ctrl+shift+arrow`（步进 10）；`equalize_splits` macOS `super+ctrl+=` / Linux **未绑** | **默认绑定**：`Ctrl+Cmd+arrow` 移分割线；均分 **仅菜单或 UI**（`L2453`） |
| 最大化当前 Pane (`Zoom`) | **未实现** | **默认绑定**：`super+shift+enter` / `ctrl+shift+enter` | **默认绑定**：`Cmd+Shift+Return` |
| 广播输入（Broadcast Input） | **未实现** | **未实现**（仅 `all:` 前缀广播快捷键动作本身，不广播 PTY 键入文本） | **默认绑定**：`Cmd+Shift+I`（全部 Tab）、`Opt+Cmd+I`（当前 Tab）、`Opt+Cmd+Shift+I`（仅当前）、`Ctrl+Opt+Cmd+Shift+I`（切换当前） |

### 5.4 剪贴板、选区、Copy Mode 与鼠标修饰交互

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 复制 | **默认绑定**：`Cmd+C` / `Ctrl+Shift+C` / 浏览器默认（裸 `Ctrl+C` 无选区透传 SIGINT） | **默认绑定**：共通 `copy` 键；macOS `[P] super+c`；Linux `ctrl+insert` & `[P] ctrl+shift+c` | **默认绑定**：`Cmd+C`（`Opt+Cmd+C` 带样式复制） |
| 粘贴 | **默认绑定**：`Cmd+V` / `Ctrl+Shift+V` / 浏览器 `paste`（支持文本/路径/图片） | **默认绑定**：共通 `paste` 键；macOS `[P] super+v`；Linux `[P] ctrl+shift+v` | **默认绑定**：`Cmd+V` |
| 选区剪贴板粘贴 | **未实现** | **默认绑定**：macOS `super+shift+v`；Linux `shift+insert`（覆盖 `paste_from_clipboard`） | **默认绑定**：`Cmd+Shift+V` |
| 高级粘贴 / Paste Protection / Paste History | **未实现** | **未实现**（无 Paste History 与保护弹窗键位） | **默认绑定**：`Opt+Cmd+V`（Advanced Paste…）、`Cmd+Shift+H`（Paste History…） |
| 全选 (`Select All`) | **未实现**（仅自绘文本框支持 `Cmd/Ctrl+A`） | **默认绑定**：`super+a` / `ctrl+shift+a` | **默认绑定**：`Cmd+A`（`Cmd+Shift+A` 选上条命令输出） |
| 选区扩展 / 调整 | **仅菜单或 UI**（桌面双击/三击、`Shift+Click/Drag` 扩选） | **默认绑定**：共通 `[P] shift+arrow`；macOS 另绑 `[P] shift+page_up/down/home/end`（Linux 被滚屏覆盖） | **默认绑定**：`Opt+Cmd+Shift+A`（Soft Boundaries）；移动选区起止端点动作 **可配置但默认未绑** |
| Vim-style Copy Mode | **未实现** | **未实现**（可用 Key Table 自行组装） | **默认绑定**：`Cmd+Shift+C`（内置 69 条 `.dict` 绑定 + Count） |
| 导出屏幕/回滚/选区文件 | **未实现** | **默认绑定**：`write_screen_file`（`ctrl+super+shift+j`、`super/ctrl+shift+j`、`super/ctrl+shift+alt+j`）；scrollback/selection **可配置但默认未绑** | **默认绑定**：`Cmd+S`（Save Selected Text…） |
| 复制 URL / 标题 | **未实现** | **可配置但默认未绑**：`copy_url_to_clipboard`、`copy_title_to_clipboard` | 经 Semantic History / URL 列表操作 |
| URL 点击 / Semantic History | **默认绑定**（桌面）：`Cmd+Click` / `Ctrl+Click`（遵循 `url_click_mode`） | 默认开启 `link-url = true` | **默认绑定**：`Cmd+Click`（URL / Semantic History）、`Opt+Cmd+O`（Open Selection）、`Opt+Cmd+E`（原生渲染选区） |
| `Shift` 绕过 TUI 鼠标上报 | **默认绑定**：桌面 `Shift+Click/Drag`、Web `Shift+右键` | 配置项 `mouse-shift-capture`（默认 `.false`）+ `toggle_mouse_reporting` **可配置但默认未绑** | 支持鼠标上报切换 `TOGGLE_MOUSE_REPORTING`（**可配置但默认未绑**） |
| 文本编辑辅助 / 输入框 | 自绘 Modal 输入框硬编码 `Cmd/Ctrl+A/C/V/X`、`Cmd+←/→`、`Shift+方向/Home/End` | macOS 默认启用 Natural Text Editing（5 条） | 内置 `Natural Text Editing` 预设（8 条，需手动加载） |
| 鼠标特殊动作（中键/手势/光标） | 拖拽松开自动复制；`Shift+滚轮` 竖滚 | `right-click-action` / `middle-click-action` 枚举配置 | `Opt+Click` 移光标、中键粘贴、三指滑切 Tab/窗（可全面自定义） |

### 5.5 滚动、清屏、Prompt/Mark 导航（OSC 133）与会话回放

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 翻页滚动 | **默认绑定**：`Shift+PageUp/PageDown` / 同左 / 虚拟键盘 `PgUp`/`PgDn` | **默认绑定**：`super+page_up/page_down` / `shift+page_up/page_down` | **默认绑定**：`Cmd+PageUp/Down`、`Shift+PageUp/Down` |
| 逐行滚动 / 跳至顶底 | **未实现**（仅滚轮与输入自动回底） | **默认绑定**：`scroll_to_top/bottom` macOS `super+home/end` / Linux `shift+home/end`；逐行/分数页/指定行 **可配置但默认未绑** | **默认绑定**：`Cmd+NumPad+Up/Down` 滚行、`Cmd+Home/End` 顶底 |
| 跳转至选区 | **未实现** | **默认绑定**（macOS）：`[P] super+j`；Linux 未绑 | **默认绑定**：`Cmd+J`（Jump to Selection） |
| 清屏 / 清除回滚 | **未实现** | **默认绑定**（macOS）：`[P] super+k`（`clear_screen`）；Linux 未绑 | **默认绑定**：`Cmd+K`（Clear Buffer）、`Cmd+Shift+K`（Clear Scrollback）、`Cmd+L`（清到选区首）、`Opt+Cmd+L`（清到上个 Mark） |
| 重置终端 (`Reset`) | **默认绑定**：`Cmd+Alt+R` / `Ctrl+Shift+R` / — | **可配置但默认未绑**：`reset` | **默认绑定**：`Cmd+R` |
| Prompt / Mark 导航（OSC 133） | **未实现快捷键**（OSC 133 已在后端解析用于 Agent/任务状态检测，`dorat-core/src/workspace.rs:49`） | **默认绑定**：macOS `super+up/down` & `super+shift+up/down`；Linux `ctrl+shift+up/down`（`jump_to_prompt:-1/+1`） | **默认绑定**：`Cmd+Shift+M`（Set Mark）、`Opt+Cmd+Shift+M`（Named）、`Cmd+Shift+J`（Jump）、`Cmd+Shift+Up/Down`（Prev/Next Mark）、`Opt+Cmd+A`（Alert on Next Mark） |
| 批注（Annotation）与行折叠 | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+M`（加批注）、`Opt+Cmd+Shift+Up/Down`（切换批注）、`Cmd+Shift+L`（折叠选区）、`Opt+Cmd+Shift+L`（全部折叠） |
| 会话回放（Instant Replay） | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+B`（开始回放）、`Opt+Cmd+K`（清除回放） |

### 5.6 搜索、过滤、命令面板（Command Palette）与快速跳转（Open Quickly）

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 终端内 Find / 增量搜索 | **未实现** | **默认绑定**：`[P] super+f` / `[P] ctrl+shift+f`；结束 `[P] escape`（macOS 另绑 `[P] super+shift+f`） | **默认绑定**：`Cmd+F`；清除查找 `Opt+Cmd+Shift+E` |
| 查找上/下一个 & 用选区查找 | **未实现** | **默认绑定**（macOS）：`[P] super+g` / `[P] super+shift+g`、`[P] super+e`（Linux 未绑）；`search:<text>` **可配置但默认未绑** | **默认绑定**：`Cmd+G` / `Cmd+Shift+G`、`Cmd+E`（选区查找）、`Opt+Cmd+Return`（选中匹配） |
| 全局查找 / 实时过滤 | **未实现** | **未实现** | **默认绑定**：`Cmd+Shift+F`（Find Globally…）、`Opt+Cmd+Shift+F`（Filter） |
| 外部浏览器搜索选中文本 | **仅菜单或 UI**（选区右键 → Search，三端一致） | **未实现** | 仅 Contextual / Semantic 扩展 |
| 匹配 URL / 智能选区 / Hint 跳转 | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+U`（Find URLs）、`Opt+Cmd+Shift+U`（Smart Selection）、`Opt+Cmd+Shift+O`（Pick Result to Open） |
| 命令面板（Command Palette） | **未实现** | **默认绑定**：`super+shift+p` / `ctrl+shift+p`（Linux 需 libadwaita ≥1.5） | **未实现**（由 Open Quickly 承担部分职责） |
| 快速跳转（Open Quickly） / 补全 / 历史 | **未实现**（仅 `Cmd/Ctrl+Shift+O` 开 Workspace 弹窗） | **未实现** | **默认绑定**：`Cmd+Shift+O`（Open Quickly）、`Cmd+;`（Autocomplete…）、`Cmd+Shift+;`（Command History…）、`Opt+Cmd+/`（Recent Directories…） |

### 5.7 字体大小与视图缩放

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 放大字体 | **默认绑定**：`Cmd+=` / `Ctrl+=` / 仅 UI 按钮（等价 `+`、`Shift+=`、`NumpadAdd`） | **默认绑定**：`super+=` & `super++` / `ctrl+=` & `ctrl++` | **默认绑定**：`Cmd++` |
| 缩小字体 | **默认绑定**：`Cmd+-` / `Ctrl+-` / 仅 UI 按钮（等价 `NumpadSubtract`） | **默认绑定**：`super+-` / `ctrl+-` | **默认绑定**：`Cmd+-` |
| 重置字体 | **默认绑定**：`Cmd+0` / `Ctrl+0` / 仅 UI 按钮（等价 `Numpad0`） | **默认绑定**：`super+0` / `ctrl+0` | **默认绑定**：`Cmd+0`（`Opt+Cmd+0` 恢复字体与会话尺寸 [ALT]） |
| 设为指定字号 | **未实现** | **可配置但默认未绑**：`set_font_size:<pt>` | 仅 Profile 设置面板 |
| 选区放大镜（Zoom In on Selection） | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+Z`（放大）、**无修饰 `Esc`**（退出 Zoom Out） |
| UI 字体大小调整 | **仅菜单或 UI**（设置面板，无快捷键） | **未实现**（仅终端字体动作） | **仅菜单或 UI** |

### 5.8 配置、主题、SSH/远程工作流与移动端体验

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| 打开配置 / 设置 | **默认绑定**：`Cmd+,` / `Ctrl+,` / 仅按钮（Settings Modal） | **默认绑定**：`super+,` / `ctrl+,`（`open_config:default`，`new_window` 仅 GTK） | **默认绑定**：`Cmd+,`（Preferences…）、`Cmd+O`（Open Profiles…）、`Cmd+I`（Edit Session…） |
| 重载配置 | **未实现**（仅 UI 提交设置触发更新） | **默认绑定**：`super+shift+,` / `ctrl+shift+,` | 无独立快捷键（Remote Prefs 异步同步） |
| 切换主题 / 配色预设 | **仅菜单或 UI**（兼容 Ghostty 主题，Modal/Popover） | **可配置但默认未绑**：`set_window_theme:<config\|system\|light\|dark>` | **可配置但默认未绑**：`LOAD_COLOR_PRESET` |
| **SSH 快速连接 Popover** | **默认绑定**：`Cmd+Shift+S` / `Ctrl+Shift+S` / —（内支持 `↑`/`↓`/`Enter`/`Esc`、`Tab`） | **未实现**（仅终端 CLI `ssh`） | 经 Profiles / Automatic Profile Switching 间接触发 |
| **Cloudflare Tunnel 一键远程** | **仅菜单或 UI**（Remote Access 开关，无快捷键） | **未实现** | **未实现** |
| **移动端虚拟键盘** | **默认绑定**（Web 触屏/窄屏默认展开 `keypad.js`：`Esc`/`Tab`/粘滞 `Ctrl`·`Alt`/方向/`Home`/`End`/`PgUp`/`PgDn`/`Paste`） | **可配置但默认未绑**：`show_on_screen_keyboard`（仅 Linux） | **未实现** |
| 打印 / 设默认终端 | **未实现** | **未实现** | **默认绑定**：`Cmd+P` / `Cmd+Shift+P` / `Opt+Cmd+P` / `Opt+Cmd+Shift+P`；`Ctrl+Cmd+Shift+\` & `Ctrl+Opt+Cmd+Shift+\`（设默认终端） |

### 5.9 高级特性、AI/Code Agent 协同与调试检查器

| 功能 | dorat（macOS / Windows / Web） | Ghostty（macOS / Linux） | iTerm2（macOS） |
| --- | --- | --- | --- |
| **Coding Agent 状态识别与跳转** | 实时识别 **9 大 Agent** 与动画图标；**未实现**快捷键跳转（仅点系统通知） | **未实现** | **未实现**（仅依赖通用 Mark/Alert） |
| **AI 聊天 / 内联交互 / 补全** | **未实现**（刻意 Anti-goal；`Shift+Enter` 交由 `libghostty-vt` 原生协议编码） | **未实现** | **默认绑定**：`Cmd+Y`（Engage AI）、`Opt+Cmd+Y`（Explain Output）、`Cmd+Shift+Y`（AI Chats）、`Ctrl+Cmd+Shift+Y`（Open AI Chat…）、`Opt+Cmd+Shift+Y`（Auto Command Completion）、`Cmd+Shift+,`（Inline Chat） |
| Password Manager | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+F` |
| Toolbelt / Composer / 辅助面板 | **未实现** | **未实现** | **默认绑定**：`Cmd+Shift+B`（Toolbelt）、`Cmd+Shift+.`（Composer）、`Opt+Cmd+Shift+.`（Auto Composer）、`Cmd+Shift+E`（Timestamps）、`Opt+Cmd+;`（Cursor Guide）、`Cmd+/`（Find Cursor）、`Cmd+\`（Annotations）、`Opt+Cmd+Shift+G`（Clippings）、`Opt+Cmd+G`（Session Note） |
| **tmux `-CC` 原生控制集成** | **未实现** | **未实现** | **默认绑定**：`Ctrl+Cmd+Shift+D/N/T/P/Return`（Detach / New Win / New Tab / Pause Pane / Dashboard） |
| Coprocess / Script Console / Triggers | **未实现** | **未实现** | **默认绑定**：`Opt+Cmd+R` / `Opt+Cmd+Shift+R`（Run/Stop Coprocess）、`Opt+Cmd+J`（Script Console）；Triggers & Log to File **仅菜单或 UI** |
| **Inspector / 调试工具** | **未实现** | **默认绑定**：`super+alt+i` / `ctrl+shift+i`（`inspector:toggle`）；`show_gtk_inspector`、`crash:<main\|io\|render>` **可配置但默认未绑** | **默认绑定**：`Opt+Cmd+Shift+C`（Cockpit）、`Ctrl+Opt+Cmd+Shift+G`（Capture GPU Frame）；Debug Logging **仅菜单或 UI** |
| **Secure Keyboard Entry** | **未实现** | **可配置但默认未绑**：`toggle_secure_input`（仅 macOS） | **默认绑定**：`Opt+Cmd+S` |
| 只读模式 / 更新检查 / 撤销重做 | **未实现** | **默认绑定**（仅 macOS）：`[P] super+z`、`[P] super+shift+z`；`toggle_readonly`、`check_for_updates` **可配置但默认未绑** | **默认绑定**：`Cmd+Z` / `Cmd+Shift+Z` |

---

## 6. 差异分析与 dorat 演进建议

dorat 的核心定位是 **极简、高速、`< 6 MB` 单文件 Rust 原生 GPU 终端 + Web 远程访问 + Coding Agent 优先**；其明确的 **Anti-goals** 包括：无 Electron / Chromium、无 AI 聊天侧边栏、无内置文件浏览器、无臃肿脚本引擎。演进策略应是：**精准补齐高频低成本痛点，把差异化做到极致，坚决拒绝架构膨胀**。

### P0：高性价比优先补齐（高频刚需、低侵入、收益显著）

| 建议项 | 收益 | 复杂度 | 建议默认键位（macOS / Windows / Web） |
| --- | --- | --- | --- |
| **1. 前 / 后切换 Tab** | 极高。目前仅有 `1..9` 直跳，超过 9 个 Tab 或相邻巡检极不便 | **极低**（复用现有 Tab 切换路径，增加 2 个 `KeyActionId`） | macOS：`Cmd+Shift+[/]`（及 `Ctrl+Tab`/`Ctrl+Shift+Tab`）；Win：`Ctrl+Tab`/`Ctrl+Shift+Tab`；Web：对齐 `Alt+Shift+[/]` |
| **2. Agent 状态跳转（差异化王牌）** | 极高。直击 dorat 核心场景——一键跳至下一个 `Blocked` / `Done` / `Error` Agent Tab，超越 Ghostty 与 iTerm2 | **极低**（状态已在 `workspace.rs` 实时维护） | macOS：`Cmd+Shift+U`（或 `Ctrl+Cmd+A`）；Win：`Ctrl+Shift+U`；Web：可选绑定或快捷按钮 |
| **3. 终端内基础 Find（含条件不抢键）** | 高。补齐开发与排查日志的最大缺失，仅需关键词/大小写高亮与上/下跳转 | **中**（复用 `libghostty-vt` scrollback 缓冲，配简单悬浮条） | macOS：`Cmd+F`、`Cmd+G`/`Cmd+Shift+G`、`Esc` 关闭；Win：`Ctrl+Shift+F`、`F3`/`Shift+F3`；Web：复用 `xterm.js` search 插件 |
| **4. 滚动与清屏/全选高频四件套** | 高。覆盖每日高频动作：`scroll_to_top` / `scroll_to_bottom`、`clear_screen`、`select_all` | **低**（均为轻量 VT/视图状态操作） | macOS：`Cmd+Home/End`、`Cmd+K`、`Cmd+A`；Win：`Shift+Home/End`、`Ctrl+Shift+L`（避让 bash `Ctrl+L`）、`Ctrl+Shift+A` |
| **5. `macos-option-as-alt` 开关** | 高。解决 macOS 上 `Option+b/f/d` 在 shell、Emacs、tmux 及 Coding Agent CLI 中的输入痛点 | **低**（参考 Ghostty：`auto` / `true` / `false` / `left` / `right`，相等复用原 `NSEvent` 保活 IME） | 配置项（无需热键），默认可评估 `auto`（US 布局开启）或 `left` |
| **6. 最小 `performable` 条件仲裁 + 全屏切换** | 中高。无选区 `Cmd+C`、无查找态 `Esc` 自动透传不抢 TUI 键；补齐原生全屏快捷键 | **低**（只需布尔返回值扩展，不引入完整 DSL） | 全屏 macOS：`Ctrl+Cmd+F`；Win：`F11` 或 `Alt+Enter` |
| **7. 缺陷修正与 Web 端基础对齐** | 中高。修复 `web/js/app.js:2604` 漏判 `!e.ctrlKey`；同步修正 3 处动作数过时注释（`24`/`25` → `27`）；评估 Windows `MinimizeWindow` 默认值提示 | **极低**（纯清理与小补丁） | Web：保留 `Alt+Shift+T` 并补齐 `!e.ctrlKey`，另评估基础 `attachCustomKeyEventHandler` 对齐 |

### P1：体验进阶可选（按用户反馈推进）

| 建议项 | 收益 | 复杂度 | 建议默认键位（macOS / Windows / Web） |
| --- | --- | --- | --- |
| **1. OSC 133 `jump_to_prompt`** | 高。dorat 后端已解析 OSC 133（`workspace.rs:49`），几乎零额外解析成本即可跳上/下条命令 | **低** | macOS：`Cmd+Shift+Up/Down`；Win：`Ctrl+Shift+Up/Down` |
| **2. 移动 Tab 顺序 & Workspace 直切** | 中高。支持键盘重排 Tab；评估 `last_tab`（MRU）及快速切上一个/下一个 Workspace | **低** | 移 Tab：`Opt+Cmd+Shift+[/]` / `Ctrl+Shift+PgUp/PgDn`；`last_tab` 默认不绑 |
| **3. 轻量 Quick Jump 面板** | 中。将现有 Workspace 弹窗升级为统一模糊跳转（Tab / Workspace / SSH Host / 主题），不造插件化命令面板 | **中** | 复用现有 `Cmd+Shift+O` / `Ctrl+Shift+O` |
| **4. 多行/危险粘贴保护 (`paste_protection`)** | 中高。保护远程 SSH 与 Agent 会话免受剪贴板误粘贴回车执行破坏性命令 | **低**（复用现有前景 Modal） | 配置开关（默认开启含 `\n` 提示或仅 SSH 开启） |
| **5. macOS Natural Text Editing 可选预设** | 中。为刚从 iTerm2 / Ghostty 迁移的 macOS 用户提供一键开关（仅 `Cmd+←/→`/`Cmd+BS`/`Opt+←/→` 等 5–8 条） | **低**（仅内置常量表，不造通用 DSL） | 设置开关（默认关闭或 macOS 引导可选） |
| **6. `toggle_readonly` & `copy_url_to_clipboard` & `reload_config`** | 中。只读锁防止误触运行中的长任务 Agent；热重载方便手动改 `config.toml` | **低** | 默认**可配置但默认未绑**（避免挤占键位空间） |
| **7. 全局唤起热键 / Quick Terminal** | 中。受部分用户欢迎，但 macOS 需 `CGEventTap` + Accessibility 权限，Windows `RegisterHotKey` 易冲突 | **中高** | **可配置但默认未绑**（需显式权限说明） |
| **8. `Shift+Enter` 兼容回退开关** | 低中。仅在目标老旧 CLI 未启用 Kitty / `modifyOtherKeys` 时作为按需回退，默认保持原生协议编码 | **极低** | 配置项（默认关闭，不破坏现代协议） |
| **9. Web 端配置同步与 GUI 录制增强** | 中。若远端桌面/平板外接键盘场景增多，可在设置页为 Keybindings 加搜索框与 TOML 片段导入导出 | **中** | 仅 UI 增强 |

### 明确不做（坚持 Anti-goals）

1. **不做声明式 `keybind` DSL、`chain=` 链式动作与可嵌套 Key Table 栈**：引入多级解析器、栈状态机与 80+ 动作会直接推翻极简深模块设计与 `< 6 MB` 体积目标。
2. **不做完整 Vim Copy Mode 与动态菜单交换（`MainMenuMangler`）**：维护独立 69 键 `.dict` 状态机或按子会话动态重写菜单栏性价比极低；重度模态用户可直接使用 tmux/zellij。
3. **不做 Split Pane、Floating Pane、Workgroup Peer 与 Broadcast Input**：dorat 的多会话抽象是「Workspace + Tab」，加入分屏与广播会重写渲染布局、序列化协议与 Web 端同步模型。
4. **不做内置 AI 聊天侧边栏、Inline Chat、命令补全与输出解释**：违反核心 Anti-goals；dorat 只做 **Agent 状态观测与高质量终端底座**，不与 Claude Code / Codex / `agy` 抢界面。
5. **不做脚本引擎、Coprocess、Triggers、Instant Replay、Password Manager、Toolbelt、Composer、打印与 GPU 检查器**：这些属于 iTerm2 式重型工作台，会显著增加维护面与攻击面（如脚本注入与多套异构存储）。
6. **不引入四套异构配置存储或历史兼容包袱**：坚持单一 `config.toml` 作为唯一事实源，不复制 plist / `.dict` / `.xib` / `UserDefaults` 四层分裂与 `DeprecatedProfileKeyMappings`、`Bucky Bits`、`Simulate Numlock` 等遗留包袱。

---

## 7. 核心源码参考索引

### `dorat`（`v0.1.13` / `8752669`）

- `Cargo.toml:16`（版本基线 `0.1.13`）
- `README.zh.md:7, 21`（`< 6 MB` 单文件定位、无 Electron/AI 侧边栏/文件树）
- `crates/dorat-core/src/keybindings.rs:10-80, 451-545, 656-688, 703-706, 743-771, 775-809, 845-929`（27 动作枚举、TOML 键名、解析别名、过时注释 `"25"`、macOS/Windows 默认表、等价键回退与冲突检测）
- `crates/dorat-core/src/config.rs:375-413, 479, 749-751, 1023-1030, 1273-1299, 1364-1365, 1509, 1722-1725`（`url_click_mode`、`[keybindings]` 解析与显式 `""` 保留）
- `crates/dorat-core/src/workspace.rs:49-56`（OSC 133 `ShellState`）
- `crates/dorat-client/src/view_input.rs:169-195, 456-648, 795-1105, 1483-1785`（7 层单锁状态机、`Ctrl+C` 特例、Popover/模态/菜单键盘路由）
- `crates/dorat-client/src/session_view.rs:3404-3469, 3665-4040, 4190-4209, 6294-6300`（PTY 编码回底、选区、URL 点击、`Shift` 绕过 TUI、Bracketed Paste）
- `crates/dorat-client/src/text_field.rs:286, 300-316, 513-591, 629-634`（输入框编辑、掩码复制保护、单行化粘贴）
- `crates/dorat-client/src/settings_panes/keybindings.rs:19-286`（GUI 录制器、冲突确认弹窗、单键/全量重置）
- `crates/dorat-client/src/runtime.rs:869, 3205, 3218`（过时注释 `"24"`、`ConfigChanged` 菜单重建）
- `crates/dorat-vt/src/input.rs:64-89, 334-366`、`crates/dorat-vt/tests/vt_tests.rs:190-230`（`WIN32_INPUT = false`、Kitty/modifyOtherKeys 测试、DEC 2004）
- `crates/ghostty-vt-sys/build.rs:10`、`scripts/build-libghostty-vt.sh:179`（`-nokitty` 仅禁图形协议）
- `crates/dorat-gui/src/macos/window.rs:327-341, 437-709, 2399-2431, 3165-3446, 3786-3895, 4454-4582`（`NSUserDefaults`、动态 `NSMenu`、过时注释 `"24"`、`performKeyEquivalent:`、IME、`macos_event_to_key_code`）
- `crates/dorat-gui/src/windows/window.rs:2115-2307, 2523-2605, 3363-3423, 3686-3711`、`crates/dorat-gui/src/win_chrome.rs:267`（`VK_PROCESSKEY`、`AltGr`、`Alt+F4`、`win32_vk_to_key_code`、`WM_CHAR`）
- `web/js/app.js:361-372, 2226-2269, 2328-2445, 2554-2617`、`web/js/terminal.js:200, 252, 380, 586-604, 670-685, 943-974`、`web/js/keypad.js:22-37, 60-106, 144-157`（`Alt+Shift+T` 漏判 `!e.ctrlKey`、`xterm.js` 透传、移动虚拟键盘）

### `3rd/ghostty`（`1.4.1-dev` / `90c60853d`）

- `build.zig.zon:3`（`.version = "1.4.1-dev"`）
- `src/input/Binding.zig:31-70, 74-213, 303-1007, 1808-1812, 1872-1986, 2126-2167, 2578-2582, 2720-2765, 3905-3906, 4927-4943`（4 个前缀、解析器、89 动作、`physical:` 旧兼容、`reverse` 排除规则、`chain=`、`getEvent` 优先级）
- `src/config/Config.zig:102-106, 930-1000, 1474, 1639-1686, 1716, 1802-1804, 1847-1850, 1918-1987, 2569-2602, 2776, 3520-3553, 3716, 3960, 6718-7592`（默认绑定、3 组 Linux 覆盖 quirk、`mouse-*`、`key-remap`、`macos-option-as-alt`、`macos-shortcuts`、Natural Text Editing）
- `src/config/conditional.zig:9-60`（仅限枚举条件如主题，无 per-app 键位）
- `src/Surface.zig:62, 3050-3225`（`max_active_key_tables = 8`、查找栈顺序、`unconsumed:` / `performable:` / `ignore`）
- `src/input/key_encode.zig:98-120`、`src/input/kitty.zig:1-134`（编码协议优先级与 Kitty 键码表）
- `macos/Sources/Ghostty/Ghostty.MenuShortcutManager.swift:10-115`、`macos/Sources/App/AppDelegate.swift:241, 1023-1079, 1244-1310`、`macos/Sources/App/MainMenu.xib`（菜单同步、6 项硬编码等效键、`ApplePressAndHoldEnabled`、Secure Input）
- `macos/Sources/Ghostty/Surface View/SurfaceView_AppKit.swift:1132-1219, 1326-1380`、`macos/Sources/Features/Global Keybinds/GlobalEventTap.swift:90-92`、`macos/Sources/Features/App Intents/KeybindIntent.swift:4-15`、`macos/Sources/Features/Command Palette/CommandPalette.swift:12, 416`
- `src/apprt/gtk/class/application.zig:1184-1226`、`src/apprt/gtk/winproto/wayland.zig:75`、`src/apprt/gtk/class/global_shortcuts.zig:194-229`（GTK 菜单加速键同步、Wayland 全局热键）

### `3rd/iTerm2-master`（`3.7-dev`）

- `version.txt:1`（`3.7.%(extra)s`）
- `sources/AppKit/iTermApplication.m:395-472, 562-695, 783-828, 856-970`（`sendEvent:` 9 层分发、Leader、Secure Input 兜底、物理键建议、Workgroup Peer）
- `sources/MainMenu/Base.lproj/MainMenu.xib`（140+ 条绑定、真实冲突 `L2128/2467` 与 `L2135/2474`、`Web` 菜单 `L2638-2664`、AI `L796-802/1256/1293/1493/2506`、tmux `-CC` `L441-479`）
- `sources/MainMenu/MainMenuMangler.swift:245-356`（Web/终端动态菜单键位交换）
- `sources/Keyboard/iTermKeyBindingAction.h:20-119`、`iTermKeyBindingAction.m:268-295, 472-505`（79 个 `KEY_ACTION`、`ApplyMode`、Escaping、`SEQUENCE`、`INVOKE_SCRIPT_FUNCTION`）
- `sources/Keyboard/iTermKeyMappings.m:40-57, 123-139`、`iTermKeystroke.h:13`、`iTermKeystroke.m:347-459`、`iTermModifierRemapper.h:12-18`（Profile→Global 查询、Leader 标志、物理键匹配）
- `sources/Keyboard/iTermUndoCloseMigrationWarning.swift:5-9`、`iTermUndoCloseShortcutChangeWarning.swift:5-11`（`Cmd+Shift+T`/`U` 迁移与弹窗）
- `sources/Settings/iTermKeyMappingViewController.m:39-156, 424-585`、`iTermPresetKeyMappings.swift:10-152`、`iTermPreferences.m:583, 727-730, 899-931`、`Pages/KeysPages.swift:89-151`、`Pages/ProfilesKeysPages.swift:236-330`（GUI 编辑器、Presets、JSON 导入导出、`ApplePressAndHoldEnabled`、Hotkey Window）
- `sources/AutomaticProfileSwitching/AutomaticProfileSwitchingSession.swift:12, 67`、`sources/PTYSession/PTYSession.m:7591-7627, 9184, 20757, 21092, 27586`（自动切换 Profile、按键编码优先级、`KeystrokeFilter`）
- `sources/proto/Api.pbobjc.h:237, 3674-3700`（Python API `KeystrokeMonitor` / `KeystrokeFilter`）
- `sources/VT100/VT100Terminal.h:20-27, 88-90`、`VT100Terminal.m:3253-3256`（Kitty 5-flag、`cursorMode`/`keypadMode`）
- `sources/CopyMode/iTermCopyModeHandler.m:203-267, 615-645`、`OtherResources/iTermCopyModeKeyBindings.dict`（69 条 Vim Copy Mode + Hint 跳转模式）
- `plists/DefaultGlobalKeyMap.plist`（14 条）、`plists/DefaultBookmark.plist`（0 条）、`plists/PresetKeyMappings.plist`（3 套）、`plists/DeprecatedProfileKeyMappings.plist`（55 条）、`plists/DefaultPointerActions.plist`（6 条）
