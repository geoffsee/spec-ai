#!/usr/bin/env python3
"""Export Nemotron OCR v2 detector and recognizer checkpoints to ONNX.

Requires the source snapshot from https://huggingface.co/nvidia/nemotron-ocr-v2.
Only this one-time export needs Python/PyTorch; spec-ai uses ort at runtime.
"""

import argparse
import json
import sys
from pathlib import Path

import torch
from torch import nn


class DetectorExport(nn.Module):
    def __init__(self, detector):
        super().__init__()
        self.detector = detector

    def forward(self, image):
        confidence, _, rboxes, features = self.detector(image)
        return confidence, rboxes, features


class RecognizerExport(nn.Module):
    def __init__(self, recognizer):
        super().__init__()
        self.recognizer = recognizer

    def forward(self, region_features):
        logits, _ = self.recognizer(region_features)
        return logits


def load_checkpoint(path):
    return torch.load(path, map_location="cpu", weights_only=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", type=Path, required=True, help="Nemotron repository root")
    parser.add_argument("--checkpoints", type=Path, required=True, help="v2_english or v2_multilingual directory")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    torch.backends.mha.set_fastpath_enabled(False)

    sys.path.insert(0, str(args.source / "nemotron-ocr" / "src"))
    from nemotron_ocr.inference.models.detector.fots_detector import FOTSDetector
    from nemotron_ocr.inference.models.recognizer import TransformerRecognizer

    config = json.loads((args.checkpoints / "model_config.json").read_text())
    detector = FOTSDetector(
        coordinate_mode="RBOX",
        backbone=config.get("backbone", "regnet_x_8gf"),
        scope=config.get("scope", 2048),
        verbose=False,
    )
    detector.load_state_dict(load_checkpoint(args.checkpoints / "detector.pth"), strict=True)
    detector.eval()
    args.output.mkdir(parents=True, exist_ok=True)

    # Exporting does not require CUDA. Keep FP32 for portable CPU inference.
    with torch.inference_mode():
        torch.onnx.export(
            DetectorExport(detector),
            (torch.zeros(1, 3, 1024, 1024),),
            args.output / "detector.onnx",
            input_names=["image"],
            output_names=["confidence", "rboxes", "features"],
            opset_version=18,
            do_constant_folding=True,
            dynamo=False,
        )
    del detector

    recognizer = TransformerRecognizer(
        nic=128,
        num_tokens=config["num_tokens"],
        max_width=config["max_width"],
        use_pre_norm=config.get("has_pre_norm", False),
        use_final_norm=config.get("has_tx_norm", True),
        norm_first=config.get("norm_first", True),
        depth=config.get("depth", 128),
        num_layers=config.get("num_layers", 3),
        nhead=config.get("nhead", 8),
        dim_feedforward=config.get("dim_feedforward"),
    )
    recognizer.load_state_dict(load_checkpoint(args.checkpoints / "recognizer.pth"), strict=True)
    recognizer.eval()
    with torch.inference_mode():
        torch.onnx.export(
            RecognizerExport(recognizer),
            (torch.zeros(1, 128, 8, config["max_width"]),),
            args.output / "recognizer.onnx",
            input_names=["region_features"],
            output_names=["logits"],
            dynamic_axes={"region_features": {0: "regions"}, "logits": {0: "regions"}},
            opset_version=18,
            do_constant_folding=True,
            dynamo=False,
        )
    (args.output / "LICENSE").write_bytes((args.source / "LICENSE").read_bytes())
    (args.output / "charset.txt").write_bytes((args.checkpoints / "charset.txt").read_bytes())
    (args.output / "model_config.json").write_text(json.dumps(config, indent=2) + "\n")
    print(f"Exported ONNX models to {args.output}")


if __name__ == "__main__":
    main()
