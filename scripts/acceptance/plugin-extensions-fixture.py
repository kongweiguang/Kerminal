"""Serves a one-shot HTTP catalog and real archives only to the isolated acceptance process."""
# @author kongweiguang

import argparse
import hashlib
import io
import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import tarfile


def package(plugin_id: str) -> bytes:
    """Use minimal packages in full format so later downloads still go through production unpacking, manifest and digest checks."""
    manifest = json.dumps({
        "schema": 1, "id": plugin_id, "name": {"en": plugin_id},
        "description": {"en": "Isolated marketplace fixture"},
        "version": "1.0.0", "api": "^1.0", "publisher": "acme",
        "runtime": {"kind": "none"},
    }, separators=(",", ":")).encode()
    output = io.BytesIO()
    with tarfile.open(fileobj=output, mode="w:gz") as archive:
        header = tarfile.TarInfo("kerminal-plugin.json")
        header.size = len(manifest)
        header.mode = 0o644
        archive.addfile(header, io.BytesIO(manifest))
    return output.getvalue()


def main() -> None:
    """Listen on a random loopback port and publish a ready receipt; the parent script exclusively owns terminating and reading back this process."""
    parser = argparse.ArgumentParser()
    parser.add_argument("--ready", type=Path, required=True)
    args = parser.parse_args()
    routes: dict[str, bytes] = {}

    class Handler(BaseHTTPRequestHandler):
        """Serve only pre-built paths, forbidding directory mapping and arbitrary file reads."""

        def do_GET(self) -> None:
            """Every response states explicit size and close boundaries; unknown paths keep a real 404."""
            body = routes.get(self.path)
            self.send_response(200 if body is not None else 404)
            self.send_header("Content-Length", str(len(body) if body else 0))
            self.send_header("Connection", "close")
            self.end_headers()
            if body:
                self.wfile.write(body)

        def log_message(self, _format: str, *_args: object) -> None:
            """The fixture has no credentials and still logs only status codes and fixed resource paths, avoiding default reverse DNS behavior."""
            print(f"fixture GET {self.path}", flush=True)

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    address = f"http://127.0.0.1:{server.server_address[1]}"
    plugins = []
    for plugin_id in ["acme.market-one", "acme.market-two"]:
        body = package(plugin_id)
        path = f"/{plugin_id}.kplugin"
        routes[path] = body
        plugins.append({
            "id": plugin_id, "name": {"en": plugin_id},
            "description": {"en": "Isolated marketplace fixture"},
            "publisher": "acme", "categories": ["productivity"],
            "repository": "https://github.com/acme/fixture", "permissions": [],
            "versions": [{"version": "1.0.0", "api": "^1.0",
                          "published_at": "2026-01-01T00:00:00Z", "assets": [{
                              "platform": "any", "url": address + path,
                              "size": len(body), "sha256": hashlib.sha256(body).hexdigest(),
                          }]}],
        })
    # A custom source identifier proves the catalog is no longer bound to a fixed channel; only JSON is published, with no signature files.
    raw = json.dumps({"schema": 1, "source_id": "fixture", "sequence": 1,
                      "plugins": plugins}, separators=(",", ":")).encode()
    routes["/catalog.json"] = raw
    ready_temporary = args.ready.with_suffix(".tmp")
    ready_temporary.write_text(json.dumps({"url": address + "/catalog.json",
                                          "catalogSha256": hashlib.sha256(raw).hexdigest()}), encoding="utf-8")
    ready_temporary.replace(args.ready)
    try:
        server.serve_forever(poll_interval=0.2)
    finally:
        server.server_close()


if __name__ == "__main__":
    main()
