# OCR and file extraction setup

The `file_extract` tool reads UTF-8 text files and text-based PDFs directly. Images use NVIDIA Nemotron OCR v2 through `ort` and ONNX Runtime. No Java, Gradle, GraalVM, Python, or NVIDIA GPU is required at runtime.

The OCR implementation currently uses the English detector and recognizer, greedy token decoding, and geometric reading order. It does not include Nemotron's relational paragraph model. Scanned PDFs and binary Office documents are not currently supported.

## Model files

Set `NEMOTRON_OCR_MODEL_DIR` to a directory containing:

- `detector.onnx`
- `recognizer.onnx`
- `charset.txt`
- `model_config.json`

If unset, the default is `/opt/nemotron-ocr`. The supplied Dockerfile exports and installs these files automatically.

## Export models manually

Nemotron publishes PyTorch checkpoints. Export is a one-time step and requires Python, PyTorch, and ONNX. Install the Hugging Face CLI, then run:

```bash
hf download nvidia/nemotron-ocr-v2 \
  --include "v2_english/*" \
  --local-dir /tmp/nemotron-checkpoints

git clone --depth 1 https://huggingface.co/nvidia/nemotron-ocr-v2 /tmp/nemotron-source

uv run --with torch --with torchvision --with onnx \
  python scripts/export_nemotron_ocr_v2.py \
  --source /tmp/nemotron-source \
  --checkpoints /tmp/nemotron-checkpoints/v2_english \
  --output /tmp/nemotron-onnx

export NEMOTRON_OCR_MODEL_DIR=/tmp/nemotron-onnx
```

The multilingual checkpoint uses the same export command with `v2_multilingual`. It is larger and slower than the English model.

## Tests

```bash
cargo test -p spec-ai-core file_extract
```

## Model license

Nemotron OCR v2 is governed by the NVIDIA Open Model License. See the [model card](https://huggingface.co/nvidia/nemotron-ocr-v2) and included license before redistributing exported weights.
