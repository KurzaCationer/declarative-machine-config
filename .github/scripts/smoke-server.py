"""Serve one smoke test's release files on an OS-assigned loopback port."""

import sys
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class ReleaseHandler(SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=root / "release", **kwargs)

    def do_GET(self):
        with (root / "req.log").open("a", encoding="utf-8") as log:
            print(self.path, file=log)
        super().do_GET()


if __name__ == "__main__":
    root = Path(sys.argv[1])
    with ThreadingHTTPServer(("127.0.0.1", 0), ReleaseHandler) as server:
        # Publish only after bind/listen, and never expose an empty port file.
        ready = root / "port.tmp"
        ready.write_text(str(server.server_port), encoding="ascii")
        ready.replace(root / "port")
        server.serve_forever()
