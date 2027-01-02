# 输入指示器 (IME Indicator)

简体中文 | [English](./README.en.md) | [日本語](./README.ja.md) | [한국어](./README.ko.md)

一个轻量级的 Windows 输入法与大小写状态实时提示工具。在文本光标旁用彩色小点指示当前输入语言（中、英、日、韩及任意系统语言）与 CapsLock 状态，极尽简洁克制但有效。


![GUI 设置界面](./assets/GUI.png)

![demo](./assets/demo.gif)



## 核心特性

- **多语言与大写锁定指示**：按语言（ISO 639-1 语言码，如 `zh`/`en`/`ja`/`ko`/`fr`/`de` 等）自定义指示颜色；支持 `caps` 高优警示色，开启 CapsLock 时优先覆盖语言颜色。
- 进入可编辑输入位置时，caret 附近短暂显示 `A`、`中`、`英` 或未知状态 `?`；Caps Lock 的 `A` 保持白色。同焦点内移动 caret 只移动浮窗，状态变化才重弹。可调 `[text_popup]` 的位置偏移、时长、文字大小、边距和透明度；还可设置同窗口重新进入输入框时是否再次提醒。颜色设为 `"off"` 只影响上游彩点，不会隐藏文字浮窗。
- **自动切换方式**：`method = "ime"` 使用通用 `WM_IME_CONTROL` 请求并等待新鲜 WM readback；`method = "nova"` 通过 ID 0 读取并设置 Nova 单一全局输入状态；有 Rime session 时操作实际 `ascii_mode`，暂时没有 session 时 GET 返回最近全局状态，SET 保留目标并在下一个 session 创建时应用。IPC 超时或错误时状态保持未知（灰色及 `?`），绝不从 `open == 0` 或 WM 镜像推断英文。切换请求在焦点稳定 80ms 后发送；若 Caps Lock 开启，会先单独发送 CapsLock 解除大写锁定，再发送中英切换；CapsLock 无法关闭时跳过本次中英写入。Nova 自动切换按应用记忆或默认/例外规则决定目标，只在 exe、输入布局或规则变化时 SET；同一应用内的控件焦点、caret 探测和键盘快捷键不触发重复切换。焦点稳定后直接 SET，不等待前置 GET；首次应用在 SET 回包前保持未知，避免显示上一应用缓存的全局状态。SET 回包确认当前全局状态；无 session 时回复并缓存目标，等待下一个 session 应用。Nova GET、SET 回包或全局广播若与 Indicator 目标冲突，会按同一自动路径纠正回目标。Nova 全局中英状态变化通过 Windows registered message 广播（`wParam=1/2`，`lParam=0`）；因 ID 0 广播不携带 app 来源，不会据此更新任何 app 记忆。收到首个广播前以100ms GET兼容旧 Nova，确认广播支持后以广播为准。CapsLock 每次自动 SET 前都会尝试关闭并读回确认，失败则取消该 SET。
- **光标跟随**：在文本光标下方显示彩色指示球（支持记事本、VS Code、Chrome、Windows Terminal、Zed、微信等主流软件）。
- **文字浮窗**：优先跟随真实插入符；输入框暂未暴露 caret 时，用可编辑 UIA 控件矩形定位文字浮窗，不必先打字才显示。
- **自动切换**：切换到前台程序时按默认状态（中文/英文）请求切换；命中例外名单时请求相反状态。名单标题随默认状态显示为“英文程序名单”或“中文程序名单”，按程序文件名匹配。仅处理中文输入布局；关闭自动切换时不改输入状态。
- **Nova 全局输入状态 IPC**：`method = "nova"` 通过官方有界 named-pipe API 读取/设置一个全局中英状态；GET/SET 均使用 ID `0`，无 session 时读取最近全局状态，SET 会在下一 session 创建时应用。每次 I/O 最长 180ms。不检测 TSF profile；若当前使用其他输入法，命令仍作用于 Nova 全局状态。
- **可选应用状态记忆**：默认关闭。在自动切换设置中用拖动拾取或输入 exe 名选择应用，并设置 1–1440 分钟 TTL。仅选中的应用会在有效期内优先使用该应用最近一次可归属的 WM IME 状态；过期立即清除，之后重新进入时按 `default_state/match`。未选中应用永不记忆。Nova ID 0 GET/广播是全局状态，无法归属到某个 exe，因此不会写入 per-exe memory；目标冲突时按 Indicator 规则纠正。
- **图形设置界面**：托盘菜单打开，实时预览并调整指示球，拖动靶心可拾取程序名，改动即时生效。
- **配置文件**：也可直接编辑 `config.toml`，缺项自动补全，无效值回退默认。

