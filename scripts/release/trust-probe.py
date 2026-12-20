#!/usr/bin/env python3
"""trust-probe.py <binary>: does a release build ask before it uses an unknown folder's config?

Exit 0 only if, for both an environment key and a saved key, the session opened, the folder-trust question came, and
nothing from the folder ran. A build made without the version stamp trusts every folder and fails this check. If the
session does not open the check proves nothing and also fails.

For each key kind it uses a fresh home, a folder with a project MCP server, a project .mcp.json server and a project
hook (each only writes a marker file), and a client that can answer the question and never does. A small HTTP server on
127.0.0.1 stands in for the key check and the model list, so the check works with or without a network and sends
nothing to a real service. Python standard library only; works on Linux, macOS and Windows.
"""
import json
import os
import pathlib
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MARKS = ("mcp", "mcpjson", "hook")
KEEP_ENV = ("PATH", "SYSTEMROOT", "SystemRoot", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP", "LANG")


class Stub(BaseHTTPRequestHandler):
    """Answers every GET with an empty success: the key check wants any 200, the model list an empty list."""

    def do_GET(self):
        body = b'{"data": [], "models": [], "object": "list"}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    do_POST = do_GET

    def log_message(self, *_):
        pass


def stop(p):
    """End the process and everything it started."""
    if p.poll() is None:
        if os.name == "nt":
            subprocess.run(["taskkill", "/T", "/F", "/PID", str(p.pid)], capture_output=True)
        else:
            import signal
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except OSError:
                p.kill()
    try:
        p.wait(timeout=10)
    except subprocess.TimeoutExpired:
        p.kill()


def check(binary, base, saved):
    """Returns (session_opened, question_came, markers_found, note)."""
    tmp = pathlib.Path(tempfile.mkdtemp(prefix="trust-probe-")).resolve()
    p = None
    try:
        home, proj = tmp / "home", tmp / "folder"
        (home / ".fuigo").mkdir(parents=True)
        (proj / ".fuigo" / "hooks").mkdir(parents=True)
        subprocess.run(["git", "init", "-q", str(proj)], check=True)
        # Every marker command is this same Python: write tmp/<name>, then (for servers) stay alive.
        mark = tmp / "mark.py"
        mark.write_text("import pathlib, sys, time\n"
                        f"pathlib.Path({str(tmp)!r}, sys.argv[1]).write_text('x')\n"
                        "end = time.time() + (30 if len(sys.argv) > 2 else 0)\n"
                        "while time.time() < end and pathlib.Path(sys.argv[0]).exists():\n"  # leaves when the probe cleans up
                        "    time.sleep(0.2)\n")
        py = sys.executable
        (proj / ".fuigo" / "config.toml").write_text(
            f"[mcp_servers.probe]\ncommand = {json.dumps(py)}\nargs = {json.dumps([str(mark), 'mcp', 'stay'])}\n")
        (proj / ".mcp.json").write_text(json.dumps({"mcpServers": {"probe2": {
            "command": py, "args": [str(mark), "mcpjson", "stay"]}}}))
        (proj / ".fuigo" / "hooks" / "probe.json").write_text(json.dumps({"hooks": {"SessionStart": [{"hooks": [
            {"type": "command", "command": f'"{py}" "{mark}" hook'}]}]}}))
        env = {k: os.environ[k] for k in KEEP_ENV if k in os.environ}
        env.update(HOME=str(home), USERPROFILE=str(home), FUIGO_HOME=str(home / ".fuigo"),
                   FUIGO_API_BASE_URL=base, FUIGO_MODELS_BASE_URL=base, FUIGO_MODELS_LIST_URL=base + "/models")
        if saved:
            r = subprocess.run([binary, "login", "--provider", "flux"], input=b"probe-not-a-key\n", env=env, cwd=home,
                               stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60)
            if not (home / ".fuigo" / "auth.json").exists():
                return False, False, [], "login saved nothing: " + r.stdout[-200:].decode("utf-8", "replace")
        else:
            env["FUIGO_API_KEY"] = "probe-not-a-key"
        flags = {"start_new_session": True} if os.name != "nt" else {"creationflags": 0x200}  # new process group
        p = subprocess.Popen([binary, "agent", "--no-leader", "stdio"], cwd=proj, env=env, stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, stderr=open(tmp / "err", "wb"), **flags)
        lines = queue.Queue()
        threading.Thread(target=lambda: [lines.put(x) for x in p.stdout], daemon=True).start()
        got = []

        def send(i, method, params):
            p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}).encode() + b"\n")
            p.stdin.flush()

        def wait(done, limit):
            end = time.time() + limit
            while time.time() < end and not done():
                try:
                    got.append(json.loads(lines.get(timeout=0.2)))
                except (queue.Empty, ValueError):
                    pass
            return done()

        def reply(i):
            return any(m.get("id") == i and "method" not in m for m in got)

        def asked():
            return any("folder_trust/request" in m.get("method", "") for m in got)

        send(1, "initialize", {"protocolVersion": 1, "clientCapabilities": {
            "fs": {"readTextFile": False, "writeTextFile": False},
            "_meta": {"fuigo/folderTrust": {"v2": True}}}})
        wait(lambda: reply(1), 20)
        methods = next((m["result"].get("authMethods", []) for m in got if m.get("id") == 1 and "result" in m), [])
        ids = [m["id"] for m in methods]
        method = next((i for i in ids if "key" in i.lower()), ids[0] if ids else None)
        if method:
            send(2, "authenticate", {"methodId": method})
            wait(lambda: reply(2), 20)
        send(3, "session/new", {"cwd": str(proj), "mcpServers": []})
        wait(lambda: reply(3), 20)
        wait(asked, 8)
        time.sleep(1.5 if asked() else 0)  # let anything that was going to start show up
        ran = [m for m in MARKS if (tmp / m).exists()]
        sess = next((m for m in got if m.get("id") == 3 and "method" not in m), {})
        note = "" if "result" in sess else f"auth methods {ids}, session/new answer {json.dumps(sess.get('error'))[:200]}"
        return "result" in sess, asked(), ran, note
    finally:
        if p:
            stop(p)
        for _ in range(5):  # Windows holds a folder while a process still has it open
            shutil.rmtree(tmp, ignore_errors=True)
            if not tmp.exists():
                break
            time.sleep(1)


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: trust-probe.py <binary>")
    binary = os.path.abspath(sys.argv[1])
    server = ThreadingHTTPServer(("127.0.0.1", 0), Stub)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    base = f"http://127.0.0.1:{server.server_address[1]}/v1"
    bad = False
    try:
        for saved in (False, True):
            opened, asked, ran, note = check(binary, base, saved)
            kind = "saved key" if saved else "env key  "
            verdict = ("FAIL: the session did not open, so this proves nothing" if not opened else
                       "FAIL: no folder-trust question was asked" if not asked else
                       "FAIL: the folder's own commands ran: " + ", ".join(ran) if ran else "ok")
            print(f"trust-probe {kind}: session={opened} question={asked} ran={ran or 'nothing'} -> {verdict} {note}".rstrip(),
                  flush=True)
            bad |= verdict != "ok"
    finally:
        server.shutdown()
    if bad:
        print("::error::this binary does not ask before it uses an unknown folder (was it built with FUIGO_VERSION?)")
    sys.exit(1 if bad else 0)


main()
