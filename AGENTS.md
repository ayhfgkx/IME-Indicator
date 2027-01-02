# AGENTS.md

Windows 输入法多语言与大写锁定状态指示工具：在文本光标旁以彩色小点提示当前输入语言（ISO 639-1 语言码）及 `caps` 大写锁定状态，并支持按前台程序自动切换中文/英文：未命中名单使用默认状态，命中例外名单使用相反状态。托盘进程常驻后台，图形设置窗口以独立进程按需拉起。

仓库含两个实现：`rust_indicator/`（主力，所有新功能与修复只进此目录）与 `python_indicator/`（早期原型，仅作 Win32 调用参考）。

## 构建、测试与排查

按当前仓库工作约束，不在本机运行 Rust/Cargo。修改后可运行 `git diff --check`；Windows tests/release 由 `.github/workflows/windows-rust.yml` 验证。以下 Cargo 命令仅作手动开发参考，不代表本任务在本机执行：

```powershell
cargo run              # 调试运行托盘与指示器（windows 子系统无控制台输出）
cargo build --release  # 发布构建（单 exe，开启 LTO）
cargo test             # 纯逻辑单测（config.rs、ime_switcher.rs、updater.rs 及 gui 下的拾取/规则/主题等）
```

- **GUI 依赖**：设置窗口基于 [cpui](https://github.com/DEEIX-AI/cpui)，`Cargo.toml` 中为本地 path 依赖（有意跟随本地 HEAD，不用发版滞后的 crate）。换机构建需自备 cpui 仓库并调整路径。
- **单独调试设置窗口**：`cargo run -- --settings` 直接拉起设置进程；正常使用时由托盘左键或菜单「设置」拉起。
- **嵌套构建**：`build.rs` 会自动以 release 模式嵌套构建 `payload_ime/` 并通过 `IMECOMP_DLL` 环境变量由 `include_bytes!` 内嵌进主程序（`Cargo.toml` 的 `default-members` 刻意排除了 `payload_ime`）。
- **运行日志**：无控制台输出；排查问题时将 exe 同目录 `config.toml` 的 `[log] level` 设为 `"debug"`，日志写入 exe 同目录 `latest.log`（单文件追加，启动时超 1MB 自动重建）。轮询类日志按「内容变化才打」收口，不会刷屏。`--settings` 进程刻意不初始化 logger，避免与宿主争写同一文件，错误以窗口内 toast 呈现。
- **Win32 行为探针**：Win32 相关逻辑（光标探测、IME 读写、悬浮窗）无自动化测试，改动前/后结合 `tools/` 探针验证：
  - `tools/caret_probe_gui.py`：与 `caret_detector.rs` 探测路径对应的实时 GUI 探针（`uv run --with uiautomation python -u tools/caret_probe_gui.py`）
  - `tools/ime_switch_test.py`：复刻 `ime_switcher.rs` 切换逻辑，用于测试第三方输入法
  - `tools/test_*.py`：设置窗口 IPC / 重启 / 显隐行为的外部验证脚本
- **验收边界**：UI 视觉、动效与动态跟随体验由用户本人实测验收，代理不替代验收。

## 架构与模块地图

### 进程与线程模型（`main.rs`）

进程分两类：托盘宿主（单实例常驻，负责指示与托盘）与设置窗口（用户打开时独立拉起，带 `--settings`）。两者不共享内存地址空间，只通过 Win32 IPC 协作。

宿主由主线程和检测线程协作：

1. **主线程**：托盘消息循环（`tray.rs`，`Shell_NotifyIconW`），同时承载 `WM_COPYDATA` 跨进程命令。
2. **检测线程（`run_detector_loop`）**：每 `100ms` 读取输入语言与 CapsLock 状态（`resolve_color`），并仅在前台程序/输入布局或自动切换规则变化时应用目标状态；随后跑文本 caret 探测管线，并按配置的 caret 跟踪间隔复用新鲜位置刷新 overlay。

设置窗口是独立进程（cpui 事件循环）；它持有配置草稿，通过 IPC 让宿主预览/落盘/重启。Raw Input 活动监听独立维护静默时间与左键状态；输入活动仅唤醒检测线程，绝不能直接触发输入模式 SET。

### 模块职责

| 模块 | 职责 |
| :--- | :--- |
| `main.rs` | 线程编排、`SharedState`、`resolve_color`（`caps` 高优覆盖语言色） |
| `caret_detector.rs` | 五路光标探测管线与只读文档门控 |
| `ime_detector.rs` | 键盘布局语言码提取、CJK IME 原生/英文态探测、`ImeTracker` 防抖、`caps_lock_on` |
| `ime_switcher.rs` | 按前台程序、输入布局与规则代数去重的自动切换状态机，按配置下发 IME 消息或 Nova ID 0 mode SET；不得注入 Ctrl/Shift+Space |
| `ime_comp.rs` & `payload_ime/` | 针对自绘应用的 DLL 注入通道与共享内存读取 |
| `dpi.rs` | `PER_MONITOR_AWARE_V2` 下的多屏物理坐标与字高换算 |
| `overlay.rs` | GDI+ 分层窗口绘制与位置更新（按上次状态缓存跳过重复重绘） |
| `config.rs` | 零依赖 TOML 解析、模板合并、`parse_and_repair` 校验回退、不可变快照与代数热更新 |
| `tray.rs` / `logger.rs` | 系统托盘菜单与极简文件日志 |
| `gui/` | cpui 设置窗口：五个页面、文本 caret 预览舞台、拖动拾取、无边框窗口子类化 |
| `ipc.rs` | `WM_COPYDATA` 命令、设置窗单实例与 HWND 发布、宿主存活探测 |
| `updater.rs` | 「关于」页版本检查、下载与自替换 |
| `autostart.rs` | 开机自启（普通权限写 Run 键，管理员写最高权限计划任务） |
| `i18n.rs` | 托盘/对话框四语文案与语言热切换（设置窗口文案另在 `gui/locale.rs`） |
| `idle_wake.rs` | 键鼠与窗口活动监听、左键状态跟踪与松手延迟任务，空闲后进入事件驱动休眠 |
| `win_ctx.rs` | 前台窗口快照、进程名/提权判定、exe 目录与 shell 打开 |

## 关键设计与硬约束

### 1. 光标检测管线（`caret_detector.rs`）

按 `config.toml` 中 `[caret] methods` 的配置顺序依次尝试（不列入即不启用）：

1. `gui_info`：`GetGUIThreadInfo.hwndCaret`，过滤 `(0,0)` 的 `1x1` 占位 caret 及虚拟屏幕外坐标，覆盖记事本等原生控件。
2. `msaa_caret`：`AccessibleObjectFromWindow(OBJID_CARET)`，结合 `INVISIBLE` 状态位过滤 Chromium 失焦残留，覆盖 VS Code / Edge。
3. `uia_selection`：UIA TextPattern `GetSelection` 包围盒取右缘；无选区时将退化区间扩一个字符格，并用 `CompareEndpoints` 区分插入点在格左缘还是右缘，覆盖 Listary 自绘控件与 Windows Terminal。
4. `ime_comp`：注入目标进程读取 IME 组合窗坐标（见下节），覆盖 Zed 等自绘应用。
5. `uia_empty_edit`：可编辑 Edit/Document 且前路全空时返回控件左上角，兜底微信空输入框。

- **只读文档门控**（`focus_is_readonly_document`）：仅闸住 UIA 推断类（`uia_selection`、`uia_empty_edit`）以防浏览器只读页面误报；**不能**闸 `gui_info` / `msaa_caret`（真实系统插入符，否则 conhost 等会被误杀）。

### 2. 注入通道（`ime_comp.rs` + `payload_ime/`）

- **双重安全边界**：需同时满足 `[caret] methods` 包含 `ime_comp` **且**前台进程命中 `[ime_comp] match`（默认 `zed.exe`）才会触发注入；注入失败静默返回 `None`（可能被杀软拦截）。
- **常驻与回收模型**：`payload_ime.dll` 注入一次即常驻目标进程，每 `50ms` 按指示器写入的 HWND 直连采样 `ImmGetContext`；指示器每拍用 `WaitForSingleObject` 验活（按 PID 缓存多目标），目标退出时内核句柄置有信号，payload 借同一哨兵句柄 `FreeLibraryAndExitThread` 自卸载。
- **共享内存协议**：命名段 `Local\ime_indicator_comp_{pid}`，双侧通过 `#[path]` 共用 `payload_ime/src/shm.rs`（奇偶 seqlock 原子协议）；**修改内存布局必须双侧同步重编**。

### 3. 输入语言、CapsLock 与自动切换（`ime_detector.rs` / `ime_switcher.rs`）

- **语言探测两层解耦**：先由 `GetKeyboardLayout` + `GetLocaleInfoW(LOCALE_SISO639LANGNAME)` 取 ISO 639-1 语言码（`ImeTracker` 缓存布局并做连续超时防抖）；对中日韩（`zh`/`ja`/`ko`）等 IME 布局再经 `ImmGetDefaultIMEWnd` + `WM_IME_CONTROL`（`IMC_GETOPENSTATUS` / `IMC_GETCONVERSIONMODE`）以 `IME_CMODE_NATIVE` 区分原生输入态与英文态（英文态统一归为 `en`）。`open==0` 默认判英文以兼容微信假镜像；但若 open 持续为 0 期间观测到 NATIVE 位翻转（小狼毫类 IME），则转为按 `conv` 判定，直到 open 恢复为 1 或切换窗口/布局后重置。
- **自动切换规则**：`[autoswitch] default_state` 只允许 `zh` / `en`，默认 `zh`；空 `match` 表示所有前台 exe 使用默认状态，命中 `match` 的程序使用相反状态。per-exe memory 默认关闭；仅 `memory_match` 选中的程序可记忆状态，`memory_minutes` TTL 为 1–1440 分钟，过期立即清理，之后按 `default_state/match`。Nova ID 0 GET/SET 回包本身不写 memory；稳定广播仅在同一 exe/layout/config generation 内确认真实状态变化时归属于当前 exe，自动 SET 产生的广播不得刷新 memory。切换 app/layout 后先建立新 generation 基线，未选 exe 不记忆。自动 SET 目标只来自有效的选中 app memory 或 Indicator default/match。同一 exe 的多个 HWND/线程按一个应用处理；只按 exe、输入布局或规则代数变化触发，子控件焦点、caret 探测和键盘/快捷键活动均不得触发 SET。自动写入仅针对中文主语言布局 `0x004`；英文布局保持英文，日/韩等其他布局不改写。Nova 观察状态与目标冲突时，应通过同一自动 SET 路径纠正回目标。
- **自动 SET 与 Caps Lock**：所有自动 mode SET 入口（包括 Nova broadcast/GET 冲突纠正）都必须走同一个 CapsLock 关闭 helper：只发送一次 CapsLock down/up，再从前台输入队列短暂轮询确认（有界 200ms）；失败明确记录并取消该 mode SET，不得为确认失败重复 toggle。运行期间每次前台 executable 变化也必须调用该 helper 并读回 CapsLock，即使无需切换中英；同一 exe transition 只处理一次。失败阻止该 exe/config generation 的 SET，配置规则 generation 改变后的新 SET 必须重新检查真实 CapsLock。AutoSwitcher 不可注入 Ctrl/Shift+Space；日志无键码时不得把 Ctrl 事件写成已确认的具体键。不得修改 Nova/Rime active 用户配置。
- **切换方式（`[autoswitch] method`）**：
  - `"ime"`（默认）：通用 IME 路径，按目标调用 `WM_IME_CONTROL`；请求发送后状态保持未知，直到第一次新鲜 WM readback，并记录实际不匹配。
  - `"nova"`：使用官方 bounded named-pipe API 的 ID 0 操作 Nova 单一全局输入状态。session 可用时读写实际 Rime `ascii_mode`；无 session 时 GET 返回最近全局状态，SET 更新全局目标并在新 session 创建时应用。目标只来自有效的 opt-in per-exe 记忆或 default/match。Nova 变化广播只传 `wParam=1/2` 和 `lParam=0`，广播本身无 exe 身份；接收时必须已处于稳定 exe/layout/config/focus 且无 app/focus transition 或 pending switch/set，100ms 确认时继续要求相同 generation/focus 且无 pending 操作，才可归属当前 exe。自动 SET 广播标记必须匹配 SET generation 与目标 mode，其他 mode 广播不得消费标记。超时/错误保持未知；不从 WM 镜像或 `open == 0` 推断英文，不回退到 WM。Nova 状态与 Indicator 目标不匹配时按目标纠正；单个 app/layout generation 与目标最多纠正 3 次，尝试间隔递增，避免失败时无限 SET。每次 I/O timeout 为 180ms；首个广播前用100ms GET兼容旧 Nova，确认广播支持后以广播为准。Nova 回包按 exe、布局和配置代数校验。
  - 两种方式共用同一自动切换决策和 80ms 稳定焦点 pending；子控件焦点代数变化不重新计时。Nova pending 按 exe/布局验证，`ime` pending 仍要求原前台窗口稳定。若 Caps Lock 开启，发送中英写入前先单独发送一次 CapsLock 解除大写；若无法关闭，则取消本次中英写入。
  - 文字浮窗优先用真实 caret 坐标；无 caret 时用非只读 UIA Edit/Document 的控件矩形作为 popup anchor。Caret dot 仍只用真实 caret 位置。
  - `DetectorWorker` 仅为 opt-in exe 保存带 TTL 的状态。切换 `ime`/`nova` 时保留仍有效且仍被选中的记忆；Nova 全局广播只有通过稳定、同 generation 的状态变化归属校验后才可更新选中 exe memory，Indicator 自动 SET 产生的广播不刷新 TTL。

### 4. 配置与多屏 DPI

- **配置（`config.rs`）**：`config.toml` 位于 exe 同目录（开发时在 `target/debug/config.toml`，`rust_indicator/config.toml` 已被 gitignore）。`[colors]` 为动态字典段，只要用户配置存在非空 `[colors]` 段即原文透传，不强制补回用户注释/删除的键；其余段缺失键补默认并回写，模板外旧键丢弃，无效值由 `parse_and_repair` 回退默认并回写。
- **运行期配置模型**：内存中保存不可变 `Arc<Config>` 快照 + 单调递增 `generation`。设置窗口走两条写路径：`save_config` 序列化落盘并刷新快照与代数；`apply_preview_toml` 只刷新内存不落盘。宿主检测线程通过 `ConfigWatcher` 观察代数变化拉取新快照，实现 caret 样式、托盘显隐、日志级别与语言同步。
- **四语资源**：默认配置模板与注释在 `rust_indicator/assets/config.{zh,en,ja,ko}.toml`，新增配置键必须四份同步（单测会检查模板无缺项）；设置窗口文案在 `gui/locale.rs`，托盘/对话框文案在 `i18n.rs`，同样需四语补齐。
- **DPI（`dpi.rs`）**：启动即升 `PER_MONITOR_AWARE_V2`。`rect_to_physical` 区分 PM-Aware 窗口（`ClientToScreen` 直转）与 System/Unaware 窗口（按所在屏 DPI 缩放客户区偏移）。

### 5. 图形设置窗口（`gui/` + `ipc.rs`）

- **进程与生命周期**：托盘左键或菜单「设置」调用 `ipc::toggle_or_spawn_settings`——已有窗口则切换显隐，否则以 `--settings` 拉起子进程；`Local\ime_indicator_settings` 互斥锁保证设置窗单实例，冷启动期另有 1 秒 spawn 冷却防连点双开。设置进程不初始化 logger、不抢宿主单实例锁。宿主已常驻时再次运行 exe（无参数）会置位命名事件 `Local\ime_indicator_show_settings`（内核对象，不受 UIPI 完整性级别限制，提权宿主也能收到）后退出，由宿主监听线程置前/拉起设置窗口（托盘左键才是切换显隐）——托盘图标被隐藏后仍可借此唤出界面，且设置子进程继承宿主权限、IPC 不降级；带 `restart` 参数的启动仍按原逻辑等待旧宿主释放锁。
- **关闭语义**：用户 Alt+F4 / 关闭按钮 / Esc 默认仅隐藏，进程常驻，托盘可再唤出；宿主退出时向其存活窗口投递携带魔数 `HOST_QUIT_WPARAM` 的 `WM_CLOSE`，设置窗据此真正退出。若宿主已不在（`Local\ime_indicator_instance` 不可打开），关闭即退出——没有托盘入口可以唤回。
- **IPC（`WM_COPYDATA`）**：`PreviewToml`（内存预览）、`ReloadDisk`（从磁盘重载）、`RestartHost`、`RestartHostElevated`（宿主侧触发 UAC）。设置窗 HWND 发布到 `Local\ime_indicator_settings_hwnd` 供置前/显隐/退出关闭查询。命令用 `SendMessageTimeoutW`（1s 超时），返回 `Sent` / `HostNotFound` / `SendRejected` 三态；提权宿主会因 UIPI 拒绝低权限设置窗的消息，界面须区分提示。
- **配置草稿同步（`gui/sync.rs`）**：设置窗持有 `draft` 与 `initial`。离散修改（开关、增删项、选项）立即 `save_config` 落盘并通知宿主；连续修改（滑块、数字框、调色盘、舞台拖拽）30ms 节流发 `PreviewToml`，停止 350ms 后防抖落盘。窗口隐藏/退出前 `flush_if_dirty`，保证不丢改动。侧栏底部显示「已保存 / 预览中」并可在有改动时一键还原。
- **页面**：`gui/pages/` 下为「指示器」（文本 caret 预览、语言色表、大小/偏移）、「自动切换」（开关、默认中/英状态、动态命名的反向例外名单及 `ime` / `nova` 方法）、「探测规则」（按 exe 定制光标探测方法顺序 + `ime_comp` 注入名单）、「系统」（开机自启、托盘、语言、日志级别、采样间隔、重启宿主）、「关于」（更新、使用说明、友链）。页面只产出 `PageChange` / `PageOutcome`，不直接碰 IPC。
- **拖动拾取（`gui/picker.rs`）**：`SetCapture` 主窗 → 每 16ms `GetCursorPos` → `WindowFromPoint` → 跳过自身进程与 DWM cloaked 幽灵窗 → `GetAncestor(GA_ROOT)` → 解析 exe 名 → cpui 叠加窗画描边与信息（不在目标窗口 DC 上落笔）。松手按发起拾取的输入框写回，Esc 取消。
- **窗口外壳（`gui/win_frame.rs`）**：cpui/winit 无边框窗口 + Win32 轻量子类化处理 `WM_NCCALCSIZE` / `WM_NCHITTEST`（边缘缩放、标题栏拖动、最小化/最大化/关闭按钮），并同步 DWM 圆角与暗色模式。主窗依赖 `WS_CAPTION` 识别，不能取「线程内首个可见窗口」——会命中 winit 内部消息窗。
- **自动更新（`updater.rs`）**：请求 GitHub `releases/latest`，直连失败回退 `gh-proxy.org`；只接受以 `.exe` 结尾的 release 资产。下载到 `<exe>.new`，把当前 exe 改名为 `<exe>.old*`，再把新文件改名为当前 exe；下次启动 `cleanup_old_exe` 清理旧备份。下载完成由「关于」页通知宿主重启。

## 发布与参考文档

- **Windows CI**：`.github/workflows/windows-rust.yml` 在推送/PR 时运行 Rust tests 与 release 构建，并上传 Windows x64 artifact；Win32 视觉和真实 IME 行为仍需桌面实测。
- **发版**：同步更新 `rust_indicator/Cargo.toml` 的 `version` 并提交「版本 vX.Y.Z」，按需从已验证构建发布 exe 至 GitHub Releases。release 资产名必须以 `.exe` 结尾——「关于」页自动更新只挑选第一个 `.exe` 附件；版本号显示取自 Cargo 版本。
- **设计文档**：
  - `docs/superpowers/specs/2026-09-18-caret-editable-check-design.md`（只读文档门控设计）
  - `docs/superpowers/specs/2026-11-29-ime-comp-in-methods-design.md`（`ime_comp` 纳入 `methods` 调序设计）
  - `docs/superpowers/specs/2026-12-06-window-picker-design.md`（拖动拾取程序名）
  - `docs/HOOK注入取位方案.md`（微信 4.x 空输入框远线程 HOOK 调研）
  - `docs/调研-language-indicator多语言与低延迟机制.md`（多语言与探测机制调研）
- **源码注释原则**：各模块头部与关键分支含大量「实测结论」注释（如 CUAS 假镜像、GDI 对象泄漏、假 caret 坐标特征等），**修改任何 Win32 逻辑前务必先读对应模块注释，不要推翻已验证的实测结论**。
