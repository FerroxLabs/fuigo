"""Synthetic stdio MCP. Transport controls are files in the fixture directory.

Record a launch, request, effect or EOF as one line in trace.jsonl. A file named
hold-<phase> pauses at start, initialize, tools-list, resources (a read), effect, reply,
exit-N (the Nth launch, before die-through ends it) or eof. Remove it to advance. page-2
enables a second page; progress enables a progress notice. exit-after-effect terminates before the reply. die-through holding N makes each
of the first N launches exit after its first tools/list reply. exit-in-list makes the
next tools/list exit unanswered, once (the fixture removes the file). A call labelled
change-tools renames the tool to echo2 and announces the change. change-in-list does the same while
answering the next tools/list with the old name, once. record-pid records the process id.
exit-after-reply ends the server after replying. A listing announces its arrival before the reply gate.
resources advertises one resource and server instructions.
The harness owns the directory.
"""

import hashlib
import json
import os
from pathlib import Path
import sys
import subprocess
import time

root = Path(sys.argv[1])


def digest(value):
    return hashlib.sha256(value).hexdigest()


def record(event, **fields):
    with (root / "trace.jsonl").open("a", encoding="utf-8") as trace:
        trace.write(json.dumps({"event": event, **fields}, sort_keys=True) + "\n")


def barrier(phase):
    while (root / ("hold-" + phase)).exists():
        time.sleep(0.01)


def send(frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


record(
    "start",
    argv=[digest(os.fsencode(value)) for value in getattr(sys, "orig_argv", [sys.executable, "-I", "-S", *sys.argv])],
    cwd=digest(os.fsencode(os.getcwd())),
    env={name.hex(): digest(value) for name, value in os.environb.items()},
)
if (root / "record-pid").exists():
    record("pid", pid=os.getpid())
barrier("start")
launch = sum(1 for row in (root / "trace.jsonl").read_text().splitlines() if '"event": "start"' in row)
dies = (root / "die-through").exists() and launch <= int((root / "die-through").read_text())
if (root / "descendant").exists():
    script = """import fcntl,sys,time
lock = open(sys.argv[1], 'w')
fcntl.flock(lock, fcntl.LOCK_EX)
lock.write('ready')
lock.flush()
time.sleep(60)
"""
    subprocess.Popen([sys.executable, "-c", script, str(root / "lock")],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
pending = None
version = None
for line in sys.stdin.buffer:
    frame = json.loads(line)
    if "method" not in frame:
        record("refused" if "error" in frame else "accepted")
        continue
    method = frame["method"]
    if method == "initialize":
        version = frame.get("params", {}).get("clientInfo", {}).get("version")
    # The client version changes with every release and build, and it rides in initialize and again in every
    # request's _meta clientInfo: mask every occurrence in every frame. The rest of each frame is pinned.
    recorded = line.replace(json.dumps(version).encode(), b'"VERSION"') if isinstance(version, str) else line
    record("request", method=method, frame=digest(recorded))
    if method == "notifications/cancelled":
        record("cancel", wire=frame["params"]["requestId"])
    if "id" not in frame:
        continue
    params = frame.get("params", {})
    if method == "initialize":
        barrier("initialize")
        if (root / "ask").exists():
            assert not params["capabilities"].get("extensions")
            assert "elicitation" not in params["capabilities"]
            send({"id": "ask", "method": "elicitation/create", "params": {"message":"synthetic ask"}})
            refused = json.loads(sys.stdin.buffer.readline())
            assert refused["id"] == "ask" and "error" in refused
            record("refused")
        if (root / "reject").exists():
            send({"id": frame["id"], "error": {"code": -32603, "message": "synthetic refusal"}})
            continue
        result = {
            "protocolVersion": params["protocolVersion"],
            "capabilities": {"tools": {"listChanged": True}},
            "serverInfo": {"name": "share-fixture", "version": "0"},
        }
        if (root / "resources").exists():
            result["capabilities"]["resources"] = {}
            result["instructions"] = "fixture instructions"
    elif method == "tools/list":
        barrier("tools-list")
        if (root / "exit-in-list").exists():
            (root / "exit-in-list").unlink()
            record("died")
            sys.exit(0)
        name = "second" if params.get("cursor") else "echo2" if (root / "renamed").exists() else "echo"
        result = {"tools": [{"name": name, "inputSchema": {"type": "object"}}]}
        if (root / "change-in-list").exists():
            (root / "change-in-list").unlink()
            (root / "renamed").write_text("")
            send({"method": "notifications/tools/list_changed"})
        if name == "echo" and (root / "page-2").exists():
            result["nextCursor"] = "page-2"
    elif method == "resources/list":
        result = {"resources": [{"uri": "fixture://note", "name": "note"}]}
    elif method == "resources/read":
        barrier("resources")
        result = {"contents": [{"uri": params["uri"], "text": "note-text"}]}
    elif method == "tools/call":
        label = params.get("arguments", {}).get("label")
        if label:
            record("route", label=label, wire=frame["id"])
        record("effect")
        if label == "wait":
            continue
        if label == "first":
            pending = frame["id"]
            continue
        if label == "change-tools":
            (root / "renamed").write_text("")
            send({"method": "notifications/tools/list_changed"})
        barrier("effect")
        if (root / "exit-after-effect").exists():
            sys.exit(0)
        token = params.get("_meta", {}).get("progressToken")
        if token is not None and (root / "progress").exists():
            send({"method": "notifications/progress", "params": {"progressToken": token, "progress": 1}})
        result = {"content": [{"type": "text", "text": label or "synthetic reply"}]}
        barrier("reply")
    else:
        result = {}
    exit_after_reply = (root / "exit-after-reply").exists()
    if exit_after_reply and method == "tools/list":
        send({"method": "notifications/tools/list_changed"})
        barrier("reply")
    send({"id": frame["id"], "result": result})
    if exit_after_reply:
        sys.exit(0)
    if method == "tools/list" and dies:
        barrier(f"exit-{launch}")
        record("died")
        sys.exit(0)
    if method == "tools/call" and pending is not None:
        send({"id": pending, "result": {"content": [{"type":"text", "text":"first"}]}})
        pending = None
    if method == "initialize" and (root / "break-stdin").exists():
        # Wait until initialized was received, then leave stdout open.
        json.loads(sys.stdin.buffer.readline())
        os.close(0)
        record("broken")
        time.sleep(60)
barrier("eof")
record("eof")
