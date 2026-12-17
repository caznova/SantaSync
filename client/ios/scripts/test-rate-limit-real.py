#!/usr/bin/env python3
"""Run native iOS-kit tests against a hash-pinned real server, with wire receipts.

Only synthetic credentials and isolated state. The HTTP relay primes the real
request bucket before forwarding GET /v1/vault unchanged. It never synthesizes
responses. Any other request reaching the relay, whatever its method, path or
framing, is put on the wire record and fails the run. Run from the repo root
after regenerating bindings; pass a prebuilt Swift test command after -- if
needed. No production service or deployment.
"""
import argparse
import hashlib
import http.client
import http.server
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import threading
import time

PIN = "cff5ab9deb566dfa0ce2e24d8ae80eb0c5b57883797eaed08b0a73094f895c5e"
MACOS_ARM64_PIN = "5bc26aaebf0fcaf2b057e5d1806f0861996e41041ba663281e120e8f3bca94bd"
TOKEN = "RATE-test-only-bearer-0123456789_abcdefghij"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def verify_run(returncode, tests_log_text, events):
    require(returncode == 0, f"test exit {returncode}")
    require("RATE_LIMIT_NATIVE_AND_CALLER_PASS" in tests_log_text, "real test did not run")
    # Fail closed on every request the relay answered itself. http.server replies
    # to any method without a do_<METHOD> handler (501) and to every unparsable
    # request line or header block (400/414/431/505) without reaching do_GET, so
    # those requests are recorded by the relay's send_error and must end the run
    # whatever their method, path or framing.
    unaccounted = [e for e in events if e.get("kind") not in ("prime", "request", "response")]
    if unaccounted:
        first = unaccounted[0]
        if first.get("kind") == "unexpected_path":
            raise RuntimeError(f"unexpected request path: {first.get('path')}")
        if first.get("method"):
            raise RuntimeError(f"unexpected request method: {first.get('method')} {first.get('path')}")
        if first.get("request_line") is not None:
            raise RuntimeError(f"unexpected request line: {first.get('request_line')!r}")
        raise RuntimeError(f"unexpected request on the wire: {first.get('kind')}")
    requests = [e for e in events if e.get("kind") == "request"]
    responses = [e for e in events if e.get("kind") == "response"]
    require(
        len(requests) == len(responses) == 2,
        "unexpected request or inline/automatic/early manual retry",
    )
    for req in requests:
        require(req.get("path") == "/v1/vault", f"unexpected request path: {req.get('path')}")
    for r in responses:
        require(
            r.get("status") == 429 and r.get("retry_after") == "1",
            f"unexpected response status/retry-after: status={r.get('status')!r} retry_after={r.get('retry_after')!r}",
        )
        body = r.get("body")
        error = body.get("error") if isinstance(body, dict) else None
        code = error.get("code") if isinstance(error, dict) else None
        require(code == "rate_limited", f"unexpected error code: {code!r}")


