# IME 표시기 (IME Indicator)

[简体中文](./README.md) | [English](./README.en.md) | [日本語](./README.ja.md) | 한국어

가벼운 Windows 입력 언어 및 Caps Lock 상태 실시간 표시 도구입니다. 텍스트 캐럿 옆에 작은 색상 점을 표시해 현재 입력 언어(한국어, 영어, 중국어, 일본어 및 모든 시스템 언어)와 Caps Lock 상태를 깔끔하고 방해 없이 알려줍니다.

![GUI 설정 창](./assets/GUI.png)

![demo](./assets/demo.gif)

## 주요 기능

편집 가능한 caret를 감지하면 가까이에 `A`, `中`, `英` 또는 알 수 없음을 뜻하는 `?` 팝업을 잠시 표시합니다. Caps Lock의 `A`는 흰색입니다. 같은 포커스에서 caret가 움직일 때는 위치만 따라가며 상태가 바뀌면 다시 표시합니다. `[text_popup]` 또는 설정 화면에서 위치, 표시 시간, 글자 크기, 여백과 불투명도를 조정할 수 있습니다. 같은 창에서 입력 칸으로 다시 돌아올 때 팝업을 다시 표시할지도 선택할 수 있습니다.

- **자동 전환 방식**: `method = "ime"`은 일반 `WM_IME_CONTROL` 요청을 보내고 새 WM readback을 기다립니다. `method = "nova"`는 ID 0으로 Nova의 단일 전역 입력 상태를 읽고 설정합니다. Rime session이 있으면 실제 `ascii_mode`를 조작하고, 없으면 GET은 최근 전역 상태를 반환하며 SET은 다음 session에 적용되도록 보류합니다. IPC 시간 초과/오류 시 상태는 알 수 없음(회색 및 `?`)으로 유지하며, `open == 0`이나 WM 미러만으로 영어라고 판단하지 않습니다. 요청은 포커스가 80ms 안정된 뒤 전송합니다. Caps Lock이 켜져 있으면 먼저 CapsLock 키를 한 번 보내 잠금을 해제한 뒤 중/영을 전환하며, 해제할 수 없으면 모드 쓰기를 건너뜁니다. 자동 전환은 앱 기억 또는 기본/예외 규칙으로 목표를 정하고, exe·입력 레이아웃·규칙이 바뀔 때만 SET을 보냅니다. 같은 앱 안의 하위 컨트롤 포커스, caret 탐지, 키보드 단축키는 재전환을 일으키지 않습니다. 포커스가 안정되면 사전 GET을 기다리지 않고 SET을 보냅니다. 처음 보는 앱은 SET 응답 전까지 상태를 알 수 없음으로 표시해 이전 앱의 캐시된 전역 상태가 깜박이지 않게 합니다. SET 응답은 Nova의 전역 상태를 확인하며, session이 없으면 목표를 반환하고 다음 session에 적용되도록 보류합니다. Nova GET, SET 응답 또는 브로드캐스트가 Indicator 목표와 다르면 같은 자동 SET 경로로 목표 상태를 다시 적용합니다. Nova 전역 중/영 상태 변경은 Windows registered message로 알립니다(`wParam=1/2`, `lParam=0`). ID 0 알림에는 앱 출처가 없으므로 앱별 기억에 저장하지 않습니다. 자동 SET 전마다 Caps Lock을 끄고 상태를 다시 읽어 확인하며, 확인에 실패하면 SET을 취소합니다. 첫 알림 전에는 구버전 Nova 호환을 위해 100ms GET을 사용하고, 알림 지원을 확인한 뒤에는 브로드캐스트를 우선합니다. 공식 named-pipe API를 사용하며 I/O는 최대 180ms입니다.

- **다국어 및 Caps Lock 표시**：ISO 639-1 언어 코드(`ko`/`en`/`zh`/`ja`/`fr`/`de` 등)별로 색상을 지정할 수 있으며, `caps` 색상은 Caps Lock 활성화 시 언어 색상을 덮어씁니다. 미설정 또는 `"off"` 상태는 자동으로 숨겨집니다.
- **캐럿 추적**：메모장, VS Code, Chrome, Windows Terminal, Zed, WeChat 등 다양한 앱의 입력 커서 위치에 색상 점을 표시합니다.
- **문자 팝업 위치**：실제 caret를 우선 사용하고, 입력 컨트롤이 아직 caret를 제공하지 않으면 읽기 전용이 아닌 UIA 컨트롤 사각형으로 팝업을 배치하므로 먼저 입력할 필요가 없습니다.
- **자동 전환**：앱이 바뀌면 선택된 앱의 TTL 내 기억 상태를 우선하고, 그 외에는 `default_state/match`를 적용합니다. 앱 상태 기억은 기본 꺼짐이며 설정에서 exe 이름과 1~1440분 TTL을 지정합니다. 선택하지 않았거나 만료된 앱은 규칙을 따릅니다. Nova ID 0은 전역 상태라 앱별 기억에 저장하지 않습니다. 중국어 입력 레이아웃만 변경하며 exe·레이아웃·규칙 변화만 자동 SET을 유발합니다. 하위 컨트롤 포커스, caret 탐지, 키 이벤트는 SET을 유발하지 않습니다.
- **그래픽 설정 창**：트레이 메뉴에서 열어 표시기를 실시간으로 미리 보고 조정할 수 있습니다. 조준점을 창으로 끌면 프로그램 이름을 가져오며, 변경 사항은 즉시 적용됩니다.
- **설정 파일**：`config.toml`을 직접 편집할 수도 있으며 누락된 항목 자동 보완과 잘못된 값 기본값 복원을 지원합니다.

## 프로젝트 구조

이 저장소에는 두 가지 구현이 포함되어 있습니다：

- **[rust_indicator/](./rust_indicator/) (권장)**：
  - Rust + Win32 API 로 개발되었으며 UI 는 [cpui](https://github.com/DEEIX-AI/cpui) 를 사용합니다.
  - **단일 실행 파일**：아이콘이 내장된 단독 `.exe`로 빌드되며 런타임이 필요 없습니다.
  - **시스템 트레이 및 그래픽 설정**：백그라운드에서 상주하며 필요할 때 설정 창을 엽니다.

- **[python_indicator/](./python_indicator/) (참고용)**：
  - 초기 Python + ctypes 프로토타입입니다.
  - Win32 API 호출 참고용으로 적합합니다.
  - 실행하려면 Python 환경이 필요합니다.

## 바로 실행하기

Releases 페이지에서 빌드된 [IME-Indicator.exe](https://github.com/HaujetZhao/IME-Indicator/releases/latest/download/IME-Indicator.exe) 파일을 내려받아 실행하면 됩니다.

## 직접 빌드하기 (Rust 버전)

1. [Rust](https://www.rust-lang.org/) 를 설치합니다.
2. `rust_indicator` 디렉터리로 이동합니다.
3. 디버그 실행：`cargo run`
4. 릴리스 빌드：`cargo build --release`

---
제작자: Antigravity & Haujet  
GitHub: [https://github.com/HaujetZhao/IME-Indicator](https://github.com/HaujetZhao/IME-Indicator)  
라이선스: [MIT License](./LICENSE)
