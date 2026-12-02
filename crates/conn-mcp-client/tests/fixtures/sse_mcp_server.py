"""A legacy SSE MCP server for the web bridge tests. Prints its port, then serves.

`GET /sse` names the endpoint `/messages?sessionId=<private>`. With `/sse-fail-list`, every
`tools/list` POST is dropped without an answer; otherwise the first `tools/list` answers and
later ones are dropped. Every `tools/call` POST is dropped. A dropped POST fails in the client
with an error that names the endpoint URL.
"""
import json
import queue
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SESSION = "priv-sse-session-7731"
streams = []
state = {"lists": 0, "fail_list": False}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        state["fail_list"] = self.path.startswith("/sse-fail-list")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.end_headers()
        events = queue.Queue()
        streams.append(events)
        self.wfile.write(f"event: endpoint\ndata: /messages?sessionId={SESSION}\n\n".encode())
        self.wfile.flush()
        while True:
            message = events.get()
            self.wfile.write(f"event: message\ndata: {json.dumps(message)}\n\n".encode())
            self.wfile.flush()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        method, request_id = body.get("method"), body.get("id")
        if method == "tools/list":
            state["lists"] += 1
        if method == "tools/call" or (
            method == "tools/list" and (state["fail_list"] or state["lists"] > 1)
        ):
            self.close_connection = True
            self.connection.close()
            return
        self.send_response(202)
        self.send_header("Content-Length", "0")
        self.end_headers()
        if request_id is None:
            return
        if method == "initialize":
            result = {"protocolVersion": body["params"]["protocolVersion"],
                      "capabilities": {"tools": {}},
                      "serverInfo": {"name": "sse-fixture", "version": "0.0.1"}}
        elif method == "tools/list":
            result = {"tools": [{"name": "who", "inputSchema": {"type": "object"}}]}
        else:
            result = {}
        streams[-1].put({"jsonrpc": "2.0", "id": request_id, "result": result})


server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
