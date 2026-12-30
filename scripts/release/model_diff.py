#!/usr/bin/env python3
"""Compare the bundled catalog with models.dev/api.json on stdin."""
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2] / "crates/codegen/fuigo-models"


def canonical(name):
    return name.rsplit("/", 1)[-1].removeprefix("flux-pinned-").lower().replace(".", "-")


def window(info):
    limit = info["limit"]
    return limit.get("input") or limit["context"]


def compare(api, limits, models):
    current = {}
    providers = {}
    for provider in sorted({key.split("/")[0] for key in limits}):
        for name, info in api[provider]["models"].items():
            providers[provider, canonical(name)] = info
            if window(info) > 0:
                current[f"{provider}/{name}"] = window(info)
    for key in sorted(limits.keys() | current.keys()):
        if limits.get(key) != current.get(key):
            print(f"{key} input: {limits.get(key)} -> {current.get(key)}")

    for row in models:
        name, provider = row["model"], row["model_family"]
        if provider == "flux":
            print(f"{name}: routed pool, check its floor separately")
            continue
        info = providers.get((provider, canonical(name)))
        if not info:
            print(f"{name}: no direct {provider} listing")
            matches = [m for p in api.values() for k, m in p["models"].items()
                       if canonical(k) == canonical(name)]
        else:
            matches = [info]
        # The picker assumes image input when the catalog supplies no modality metadata.
        fields = {
            "input": (row["context_window"], {window(m) for m in matches}),
            "output": (row.get("max_completion_tokens"), {m["limit"]["output"] for m in matches}),
            "images": (True, {"image" in m["modalities"]["input"] for m in matches}),
            "reasoning": (row.get("supports_reasoning_effort", False), {m["reasoning"] for m in matches}),
        }
        for field, (old, values) in fields.items():
            if values and values != {old}:
                change = f"-> {values.pop()}" if info else f"vs gateways {sorted(values)}"
                print(f"{name} {field}: {old} {change}")


if __name__ == "__main__":
    limits = json.loads((ROOT / "model_limits.json").read_bytes())
    catalog = json.loads((ROOT / "default_models.json").read_bytes())
    compare(json.load(sys.stdin), limits, catalog["models"])
