#!/usr/bin/env python3
"""Regenerate crates/codegen/fuigo-models/model_limits.json from a models.dev api.json.

usage: gen-model-limits.py <path-to-api.json>

No network call: pass a file you already fetched. Keeps only the providers Fuigo routes to,
keyed "<provider>/<model>" -> limit.input, or limit.context when there is no input limit.
Sorted, so a re-run on the same input is byte-identical.
"""
import json
import pathlib
import sys

PROVIDERS = ("openai", "xai", "anthropic", "google")
OUT = pathlib.Path(__file__).resolve().parents[2] / "crates/codegen/fuigo-models/model_limits.json"


def main(path: str) -> None:
    with open(path, encoding="utf-8") as f:
        api = json.load(f)
    out = {}
    for provider in PROVIDERS:
        for model, info in api.get(provider, {}).get("models", {}).items():
            limit = info.get("limit") or {}
            size = limit.get("input") or limit.get("context")
            if isinstance(size, int) and size > 0:
                out[f"{provider}/{model}"] = size
    OUT.write_text(json.dumps(dict(sorted(out.items())), indent=1) + "\n", encoding="utf-8")
    print(f"{len(out)} models -> {OUT}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
