"""Persistent capture-hook worker (stdin/stdout JSON-RPC).

This worker is intentionally tiny: the host sends one JSON object per line with
`id`, `phase`, `source` and `input`; the worker executes the user source in a
persistent namespace and calls `on_request` / `on_response` (snake_case or
camelCase). Replies are `{"id":..., "ok":true, "result":...}` or
`{"id":..., "ok":false, "error":...}`.

There is no Python sandbox: the source runs with the application's own
privileges. Use the WASM adapter for untrusted scripts.
"""

import json
import sys

MAX_SOURCE = 64 * 1024
MAX_LINE = 2 * 1024 * 1024
MAX_RESULT = 1024 * 1024

_namespace = {"__name__": "traffic_studio_hook"}


def _reply(payload):
    sys.stdout.write(json.dumps(payload, ensure_ascii=True) + "\n")
    sys.stdout.flush()


def _callback(phase):
    names = (
        ("on_request", "onRequest")
        if phase == "request"
        else ("on_response", "onResponse")
    )
    for name in names:
        candidate = _namespace.get(name)
        if callable(candidate):
            return candidate
    return None


def _handle(line):
    try:
        request = json.loads(line)
    except Exception:
        _reply({"id": None, "ok": False, "error": "protocol"})
        return True
    if not isinstance(request, dict):
        _reply({"id": None, "ok": False, "error": "protocol"})
        return True
    if request.get("shutdown") is True:
        return False
    ident = request.get("id")
    try:
        phase = request.get("phase")
        source = request.get("source")
        payload = request.get("input")
        if (
            phase not in ("request", "response")
            or not isinstance(source, str)
            or len(source) > MAX_SOURCE
            or not isinstance(payload, dict)
        ):
            raise ValueError("limits")
        exec(compile(source, "<hook>", "exec"), _namespace, _namespace)
        callback = _callback(phase)
        result = {"action": "continue"} if callback is None else callback(payload)
        if result is None:
            result = {"action": "continue"}
        encoded = json.dumps(result, ensure_ascii=True)
        if len(encoded) > MAX_RESULT:
            raise ValueError("result")
        _reply({"id": ident, "ok": True, "result": json.loads(encoded)})
    except BaseException as error:  # A hook must never kill the worker.
        _reply({"id": ident, "ok": False, "error": type(error).__name__})
    return True


def _main():
    for line in sys.stdin:
        if len(line) > MAX_LINE:
            _reply({"id": None, "ok": False, "error": "protocol"})
            continue
        if not _handle(line):
            break


if __name__ == "__main__":
    _reply({"ready": True})
    _main()
