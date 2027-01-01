#!/usr/bin/env python3
"""Pure unit tests for right-rail-split-linux-native.py (same-directory only).

Tests only pure functions and static guards; never runs --run, --inner, GUI or Xvfb, and touches no real
data; all temp files live in a dedicated directory from tempfile and are deleted after tests. Real
bwrap only runs in --check on a Linux host, outside pure unit test scope; but the embedded Python
code constant actually executed by the probe must be parsed directly with ast.parse -- a historical version wrote try/except
as a semicolon line making the probe always SyntaxError, which mocked _run unit tests never caught, so
parsing the executed code is a regression here. The loopback self-connect logic also runs once on the local 127.0.0.1
with a real socket (no bwrap dependency, no external network).

Run:
    python3 right-rail-split-linux-native.test.py

@author kongweiguang
"""

from __future__ import annotations

import ast
import importlib.util
import json
import os
import pathlib
import socket
import struct
import sys
import tempfile
import threading
import types
import zlib

HERE = pathlib.Path(__file__).resolve().parent
SCRIPT = HERE / "right-rail-split-linux-native.py"

failures: list[str] = []
checks = 0


def check(condition: bool, message: str) -> None:
    """Record assertion results; continue after failures and summarize at the end, so all problems are visible at once."""
    global checks
    checks += 1
    if not condition:
        failures.append(message)


def load_script():
    """Load the script as an independent module; being importable on non-Linux platforms is a prerequisite for pure unit tests.

    dataclass resolution requires the module to be registered in sys.modules, so register before executing.
    """
    spec = importlib.util.spec_from_file_location("rr_split_script", SCRIPT)
    if spec is None or spec.loader is None:
        raise RuntimeError("cannot load script module")
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def make_png(
    width: int,
    height: int,
    pixel_fn,
    *,
    color_type: int = 2,
    trns: bytes | None = None,
    palette: bytes | None = None,
) -> bytes:
    """Build an 8-bit non-interlaced PNG; color_type 2=RGB, 3=palette, 6=RGBA.

    trns/palette allow building real PNG bytes with transparency, to verify tRNS semantics instead of
    forged in-memory objects; pixel_fn(x, y) returns the raw byte sequence for that format.
    """
    bpp = {2: 3, 3: 1, 6: 4}[color_type]
    raw = bytearray()
    for y in range(height):
        raw.append(0)  # filter type 0 (None), known data can be restored directly
        for x in range(width):
            raw.extend(pixel_fn(x, y))
    compressed = zlib.compress(bytes(raw))

    def chunk(kind: bytes, payload: bytes) -> bytes:
        return (
            struct.pack(">I", len(payload))
            + kind
            + payload
            + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)
        )

    data = b"\x89PNG\r\n\x1a\n" + chunk(
        b"IHDR", struct.pack(">IIBBBBB", width, height, 8, color_type, 0, 0, 0)
    )
    if palette is not None:
        data += chunk(b"PLTE", palette)
    if trns is not None:
        data += chunk(b"tRNS", trns)
    data += chunk(b"IDAT", compressed) + chunk(b"IEND", b"")
    return data


def test_probe_program_is_real_code(module) -> None:
    """Regression: ast.parse must parse the probe code constant that is actually executed.

    The historical defect was embedded code joining try/except with semicolons, inevitably SyntaxError at runtime, while old
    unit tests mocked _run and never executed that text, so the defect escaped. Here the constant itself is parsed directly,
    not the whole script source.
    """
    try:
        ast.parse(module.SANDBOX_PROBE_PROGRAM)
    except SyntaxError as error:
        check(False, f"SANDBOX_PROBE_PROGRAM must be executable Python: {error}")
    else:
        check(True, "probe program parses")
    # The program must really contain the key loopback self-connect calls, preventing degradation into a weak bind-only probe.
    program = module.SANDBOX_PROBE_PROGRAM
    for required in (
        "socket.socket(",
        ".bind((",
        ".listen(",
        ".connect(",
        ".accept(",
        '"usable"',
    ):
        check(
            required in program,
            f"probe program must actually self-connect on loopback (missing {required!r})",
        )
    # userns determination must be a namespace identity measurement, never falling back to uid_map shape guessing (historical defect:
    # uid_map has 3 fields per line, and old logic checked 4 fields after split, always false, making userns always true).
    check(
        "ns/user" in program and "st_ino" in program,
        "probe must report its /proc/self/ns/user identity, not guess from uid_map",
    )
    check(
        "uid_map" not in program,
        "probe must not use uid_map shape guessing for the userns verdict",
    )
    # The whole script source must also remain parseable, the first prerequisite for --check/--run to start.
    try:
        ast.parse(SCRIPT.read_text(encoding="utf-8"))
    except SyntaxError as error:
        check(False, f"script source must stay parseable: {error}")


def test_probe_parses_probe_output(module) -> None:
    """Probe output parsing: valid marker, corrupt JSON, missing marker and sandboxOk=False must all fail closed.

    A usernsIdentity list [dev, ino] parses into a 2-tuple; missing, malformed or boolean is treated as
    untested (None) with details kept, for the upper layer to compare with the host identity.
    """
    ok_line = "SANDBOX_PROBE "
    ok_line += json.dumps(
        {
            "sandboxOk": True,
            "usernsIdentity": [37, 4026532718],
            "loopback": "usable",
            "loopbackDetail": "",
        },
        sort_keys=True,
    )
    done, identity, usable, detail = module._parse_sandbox_probe_output(ok_line + "\n")
    check(
        done and identity == (37, 4026532718) and usable is True and detail == "",
        f"valid probe output must parse identity and usable: {done} {identity} {usable} {detail!r}",
    )
    done, _, usable, detail = module._parse_sandbox_probe_output(
        "SANDBOX_PROBE {broken json\n"
    )
    check(not done and usable is None and "unparseable" in detail,
          "corrupt probe JSON must fail closed")
    done, _, _, detail = module._parse_sandbox_probe_output("no marker here\n")
    check(not done and "no sandbox probe marker" in detail,
          "missing marker must fail closed")
    fail_line = "SANDBOX_PROBE " + json.dumps(
        {"sandboxOk": True, "usernsIdentity": [1, 2],
         "loopback": "unavailable:101", "loopbackDetail": "Network is unreachable"},
        sort_keys=True,
    )
    done, _, usable, detail = module._parse_sandbox_probe_output(fail_line)
    check(done and usable is False and "unavailable:101" in detail,
          "loopback failure must be reported as not usable, not dropped")
    # Missing/malformed identity must parse as None (untested), never guessed or treated as passing.
    for label, payload in (
        ("missing identity", {"sandboxOk": True, "loopback": "usable"}),
        (
            "malformed identity",
            {"sandboxOk": True, "usernsIdentity": "4026532718", "loopback": "usable"},
        ),
        (
            "wrong arity",
            {"sandboxOk": True, "usernsIdentity": [1, 2, 3], "loopback": "usable"},
        ),
        (
            "bool elements",
            {"sandboxOk": True, "usernsIdentity": [True, 2], "loopback": "usable"},
        ),
    ):
        line = "SANDBOX_PROBE " + json.dumps(payload, sort_keys=True)
        done, identity, usable, detail = module._parse_sandbox_probe_output(line)
        check(
            done and identity is None and "userns identity missing" in detail,
            f"{label} must parse as unmeasured identity with detail, got: {identity} / {detail!r}",
        )


