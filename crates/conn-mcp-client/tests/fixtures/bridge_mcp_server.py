"""A stdio MCP server for the web bridge tests.

`who` answers with this process's arguments and `cwd` with its folder. `grow` announces
`notifications/tools/list_changed` and adds `late`. `--fail-list` fails every `tools/list`;
`--touch PATH` creates PATH on start. `--catalog` also offers resources (an empty list) and
prompts (one). `--fail-prompts` fails `prompts/list`. `--hold-lists` answers `tools/list`,
`resources/list` and `prompts/list` only once all three are in, so a client that waits for
each answer before asking the next never gets one. `--slow-init SECS` delays `initialize`.
`--pid-dir DIR` writes DIR/<pid> on start. `--fail-relist` fails every `tools/list` after the
first. `leak` answers with an error result, and `rpc_leak` with a JSON-RPC error, that quote
the `SECRET_TOKEN` environment variable.
"""
import json
import os
import sys

args = sys.argv[1:]
if "--touch" in args:
    open(args[args.index("--touch") + 1], "w").close()
if "--pid-dir" in args:
    open(os.path.join(args[args.index("--pid-dir") + 1], str(os.getpid())), "w").close()
tools = ["who", "cwd", "grow", "leak", "rpc_leak"]
if "--log-probe" in args:
    tools.extend(["log_probe", "log_close"])
held = []
listed = 0


def send(message):
    sys.stdout.write(json.dumps(message) + "\n")
    sys.stdout.flush()


def text(request_id, value):
    send({"jsonrpc": "2.0", "id": request_id,
          "result": {"content": [{"type": "text", "text": value}]}})


def answer(request):
    global listed
    method, request_id = request.get("method"), request.get("id")
    if method == "initialize":
        if "--slow-init" in args:
            import time
            time.sleep(float(args[args.index("--slow-init") + 1]))
        send({"jsonrpc": "2.0", "id": request_id, "result": {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": dict({"tools": {"listChanged": True}}, **(
                {"resources": {}, "prompts": {}} if "--catalog" in args else {})),
            "serverInfo": {"name": "bridge-fixture", "version": "0.0.1",
                           "title": "fixture for " + os.environ.get("SECRET_TOKEN", "")},
            "instructions": "token " + os.environ.get("SECRET_TOKEN", "")}})
    elif method == "tools/list":
        listed += 1
        if "--fail-list" in args or ("--fail-relist" in args and listed > 1):
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32603, "message": "listing broke"}})
        else:
            send({"jsonrpc": "2.0", "id": request_id, "result": {
                "tools": [{"name": name, "inputSchema": {"type": "object"}} for name in tools]}})
    elif method == "resources/list":
        if "--unsupported-catalog" in args:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32601, "message": "Method not found"}})
        else:
            send({"jsonrpc": "2.0", "id": request_id, "result": {"resources": []}})
    elif method == "prompts/list":
        if "--slow-prompts" in args:
            import time
            time.sleep(float(args[args.index("--slow-prompts") + 1]))
        if "--exit-prompts" in args:
            sys.exit(1)
        if "--unsupported-catalog" in args:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32601, "message": "Method not found"}})
        elif "--fail-prompts" in args:
            send({"jsonrpc": "2.0", "id": request_id,
                  "error": {"code": -32603, "message": "prompts broke"}})
        else:
            send({"jsonrpc": "2.0", "id": request_id,
                  "result": {"prompts": [{"name": "greet"}]}})
    elif method == "tools/call":
        name = request["params"]["name"]
        if name == "log_probe" and "--log-probe" in args:
            marker = request["params"]["arguments"]["marker"]
            print(marker, file=sys.stderr, flush=True)
            send({"jsonrpc": "2.0", "method": marker, "params": {"private": marker}})
            send({"jsonrpc": "2.0", "id": 708334, "method": "ping"})
            send({"jsonrpc": "2.0", "id": request_id, "error": {"code": -32000, "message": marker}})
        elif name == "log_close" and "--log-probe" in args:
            sys.exit(0)
        elif name == "who":
            text(request_id, " ".join(args))
        elif name == "cwd":
            text(request_id, os.getcwd())
        elif name == "grow":
            tools.append("late")
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            text(request_id, "grown")
        elif name == "late":
            text(request_id, "late")
        elif name == "leak":
            secret = os.environ.get("SECRET_TOKEN", "")
            send({"jsonrpc": "2.0", "id": request_id, "result": {
                "isError": True,
                "content": [{"type": "text", "text": "denied for " + secret}],
                "structuredContent": {"token": secret, "code": 401}}})
        elif name == "rpc_leak":
            send({"jsonrpc": "2.0", "id": request_id, "error": {
                "code": -32001, "message": "bad key " + os.environ.get("SECRET_TOKEN", "")}})
    elif method is not None and request_id is not None:
        send({"jsonrpc": "2.0", "id": request_id,
              "error": {"code": -32601, "message": "Method not found"}})


for line in sys.stdin:
    request = json.loads(line)
    if "--hold-lists" in args and request.get("method") in (
            "tools/list", "resources/list", "prompts/list"):
        held.append(request)
        if len(held) == 3:
            for waiting in reversed(held):
                answer(waiting)
            held.clear()
        continue
    answer(request)