## 项目结构

本仓库包含两个版本的实现：

- **[rust_indicator/](./rust_indicator/) (推荐)**: 
  - 使用 Rust + Win32 API 开发，界面基于 [cpui](https://github.com/DEEIX-AI/cpui)。
  - **单文件运行**：编译后为单个独立 `.exe` 文件，内嵌图标，无需运行时。
  - **系统托盘与图形设置界面**：后台常驻，设置窗口按需打开。

- **[python_indicator/](./python_indicator/) (参考)**: 
  - 原始的 Python + ctypes 实现。
  - 适合作为学习 Win32 API 调用的参考。
  - 需要 Python 环境运行。


## 直接运行

到 releases 界面下载 [已编译好的 exe](https://github.com/HaujetZhao/IME-Indicator/releases/latest/download/IME-Indicator.exe) 文件，双击运行即可。

## 光标探测性能测试

采样默认关闭。使用同一个新构建，在系统页面将日志级别设为 `debug` 或 `trace`；退出已有托盘宿主后，从 PowerShell 启动该构建（需在自己的测试副本中操作）：

```powershell
$env:IME_CARET_PROFILE = '1'
& 'C:\path\to\IME-Indicator.exe'
```

环境变量在宿主启动时读取；结束测试后退出宿主并在启动它的 PowerShell 中执行 `Remove-Item Env:IME_CARET_PROFILE`。日志位于 exe 同目录的 `latest.log`；启动时超过 1 MB 的旧日志可能被重建，请分别保存 A、B 两轮日志的副本。采样产生大量日志和磁盘 I/O，结果包含采样期间的干扰。

1. 在 GUI「探测规则」中新增 `alma.exe` 规则，第一轮保持 default 顺序：`gui_info → msaa_caret → uia_selection → ime_comp → uia_empty_edit`。IMEcomp 匹配名单须包含 `alma.exe`。
2. 在 Alma 中重复相同输入、移动光标、切换输入框与窗口等操作，保存第一轮日志。第二轮在该规则中只将 `ime_comp` 拖到 `uia_selection` 前，其他顺序保持不变；使用同一构建、配置和操作收集第二轮日志。比较时按相同应用、阶段和场景分别查看；规则调整会改变方法优先级，需核对坐标正确性。
3. 分别运行 `python tools/analyze_caret_profile.py 路径\第一轮.log` 和 `python tools/analyze_caret_profile.py 路径\第二轮.log`。脚本只读日志，按阶段和程序统计全部样本的次数、微秒 p50/p95/p99（最近秩）、无效快照及未命中比例；未命中和无效样本也包含在耗时分布中。两轮分别统计并比较同一口径；例如同一场景的 A 段 p95 从 300000µs 降至不超过 30000µs 才是该指标的 10 倍。

`[caret-profile]` 记录 A 段完整 `probe` 或 B 段独立 `detect_pos` 的调用时长，B 复用 A 结果时不产生样本。`exe_hex` 是快照已有进程文件名的 UTF-8 十六进制编码，不记录输入文字或命令行；A 的 `hit` 表示当拍探测方法直接返回位置，不把 `held` 的旧保持位置算作新命中；B 的 `hit` 表示可用位置命中，B 的来源和只读状态不可得，记为 `unknown`。A 的 `readonly` 表示只读门控命中，其他情况为 `unknown`，并不证明可编辑。`valid` 仅表示既有前台/焦点句柄/线程/布局快照校验通过，不保证同一窗口内控件未变，也不证明坐标准确。须人工核对匹配及非匹配应用、只读区域、同窗口不同控件、跨窗口和输入法状态的结果。方法调用耗时不等于用户操作到屏幕正确显示的延迟，后者须另外测量；无法仅凭采样声称已经达到 10 倍。

## 自行编译 (Rust 版)

1. 安装 [Rust](https://www.rust-lang.org/)。
2. 进入 `rust_indicator` 目录。
3. 运行调试：`cargo run`。
4. 编译发布版：`cargo build --release`。

---
作者：Antigravity & Haujet  
GitHub: [https://github.com/HaujetZhao/IME-Indicator](https://github.com/HaujetZhao/IME-Indicator)  
许可证：[MIT License](./LICENSE)