def test_sandbox_probe_no_go_semantics(module) -> None:
    """--check NO-GO semantics: pass only when identities differ; equal/untested/malformed/missing marker all block.

    The host identity is injected by stubbing _read_userns_identity, covering equal identity, different identity, host or probe
    side missing four cases; unavailable loopback still blocks separately. userNamespaceMeasured is True only when
    determined different, and None when untested.
    """
    probe_identity = [37, 4026532718]
    host_identity = (37, 4026532718)
    host_other = (37, 1)

    def payload(identity):
        data = {"sandboxOk": True, "loopback": "usable", "loopbackDetail": ""}
        if identity is not None:
            data["usernsIdentity"] = identity
        return "SANDBOX_PROBE " + json.dumps(data, sort_keys=True)

    class FakeResult:
        def __init__(self, stdout: str) -> None:
            self.returncode = 0
            self.stdout = stdout

    original_run = module._run
    original_identity_reader = module._read_userns_identity
    try:
        # Scenario A: probe identity differs from host -> no block, Measured=True, identity enters the report.
        report = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult(payload(probe_identity))
        module._read_userns_identity = lambda: host_other
        module._sandbox_probe("/usr/bin/bwrap", report)
        check(
            not report.blockers
            and report.sandbox.get("userNamespaceMeasured") is True
            and report.sandbox.get("userNamespaceIdentity", {}).get("probe") == probe_identity,
            f"different identities must pass and record both sides: {report.sandbox.get('userNamespaceMeasured')} / {report.blockers}",
        )
        # Scenario B: equal identity (bwrap did not create a new userns) -> must block with Measured=False.
        report_same = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult(payload(probe_identity))
        module._read_userns_identity = lambda: host_identity
        module._sandbox_probe("/usr/bin/bwrap", report_same)
        check(
            report_same.blockers
            and report_same.sandbox.get("userNamespaceMeasured") is False,
            "identical host/probe identity must block (no new user namespace)",
        )
        check(
            any("did not create a new user namespace" in blocker for blocker in report_same.blockers),
            f"equal identity must name the namespace failure: {report_same.blockers}",
        )
        # Scenario C: host-side identity unreadable -> untested must fail closed, not guess from mapping shape.
        report_nohost = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult(payload(probe_identity))
        module._read_userns_identity = lambda: None
        module._sandbox_probe("/usr/bin/bwrap", report_nohost)
        check(
            report_nohost.blockers
            and report_nohost.sandbox.get("userNamespaceMeasured") is None,
            "unreadable host identity must fail closed as unmeasured (None)",
        )
        # Scenario D: probe identity missing/malformed -> untested must fail closed.
        for label, bad in (
            ("missing", None),
            ("malformed", "4026532718"),
            ("wrong-arity", [1, 2, 3]),
        ):
            report_bad = module.DependencyReport()
            module._run = lambda argv, **kwargs: FakeResult(payload(bad))
            module._read_userns_identity = lambda: host_other
            module._sandbox_probe("/usr/bin/bwrap", report_bad)
            check(
                report_bad.blockers
                and report_bad.sandbox.get("userNamespaceMeasured") is None,
                f"probe identity {label} must fail closed as unmeasured",
            )
        # Unavailable loopback (with differing identities) must still NO-GO separately.
        fail_payload = "SANDBOX_PROBE " + json.dumps(
            {"sandboxOk": True, "usernsIdentity": probe_identity,
             "loopback": "unavailable:101", "loopbackDetail": "Network is unreachable"},
            sort_keys=True,
        )
        report_loop = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult(fail_payload)
        module._read_userns_identity = lambda: host_other
        module._sandbox_probe("/usr/bin/bwrap", report_loop)
        check(
            report_loop.sandbox.get("loopbackUsable") is False,
            "unusable loopback must not be reported as usable",
        )
        check(
            any("loopback" in blocker for blocker in report_loop.blockers),
            "unproven loopback must produce a NO-GO blocker",
        )
        check(
            report_loop.sandbox.get("networkExercised") == "loopback-only self-connect inside the probe namespace",
            "sandbox report must state the probe only exercised loopback self-connect",
        )
        # The probe argv must really pass the embedded program to python3 -c (not a legacy broken concatenation).
        report_argv = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult(payload(probe_identity))
        module._sandbox_probe("/usr/bin/bwrap", report_argv)
        ok_argv = report_argv.sandbox.get("argv", [])
        check(
            ok_argv[-4:] == ["/usr/bin/python3", "-I", "-c", module.SANDBOX_PROBE_PROGRAM],
            "probe argv must execute the SANDBOX_PROBE_PROGRAM constant",
        )
        # Missing marker in output (e.g. probe crash) must also fail closed.
        report_broken = module.DependencyReport()
        module._run = lambda argv, **kwargs: FakeResult("Traceback (most recent call last)")
        module._sandbox_probe("/usr/bin/bwrap", report_broken)
        check(
            report_broken.sandbox.get("probeCompleted") is False
            and report_broken.blockers,
            "probe crash output must fail closed with a blocker",
        )
    finally:
        module._run = original_run
        module._read_userns_identity = original_identity_reader


def test_loopback_self_connect_real_socket(module) -> None:
    """Actually run the probe's connection semantics on the local loopback (no bwrap dependency, no external network).

    The probe program itself depends on in-sandbox assertions (/home invisible etc.) and cannot run directly on the host;
    so an equivalent socket sequence verifies that bind+listen+connect+accept+echo must all succeed
    before usable is judged, and that accept has a timeout.
    """
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    client = None
    accepted = None
    usable = False
    try:
        listener.bind(("127.0.0.1", 0))
        listener.settimeout(5.0)
        listener.listen(1)
        client = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        client.settimeout(5.0)
        client.connect(listener.getsockname())
        client.sendall(b"kerminal-loopback-probe")
        accepted, _ = listener.accept()
        accepted.settimeout(5.0)
        usable = accepted.recv(64) == b"kerminal-loopback-probe"
    except OSError as error:
        check(False, f"loopback self-connect must work on this host: {error}")
    finally:
        for resource in (accepted, client):
            if resource is not None:
                try:
                    resource.close()
                except OSError:
                    pass
        try:
            listener.close()
        except OSError:
            pass
    check(usable, "loopback echo must round-trip through bind/listen/connect/accept")


