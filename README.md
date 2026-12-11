# 指して話す (sashite-hanasu)

画面を指しながら話した指摘を、指した部品・画面の写真・書き起こしつきの 1 枚のメモ (`指摘.md`) にまとめる Windows のアプリです。

> A Windows tray app for spoken screen reviews: click, box or trace what you are talking about while you talk, and get a Markdown note with the pointed UI elements, annotated screenshots and a local Japanese transcript. Everything stays on your PC.

「ここの余白が狭い」「この行だけずれている」と話しながら画面をクリックすると、「ここ」がどの部品か (文字・大きさ・字下げ) を記録し、話した言葉と時刻で結びます。画面のレビューや、直してほしい所を人に伝えるときに使います。

## できること

- タスクトレイに常駐し、メニューか呼び出しのキー (既定 Alt+S・設定で変更) で録音を始める・止める
- 録音中は画面の右下に帯が出て、指し方を選べます

  | 帯のボタン | 指し方 | キー |
  |---|---|---|
  | ◎ | 指す: クリックした部品に印 | Alt+1 |
  | ⬚ | 囲む: ドラッグで四角く囲む (行ごとの左端と字下げの差を表にする) | Alt+2 |
  | 〰 | なぞる: ドラッグで線を引く (線の上の文字を拾う) | Alt+3 |
  | ↖ | 操作も: アプリをふつうに操作しながら、押した所も記録 | Alt+4 |
  | ↶ | 最後の印を取り消す | Alt+Backspace |
  | ■ | 止める | 呼び出しのキー |

- 指した所の部品の情報は UI Automation で、読めないときは Windows の文字の読み取り (OCR) で取ります
- 写真には赤い枠と番号を描きます。画面の上に出る印は写真には写りません
- マウスを止めた所の部品も、話の「ここ」「これ」と結ぶ手がかりとして残します
- 無音が 5 分続くか、60 分たつと自動で止まります
- 止めると右下にカードが出て、`指摘.md` のパスをコピーできます。「記録の一覧」で過去の回を探す・名前を付ける・見返すことができます

声と画面は PC の外に出しません。書き起こしもこの PC の中で行います。

## 動く環境

- Windows 10 (2004 以降) / Windows 11。WebView2 ランタイム (Windows 11 には入っています)
- 文字の読み取りには、Windows の日本語の言語パック (OCR) が要ります
- 書き起こしには NVIDIA の GPU (CUDA 12 と cuBLAS・cuDNN) が要ります。モデルは [faster-whisper](https://github.com/SYSTRAN/faster-whisper) の `mobiuslabsgmbh/faster-whisper-large-v3-turbo` を使います
- macOS 版は準備中です

## 準備

1. Rust (stable・MSVC) と Python 3.12 を入れる
2. 受け手 (書き起こしと保存をする Python の部分) の部品を入れる

   ```
   python -m pip install faster-whisper pillow
   python -c "from huggingface_hub import snapshot_download; snapshot_download('mobiuslabsgmbh/faster-whisper-large-v3-turbo')"
   ```

3. アプリを作る

   ```
   cd app/src-tauri
   cargo build --release
   ```

   できたアプリは `app/src-tauri/target/release/sashite-app.exe` です。このリポの中に置いたまま起動すると、受け手 (`host/host.py`) を自動で見つけます。

4. 起動して、タスクトレイのアイコン → 設定 → 「受け手を確かめる」で、受け手が動くことを確かめる。Python の場所が違うときは、設定で直します

## 保存先

既定では、このリポの `captures/` に 1 回ごとのフォルダを作ります (`host/config.json` の `output_root`)。

| ファイル | 中身 |
|---|---|
| `指摘.md` | 話した言葉と、指した所 (部品・写真のパス) を時刻の順に並べたメモ |
| `見返し.html` | 写真と書き起こしを並べて見返す画面 |
| `shots/` | 指した時の画面の写真 (赤い印つき) と拡大 |
| `audio.wav`・`transcript.json`・`events.jsonl` | 声・書き起こし・指した記録 |

## 構成

| 場所 | 中身 |
|---|---|
| `app/src-tauri/` | Windows のアプリ (Rust・[Tauri 2](https://tauri.app/))。マウスの見張り・印・写真・UI Automation・OCR・マイク |
| `app/ui/` | 帯・印の板・カード・記録の一覧・設定の画面 |
| `host/` | 受け手 (Python)。保存・書き起こし・`指摘.md` と `見返し.html` の作成 |
| `tests/unit/` | 受け手の試験 |

もとは Chrome の拡張機能として作った物で、受け手との通信の形 (4 バイトの長さ + JSON) はそのときのままです。

## 試験

```
cd app/src-tauri
cargo test
cd ../..
python -m pip install pytest
python -m pytest
```

## ライセンス

[MIT](LICENSE)
