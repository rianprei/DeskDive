#!/usr/bin/env python3
"""Muse -> DeskDive tool channel.

Muse thinks and decides step by step; DeskDive is the body that executes
on screen. This driver speaks MCP (line-delimited JSON-RPC) to
`deskdive mcp`, which attaches to the resident daemon over its local
Unix-socket IPC. No typing into a terminal/HUD, no voice, no prompt to
another brain: each invocation is one tool call decided by the caller.

Usage:
  deskdive-tool.py status
  deskdive-tool.py observe <out.jpg> [max_w max_h]
  deskdive-tool.py act <out.jpg> '<action-json>'
  deskdive-tool.py find <query> [--app X] [--role R]     (AT-SPI, no coords)
  deskdive-tool.py act-a11y <query> [--app X] [--index N] [--dry-run]
  deskdive-tool.py marks <out.png> [--app X] [--ocr]     (set-of-marks)
  deskdive-tool.py apps | windows
  deskdive-tool.py perceive analyze <video> [--max-frames N] [--lang pt]
  deskdive-tool.py perceive capture --source screen|window --duration S
                   [--audio mic|monitor|both|none] [--dry-run]
  deskdive-tool.py watch start|stop|status|wipe [--yes-i-want-recording]
  deskdive-tool.py recent [--seconds 60]   (what just happened, ring)

Action examples (coordinates are fractions 0..1 of the observed frame):
  {"click":{"target":{"point":{"x":0.5,"y":0.5}},"button":"left","count":1}}
  {"drag":{"from":{"point":{"x":0.2,"y":0.8}},"to":{"point":{"x":0.7,"y":0.4}}}}
  {"key":{"chord":["F2"]}}
  {"move":{"target":{"point":{"x":0.5,"y":0.5}}}}
  {"wait":{"secs":2,"nanos":0}}

Prints one JSON line: meta (envelope, bounds, active window, action
result) plus the saved image path/sha256. The image itself is written
to <out.jpg> for the caller to look at before deciding the next step.
"""
import base64, hashlib, json, os, subprocess, sys

BIN = os.environ.get("DESKDIVE_BIN", os.path.expanduser("~/.local/bin/deskdive"))

class Mcp:
    def __init__(self):
        self.proc = subprocess.Popen([BIN, "mcp"], stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                     text=True, bufsize=1)
        self.next_id = 0
        self.call_raw("initialize", {"protocolVersion": "2025-06-18",
                                     "capabilities": {},
                                     "clientInfo": {"name": "muse-tool-driver", "version": "1"}})
    def call_raw(self, method, params):
        self.next_id += 1
        rid = self.next_id
        self.proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": rid,
                                          "method": method, "params": params}) + "\n")
        self.proc.stdin.flush()
        while True:
            line = self.proc.stdout.readline()
            if not line:
                err = self.proc.stderr.read() if self.proc.stderr else ""
                raise SystemExit(f"deskdive mcp closed stdout; stderr: {err[-2000:]}")
            msg = json.loads(line)
            if msg.get("id") == rid:
                if "error" in msg:
                    raise SystemExit(json.dumps({"error": msg["error"]}))
                return msg["result"]
    def tool(self, name, arguments=None):
        return self.call_raw("tools/call", {"name": name, "arguments": arguments or {}})
    def close(self):
        try:
            self.tool("session_finish")
        except Exception:
            pass
        try:
            self.proc.stdin.close(); self.proc.wait(timeout=5)
        except Exception:
            self.proc.kill()

def split_result(result, out_path):
    meta, image = {}, None
    for item in result.get("content", []):
        if item.get("type") == "text":
            try: meta = json.loads(item["text"])
            except Exception: meta = {"text": item["text"]}
        elif item.get("type") == "image":
            image = base64.b64decode(item["data"])
    if result.get("structuredContent"):
        meta = result["structuredContent"]
    meta["isError"] = bool(result.get("isError"))
    if image is not None and out_path:
        with open(out_path, "wb") as f: f.write(image)
        meta["image_path"] = out_path
        meta["image_bytes"] = len(image)
        meta["image_sha256"] = hashlib.sha256(image).hexdigest()
    return meta

def main():
    if len(sys.argv) < 2:
        raise SystemExit(__doc__)
    cmd = sys.argv[1]
    # Perception channel (video+audio timeline, ring buffer): local
    # module next to this script in the repo, or installed alongside.
    if cmd in ("perceive", "watch", "recent"):
        here = os.path.dirname(os.path.abspath(__file__))
        candidates = [os.path.join(here, "deskdive-perceive.py"),
                      os.path.expanduser("~/.local/bin/deskdive-perceive")]
        module = next((c for c in candidates if os.path.exists(c)), None)
        if not module:
            raise SystemExit("deskdive-perceive module not found next to "
                             "deskdive-tool or in ~/.local/bin")
        args = sys.argv[2:] if cmd == "perceive" else [cmd] + sys.argv[2:]
        proc = subprocess.run([sys.executable, module] + args)
        raise SystemExit(proc.returncode)
    # Semantic AT-SPI channel: direct `deskdive a11y`, no brain, no HUD typing.
    # Muse picks the element/mark; the toolkit performs the action.
    if cmd in ("find", "act-a11y", "marks", "apps", "windows", "tree"):
        sub = {"act-a11y": "act"}.get(cmd, cmd)
        args = [BIN, "--json", "a11y", sub]
        rest = sys.argv[2:]
        if cmd == "marks":
            if not rest:
                raise SystemExit("marks needs <out.png>")
            args += ["--out", rest[0]] + rest[1:]
        else:
            args += rest
        proc = subprocess.run(args, capture_output=True, text=True, timeout=120)
        sys.stdout.write(proc.stdout)
        if proc.returncode != 0:
            sys.stderr.write(proc.stderr)
            raise SystemExit(proc.returncode)
        return
    # Physical input pauses the resident (takeover protection). The caller
    # authorized this gameplay, so resume over IPC before each tool call;
    # this is the same local socket, never typing into a window.
    subprocess.run([BIN, "--json", "session", "resume"],
                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=15)
    mcp = Mcp()
    try:
        if cmd == "status":
            print(json.dumps(split_result(mcp.tool("session_status"), None)))
        elif cmd == "observe":
            out = sys.argv[2]
            args = {}
            if len(sys.argv) > 4:
                args["max_size"] = [int(sys.argv[3]), int(sys.argv[4])]
            print(json.dumps(split_result(mcp.tool("desktop_observe", args), out)))
        elif cmd == "act":
            out, action = sys.argv[2], json.loads(sys.argv[3])
            before = split_result(mcp.tool("desktop_observe", {"max_size": [1280, 720]}), None)
            envelope = before.get("envelope")
            if not envelope:
                raise SystemExit(json.dumps({"error": "observe returned no envelope", "before": before}))
            result = mcp.tool("desktop_act", {"envelope": envelope, "action": action,
                                              "return_observation": {"after_ms": 900, "max_size": [1280, 720]}})
            meta = split_result(result, out)
            meta["decided_action"] = action
            print(json.dumps(meta))
        else:
            raise SystemExit(f"unknown command {cmd}")
    finally:
        mcp.close()

if __name__ == "__main__":
    main()
