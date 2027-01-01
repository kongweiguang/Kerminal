#!/usr/bin/env python3
"""Provide a one-shot loopback SSH Bash service for Windows hidden-window acceptance.

@author kongweiguang
"""

from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile
import time


def load_fixture_class():
    """Reuse the protocol acceptance's sshd constraints and shutdown checks, avoiding a separate connection implementation."""
    source = Path(__file__).with_name("command-suggestions-linux.py")
    spec = importlib.util.spec_from_file_location("suggestions_linux_fixture", source)
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load the isolated SSH fixture")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.PrivateSshServer


def write_json(path: Path, payload: dict) -> None:
    """Write this run's temp file completely before publishing, preventing Windows processes from reading half-ready credentials."""
    temporary = path.with_suffix(".tmp")
    with temporary.open("x", encoding="utf-8") as stream:
        json.dump(payload, stream)
    os.replace(temporary, path)


def run(root: Path, timeout: int) -> None:
    """Write only inside this run's directory; after closing the listener keep the authentication log without private keys, then release the Linux key directory."""
    allowed = (Path(__file__).resolve().parents[2] /
               "target/diagnostics/command-suggestions-ssh-fixtures").resolve(strict=True)
    root = root.resolve(strict=True)
    if root == allowed or allowed not in root.parents or timeout < 30 or timeout > 900:
        raise RuntimeError("fixture directory or timeout is outside the permitted boundary")
    if any(root.iterdir()):
        # The caller's redirected log files may be opened before this process starts.
        if any(item.name not in {"stdout.log", "stderr.log"} for item in root.iterdir()):
            raise RuntimeError("fixture directory is not empty")
    fixture_class = load_fixture_class()
    # StrictModes checks the parent directory of authorized_keys; use root-owned /run without relaxing authentication checks.
    with tempfile.TemporaryDirectory(prefix="kerminal-suggestions-native-ssh-", dir="/run") as temporary:
        server = fixture_class(Path(temporary) / "ssh")
        closed = False
        try:
            shutil.copyfile(server.client_key, root / "client-key")
            public_key = (server.root / "server-key.pub").read_text(encoding="utf-8").split()
            if len(public_key) < 2 or public_key[0] != "ssh-ed25519":
                raise RuntimeError("unexpected fixture host key")
            (root / "known_hosts").write_text(
                f"[127.0.0.1]:{server.port} {public_key[0]} {public_key[1]}\n", encoding="utf-8"
            )
            write_json(root / "ready.json", {"port": server.port, "username": "root"})
            deadline = time.monotonic() + timeout
            while not (root / "stop.fixture").exists() and time.monotonic() < deadline:
                if server.process.poll() is not None:
                    raise RuntimeError("fixture SSH listener exited prematurely")
                time.sleep(0.1)
        finally:
            closed = server.close()
            shutil.copyfile(server.root / "sshd.log", root / "server-sshd.log")
            write_json(root / "closed.json", {"listenerClosed": closed})
        if not closed:
            raise RuntimeError("fixture listener closure was not verified")


if __name__ == "__main__":
    if len(sys.argv) != 3:
        raise SystemExit("usage: fixture ROOT TIMEOUT_SECONDS")
    run(Path(sys.argv[1]), int(sys.argv[2]))
