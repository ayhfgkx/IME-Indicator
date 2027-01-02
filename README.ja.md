# IME インジケーター (IME Indicator)

[简体中文](./README.md) | [English](./README.en.md) | 日本語 | [한국어](./README.ko.md)

Windows 向けの軽量な入力言語・CapsLock 状態リアルタイム表示ツールです。テキストキャレットのそばに小さなカラー点を表示し、現在の入力言語（日本語・英語・中国語・韓国語など任意のシステム言語）や CapsLock 状態をシンプルかつ邪魔にならずに知らせます。

![GUI 設定画面](./assets/GUI.png)

![demo](./assets/demo.gif)

## 主な機能

編集可能な caret を検出したとき、近くに `A`・`中`・`英`・不明を示す `?` を短時間表示します。Caps Lock の `A` は白色です。同じフォーカス内の移動では位置だけを追従し、状態変化時に再表示します。`[text_popup]` または設定画面で位置、表示時間、文字サイズ、余白、不透明度を調整できます。同じウィンドウ内で入力欄に戻ったとき再表示するかも選べます。

- **自動切替方式**：`method = "ime"` は汎用 `WM_IME_CONTROL` を送り、新しい WM readback を待ちます。`method = "nova"` は ID 0 で Nova の単一グローバル入力状態を読み書きします。Rime session があれば実際の `ascii_mode` を操作し、無ければ GET は直近のグローバル状態を返し SET は次の session まで保留します。IPC のタイムアウト・エラー時は状態不明（灰色と `?`）です。`open == 0` や WM mirror から英語と推測しません。要求はフォーカスが 80ms 安定してから送信します。Caps Lock がオンなら、先に CapsLock キーを一度だけ送り解除してから中/英を切り替え、解除できない場合は切替を書き込みません。自動切替はアプリ記憶またはデフォルト/例外ルールから目標を決め、exe・入力レイアウト・ルールが変わった時だけ SET を送信します。同一アプリ内の子コントロールフォーカス、caret 探測、キーボードショートカットでは再切替しません。フォーカス安定後に前置 GET を待たず SET を送信します。初回は SET 返答まで状態不明とし、前アプリから残ったグローバル状態を表示しません。SET 返答は Nova のグローバル状態を確認します。session が無い場合は目標値を返して次の session まで保留します。Nova GET、SET 返答、ブロードキャストが Indicator の目標と異なる場合は、同じ自動 SET 経路で目標へ修正します。Nova の中/英グローバル状態変化は Windows registered message で通知します（`wParam=1/2`、`lParam=0`）。ID 0 の通知にはアプリ元の情報がないため、アプリ記憶には保存しません。自動 SET の前に Caps Lock を解除して状態を読み戻し、確認できない場合は SET を中止します。最初の通知までは旧 Nova 互換で100ms GETを使い、対応確認後はブロードキャストを優先します。Nova IPC は公式 named-pipe API を使い、I/O は最大 180ms です。

- **多言語・CapsLock インジケーター**：ISO 639-1 言語コード（`ja`/`en`/`zh`/`ko`/`fr`/`de` など）ごとに色をカスタマイズ可能。`caps` を設定すると CapsLock オン時に言語色より優先して表示されます。未設定または `"off"` の状態は自動的に非表示になります。
- **キャレット追従**：メモ帳、VS Code、Chrome、Windows Terminal、Zed、WeChat などの入力位置にカラー点を追従表示します。
- **文字ポップアップ**：実際のキャレットを優先し、入力コントロールがまだ caret を公開しない場合は非読み取り専用 UIA コントロールの矩形を使うため、先に文字を入力する必要はありません。
- **自動切替**：前面アプリが変わると、選択した有効 TTL 内の記憶状態、または `default_state/match` に従って切り替えます。記憶は既定でオフです。設定画面で exe 名を選び、記憶時間を 1～1440 分に設定できます。未選択または期限切れのアプリは毎回ルールを使います。Nova ID 0 はグローバル状態のため app memory に保存しません。中国語入力レイアウトだけを変更し、exe・入力レイアウト・ルール変更だけで自動 SET します。子コントロールのフォーカス、caret 探測、キーイベントは SET を起こしません。
- **グラフィカル設定画面**：トレイメニューから開き、インジケーターをリアルタイムにプレビュー・調整できます。照準をウィンドウへドラッグするとプログラム名を取得でき、変更は即時反映されます。
- **設定ファイル**：`config.toml` を直接編集することもでき、不足キーの自動補完や不正値のフォールバックに対応しています。

## プロジェクト構成

リポジトリには 2 つの実装が含まれています：

- **[rust_indicator/](./rust_indicator/)（推奨）**：
  - Rust + Win32 API 製。UI は [cpui](https://github.com/DEEIX-AI/cpui) を使用。
  - **単一実行ファイル**：アイコン内蔵のスタンドアロン `.exe` にコンパイルされ、ランタイム不要。
  - **システムトレイ＆グラフィカル設定**：バックグラウンドで常駐し、必要時に設定ウィンドウを開きます。

- **[python_indicator/](./python_indicator/)（参考）**：
  - 初期の Python + ctypes 実装。
  - Win32 API 呼び出しの学習参考用です。
  - 実行には Python 環境が必要です。

## すぐ使う

Releases ページからビルド済みの [IME-Indicator.exe](https://github.com/HaujetZhao/IME-Indicator/releases/latest/download/IME-Indicator.exe) をダウンロードし、そのまま実行してください。

## ソースからビルド (Rust 版)

1. [Rust](https://www.rust-lang.org/) をインストールします。
2. `rust_indicator` ディレクトリへ移動します。
3. デバッグ実行：`cargo run`
4. リリースビルド：`cargo build --release`

---
作成者: Antigravity & Haujet  
GitHub: [https://github.com/HaujetZhao/IME-Indicator](https://github.com/HaujetZhao/IME-Indicator)  
ライセンス: [MIT License](./LICENSE)