def test_pixel_gates(module) -> None:
    """Positive and negative pixel gate cases: all-black, solid, uniform, transparent and real content frames."""
    size = (64, 48)
    solid_black = make_png(*size, lambda x, y: (0, 0, 0))
    solid_gray = make_png(*size, lambda x, y: (128, 128, 128))
    # Horizontal gradient: many distinct RGB but small luminance span, verifying the luminance gate works independently of color.
    gradient = make_png(*size, lambda x, y: (100 + x % 5, 100, 100))
    content = make_png(
        *size, lambda x, y: (x * 4 % 256, y * 5 % 256, (x + y) * 3 % 256)
    )
    for label, data in (
        ("solid-black", solid_black),
        ("solid-gray", solid_gray),
        ("flat-gradient", gradient),
    ):
        try:
            width, height, pixels = module._decode_png_pixels(data)
            stats = module._pixel_stats(pixels, 0, 0, width, height)
            module._gate_pixel_stats(stats, label)
        except module.AcceptanceError as error:
            check(
                PIXEL_MIN in str(error) or "blank" in str(error) or "flat" in str(error),
                f"{label} should be rejected by the anti-blank gate, got: {error}",
            )
        else:
            check(False, f"{label} frame must fail the anti-blank gate")
    try:
        width, height, pixels = module._decode_png_pixels(content)
        stats = module._pixel_stats(pixels, 0, 0, width, height)
        module._gate_pixel_stats(stats, "content")
    except module.AcceptanceError as error:
        check(False, f"content-rich frame must pass the gate, got: {error}")
    else:
        check(
            stats.distinct_rgb >= module.PIXEL_MIN_DISTINCT_RGB,
            "content frame stats should reflect many distinct RGB values",
        )


PIXEL_MIN = "distinct RGB"


