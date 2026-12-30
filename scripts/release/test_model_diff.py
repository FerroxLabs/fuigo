import io
import unittest
from contextlib import redirect_stdout

from model_diff import compare


class ModelDiffTest(unittest.TestCase):
    def test_pin_uses_provider_input_and_capabilities(self):
        model = {
            "limit": {"context": 1000, "input": 800, "output": 200},
            "modalities": {"input": ["text"]},
            "reasoning": True,
        }
        api = {"maker": {"models": {"example-1.2": model}}}
        pin = {"model": "flux-pinned-example-1-2", "model_family": "maker",
               "context_window": 1000, "max_completion_tokens": 100}
        with redirect_stdout(io.StringIO()) as output:
            compare(api, {"maker/example-1.2": 900}, [pin])
        report = output.getvalue()
        self.assertIn("maker/example-1.2 input: 900 -> 800", report)
        self.assertIn("flux-pinned-example-1-2 input: 1000 -> 800", report)
        self.assertIn("output: 100 -> 200", report)
        self.assertIn("images: True -> False", report)
        self.assertIn("reasoning: False -> True", report)

    def test_gateway_only_limit_is_flagged_for_review(self):
        model = {
            "limit": {"context": 1000, "output": 200},
            "modalities": {"input": ["text", "image"]},
            "reasoning": False,
        }
        api = {"maker": {"models": {}}, "gateway": {"models": {"maker/example": model}}}
        pin = {"model": "flux-pinned-example", "model_family": "maker", "context_window": 800}
        with redirect_stdout(io.StringIO()) as output:
            compare(api, {"maker/example": 800}, [pin])
        report = output.getvalue()
        self.assertIn("no direct maker listing", report)
        self.assertIn("input: 800 vs gateways", report)


if __name__ == "__main__":
    unittest.main()
