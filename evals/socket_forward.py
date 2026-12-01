"""Runs a command in a container that has no network, with the meter's Unix
socket relayed from a port of the container's own.

usage: socket_forward.py SOCKET PORT STARTED COMMAND...

STARTED is printed to stderr before the command starts, which shows that the
container itself did. The exit status is 0 only if the command's is.
"""
import socket
import subprocess
import sys
import threading


def copy(source, sink):
    try:
        while data := source.recv(65536):
            sink.sendall(data)
    except OSError:
        pass
    for end in (source, sink):
        try:
            end.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def forward(socket_path, port):
    listener = socket.create_server(("127.0.0.1", port))

    def serve():
        while True:
            client, _ = listener.accept()
            meter = socket.socket(socket.AF_UNIX)
            try:
                meter.connect(socket_path)
            except OSError:
                client.close()
                meter.close()
                continue
            for pair in ((client, meter), (meter, client)):
                threading.Thread(target=copy, args=pair, daemon=True).start()

    threading.Thread(target=serve, daemon=True).start()


if __name__ == "__main__":
    forward(sys.argv[1], int(sys.argv[2]))
    print(sys.argv[3], file=sys.stderr, flush=True)
    status = subprocess.run(sys.argv[4:], stdin=subprocess.DEVNULL).returncode
    if status != 0:
        print(f"the command ended with status {status}", file=sys.stderr, flush=True)
    sys.exit(1 if status else 0)