def test_transparent_rgba_frame_rejected(module) -> None:
    """Transparent frame gate: RGBA frames with large alpha=0 areas must be rejected (scrot may produce RGBA)."""
    width, height = 32, 32
    data = make_png(
        width,
        height,
        lambda x, y: (10, 20, 30, 0 if y < height // 2 else 255),
        color_type=6,
    )
    _, _, pixels = module._decode_png_pixels(data)
    stats = module._pixel_stats(pixels, 0, 0, width, height)
    try:
        module._gate_pixel_stats(stats, "mostly-transparent")
    except module.AcceptanceError as error:
        check("transparent" in str(error), f"expected transparency rejection, got: {error}")
    else:
        check(False, "mostly transparent frame must fail the gate")


def test_semitransparent_frame_rejected(module) -> None:
    """Semi-transparent frame gate: pixels with alpha=1..254 do not count as opaque; nearly invisible content layers must be rejected."""
    width, height = 32, 32
    # Whole frame alpha=3 with varied RGB: if residual color counted as color/luminance evidence, the gate would be bypassed.
    data = make_png(
        width,
        height,
        lambda x, y: (x * 7 % 256, y * 11 % 256, (x + y) * 5 % 256, 3),
        color_type=6,
    )
    _, _, pixels = module._decode_png_pixels(data)
    stats = module._pixel_stats(pixels, 0, 0, width, height)
    check(stats.opaque_samples == 0, "alpha=3 pixels must not count as opaque")
    check(
        stats.distinct_rgb == 0 and stats.luma_range == 0,
        "semitransparent residuals must not be folded into color/luma evidence",
    )
    try:
        module._gate_pixel_stats(stats, "semitransparent")
    except module.AcceptanceError as error:
        check("transparent" in str(error), f"expected transparency rejection, got: {error}")
    else:
        check(False, "fully semi-transparent frame must fail the gate")


def test_palette_trns_transparency(module) -> None:
    """Palette tRNS: a fully transparent palette frame must not bypass the gate as opaque; opaque palettes count normally."""
    width, height = 32, 32
    # 8 distinct palette entries (RGB diversity enough to pass the color gate), but tRNS all 0:
    # if decoding treated transparent entries as opaque, this frame would forge enough color/luminance span.
    palette = bytes(bytearray(
        channel
        for index in range(8)
        for channel in (index * 30 % 256, index * 17 % 256, index * 53 % 256)
    ))
    transparent = make_png(
        width,
        height,
        lambda x, y: bytes([(y * width + x) % 8]),
        color_type=3,
        palette=palette,
        trns=b"\x00" * 8,
    )
    _, _, pixels = module._decode_png_pixels(transparent)
    stats = module._pixel_stats(pixels, 0, 0, width, height)
    check(stats.opaque_samples == 0, "palette entries with tRNS alpha=0 must stay transparent")
    try:
        module._gate_pixel_stats(stats, "palette-transparent")
    except module.AcceptanceError as error:
        check("transparent" in str(error), f"expected transparency rejection, got: {error}")
    else:
        check(False, "fully transparent palette frame must fail the gate")
    # Control: the same palette opaque (no tRNS) should pass the transparency gate and keep all colors.
    # The index varies with (x+y) so all 8 entries appear in the frame.
    opaque = make_png(
        width,
        height,
        lambda x, y: bytes([(x + y) % 8]),
        color_type=3,
        palette=palette,
    )
    _, _, pixels = module._decode_png_pixels(opaque)
    stats = module._pixel_stats(pixels, 0, 0, width, height)
    check(stats.opaque_samples == width * height, "palette without tRNS must be opaque")
    check(stats.distinct_rgb == 8, "all palette colors must be counted")


def test_truecolor_trns_rejected(module) -> None:
    """Truecolor tRNS is color-key transparency, not per-pixel alpha; it cannot be approximated safely and must be rejected explicitly."""
    width, height = 16, 16
    data = make_png(width, height, lambda x, y: (1, 2, 3), trns=b"\x00\x01\x02")
    try:
        module._decode_png_pixels(data)
    except module.AcceptanceError as error:
        check("tRNS" in str(error), f"truecolor tRNS must be rejected explicitly: {error}")
    else:
        check(False, "truecolor tRNS frame must fail closed")


def test_malformed_png_fail_closed(module) -> None:
    """Malformed PNGs must fail closed: truncated scanlines, forged chunk lengths, over-budget decompression must not falsely succeed."""
    good = make_png(8, 8, lambda x, y: (1, 2, 3))
    # Truncate in the middle of IDAT data: the chunk-declared length exceeds remaining bytes, decoding must error.
    idat_index = good.find(b"IDAT")
    truncated = good[: idat_index + 4 + 4]  # keep only the first 4 bytes of actual IDAT data
    try:
        module._decode_png_pixels(truncated)
    except module.AcceptanceError:
        check(True, "truncated PNG must fail closed")
    except Exception as error:
        check(False, f"truncated PNG must raise AcceptanceError, got {type(error).__name__}")
    else:
        check(False, "truncated PNG must not decode")
    # Forged oversized chunk length: must not slice or inflate memory by the forged length.
    forged = bytearray(make_png(8, 8, lambda x, y: (1, 2, 3)))
    forged[8:12] = struct.pack(">I", 0xFFFFFFF0)
    try:
        module._decode_png_pixels(bytes(forged))
    except module.AcceptanceError as error:
        check("exceeds" in str(error) or "truncated" in str(error),
              f"forged chunk length must be rejected: {error}")
    else:
        check(False, "forged chunk length must not decode")
    # A bomb claiming huge data: high-compression IDAT exceeding the decompression budget must be rejected.
    bomb_payload = zlib.compress(b"\x00" * (module.PNG_MAX_RAW_BYTES + 4096))
    bomb = bytearray(make_png(module.PNG_MAX_DIMENSION, 4, lambda x, y: (1, 2, 3)))
    idat_index = bomb.find(b"IDAT")
    original_length = struct.unpack(">I", bomb[idat_index - 4 : idat_index])[0]
    bomb[idat_index - 4 : idat_index] = struct.pack(">I", len(bomb_payload))
    bomb[idat_index + 4 : idat_index + 4 + original_length] = bomb_payload
    try:
        module._decode_png_pixels(bytes(bomb))
    except module.AcceptanceError as error:
        check("exceeds" in str(error), f"decompression bomb must be rejected: {error}")
    except Exception as error:
        check(False, f"bomb must raise AcceptanceError, got {type(error).__name__}")
    else:
        check(False, "decompression bomb must not decode")


def test_region_fraction(module) -> None:
    """The assumed right-rail region fraction must fall inside the window, and region stats split by geometry."""
    width, height = 160, 100
    pixels = [
        [(x, y, 60, 255) for x in range(width)] for y in range(height)
    ]
    fx0, fy0, fx1, fy1 = module.RIGHT_RAIL_REGION_FRACTION
    stats = module._pixel_stats(
        pixels, int(width * fx0), int(height * fy0), int(width * fx1), int(height * fy1)
    )
    check(
        0.0 <= fx0 < fx1 <= 1.0 and 0.0 <= fy0 < fy1 <= 1.0,
        "right rail region fraction must be a valid sub-rectangle",
    )
    check(
        stats.total_samples == int(width * (fx1 - fx0)) * int(height * (fy1 - fy0)),
        "region stats should cover exactly the fractional area",
    )


def test_verify_history_pure(module) -> None:
    """Identity check pure function: same tab with different pane/session passes; missing or equal must fail."""
    base = {
        "command": "a",
        "source": "user",
        "target": "local",
        "pane_id": "p1",
        "session_id": "s1",
        "tab_id": "t1",
        "rowid": "10",
    }
    other = dict(base, command="b", pane_id="p2", session_id="s2", rowid="11")
    result = module._verify_history(base, other)
    check(all(result.values()), f"valid pair must pass all checks: {result}")
    same_pane = dict(other, pane_id="p1")
    check(
        not module._verify_history(base, same_pane)["distinctPane"],
        "equal pane_id must fail distinctPane",
    )
    same_tab = dict(other, tab_id="t2")
    check(
        not module._verify_history(base, same_tab)["sameTab"],
        "different tab_id must fail sameTab",
    )
    check(
        not module._verify_history(base, dict(other, rowid="5"))["aBeforeB"],
        "B before A must fail aBeforeB",
    )


def test_sandbox_identity_parsing(module) -> None:
    """--inner identity parsing: pid-1 bwrap + run id passes; single-level NSpid is no longer an error.

    When procfs is mounted by the innermost PID namespace NSpid shows only a single level (measured on Linux 5.15 +
    bwrap 0.6.1), so the legitimate sandbox shape NSpid: 2 must pass rather than be rejected.
    """
    pid1_comm = "bwrap\n"
    pid1_cmdline = (
        "bwrap\0--unshare-all\0--die-with-parent\0--cap-drop\0ALL\0"
        "--setenv\0KERMINAL_LINUX_ACCEPTANCE_RUN_ID\0cafe1234\0"
        "/usr/bin/python3\0-I\0/kerminal-run/controller.py\0--inner\0"
    )
    status_single = "NSpid:\t2\nCapEff:\t0000000000000000\n"
    identity = module._parse_sandbox_identity(pid1_comm, pid1_cmdline, status_single, "cafe1234")
    check(
        identity.get("unshareAllProven") is True and identity.get("capEffZero") is True,
        f"legal sandbox identity must pass: {identity}",
    )
    check(
        identity.get("runIdMatchedOnPid1Cmdline") is True,
        "run id on pid-1 cmdline must be recorded as proven",
    )
    # Host shape: pid 1 is not bwrap and must fail closed.
    for label, args in (
        ("host pid-1", ("systemd\n", pid1_cmdline, status_single, "cafe1234")),
        ("missing unshare", ("bwrap\n", "bwrap\0--die-with-parent\0--setenv\0KERMINAL_LINUX_ACCEPTANCE_RUN_ID\0cafe1234\0", status_single, "cafe1234")),
        ("run id mismatch", (pid1_comm, pid1_cmdline, status_single, "deadbeef")),
        ("empty run id", (pid1_comm, pid1_cmdline, status_single, "")),
        ("cap missing", (pid1_comm, pid1_cmdline, "NSpid:\t2\n", "cafe1234")),
        ("cap nonzero", (pid1_comm, pid1_cmdline, "NSpid:\t2\nCapEff:\t00000000000001ff\n", "cafe1234")),
        ("cap unparseable", (pid1_comm, pid1_cmdline, "NSpid:\t2\nCapEff:\tnot-hex\n", "cafe1234")),
    ):
        try:
            module._parse_sandbox_identity(*args)
        except module.PreflightError:
            check(True, f"{label} must fail closed")
        else:
            check(False, f"{label} identity must be rejected")


def test_screenshot_remap_pure(module) -> None:
    """Host screenshot path mapping: rewrite the sandbox prefix, mark existence, keep abnormal entries, block escapes."""
    with tempfile.TemporaryDirectory(prefix="rr-test-remap-") as temp:
        host_root = pathlib.Path(temp)
        (host_root / "evidence").mkdir()
        (host_root / "evidence" / "01.png").write_bytes(b"png")
        entries = [
            {"file": "/kerminal-run/evidence/01.png", "sha256": "a"},
            {"file": "/kerminal-run/evidence/missing.png", "sha256": "b"},
            {"file": "unexpected", "sha256": "c"},
            {"sha256": "d"},
            "not-a-dict",
            {"file": "/kerminal-run/../../etc/passwd", "sha256": "e"},
        ]
        remapped = module._remap_screenshot_paths(entries, host_root)
        check(len(remapped) == 6, "all entries must survive remapping")
        check(
            remapped[0]["fileHost"] == str(host_root.resolve() / "evidence" / "01.png")
            and remapped[0]["fileHostExists"] is True
            and remapped[0]["remapStatus"] == "ok",
            "existing host evidence must map with remapStatus ok",
        )
        check(
            remapped[1]["fileHostExists"] is False
            and remapped[1]["remapStatus"] == "host-file-missing",
            "missing host evidence must be flagged, not silently dropped",
        )
        check(
            remapped[2]["remapStatus"] == "unmapped" and "fileHost" not in remapped[2],
            "non-sandbox paths must not be rewritten",
        )
        check(
            remapped[3]["remapStatus"] == "malformed-entry",
            "entry without file must be marked malformed",
        )
        check(
            remapped[4]["remapStatus"] == "malformed-entry"
            and remapped[4]["originalEntry"] == "not-a-dict",
            "non-dict entry must survive as malformed, not be dropped",
        )
        check(
            remapped[5]["remapStatus"] == "error"
            and "fileHost" not in remapped[5],
            "escaping path must be an error without an openable host path",
        )
        # Non-list input must also error explicitly instead of returning an empty list pretending success.
        non_list = module._remap_screenshot_paths({"nope": True}, host_root)
        check(
            len(non_list) == 1 and non_list[0]["remapStatus"] == "error",
            "non-list screenshots value must be reported as an error",
        )


def test_no_auto_delete_path(module) -> None:
    """Evidence retention: the script must contain no run root deletion entry; --remove-run-root must be gone."""
    source = SCRIPT.read_text(encoding="utf-8")
    check(
        "remove-run-root" not in source,
        "--remove-run-root must not exist; evidence is never auto-deleted",
    )
    check(
        "rmtree" not in source,
        "no rmtree call may remain in the script",
    )
    tree = ast.parse(source)
    functions = {node.name for node in ast.walk(tree) if isinstance(node, ast.FunctionDef)}
    check(
        "_cleanup_run_root" not in functions,
        "run-root deletion function must be removed",
    )


def test_plan_contract(module) -> None:
    """Plan contract: no side effects, honestly declare --check's sandbox probe side effects and evidence retention."""
    plan = module._plan()
    check(plan["executionRequiresApproval"] is True, "plan must require approval")
    cleanup_text = json.dumps(plan["cleanup"], ensure_ascii=False)
    check(
        "always retained" in cleanup_text,
        "plan must state the run root is always retained",
    )
    check(
        "creates the run root" in plan["isolation"]["limitations"][1],
        "plan must not claim the host launcher deletes the run root",
    )
    claims_text = json.dumps(plan["claims"], ensure_ascii=False)
    check(
        "humanReviewRequired" in claims_text and plan["claims"]["humanReviewRequired"] is True,
        "plan must keep humanReviewRequired",
    )
    gate_text = json.dumps(plan.get("screenshotGate", {}), ensure_ascii=False)
    check(
        "anti-blank" in gate_text and "does not prove right-rail presence" in gate_text,
        "plan must describe the pixel gate scope honestly",
    )
    network_text = plan["isolation"]["networkNamespace"]
    check(
        "NO-GO" in network_text and "bind-only" in network_text,
        "plan must state the loopback self-connect NO-GO rule and reject bind-only",
    )
    pid_text = plan["isolation"]["pidNamespace"]
    check(
        "not measured" in pid_text and "pid-1" in pid_text,
        "plan must be honest about PID-namespace cleanup and the --inner pid-1 proof",
    )


def test_screenshot_call_sites_bind_arguments_correctly(module) -> None:
    """Regression: run_inner's six screenshot calls must not swap SANDBOX_ROOT and the file name in pairs.

    Historical defect: _screenshot had a fourth sandbox_root parameter, and run_inner called
    _screenshot(display, paths, SANDBOX_ROOT, "01-....png"), swapping name and root.
    pathlib resets entirely on an absolute path component, so paths.evidence / /kerminal-run actually points to
    /kerminal-run, placing screenshot evidence in the wrong location. Here actual call arguments are bound by AST (not
    only testing _screenshot itself), requiring the third argument to be a file name literal and the parameter list to exclude
    sandbox_root -- pre-fix code fails both assertions.
    """
    source = SCRIPT.read_text(encoding="utf-8")
    tree = ast.parse(source)
    func = next(
        node for node in ast.walk(tree)
        if isinstance(node, ast.FunctionDef) and node.name == "_screenshot"
    )
    params = [arg.arg for arg in func.args.posonlyargs + func.args.args]
    check(
        params == ["display", "paths", "name"],
        f"_screenshot signature must be (display, paths, name), got: {params}",
    )
    run_inner = next(
        node for node in ast.walk(tree)
        if isinstance(node, ast.FunctionDef) and node.name == "run_inner"
    )
    calls = [
        node for node in ast.walk(run_inner)
        if isinstance(node, ast.Call)
        and isinstance(node.func, ast.Name)
        and node.func.id == "_screenshot"
    ]
    check(len(calls) == 6, f"run_inner must contain six _screenshot calls, got {len(calls)}")
    expected_names = {
        "01-window-ready.png",
        "02-before-logs.png",
        "03-after-logs.png",
        "10-pane-a.png",
        "20-pane-b.png",
        "30-pane-a-return.png",
    }
    seen_names = set()
    for index, call in enumerate(calls):
        check(
            len(call.args) == 3,
            f"screenshot call #{index} must pass exactly 3 args, got {len(call.args)}",
        )
        if len(call.args) != 3:
            continue
        second = call.args[2]
        check(
            isinstance(second, ast.Constant) and isinstance(second.value, str),
            f"screenshot call #{index} must pass a filename literal as arg 3, got: {ast.dump(second)}",
        )
        if isinstance(second, ast.Constant) and isinstance(second.value, str):
            seen_names.add(second.value)
    check(
        seen_names == expected_names,
        f"screenshot filenames must cover all six evidence names, got: {sorted(seen_names)}",
    )
    check(
        "SANDBOX_ROOT" not in source.split("def _screenshot")[1].split("def ")[0]
        if "def _screenshot" in source else False,
        "_screenshot body must not reference SANDBOX_ROOT",
    )
    # Behavioral fallback: on the real call path, the path must land in the evidence directory instead of being reset to the
    # sandbox root by an absolute path. A fake PNG triggers the PNG gate failure, but the scrot target was recorded before failing.
    with tempfile.TemporaryDirectory(prefix="rr-test-shot-") as temp:
        root = pathlib.Path(temp)
        evidence = root / "evidence"
        evidence.mkdir()
        paths = module.RunPaths(
            root=root,
            home=root / "home",
            config=root / "config",
            evidence=evidence,
            app=root / "app",
            shell=root / "bin" / "bash",
            xauthority=root / "xauthority",
            controller=root / "controller.py",
            xvfb_log=root / "xvfb.log",
            app_log=root / "app.log",
            sandbox_log=root / "sandbox.log",
            inner_report_file=root / "evidence" / "inner-report.json",
            report_file=root / "evidence" / "report.json",
        )
        scrot_calls: list[list[str]] = []

        def fake_scrot(argv, **kwargs):
            scrot_calls.append(argv)
            target = pathlib.Path(argv[argv.index("-o") + 1])
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(b"not a png")
            return types.SimpleNamespace(returncode=0)

        original_run = module._run
        try:
            module._run = fake_scrot
            try:
                module._screenshot(":99", paths, "01-window-ready.png")
            except module.AcceptanceError as error:
                check(
                    "not a valid PNG" in str(error),
                    f"fake scrot output must fail the PNG gate, got: {error}",
                )
            except Exception as error:
                check(False, f"_screenshot must fail typed, got {type(error).__name__}: {error}")
            else:
                check(False, "fake PNG must not pass the gate")
            check(
                len(scrot_calls) == 1
                and pathlib.Path(scrot_calls[0][scrot_calls[0].index("-o") + 1]).parent == evidence,
                f"scrot target must live under the evidence directory, argv: {scrot_calls}",
            )
        finally:
            module._run = original_run


def test_short_ihdr_chunk_fails_typed(module) -> None:
    """Regression: an IHDR shorter than 13 bytes must raise AcceptanceError, not a bare IndexError."""
    good = make_png(8, 8, lambda x, y: (1, 2, 3))
    # A normal IHDR chunk length is 13; setting the length field to 8 leaves only width+height,
    # so the decoder would have gone out of bounds at chunk[9]/chunk[12], now it must be caught by the length check.
    # The total file length stays valid (>= 57 bytes), ensuring the IHDR branch is hit rather than the entry length gate.
    forged = bytearray(good)
    forged[8:12] = struct.pack(">I", 8)
    try:
        module._decode_png_pixels(bytes(forged))
    except module.AcceptanceError as error:
        check("IHDR" in str(error), f"short IHDR must be rejected explicitly: {error}")
    except Exception as error:
        check(
            False,
            f"short IHDR must raise AcceptanceError, got {type(error).__name__}: {error}",
        )
    else:
        check(False, "short IHDR chunk must not decode")


def test_run_inner_fails_closed_without_run_root(module) -> None:
    """Regression: when SANDBOX_ROOT is absent run_inner must exit cleanly with 1, without a bare traceback.

    _prepare_existing_paths runs before the main try, and its failure was previously an uncaught CleanupError;
    after the fix the controller prints the reason and ends with exit code 1, and the host fails closed on sandbox exited with no report.
    The sandbox root points at a deliberately uncreated subdirectory under this test's private TemporaryDirectory: the directory is
    created exclusively by the test, not referencing a global fixed path, avoiding reading another's content or even writing a report
    if someone happens to have created a same-named usable directory.
    """
    original_root = module.SANDBOX_ROOT
    original_env = os.environ.get(module.RUN_ID_ENV)
    try:
        with tempfile.TemporaryDirectory(prefix="rr-inner-gone-") as temp:
            module.SANDBOX_ROOT = str(pathlib.Path(temp) / "missing-run-root")
            check(
                not pathlib.Path(module.SANDBOX_ROOT).exists(),
                "the simulated sandbox root must not exist inside the private temp dir",
            )
            os.environ[module.RUN_ID_ENV] = "test-run-id"
            code = module.run_inner()
    finally:
        # Environment and module state must be restored even on exception paths, otherwise later cases are polluted.
        module.SANDBOX_ROOT = original_root
        if original_env is None:
            os.environ.pop(module.RUN_ID_ENV, None)
        else:
            os.environ[module.RUN_ID_ENV] = original_env
    check(code == 1, f"missing run root must exit 1, got: {code}")


def test_run_inner_exit_code_matches_cleanup_report(module) -> None:
    """Regression: when the body succeeds but cleanup fails, the exit code must be downgraded to 1 matching the failure report.

    Historical defect: cleanup failure in finally set report.status to failed but kept
    status=0, so the inner layer returned 0 while carrying a failure report, self-contradictory evidence (the host failed closed on the report,
    but the inner exit code was unfaithful). Isolated injection drives the real run_inner control flow: sandbox identity and
    /proc reads stubbed, Xvfb/app/X11 stubbed to the success path, X11 close injected with an exception to simulate cleanup
    failure, verifying return 1, report status=failed, stage=cleanup; control verifies the success path
    returns 0 with no cleanup error, and that an earlier body failure's report is preserved and not overwritten by cleanup.
    """
    with tempfile.TemporaryDirectory(prefix="rr-inner-cleanup-") as temp:
        root = pathlib.Path(temp)
        (root / "evidence").mkdir()
        paths = module.RunPaths(
            root=root,
            home=root / "home",
            config=root / "config",
            evidence=root / "evidence",
            app=root / "app",
            shell=root / "bin" / "bash",
            xauthority=root / "xauthority",
            controller=root / "controller.py",
            xvfb_log=root / "xvfb.log",
            app_log=root / "app.log",
            sandbox_log=root / "sandbox.log",
            inner_report_file=root / "evidence" / "inner-report.json",
            report_file=root / "evidence" / "report.json",
        )

        class FakeXvfb:
            """Minimal Xvfb stand-in: start returns a fixed display, stop can inject a cleanup exception."""

            def __init__(self, stop_error: Exception | None = None) -> None:
                self.screen = 0
                self.stop_error = stop_error

            def start(self) -> str:
                return ":99"

            def stop(self) -> dict[str, object]:
                if self.stop_error is not None:
                    raise self.stop_error
                return {"pid": 1}

        class FakeSession:
            """Minimal X11 session stand-in; close can inject an exception to simulate cleanup failure."""

            def __init__(self, close_error: Exception | None = None) -> None:
                self.close_error = close_error

            def find_window(self, timeout: float = 60.0) -> None:
                return None

            def prepare_window(self) -> object:
                return types.SimpleNamespace(
                    window_id=1, title="kerminal", width=1, height=1, x=0, y=0
                )

            def focus_window(self) -> None:
                return None

            def click_fraction(self, x_fraction: float, y_fraction: float) -> None:
                return None

            def chord(self, modifiers, key_name: str) -> None:
                return None

            def type_text(self, text: str) -> None:
                return None

            def press_enter(self) -> None:
                return None

            def close(self) -> None:
                if self.close_error is not None:
                    raise self.close_error

        def run_with(
            capture_report, session_factory, xvfb_factory
        ) -> tuple[int, dict[str, object]]:
            """After stubbing, run the real run_inner and read back the final report via capture_report.

            The stubbed scope covers only module-level names referenced by run_inner: Xvfb/X11 stand-ins, sandbox identity
            and /proc probing, screenshot and marker waiting, app launch (subprocess.Popen)
            and all settle waits (time.sleep), avoiding real processes while letting the body traverse the success path in
            milliseconds. The app_process stand-in provides wait/poll/returncode/kill
            semantics so quit and finally cleanup branches run the real code.
            """
            class FakeAppProcess:
                """Minimal app process stand-in: simulates a running process for wait and cleanup branches.

                poll returns None (still running) before wait to pass the startup check; wait returns
                0 and records returncode, so finally cleanup skips the signal path as already exited gracefully;
                kill swallows the call, avoiding real process semantics.
                """

                pid = 4242
                returncode = None

                def poll(self):
                    return self.returncode

                def wait(self, timeout=None):
                    self.returncode = 0
                    return 0

                def kill(self):
                    return None

            originals = {
                name: getattr(module, name)
                for name in (
                    "PrivateXvfb",
                    "X11Session",
                    "_load_xlibs",
                    "_verify_sandbox_identity",
                    "_sandbox_environment",
                    "_prepare_existing_paths",
                    "_app_environment",
                    "_screenshot",
                    "_wait_marker",
                    "_read_db_rows",
                    "_write_report",
                    "subprocess",
                    "time",
                    "os",
                )
            }

            class StubSubprocess:
                """subprocess stand-in: passes exception types through, only replacing Popen; setxkbmap
                probe's CompletedProcess is returned as fake success by stub_run."""

                DEVNULL = -3
                TimeoutExpired = originals["subprocess"].TimeoutExpired
                CompletedProcess = originals["subprocess"].CompletedProcess
                PIPE = -1
                STDOUT = -2

                @staticmethod
                def Popen(argv, **kwargs):
                    return FakeAppProcess()

                @staticmethod
                def run(argv, **kwargs):
                    return originals["subprocess"].CompletedProcess(argv, 0, "")

            class StubTime:
                """time stand-in: sleep short-circuits; monotonic/strftime pass through to the real implementation."""

                @staticmethod
                def sleep(seconds):
                    return None

                @staticmethod
                def monotonic():
                    return originals["time"].monotonic()

                @staticmethod
                def strftime(fmt):
                    return originals["time"].strftime(fmt)

            class StubOs:
                """os stand-in: killpg does not exist on Windows, the stand-in is a no-op that records calls;
                environ passes through to the real implementation, ensuring RUN_ID_ENV reads/writes still use the real environment."""

                killpg_calls: list[object] = []
                environ = os.environ

                @staticmethod
                def killpg(pid, sig):
                    StubOs.killpg_calls.append((pid, sig))
                    return None

            try:
                module._prepare_existing_paths = lambda root: paths
                module.PrivateXvfb = xvfb_factory
                module.X11Session = session_factory
                module._load_xlibs = lambda report: (object(), object())
                module._verify_sandbox_identity = lambda run_id: {"pid": 1}
                module._sandbox_environment = lambda run_id: {}
                module._app_environment = lambda display, p: {}
                # Screenshot hashes differ by file name, asserted via the change around A/B and Alt+7.
                module._screenshot = lambda display, p, name: {"sha256": name}
                # Persisted history readback: hit by the passed marker, schema version fixed at 3.
                # Marker content decides identity fields, making A/B produce different pane/session with A before B,
                # passing all identity assertions in _verify_history.
                def stub_history_row(command: str) -> dict[str, str]:
                    ordinal = 1 if "rr_split_a_" in command else 2
                    return {
                        "command": command,
                        "id": command,
                        "rowid": str(ordinal),
                        "pane_id": f"pane-{ordinal}",
                        "session_id": f"session-{ordinal}",
                        "tab_id": "tab-1",
                        "source": "user",
                        "target": "local",
                    }

                module._wait_marker = lambda database, marker, timeout: stub_history_row(
                    marker
                )

                def fake_read_db_rows(database, commands):
                    return 3, [stub_history_row(command) for command in commands]

                module._read_db_rows = fake_read_db_rows
                module._write_report = capture_report
                module.subprocess = StubSubprocess
                module.time = StubTime
                module.os = StubOs
                os.environ[module.RUN_ID_ENV] = "cleanup-test-run"
                code = module.run_inner()
                return code, capture_report.last_report
            finally:
                for name, value in originals.items():
                    setattr(module, name, value)
                os.environ.pop(module.RUN_ID_ENV, None)

        class ReportCapture:
            """Record the carrier of run_inner's last report write, for assertions to read the final state."""

            def __init__(self) -> None:
                self.last_report: dict[str, object] = {}

            def __call__(self, path, report) -> object:
                self.last_report = report
                return path

        # Scenario 1: body succeeds + X11 close throws -> exit code 1, report failed, stage=cleanup.
        capture1 = ReportCapture()
        code, report = run_with(
            capture1,
            lambda x11, xtst, display: FakeSession(
                close_error=OSError("x11 close failed")
            ),
            lambda p: FakeXvfb(),
        )
        check(
            code == 1,
            f"cleanup failure after successful body must exit 1, got: {code}",
        )
        check(
            report.get("status") == "failed"
            and report.get("failure", {}).get("stage") == "cleanup",
            f"cleanup failure must produce failed report with cleanup stage, got: {report.get('status')} / {report.get('failure')}",
        )
        # Scenario 2: body succeeds + all cleanup succeeds -> exit code 0, report reaches mechanical-pass.
        capture2 = ReportCapture()
        code_ok, report_ok = run_with(
            capture2,
            lambda x11, xtst, display: FakeSession(),
            lambda p: FakeXvfb(),
        )
        check(
            code_ok == 0,
            f"fully successful body with clean cleanup must exit 0, got: {code_ok}",
        )
        check(
            report_ok.get("status") == "mechanical-pass-human-visual-review-required"
            and "cleanupErrors" not in report_ok,
            f"success path must reach mechanical-pass without cleanup errors, got: {report_ok.get('status')} / {report_ok.get('cleanupErrors')}",
        )
        # Scenario 3: body fails + cleanup also fails -> the report must keep the body stage error, not be overwritten.
        class FailingSession(FakeSession):
            """prepare_window throwing simulates body failure; close failing also simulates cleanup stacking."""

            def prepare_window(self) -> object:
                raise module.AcceptanceError("body stage failure")

        capture3 = ReportCapture()
        code_fail, report_fail = run_with(
            capture3,
            lambda x11, xtst, display: FailingSession(
                close_error=OSError("x11 close failed")
            ),
            lambda p: FakeXvfb(stop_error=OSError("xvfb stop failed")),
        )
        check(
            code_fail == 1,
            f"body failure must exit 1 regardless of cleanup, got: {code_fail}",
        )
        check(
            report_fail.get("failure", {}).get("stage") == "find-window",
            f"body failure stage must be preserved, got: {report_fail.get('failure', {}).get('stage')}",
        )
        check(
            report_fail.get("cleanupErrors"),
            f"cleanup errors must still be recorded alongside body failure: {report_fail.get('cleanupErrors')}",
        )
        # Scenario 4: body succeeds but the evidence report cannot be written (OSError) -> exit code must downgrade to 1.
        # The inner report is only written to disk, not printed, so write failure means all evidence missing and exit code 0 would fake success.
        # When sink throws, run_inner has no report to read, so assertions only check the exit code.
        def failing_report_sink(path, report) -> object:
            raise OSError("disk full")

        code_no_report, _ = run_with(
            failing_report_sink,
            lambda x11, xtst, display: FakeSession(),
            lambda p: FakeXvfb(),
        )
        check(
            code_no_report == 1,
            f"successful body with unwritable evidence report must exit 1, got: {code_no_report}",
        )
        # Scenario 5: body fails + report also unwritable -> exit code stays 1, not masked by success.
        code_fail_no_report, _ = run_with(
            FailingReportSink(),
            lambda x11, xtst, display: FailingSession(),
            lambda p: FakeXvfb(),
        )
        check(
            code_fail_no_report == 1,
            f"body failure with unwritable report must stay exit 1, got: {code_fail_no_report}",
        )


def test_launch_native_report_write_failure_degrades_exit(module) -> None:
    """Regression: when the host report cannot be written launch_native must downgrade the exit code and report honestly.

    Unlike the inner layer, the host report is also main's primary stdout output (callers can still read the content),
    but missing on-disk evidence must show in the exit code: when the sandbox judged success (status==0), a report
    write OSError must change the exit code to 1; if already failed, keep 1. Stubbed to the minimal dependency set, not
    starting the sandbox or touching resources outside the filesystem.
    """
    with tempfile.TemporaryDirectory(prefix="rr-launch-report-") as temp:
        root = pathlib.Path(temp)
        paths = module.RunPaths(
            root=root,
            home=root / "home",
            config=root / "config",
            evidence=root / "evidence",
            app=root / "app",
            shell=root / "bin" / "bash",
            xauthority=root / "xauthority",
            controller=root / "controller.py",
            xvfb_log=root / "xvfb.log",
            app_log=root / "app.log",
            sandbox_log=root / "sandbox.log",
            inner_report_file=root / "evidence" / "inner-report.json",
            report_file=root / "evidence" / "host-report.json",
        )

        class FakeSandboxProcess:
            """Sandbox process stand-in: ends immediately with the given exit code, for wait and cleanup branches."""

            pid = 777
            returncode = 0

            def poll(self):
                return self.returncode

            def wait(self, timeout=None):
                return self.returncode

            def kill(self):
                return None

        class FailingReportSink:
            """_write_report stand-in: throws OSError to simulate write failure."""

            def __call__(self, path, report) -> object:
                raise OSError("disk full")

        # inner report file missing -> host takes the sandbox-has-no-failure-report branch, status is already 1;
        # adding a report write failure verifies it stays 1 instead of being rewritten to 0.
        originals = {
            name: getattr(module, name)
            for name in (
                "check_dependencies",
                "_prepare_run_root",
                "_stage_app",
                "_stage_controller",
                "_sandbox_prefix",
                "_sandbox_environment",
                "_write_report",
                "subprocess",
                "time",
                "secrets",
            )
        }

        class StubSubprocess:
            """subprocess stand-in: Popen returns a sandbox process stand-in that exits immediately."""

            DEVNULL = -3
            TimeoutExpired = originals["subprocess"].TimeoutExpired
            CompletedProcess = originals["subprocess"].CompletedProcess

            @staticmethod
            def Popen(argv, **kwargs):
                process = FakeSandboxProcess()
                process.returncode = 0
                return process

        class StubTime:
            """time stand-in: sleep short-circuits; the wait timeout path is not triggered."""

            @staticmethod
            def sleep(seconds):
                return None

            @staticmethod
            def strftime(fmt):
                return originals["time"].strftime(fmt)

        try:
            module.check_dependencies = lambda need_app=None: (
                lambda: (
                    setattr(deps := module.DependencyReport(), "ready", True),
                    deps.tools.update({"bwrap": "/usr/bin/bwrap"}),
                    deps,
                )[-1]
            )()
            module._prepare_run_root = lambda base: paths
            module._stage_app = lambda source, p: {"sha256": "x"}
            module._stage_controller = lambda p: "y"
            module._sandbox_prefix = lambda bwrap, root: [bwrap]
            module._sandbox_environment = lambda run_id: {}
            module._write_report = FailingReportSink()
            module.subprocess = StubSubprocess
            module.time = StubTime
            module.secrets = types.SimpleNamespace(token_hex=lambda n: "feedface")

            status, report = module.launch_native(
                pathlib.Path("/nonexistent/app"), root
            )
            check(
                status == 1,
                f"missing inner report must already fail closed, got status {status}",
            )
            check(
                report.get("status") == "failed",
                f"missing inner report must produce failed host report, got: {report.get('status')}",
            )

            # Make the inner report exist and succeed, verifying the host downgrades the exit code when a report write fails on an otherwise successful run.
            paths.inner_report_file.parent.mkdir(parents=True, exist_ok=True)
            paths.inner_report_file.write_text(
                json.dumps({"status": "mechanical-pass-human-visual-review-required"}),
                encoding="utf-8",
            )
            status_ok, report_ok = module.launch_native(
                pathlib.Path("/nonexistent/app"), root
            )
            check(
                status_ok == 1,
                f"successful verdict with unwritable host report must exit 1, got: {status_ok}",
            )
            check(
                report_ok.get("status") == "mechanical-pass-human-visual-review-required",
                "host report content must keep the verdict; only the exit code degrades",
            )
        finally:
            for name, value in originals.items():
                setattr(module, name, value)


def main() -> int:
    """Run all pure unit tests; produce no persistent side effects, list all assertion messages on failure."""
    module = load_script()
    test_probe_program_is_real_code(module)
    test_probe_parses_probe_output(module)
    test_sandbox_probe_no_go_semantics(module)
    test_loopback_self_connect_real_socket(module)
    test_pixel_gates(module)
    test_transparent_rgba_frame_rejected(module)
    test_semitransparent_frame_rejected(module)
    test_palette_trns_transparency(module)
    test_truecolor_trns_rejected(module)
    test_malformed_png_fail_closed(module)
    test_region_fraction(module)
    test_verify_history_pure(module)
    test_sandbox_identity_parsing(module)
    test_screenshot_remap_pure(module)
    test_screenshot_call_sites_bind_arguments_correctly(module)
    test_short_ihdr_chunk_fails_typed(module)
    test_run_inner_fails_closed_without_run_root(module)
    test_run_inner_exit_code_matches_cleanup_report(module)
    test_launch_native_report_write_failure_degrades_exit(module)
    test_no_auto_delete_path(module)
    test_plan_contract(module)
    if failures:
        print(f"FAILED {len(failures)}/{checks}:")
        for failure in failures:
            print(f"  - {failure}")
        return 1
    print(f"right-rail-split-linux-native pure tests passed ({checks} checks).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
