"""Probe configured LiteLLM routes with a synthetic tool call and image."""

import base64
import io
import json
import urllib.request
from pathlib import Path

from PIL import Image


def probe():
    provider = json.loads((Path.home() / ".config/opencode/opencode.json").read_text())[
        "provider"
    ]["litellm"]
    options = provider["options"]

    def api(path, body=None):
        req = urllib.request.Request(
            options["baseURL"].rstrip("/") + path,
            data=json.dumps(body).encode() if body else None,
            headers={
                "User-Agent": "OpenCode",
                "Authorization": "Bearer " + options["apiKey"],
                "Content-Type": "application/json",
            },
        )
        return json.load(urllib.request.urlopen(req, timeout=35))

    available = {m["id"] for m in api("/models")["data"]}
    for model in provider["models"]:
        status = "unlisted"
        if model in available:
            status = "tool probe failed"
            for color in (None, "purple", "yellow"):
                content = "Call report with value ready"
                if color:
                    buf = io.BytesIO()
                    Image.new("RGB", (160, 160), color).save(buf, "PNG")
                    content = [
                        {
                            "type": "text",
                            "text": "Call report with the image color in one English word.",
                        },
                        {
                            "type": "image_url",
                            "image_url": {
                                "url": "data:image/png;base64,"
                                + base64.b64encode(buf.getvalue()).decode()
                            },
                        },
                    ]
                try:
                    result = api(
                        "/chat/completions",
                        {
                            "model": model,
                            "messages": [{"role": "user", "content": content}],
                            "tools": [
                                {
                                    "type": "function",
                                    "function": {
                                        "name": "report",
                                        "parameters": {
                                            "type": "object",
                                            "properties": {"value": {"type": "string"}},
                                            "required": ["value"],
                                        },
                                    },
                                }
                            ],
                        },
                    )
                    call = result["choices"][0]["message"]["tool_calls"][0]["function"]
                    if call["name"] != "report" or json.loads(call["arguments"])[
                        "value"
                    ].lower() != (color or "ready"):
                        break
                    status = "paired" if color == "yellow" else "semantic"
                except Exception as err:
                    print(model, type(err).__name__, flush=True)
                    break
        yield "litellm/" + model, status


if __name__ == "__main__":
    results = {}
    for model, status in probe():
        print(model, status, flush=True)
        results[model] = status
    Path("benchmarks/routes.json").write_text(json.dumps(results, indent=2) + "\n")
