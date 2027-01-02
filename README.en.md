# IME Indicator

[简体中文](./README.md) | English | [日本語](./README.ja.md) | [한국어](./README.ko.md)

A lightweight, real-time Windows input method and Caps Lock indicator. It displays a small colored dot next to your text caret to indicate the current input language (English, Chinese, Japanese, Korean, or any system language) and Caps Lock state—minimalist, unobtrusive, and effective.

![GUI settings window](./assets/GUI.png)

![demo](./assets/demo.gif)

## Features

When an editable caret is first detected, a brief `A`, `中`, `英`, or unknown `?` popup appears nearby; Caps Lock `A` remains white. Caret movement within the same focus only moves it; a state change shows it again. Configure its offset, duration, text size, padding, and opacity in `[text_popup]` or Settings. You can also choose whether to show it again when focus returns to an input field in the same window.

- **Auto-switch method**: `method = "ime"` sends generic `WM_IME_CONTROL` requests and waits for fresh WM readback. `method = "nova"` reads and sets the actual Rime `ascii_mode` for Nova's active/last session. Missing sessions, timeouts, and errors remain unknown (gray indicator and `?`); `open == 0` and WM mirrors never imply English in Nova mode. Requests wait for 80ms of stable focus. If Caps Lock is on, the Indicator sends one Caps Lock key event to turn it off before writing Chinese/English; if it remains on, the mode write is skipped. Nova auto-switch chooses a target from per-app memory or the default/exception rules, and sends SET only when the executable, input layout, or rules change. Child-control focus, caret probing, and keyboard shortcuts do not retrigger a switch. It sends SET after focus is stable without waiting for a preliminary GET. A first-seen app remains unknown until the SET reply, so the prior app's active/last state is not flashed. An unavailable SET result is retried once; a valid mismatch is shown as returned and is not written again. Nova active/last changes are broadcast immediately through a Windows registered message. Before the first broadcast, 100ms GET supports older Nova builds; once broadcast support is detected, the broadcast is authoritative so an old active/last GET cannot overwrite it.
- **Nova session IPC**: Uses the official bounded named-pipe API with a maximum 180ms per I/O. GET and SET always use session ID `0` for Nova's active/last session. It does not detect TSF profiles; with another input method active, commands may still target Nova's active/last session.
- **Per-app state memory**: During the Indicator process lifetime, confirmed Chinese/English states are remembered by executable name (case-insensitive). Returning to a seen app prefers its remembered state; a first-seen app starts from the configured default and exception-list rules. Changing between `ime` and `nova` clears the old method's runtime memory so the new method initializes from the current rules. Nova does not store per-app state.

- **Multi-language & Caps Lock Indicator**: Customize indicator colors per language using ISO 639-1 codes (`en`, `zh`, `ja`, `ko`, `fr`, `de`, etc.), plus a high-priority `caps` color that overrides language colors when Caps Lock is active. Unconfigured or `"off"` states are hidden automatically.
- **Caret Following**: Displays a colored dot near the text caret across Notepad, VS Code, Chrome, Windows Terminal, Zed, WeChat, and more.
- **Text Popup Anchor**: The status popup follows the real caret when available; if an editable UIA control exposes no caret yet, its control rectangle anchors the popup so you do not need to type first.
- **Auto Switch**: On foreground app changes, unlisted apps use the default Chinese or English state. Apps in the exception list use the opposite state; its title changes with the default. Automatic switching writes only on Chinese input layouts; other layouts are left alone. The list matches executable names with wildcards.
- **Graphical Settings**: Open from the tray menu to preview and tune the indicator in real time. Drag the crosshair onto a window to pick its program name; changes apply immediately.
- **Config File**: `config.toml` is still directly editable, with automatic completion of missing keys and fallback for invalid values.

## Project Structure

This repository contains two implementations:

- **[rust_indicator/](./rust_indicator/) (Recommended)**:
  - Built with Rust + Win32 API, with the UI powered by [cpui](https://github.com/DEEIX-AI/cpui).
  - **Single-file executable**: Compiles to a standalone `.exe` with an embedded icon and no runtime dependencies.
  - **System tray & graphical settings**: Runs quietly in the background; the settings window opens on demand.

- **[python_indicator/](./python_indicator/) (Reference)**:
  - Original Python + ctypes prototype.
  - Useful as a reference for Win32 API calls.
  - Requires a Python environment.

## Quick Start

Download the pre-built [IME-Indicator.exe](https://github.com/HaujetZhao/IME-Indicator/releases/latest/download/IME-Indicator.exe) from the Releases page and run it directly.

## Build from Source (Rust)

1. Install [Rust](https://www.rust-lang.org/).
2. Enter the `rust_indicator` directory.
3. Run in debug mode: `cargo run`.
4. Build release binary: `cargo build --release`.

---
Authors: Antigravity & Haujet  
GitHub: [https://github.com/HaujetZhao/IME-Indicator](https://github.com/HaujetZhao/IME-Indicator)  
License: [MIT License](./LICENSE)