def main(argv=None):
    p = argparse.ArgumentParser()
    p.add_argument("--server", required=True)
    p.add_argument("--macos-arm64-pin", action="store_true",
                   help="require the separately qualified macOS arm64 build of the same server commit")
    p.add_argument("--output", required=True)
    p.add_argument("command", nargs=argparse.REMAINDER)
    a = p.parse_args(argv)
    server = Path(a.server).resolve()
    expected = MACOS_ARM64_PIN if a.macos_arm64_pin else PIN
    actual = hashlib.sha256(server.read_bytes()).hexdigest()
    if actual != expected:
        p.error(f"server binary pin mismatch: expected {expected}, got {actual}")
    out = Path(a.output).resolve()
    out.mkdir(parents=True, exist_ok=False)
    events = []
    lock = threading.Lock()

    def emit(event):
        event["time"] = time.monotonic()
        with lock:
            events.append(event)
            with (out / "wire.jsonl").open("a") as f:
                f.write(json.dumps(event) + "\n")

    with tempfile.TemporaryDirectory(prefix="ssync-rate-") as tmp:
        root = Path(tmp)
        tokens = root / "tokens"
        tokens.write_text(f"ssync-named-tokens 1\nrevision 1\nrate rw {TOKEN}\n")
        tokens.chmod(0o600)
        config = root / "ops.toml"
        config.write_text("[limits]\nrequests_per_second = 1\nrequest_burst = 1\nglobal_requests_per_second = 100\nglobal_request_burst = 100\n")
        with (out / "server.log").open("w") as log:
            proc = subprocess.Popen([str(server), "--data-dir", str(root / "data"),
                "--listen", "127.0.0.1:0", "--named-tokens-file", str(tokens),
                "--enable-limits", "--ops-config-file", str(config), "--audit-json"],
                stdout=log, stderr=subprocess.STDOUT)
            relay = None
            try:
                for _ in range(100):
                    text = (out / "server.log").read_text()
                    match = re.search(r"listening on 127\.0\.0\.1:(\d+)", text)
                    if match:
                        break
                    require(proc.poll() is None, f"server exited early ({proc.returncode}): {text}")
                    time.sleep(.1)
                else:
                    raise RuntimeError("server did not listen")
                port = int(match[1])

                def request(method, path, headers, body=None):
                    c = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
                    try:
                        c.request(method, path, body=body, headers=headers)
                        r = c.getresponse()
                        return r.status, r.getheaders(), r.read()
                    finally:
                        c.close()

                class Relay(http.server.BaseHTTPRequestHandler):
                    protocol_version = "HTTP/1.1"
                    def log_message(self, *_):
                        pass
                    def send_error(self, code, message=None, explain=None):
                        # The one seam through which http.server answers a request it will
                        # not dispatch: unknown method (501), unparsable request line or
                        # headers (400/414/431/505). Record before answering so nothing
                        # the app sent can leave the run uncounted.
                        emit(dict(kind="unexpected_request", method=getattr(self, "command", None),
                                  path=getattr(self, "path", None), relay_status=code, detail=message,
                                  request_line=getattr(self, "requestline", None)))
                        super().send_error(code, message, explain)
                    def do_GET(self):
                        # Consume any available token immediately before the actual app
                        # request. All denials, including priming, are real server output.
                        if self.path != "/v1/vault":
                            emit(dict(kind="unexpected_path", method="GET", path=self.path))
                            # Recorded just above; answer without recording twice.
                            super().send_error(400, f"unexpected path: {self.path}")
                            return
                        headers = dict(self.headers)
                        status, _, _ = request("GET", "/v1/vault", headers)
                        emit(dict(kind="prime", status=status))
                        emit(dict(kind="request", method="GET", path=self.path))
                        status, response_headers, body = request("GET", self.path, headers)
                        hint = dict((k.lower(), v) for k, v in response_headers).get("retry-after")
                        emit(dict(kind="response", status=status, retry_after=hint,
                                  body=json.loads(body)))
                        self.send_response_only(status)
                        for k, v in response_headers:
                            if k.lower() not in ("connection", "content-length", "transfer-encoding"):
                                self.send_header(k, v)
                        self.send_header("Content-Length", str(len(body)))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        self.wfile.write(body)
                        self.close_connection = True

                relay = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Relay)
                thread = threading.Thread(target=relay.serve_forever, daemon=True)
                thread.start()
                command = a.command
                if command[:1] == ["--"]:
                    command = command[1:]
                if not command:
                    command = ["swift", "test", "--package-path", "ios/SsyncIOSKit", "--filter", "RateLimitTests"]
                env = dict(os.environ, SSYNC_RATE_URL=f"http://127.0.0.1:{relay.server_port}", SSYNC_RATE_TOKEN=TOKEN,
                           TEST_RUNNER_SSYNC_RATE_URL=f"http://127.0.0.1:{relay.server_port}", TEST_RUNNER_SSYNC_RATE_TOKEN=TOKEN)
                with (out / "tests.log").open("w") as log:
                    result = subprocess.run(command, env=env, stdout=log, stderr=subprocess.STDOUT, timeout=240)
                with lock:
                    recorded_events = list(events)
                verify_run(result.returncode, (out / "tests.log").read_text(), recorded_events)
                (out / "PASS.json").write_text(json.dumps(dict(server_sha256=actual,
                    source_commit="3a94dfc4aa0c54e0be999bd38166c49001e89783",
                    app_requests=2, denials=2, inline_or_automatic_or_early_manual_retries=0), indent=2) + "\n")
                print("PASS: real GET /v1/vault -> 429 rate_limited, Retry-After=1; native + shipping caller; no retry")
            finally:
                if relay:
                    relay.shutdown()
                    relay.server_close()
                if proc.poll() is None:
                    proc.terminate()
                proc.wait(timeout=10)


if __name__ == "__main__":
    main()
