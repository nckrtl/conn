#!/usr/bin/env -S python3 -I
import os
import socket
import sys
import threading


def pipe(source, destination):
    try:
        while (data := source.recv(4096)):
            destination.sendall(data)
    except OSError:
        pass


if os.environ.get("SSH_AUTH_SOCK") != "/tmp/vault-agent.sock":
    sys.exit("wrong agent")

_, local_port, remote_host, remote_port = sys.argv[sys.argv.index("-L") + 1].split(":")
server = socket.socket()
server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
server.bind(("127.0.0.1", int(local_port)))
server.listen()
while True:
    client, _ = server.accept()
    upstream = socket.create_connection((remote_host, int(remote_port)))
    threading.Thread(target=pipe, args=(client, upstream), daemon=True).start()
    threading.Thread(target=pipe, args=(upstream, client), daemon=True).start()
