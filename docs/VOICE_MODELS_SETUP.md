# 本地语音模型与声纹依赖配置指南

本文说明如何下载、校验并放置本地语音转写（SenseVoice / Whisper）与说话人分离/声纹识别（pyannote + CAM++）模型。

> 安全提示：严禁将二进制运行库、ONNX/GGML 模型文件或个人声纹向量（`voiceprints`）提交到 Git 仓库。所有文件统一存放在 `$ASSISTANT_HOME` 目录下。

## 目录结构

```text
$ASSISTANT_HOME/
├── sherpa-onnx/
│   ├── bin/
│   └── lib/
└── models/
    ├── sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09/
    ├── sherpa-onnx-pyannote-segmentation-3-0/
    │   └── model.int8.onnx
    ├── 3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx
    └── ggml-medium.bin   # 可选：whisper.cpp 备用模型
```

## 1. sherpa-onnx 运行库（v2.0.4, macOS arm64 shared-no-tts）

- 下载地址：`https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-osx-arm64-shared-no-tts.tar.bz2`
- SHA-256：`3cc8adbcccd438e6246c830ad27dff1bae7606fe83353a0af513b4c920dda824`
- 解压目标：将压缩包中的 `bin/` 和 `lib/` 解压到 `$ASSISTANT_HOME/sherpa-onnx/`
- 约占空间：~60 MB（解压后）

```bash
mkdir -p "$ASSISTANT_HOME/sherpa-onnx" "$ASSISTANT_HOME/models"
TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT
curl -fL -o "$TMPDIR/sherpa-onnx.tar.bz2" \
  "https://github.com/k2-fsa/sherpa-onnx/releases/download/v2.0.4/sherpa-onnx-v2.0.4-osx-arm64-shared-no-tts.tar.bz2"
echo "3cc8adbcccd438e6246c830ad27dff1bae7606fe83353a0af513b4c920dda824  $TMPDIR/sherpa-onnx.tar.bz2" | shasum -a 256 -c -
tar -xjf "$TMPDIR/sherpa-onnx.tar.bz2" -C "$ASSISTANT_HOME/sherpa-onnx" --strip-components=1
```

## 2. SenseVoiceSmall INT8 语音识别模型（2025-09-09）

- 下载地址：`https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09.tar.bz2`
- SHA-256：`7305f7905bfcf77fa0b39388a313f3da35c68d971661a65475b56fb2162c8e63`
- 解压目标：`$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09/`
- 约占空间：~240 MB（解压后）

```bash
TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT
curl -fL -o "$TMPDIR/sense-voice.tar.bz2" \
  "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09.tar.bz2"
echo "7305f7905bfcf77fa0b39388a313f3da35c68d971661a65475b56fb2162c8e63  $TMPDIR/sense-voice.tar.bz2" | shasum -a 256 -c -
tar -xjf "$TMPDIR/sense-voice.tar.bz2" -C "$ASSISTANT_HOME/models"
```

## 3. pyannote-segmentation-3-0（说话人分段模型）

- 下载地址：`https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2`
- SHA-256：`24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488`
- 解压目标：`$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/`（含 `model.int8.onnx`）
- 约占空间：~6 MB（解压后）

```bash
TMPDIR=$(mktemp -d)
trap 'rm -rf "$TMPDIR"' EXIT
curl -fL -o "$TMPDIR/pyannote-seg.tar.bz2" \
  "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-segmentation-models/sherpa-onnx-pyannote-segmentation-3-0.tar.bz2"
echo "24615ee884c897d9d2ba09bb4d30da6bb1b15e685065962db5b02e76e4996488  $TMPDIR/pyannote-seg.tar.bz2" | shasum -a 256 -c -
tar -xjf "$TMPDIR/pyannote-seg.tar.bz2" -C "$ASSISTANT_HOME/models"
```

## 4. CAM++ 说话人声纹向量模型（zh+en advanced）

- 下载地址：`https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx`
- SHA-256：`53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b`
- 保存路径：`$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx`
- 约占空间：~28 MB

```bash
curl -fL -o "$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx" \
  "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx"
echo "53cab20ba8f2eb2f6e2d89ecc18e88ef3222169b61b4419cbc13666744a4574b  $ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx" | shasum -a 256 -c -
```

## 5. 可选：whisper.cpp 备用引擎

如需启用 `channels.voice.engine = "whisper_cpp"`：

```bash
brew install whisper-cpp
# 从 Hugging Face 官方仓库下载 ggml-medium.bin（约 1.5 GB）到 $ASSISTANT_HOME/models/：
curl -fL -o "$ASSISTANT_HOME/models/ggml-medium.bin" \
  "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-medium.bin"
```

> 校验提示：下载后请前往官方发布页核对当前版本的 `SHA-256` 校验值（`shasum -a 256 "$ASSISTANT_HOME/models/ggml-medium.bin"`），本文不硬编码第三方可变链接的哈希值。

并在 `monitor_config.json` 中配置 `channels.voice.whisper_model_path = "$ASSISTANT_HOME/models/ggml-medium.bin"`。

## 6. macOS 录音权限说明

若使用控制台（`LocalAIWorkbenchApp`）的本地实时录音功能，请在 **系统设置 -> 隐私与安全性** 中授予：

- **麦克风**：用于录制本机麦克风输入（口述语音或会议己方声道）。
- **录屏与系统音频录音（Screen & System Audio Recording）**：用于通过 `ScreenCaptureKit` 仅采集会议系统音频（不录屏），无需安装虚拟声卡即可实现双声道会议录音。

> 安全提示：录音文件仅保存在本机（`$ASSISTANT_HOME/voice_inbox/`），临时文件以 `O_NOFOLLOW` + `0600` 权限创建。

## 配置默认值（`monitor_config.json`）

- `channels.integrations.sherpa_onnx_bin_dir`: `"$ASSISTANT_HOME/sherpa-onnx/bin"`
- `channels.voice.engine`: `"sense_voice"`（可选 `"sense_voice"` | `"whisper_cpp"`）
- `channels.voice.language`: `"auto"`（可选 `"auto"` | `"zh"` | `"en"` | `"yue"` | `"ja"` | `"ko"`）
- `channels.voice.priority_feishu_minutes`: `true`
- `channels.voice.sense_voice_model_dir`: `"$ASSISTANT_HOME/models/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09"`
- `channels.voice.diarization_enabled`: `true`
- `channels.voice.segmentation_model_path`: `"$ASSISTANT_HOME/models/sherpa-onnx-pyannote-segmentation-3-0/model.int8.onnx"`
- `channels.voice.speaker_embedding_model_path`: `"$ASSISTANT_HOME/models/3dspeaker_speech_campplus_sv_zh_en_16k-common_advanced.onnx"`
- `channels.voice.voiceprint_match_threshold`: `0.62`（范围 `0.3..=0.95`）
- `channels.voice.hotword_replace_threshold`: `0.85`（范围 `0.6..=0.99`）
- `channels.voice.hotword_hint_threshold`: `0.60`（范围 `0.4..=0.95`，且 `<= hotword_replace_threshold`）
- `channels.voice.hotword_blacklist`: `[]`
- `channels.voice.hotword_aliases`: `{}`
