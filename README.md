# 输入指示器 (IME Indicator)

简体中文 | [English](./README.en.md) | [日本語](./README.ja.md) | [한국어](./README.ko.md)

一个轻量级的 Windows 输入法与大小写状态实时提示工具。在文本光标旁用彩色小点指示当前输入语言（中、英、日、韩及任意系统语言）与 CapsLock 状态，极尽简洁克制但有效。


![GUI 设置界面](./assets/GUI.png)

![demo](./assets/demo.gif)



## 核心特性

- **多语言与大写锁定指示**：按语言（ISO 639-1 语言码，如 `zh`/`en`/`ja`/`ko`/`fr`/`de` 等）自定义指示颜色；支持 `caps` 高优警示色，开启 CapsLock 时优先覆盖语言颜色。
- 进入可编辑输入位置时，caret 附近短暂显示 `A`、`中`、`英` 等文字；同焦点内移动 caret 只移动浮窗，状态变化才重弹。可调 `[text_popup]` 的位置偏移、时长、文字大小、边距和透明度；还可设置同窗口重新进入输入框时是否再次提醒。颜色设为 `"off"` 只影响上游彩点，不会隐藏文字浮窗。
- **光标跟随**：在文本光标下方显示彩色指示球（支持记事本、VS Code、Chrome、Windows Terminal、Zed、微信等主流软件）。
- **自动切换**：切换到前台程序时按默认状态（中文/英文）设置输入状态；命中例外名单时切为相反状态。名单标题随默认状态显示为“英文程序名单”或“中文程序名单”，按程序文件名匹配。仅处理中文输入布局；关闭自动切换时不改输入状态。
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

## 自行编译 (Rust 版)

1. 安装 [Rust](https://www.rust-lang.org/)。
2. 进入 `rust_indicator` 目录。
3. 运行调试：`cargo run`。
4. 编译发布版：`cargo build --release`。

---
作者：Antigravity & Haujet  
GitHub: [https://github.com/HaujetZhao/IME-Indicator](https://github.com/HaujetZhao/IME-Indicator)  
许可证：[MIT License](./LICENSE)

