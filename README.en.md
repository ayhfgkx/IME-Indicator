# IME Indicator

[简体中文](./README.md) | English | [日本語](./README.ja.md) | [한국어](./README.ko.md)

A lightweight, real-time Windows input method and Caps Lock indicator. It displays a small colored dot next to your text caret to indicate the current input language (English, Chinese, Japanese, Korean, or any system language) and Caps Lock state—minimalist, unobtrusive, and effective.

![GUI settings window](./assets/GUI.png)

![demo](./assets/demo.gif)

## Features

When an editable caret is first detected, a brief `A`, `中`, `英`, or unknown `?` popup appears nearby; Caps Lock `A` remains white. Caret movement within the same focus only moves it; a state change shows it again. Configure its offset, duration, text size, padding, and opacity in `[text_popup]` or Settings. You can also choose whether to show it again when focus returns to an input field in the same window.

- **Auto-switch method**: `method = "ime"` sends generic `WM_IME_CONTROL` requests and waits for fresh WM readback. `method = "nova"` uses ID 0 for Nova's single global input mode. With a Rime session it reads/writes actual `ascii_mode`; without one, GET returns the latest global mode and SET queues the target for the next session. Pipe timeouts and errors remain unknown (gray indicator and `?`); `open == 0` and WM mirrors never imply English in Nova mode. Requests wait for 80ms of stable focus. If Caps Lock is on, the Indicator sends one Caps Lock key event to turn it off before writing Chinese/English; if it remains on, the mode write is skipped. Nova auto-switch chooses a target from per-app memory or the default/exception rules, and sends SET only when the executable, input layout, or rules change. Child-control focus, caret probing, and keyboard shortcuts do not retrigger a switch. It sends SET after focus is stable without waiting for a preliminary GET. A first-seen app remains unknown until the SET reply, so the prior app's cached global mode is not flashed. The SET reply confirms Nova's global mode; without a session, Nova returns and caches the target for the next session. A GET, SET reply, or broadcast that conflicts with the Indicator target is corrected through the same automatic SET path. Nova broadcasts use `wParam=1/2`, `lParam=0`; ID 0 has no app source, so a global broadcast is never stored as per-app memory. Caps Lock is cleared and read back before every automatic SET; a failed verification cancels the SET. Before the first broadcast, 100ms GET supports older Nova builds; afterward, the broadcast is authoritative.
- **Nova session IPC**: Uses the official bounded named-pipe API with a maximum 180ms per I/O. GET and SET always use ID `0` for Nova's global mode; Nova applies a queued SET when the next Rime session appears. It does not detect TSF profiles; with another input method active, commands still operate on Nova's single global mode.
- **Optional per-app state memory**: Off by default. Pick or enter exe names in Auto Switch settings and choose a 1–1440 minute TTL. Only selected apps may use a remembered WM IME state while its TTL is valid; expiry removes it, and the next app entry uses `default_state/match`. Unselected apps are never remembered. Nova ID 0 GET/broadcast is global and has no app attribution, so it never writes per-app memory; conflicts are corrected to the Indicator target.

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
