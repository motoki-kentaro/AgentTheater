# 第三者ソフトウェアとモデルの表示

AgentTheater 本体は [MIT License](LICENSE) です。**次の第三者の部品は MIT に変更されておらず、それぞれのライセンスが適用されます。** 本文は [`licenses/`](licenses/) にあります。

## 配布アーカイブに含まれるもの

| 部品 | 版 | ライセンス | 本文 |
|---|---|---|---|
| Rust クレート 85個（`theater-core` と `audio-worker` に組み込み） | `Cargo.lock` のとおり | MIT、Apache-2.0、BSD-3-Clause、ISC など | [一覧と本文](licenses/rust-crates.txt) |
| Rust 標準ライブラリ | 1.101.0 | MIT または Apache-2.0 ほか | [rust-std.html](licenses/rust-std.html) |
| Unicode データ（`unicode-casefold` の表） | 9.0.0 | Unicode License | [unicode.txt](licenses/unicode.txt) |
| `libsherpa-onnx-c-api.so`（[sherpa-onnx](https://github.com/k2-fsa/sherpa-onnx/tree/v2.0.4)） | 2.0.4 | Apache-2.0 | [LICENSE](licenses/sherpa-onnx/LICENSE) |
| `libonnxruntime.so`（[ONNX Runtime](https://github.com/microsoft/onnxruntime/tree/v1.28.2)） | 1.28.2 | MIT | [LICENSE](licenses/onnxruntime/LICENSE)、[第三者通知](licenses/onnxruntime/ThirdPartyNotices.txt) |

2つの共有ライブラリは、PyPI の `sherpa-onnx-core` 2.0.4（manylinux2014 x86_64）に入っているものです。AgentTheater では変更していません。

### sherpa-onnx に含まれる部品

sherpa-onnx 2.0.4 のビルド定義に基づく一覧です。

| 部品 | 版 | ライセンス | 本文 |
|---|---|---|---|
| Eigen | 5.0.1 | **MPL-2.0**（一部 BSD、Apache-2.0、Minpack） | [eigen/](licenses/sherpa-onnx/eigen/) |
| OpenFst | 1.8.5-2026-11-21 | Apache-2.0 | [本文](licenses/sherpa-onnx/openfst.txt) |
| kaldifst | 1.9.2 | Apache-2.0 | [本文](licenses/sherpa-onnx/kaldifst.txt) |
| kaldi-decoder | 0.6.5 | Apache-2.0 | [本文](licenses/sherpa-onnx/kaldi-decoder.txt) |
| kaldi-hmm-gmm | 1.4.0 | Apache-2.0 | [本文](licenses/sherpa-onnx/kaldi-hmm-gmm.txt) |
| kaldi-native-fbank | 1.23.3 | Apache-2.0 | [本文](licenses/sherpa-onnx/kaldi-native-fbank.txt) |
| kaldi_native_io | 1.23.2 | Apache-2.0 | [本文](licenses/sherpa-onnx/kaldi_native_io.txt) |
| simple-sentencepiece | 0.7 | Apache-2.0 | [本文](licenses/sherpa-onnx/simple-sentencepiece.txt) |
| KISS FFT | febd4ca | BSD-3-Clause | [表示](licenses/sherpa-onnx/kissfft.txt)、[本文](licenses/sherpa-onnx/kissfft-BSD-3-Clause.txt) |
| hclust-cpp（fastcluster） | 2026-02-25 | BSD-2-Clause | [本文](licenses/sherpa-onnx/hclust-cpp.txt) |
| utf8proc | 2.12.0 | MIT、Unicode | [本文](licenses/sherpa-onnx/utf8proc.txt) |
| JSON for Modern C++ | 3.12.0 | MIT | [本文](licenses/sherpa-onnx/nlohmann-json.txt) |
| Supertonic 由来のコード | — | MIT | [本文](licenses/sherpa-onnx/supertonic.txt) |

### MPL-2.0 の部品のソースコード（Source Code Form）

2つの共有ライブラリには、[Mozilla Public License 2.0](licenses/sherpa-onnx/eigen/COPYING.MPL2) の Eigen が含まれます。Eigen のソースコードは、同ライセンスの条件のもとで、次の場所から無償で入手できます。

The shared libraries contain Eigen, which is subject to the Mozilla Public License 2.0. Its Source Code Form is available, free of charge and under that license, at:

| 含まれる場所 | ソースコード | ハッシュ |
|---|---|---|
| `libsherpa-onnx-c-api.so` | <https://gitlab.com/libeigen/eigen/-/archive/5.0.1/eigen-5.0.1.tar.gz> | SHA-256 `e9c326dc8c05cd1e044c71f30f1b2e34a6161a3b6ecf445d56b53ff1669e3dec` |
| `libonnxruntime.so` | <https://github.com/eigen-mirror/eigen/archive/1d8b82b0740839c0de7f1242a3585e3390ff5f33.zip> | SHA-1 `05b19b49e6fbb91246be711d801160528c135e34` |

ONNX Runtime は、ビルド時に Eigen へ[2つの修正](https://github.com/microsoft/onnxruntime/tree/v1.28.2/cmake/patches/eigen)（`s390x-build.patch`、`s390x-build-werror.patch`）を当てます。ハッシュは、それぞれの上流のビルド定義に書かれた値です。

## 別に入手するもの

配布アーカイブには含まれません。入手した人に、それぞれの条件が適用されます。

### 音声認識モデル

- 名前：`sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8`
- 元のモデル：[parakeet-tdt_ctc-0.6b-ja](https://huggingface.co/nvidia/parakeet-tdt_ctc-0.6b-ja)（NVIDIA）、[CC BY 4.0](https://creativecommons.org/licenses/by/4.0/)
- 変更点：sherpa-onnx プロジェクトが ONNX 形式へ変換し、INT8 に量子化したものです。
- 変換版のアーカイブには、ライセンス文書が付いていません。再配布するときは、上の出典と変更点を表示してください。

### VAD モデル

- 名前：`silero_vad_v6.onnx`
- 元のモデル：[Silero VAD](https://github.com/snakers4/silero-vad) v6.0（MIT、Copyright (c) 2020-present Silero Team）
- 変更点：[faster-whisper](https://github.com/SYSTRAN/faster-whisper)（MIT、Copyright (c) 2023 SYSTRAN）が[ONNX の構造を組み直した](https://github.com/SYSTRAN/faster-whisper/pull/1373)もので、v1.2.1 に付属します。

### OS の部品と SDK

FFmpeg、VA-API ドライバー、C/C++ ランタイムは OS のものを使います。Muse Gadget SDK は利用者が別に導入します。どちらも再配布しません。

## ロゴ

`web/assets/logo.png` は、OpenAI の画像生成サービスで作った画像です。ファイルに来歴情報（C2PA）が入っています。
