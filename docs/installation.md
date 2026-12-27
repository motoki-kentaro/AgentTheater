# 導入手順

AI と技術者が参照する、導入の正本です。対象は v0.2.0 Technical Preview です。

書かれていない入手先やコマンドを、推測で補わないでください。

- [配布バイナリを使う人](#3-配布バイナリを使う場合)：Rust、Docker、Python の開発環境は不要です。
- [ソースコードからビルドする開発者](#6-ソースコードからビルドする場合開発者向け)

## 1. 構成

| 部品 | 役割 | 由来 |
|---|---|---|
| `theater-core` | Web サーバー、視聴の管理、Muse への配送。画面のファイルも内蔵 | 製品 |
| `audio-worker` | 音声認識。必要なときだけ `theater-core` が起動 | 製品 |
| `libsherpa-onnx-c-api.so` | 音声認識エンジン sherpa-onnx 2.0.4 | 第三者 |
| `libonnxruntime.so` | 推論エンジン ONNX Runtime 1.28.2 | 第三者 |
| 音声認識モデル | Parakeet 日本語 INT8 | 第三者 |
| VAD モデル | 発話区間の検出（Silero VAD） | 第三者 |
| `ffmpeg`、`ffprobe` | 動画の読み取りとデコード | OS に導入したもの |
| `musegadget` | Muse との通信 | Muse Gadget SDK |

`audio-worker` と2つの `.so` は同じフォルダーに置きます。`audio-worker` は共有ライブラリを自分と同じ場所（またはその1つ上）から探し、`libonnxruntime.so` は自分の隣のものを使います。`theater-core` も同じ場所に置けば、`audio-worker` を自動で見つけます。

## 2. 動作条件

### OS と CPU

- **Ubuntu 24.04 LTS（x86_64）** が対象です。ほかの Linux では確認していません。
- `openat2` を使うため、カーネル 5.6 以降が必要です。
- glibc は、Ubuntu 24.04 の 2.39 を前提にしています。

```bash
cat /etc/os-release
uname -rm
ldd --version | head -1
```

### 必要なパッケージ

| パッケージ | 用途 | 必要な場面 |
|---|---|---|
| `ffmpeg` | `ffprobe` と `ffmpeg` | 常に |
| `libstdc++6`、`libgcc-s1` | C/C++ ランタイム | 常に。通常は導入済み |
| `coreutils` | `nice` | 共同鑑賞。通常は導入済み |
| GPU に合う VA-API ドライバー | 動画のデコード | 共同鑑賞 |
| `vainfo` | VA-API の確認 | 導入時だけ |

VA-API ドライバーは **GPU に合うものだけ**を入れます。AMD なら `mesa-va-drivers` です。Intel には `intel-media-va-driver` がありますが、AgentTheater では確認していません。

```bash
dpkg -l ffmpeg libstdc++6 libgcc-s1 coreutils vainfo   # 導入済みかを調べる
sudo apt install ffmpeg vainfo                         # 足りないものだけを入れる
```

### GPU と VA-API

動画をハードウェアデコードできる GPU または APU を必須とします。使う装置は、初期設定では `/dev/dri/renderD128` です。GPU が複数あるときは、[設定](configuration.md#設定項目)の `gpu.device` で選びます。

```bash
ls -l /dev/dri
vainfo --display drm --device /dev/dri/renderD128
```

- 観る動画の形式に対応する行（例：`VAProfileH264High : VAEntrypointVLD`）が必要です。
- 実行ユーザーに、この装置の読み書き権限が必要です。Ubuntu では通常 `render` グループです。
- 確認済みの GPU は AMD Radeon Vega（Mesa radeonsi）だけです。Intel は未確認です。NVIDIA は VA-API への対応が環境によって異なり、未確認です。

VA-API が使えないと、実装は CPU でのデコードに切り替わります。これは障害時の備えで、**CPU だけでの利用は動作要件の対象外**です。

音声認識は GPU ではなく CPU で動きます。

### FFmpeg

`ffmpeg` と `ffprobe` が `PATH` にあり、`fd` プロトコルと VA-API に対応している必要があります。確認済みの版は Ubuntu 24.04 の 6.1.1 です。

```bash
ffmpeg -version | head -1
ffprobe -version | head -1
ffmpeg -hide_banner -protocols | grep -w fd
ffmpeg -hide_banner -hwaccels | grep vaapi
```

3行目で何も表示されない版は使えません。

### メモリーとディスク

- 音声認識は約 750 MB のメモリーを使います。
- 利用できるメモリーが約 4 GB を下回ると解析を控え、約 2 GB を下回ると共同鑑賞を止めます。
- ディスクは、配布物の展開後に約 50 MB、音声認識モデルの展開後に約 660 MB を使います。ダウンロードしたファイル（約 510 MB）を置く分も必要です。

### Muse Gadget SDK

Muse との共同鑑賞に必要です。Mock モードだけなら不要です。確認済みの版は `musegadget` 0.1.0 です。

- 実行ファイルは、初期設定では `/usr/local/bin/musegadget` です。別の場所にあるときは、[設定](configuration.md#設定項目)の `muse.program` で指定します。
- `musegadget` サービスが動き、Muse とペアリング済みであること。
- AgentTheater の実行ユーザーが、`/run/musegadget/musegadget.sock` に読み書きできること。SDK を導入したユーザーで動かすのが確実です。

```bash
ls -l /usr/local/bin/musegadget
systemctl status musegadget --no-pager
ls -l /run/musegadget/musegadget.sock
```

導入は SDK の公式資料に従ってください。SDK トークンとペアリングが必要です。

> **SDK を導入すると、Muse はその機械を、導入したユーザーの権限で操作できるようになります。** そのユーザーが何をできるかを確かめてから導入してください。
>
> 動作確認のために `musegadget send-user-msg` を実行しないでください。`--session-id` を省くとメインチャットへ送られます。

### 権限と動画フォルダー

- 一般ユーザーで動かします。root では動かさないでください。
- 動画フォルダーは読み取りだけできれば足ります。AgentTheater は動画を書き換えません。
- フォルダーの指定に、シンボリックリンクを含む経路は使えません。
- 対象は拡張子 `.mp4` のファイルです。シンボリックリンク、ハードリンクが複数あるファイル、空のファイルは使えません。
- 映像は H.264、HEVC、VP9、AV1、音声は AAC、MP3、Opus、FLAC です。加えて、ブラウザーがその形式を再生できる必要があります。

## 3. 配布バイナリを使う場合

1. [動作条件](#2-動作条件)を確かめます。
2. [配布アーカイブ](#配布アーカイブ)を入手し、照合して展開します。
3. [モデル](#4-モデル)を用意します。再生だけなら後でかまいません。
4. [設定ファイルを用意](configuration.md#設定ファイルを用意する)し、[起動](configuration.md#起動)します。
5. [動作を確かめます](#5-動作確認)。

### 配布アーカイブ

配布元は [GitHub Releases の v0.2.0](https://github.com/motoki-kentaro/AgentTheater/releases/tag/v0.2.0) だけです。次の2つを、同じフォルダーにダウンロードします。

- `AgentTheater-v0.2.0-linux-x86_64.tar.gz`
- `AgentTheater-v0.2.0-linux-x86_64.tar.gz.sha256`

```bash
base=https://github.com/motoki-kentaro/AgentTheater/releases/download/v0.2.0
name=AgentTheater-v0.2.0-linux-x86_64.tar.gz
curl -fLO "$base/$name"
curl -fLO "$base/$name.sha256"
sha256sum -c "$name.sha256" && tar -xzf "$name"
```

**照合が `OK` にならなければ、展開せずに中止してください。**

展開したフォルダーは、好きな場所に置けます。`theater-core`、`audio-worker`、2つの `.so` は、同じフォルダーに置いたままにします。

```bash
cd AgentTheater-v0.2.0-linux-x86_64
ldd ./theater-core ./audio-worker | grep 'not found'   # 何も表示されなければよい
```

### 更新するとき

1. 動いている AgentTheater を[終了](configuration.md#終了)します。
2. 新しいアーカイブを照合し、**別のフォルダー**に展開します。
3. `config.toml`、`state_dir` のフォルダー（配送ジャーナルを含む）、モデルを引き継ぎます。設定の相対パスは、設定ファイルのあるフォルダーが基準です。
4. 新しい `theater-core` を起動し、`state:` の行が前と同じ保存場所を指すことを確かめます。

**更新のために `state_dir` を消したり、作り直したりしないでください。** v0.1.0 より前の試作版からの移行には対応していません。

**v0.1.0 から v0.2.0 への更新：** 設定ファイルの項目とモデルは変わっていません。v0.1.0 の `config.toml`、`state_dir`、モデルをそのまま使えます。

**v0.1.0 へは戻せなくなることがあります。** v0.2.0 でコメントを送り、受理されると、その配送ジャーナルを v0.1.0 は読めません。[古い版に戻したとき](troubleshooting.md#古い版に戻したとき)

## 4. モデル

共同鑑賞に必要です。配布アーカイブには含まれず、自動ではダウンロードされません。Python は不要です。

次の例は、展開したフォルダーの中に `models` を作ります。

```bash
mkdir -p models && cd models
curl -fLO https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8.tar.bz2
curl -fLO https://raw.githubusercontent.com/SYSTRAN/faster-whisper/v1.2.1/faster_whisper/assets/silero_vad_v6.onnx
sha256sum -c <<'SUMS'
13ee279abd77f397022a67d0f80ce6a28ce22c60e95c94dbf60b5d13ca948a1c  sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8.tar.bz2
4cbf549b8326f60f80f2536d9eefeb450a9abe83365a098031c89719f1be17d2  silero_vad_v6.onnx
SUMS
```

**両方が `OK` になってから**展開します。

```bash
tar -xjf sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8.tar.bz2
```

`tar` が `bzip2` を見つけられないときは、`bzip2` パッケージを入れます。

> **照合が一致しないときは、使わずに止まってください。** 配布元のファイルが差し替えられた可能性があります。期待する値のほうを書き換えて進めないでください。

### 音声認識（Parakeet 日本語 INT8）

- 大きさ：489,184,595 バイト（圧縮時）
- 元のモデル：[nvidia/parakeet-tdt_ctc-0.6b-ja](https://huggingface.co/nvidia/parakeet-tdt_ctc-0.6b-ja)（NVIDIA、[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)）
- [sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx) プロジェクトが ONNX へ変換し、INT8 に量子化したものです。商用利用もできますが、再配布するときは出典と変更点の表示が必要です。

展開したフォルダーに次の3つがあり、どれも空でないことを確かめます。フォルダーを設定の `joint.asr_model_dir` に指定します。

- `model.int8.onnx`
- `model.int8.weights`
- `tokens.txt`

### VAD（Silero VAD）

- 大きさ：1,245,151 バイト
- 元のモデル：[Silero VAD](https://github.com/snakers4/silero-vad) v6.0（MIT）。faster-whisper（MIT）が構造を組み直したものです。

ファイルを設定の `joint.vad_model` に指定します。

**上の URL のファイルを使ってください。** 同じ名前でも、faster-whisper の別の版のものは内容が違います。本家の Silero VAD は入出力の形式が違い、読み込めません。

## 5. 動作確認

**手順1〜6では Muse へ送信しません。** `muse.enabled` は `false` のまま行ってください。

1. 設定に `media_dir` だけを書いて[起動](configuration.md#起動)し、`http://` で始まるアドレスが表示されることを確かめる。
2. そのアドレスをブラウザーで開き、動画を選んで再生、シークする。
3. [終了](configuration.md#終了)し、設定に `[joint]` を加えて起動し直す。
4. UUID を空欄のまま「共同鑑賞開始」を押し、1分ほど再生する。
5. コメント欄に Mock の応答が出ることを確かめる。「診断情報」で、映像解析と音声解析が「失敗」でないこと、「GPU / CPU 経路」が `vaapi` であることを確かめる。
6. 「停止」を押し、[終了](configuration.md#終了)する。
7. 利用者の了承を得てから `muse.enabled = true` にして起動し直し、[使いかた](usage.md)に沿って短く試す。

「GPU / CPU 経路」が `cpu` のときは、[VA-API を確かめます](troubleshooting.md#va-api-が利用できない)。

`theater-core` が起動時に確かめるのは、モデルのファイルがあることだけです。モデルや共有ライブラリの中身に問題があっても起動はでき、**共同鑑賞を始めた時点で音声解析が失敗します**。手順5を省かないでください。

## 6. ソースコードからビルドする場合（開発者向け）

配布バイナリを使う人には不要です。

必要なもの：Rust 1.101.0（`rust-toolchain.toml` で固定）、C のリンカー、2章の動作条件、次の共有ライブラリ2つ。

| ファイル | SHA-256 |
|---|---|
| `libonnxruntime.so` | `4b3607aebd1784b26b6f9b20e4bd974c7ab8287043e4d095cb7d2cb40b5e566e` |
| `libsherpa-onnx-c-api.so` | `b39629eda4ebcac8d952a928a2ef36d0b23d519a1b31cbdba1f87776602bfba7` |

これは PyPI の [`sherpa-onnx-core` 2.0.4](https://pypi.org/project/sherpa-onnx-core/2.0.4/#files)（manylinux2014 x86_64）に入っているものです。wheel は ZIP 形式なので、`unzip` で取り出せます。`scripts/setup_native.sh` は、指定したフォルダーのファイルを照合し、`native/lib` へリンクを張ります。ダウンロードはしません。

```bash
scripts/setup_native.sh /path/to/sherpa_onnx/lib
cargo build --release --locked -p theater-core -p audio-worker
```

- 引数には、上の2つのファイルがあるフォルダーを指定します。省略できません。
- できあがりは `target/release/` に入ります。共有ライブラリも同じ場所にコピーされます。
- `native/lib` にライブラリがないと `audio-worker` のビルドは失敗します。
- `scripts/run_rust.sh` は `theater-core` だけをビルドして起動します。引数はそのまま渡します。`--config` を付けなければ、`target/release/config.toml` を使います。`audio-worker` は、先に上のコマンドで作ってください。
- 自分用の設定ファイルと `state_dir` は、リポジトリの外に置くことをおすすめします。誤ってコミットしたり、`cargo clean` で `target/` と一緒に消したりするのを防ぐためです。

### 配布アーカイブを作る

```bash
scripts/setup_native.sh /path/to/sherpa_onnx/lib
scripts/make_release.sh
```

`dist/` に `tar.gz` と `.sha256` ができます。共有ライブラリの照合、ビルド環境のパスの除去、同梱ライブラリを優先する指定（`DT_RPATH`）も行います。Python 3 が必要です。

依存クレートを変えたときは、先に `python3 scripts/rust_licenses.py` でライセンスの一覧を作り直します。

## 7. ライセンス

AgentTheater は [MIT License](../LICENSE) です。第三者の部品とモデルについては、[第三者ソフトウェアとモデルの表示](../THIRD_PARTY_NOTICES.md)にまとめています。

- 配布バイナリには、85個の Rust クレートが組み込まれています。GPL、LGPL、MPL のクレートはありません。
- 同梱する2つの共有ライブラリは、MPL-2.0 の Eigen を含みます。ソースコードの入手先は上の文書にあります。
- FFmpeg、VA-API ドライバー、Muse Gadget SDK は同梱しません。
