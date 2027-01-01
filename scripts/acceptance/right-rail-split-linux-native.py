#!/usr/bin/env python3
"""Linux-native external acceptance for switching the Kerminal right-rail same-Tab split view (minimal viable version).

The whole controller, Xvfb and the app under test run in the same bubblewrap --unshare-all namespace:
/tmp is a private tmpfs and the X socket never lands on the host filesystem; the private PID namespace reclaims all descendants
when the controller exits. The controller sends real mouse/keyboard events via external XTest, types non-sensitive markers in two panes,
then uses read-only command.sqlite to prove the same Tab has different pane/session. Screenshots, besides signature and
size, also pass a per-pixel content gate (rejecting pure black/solid/uniform/transparent frames); the right-rail content itself is not proven
by whole-screen hashes or region crops, only provided as manual review material, and no single item (sqlite, in-process events or screenshot
hash) is claimed as visual pass.

Modes and side effects (stated honestly):
    --plan  Print a pure JSON plan, with no side effects.
    --check Static dependency check, plus one real bubblewrap --unshare-all namespace probe
            (runs /usr/bin/python3 -I inside); starts no GUI, no app, and creates no run root.
            Probe measurements: pid-1 is the bwrap launched by this script, capabilities are cleared, /home and /mnt are invisible,
            /tmp is a private mount, a user namespace is established, and one real 127.0.0.1 loopback
            TCP self-connect runs (bind/listen/connect/accept/echo, each stage timed and each closed item by item).
            bind success does not mean loopback works -- lo defaults to DOWN in a new network namespace, so a full
            self-connect must succeed; any unproven item is NO-GO, without weakening network isolation or pretending it was verified.
    --run   Full implementation, constrained by the same precondition gates; any unprovable gate fails closed.
    --inner Only called by the host launcher; the controller first uses /proc evidence to prove it runs in the bwrap namespace
            launched by this script (pid-1 is bwrap with --unshare-all, cmdline carries this run's unique run id,
            CapEff is zero, /tmp is private, /home and /mnt are invisible); if unprovable, refuse to start Xvfb or the app (running --inner directly on the host always fails closed).
            Note: when procfs is mounted by the innermost PID namespace, NSpid shows only a single level, which is a
            normal shape (measured on Linux 5.15 + bwrap 0.6.1), not used as a gate basis.

The run root (including all screenshot evidence) is always kept for manual review; no automatic deletion is provided.

Usage:
    python3 right-rail-split-linux-native.py --plan
    python3 right-rail-split-linux-native.py --check [--app /abs/path/kerminal-desktop]
    python3 right-rail-split-linux-native.py --run --app /abs/path/kerminal-desktop

@author kongweiguang
"""

from __future__ import annotations

import argparse
import ctypes
import ctypes.util
import hashlib
import inspect
import json
import os
import pathlib
import random
import secrets
import shutil
import signal
import sqlite3
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from typing import Iterable, Optional
from urllib.parse import quote

# pwd exists only on Linux; --plan and pure unit tests must run on any platform, so import lazily.
try:
    import pwd as pwd_module
except ImportError:  # pragma: no cover - no pwd on Windows, as expected
    pwd_module = None

SCHEMA_VERSION = 1
RUN_ID_ENV = "KERMINAL_LINUX_ACCEPTANCE_RUN_ID"
WINDOW_WIDTH = 1600
WINDOW_HEIGHT = 1000
SCREEN_DEPTH = 24
SCREEN_DPI = 96
SHELL_SETTLE_SECONDS = 10.0
SPLIT_SETTLE_SECONDS = 8.0
MARKER_TIMEOUT_SECONDS = 30.0
PANEL_SETTLE_SECONDS = 3.0
QUIT_TIMEOUT_SECONDS = 15.0
SANDBOX_TIMEOUT_SECONDS = 300.0
PROCESS_TERM_TIMEOUT_SECONDS = 5.0
PROCESS_KILL_TIMEOUT_SECONDS = 2.0
# Pixel content gate thresholds share the same source as crates/kerminal-desktop/tests/acceptance/settings_acceptance/
# workbench_right_rail_split_switch.rs's PixelContentEvidence:
# all-black, solid-color and uniform-gradient frames have distinct RGB or luminance span below the thresholds and are rejected accordingly.
# Thresholds are an anti-forgery gate, not evidence of seeing the target; right-rail content still needs manual screenshot review.
PIXEL_MIN_DISTINCT_RGB = 8
PIXEL_MIN_LUMA_RANGE = 8
CURRENT_TIME = 0
IS_VIEWABLE = 2
REVERT_TO_PARENT = 2

KEY_CTRL = 0xFFE3
KEY_ALT = 0xFFE9
KEY_SHIFT = 0xFFE1

# Type only the characters the acceptance marker needs; characters not representable by the current XKB two-level mapping fail closed directly.
CHAR_KEYSYMS = {
    " ": "space",
    "_": "underscore",
    "-": "minus",
    ".": "period",
    "/": "slash",
    ":": "colon",
}

# Support both left-right and top-bottom splits: A sits upper-left, B sits lower-right, so both directions land in different panes.
PANE_A_POINT = (0.30, 0.35)
PANE_B_POINT = (0.62, 0.65)

SANDBOX_ROOT = "/kerminal-run"
SANDBOX_CONTROLLER = "/kerminal-run/controller.py"
BASE_ENVIRONMENT = {
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "LANG": "C.UTF-8",
    "LC_ALL": "C.UTF-8",
}


class AcceptanceError(RuntimeError):
    """Carry only fixed stage information; never splice paths, command text or environment values into external errors."""


class PreflightError(AcceptanceError):
    """A static precondition is unmet; no display is created, no app started, no user data read."""


class CleanupError(AcceptanceError):
    """Cleanup was not fully proven complete; keep the original error and report residual objects."""


@dataclass
class PixelStats:
    """PNG pixel statistics: opaque samples, distinct RGB count and luminance span, used for the anti-forgery gate."""

    opaque_samples: int
    total_samples: int
    distinct_rgb: int
    luma_range: int


@dataclass
class ScreenshotRecord:
    """Screenshot evidence record; regionStats carries the gate statistics for the assumed right-rail region."""

    file_host: str
    sha256: str
    width: int
    height: int
    frame_stats: PixelStats
    region_stats: PixelStats


@dataclass
class DependencyReport:
    """Read-only dependency probe result, reused by the static check and the final report."""

    ready: bool = False
    blockers: list[str] = field(default_factory=list)
    tools: dict[str, str] = field(default_factory=dict)
    libraries: dict[str, str] = field(default_factory=dict)
    versions: dict[str, str] = field(default_factory=dict)
    sandbox: dict[str, object] = field(default_factory=dict)
    vulkan_icd: str = ""
    parent_display_present: bool = False
    parent_wayland_present: bool = False
    parent_dbus_present: bool = False
    sqlite_version: str = ""

    def blocker(self, message: str) -> None:
        """Deduplicate blockers so the same missing dependency does not repeat."""
        if message not in self.blockers:
            self.blockers.append(message)


@dataclass
class RunPaths:
    """All writable paths are anchored inside this run's exclusive run root, for item-by-item verification during cleanup."""

    root: pathlib.Path
    home: pathlib.Path
    config: pathlib.Path
    evidence: pathlib.Path
    app: pathlib.Path
    shell: pathlib.Path
    xauthority: pathlib.Path
    controller: pathlib.Path
    xvfb_log: pathlib.Path
    app_log: pathlib.Path
    sandbox_log: pathlib.Path
    inner_report_file: pathlib.Path
    report_file: pathlib.Path


@dataclass
class WindowInfo:
    """Real X11 top-level window identity and size; later clicks are based on this geometry."""

    window_id: int
    title: str
    width: int
    height: int
    x: int
    y: int


class XWindowAttributes(ctypes.Structure):
    """Xlib XWindowAttributes layout; only map_state and client size are needed."""

    _fields_ = [
        ("x", ctypes.c_int),
        ("y", ctypes.c_int),
        ("width", ctypes.c_int),
        ("height", ctypes.c_int),
        ("border_width", ctypes.c_int),
        ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p),
        ("root", ctypes.c_ulong),
        ("class_", ctypes.c_int),
        ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int),
        ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong),
        ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int),
        ("colormap", ctypes.c_ulong),
        ("map_installed", ctypes.c_int),
        ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_long),
        ("your_event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long),
        ("override_redirect", ctypes.c_int),
        ("screen", ctypes.c_void_p),
    ]


def _run(
    argv: list[str],
    *,
    env: Optional[dict[str, str]] = None,
    timeout: float = 15.0,
    cwd: Optional[pathlib.Path] = None,
) -> subprocess.CompletedProcess[str]:
    """Run only bounded, shell-free argv; timeouts are converted into a fixed error by the caller."""
    return subprocess.run(
        argv,
        env=env,
        cwd=str(cwd) if cwd else None,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=timeout,
        check=False,
    )


def _which(tool: str) -> str:
    """Return the tool's absolute path; PATH is only used for static location, the runtime sandbox rebuilds the environment."""
    found = shutil.which(tool)
    return os.path.abspath(found) if found else ""


# Input upper bound for the PNG gate: scrot only produces 1600x1000 screenshots, with headroom to reject malformed large images,
# preventing forged PNG-claimed dimensions or huge IDAT from consuming unbounded memory during decoding.
PNG_MAX_INPUT_BYTES = 16 * 1024 * 1024
PNG_MAX_DIMENSION = 4096
# Decompressed output budget = full raw scanline data (1 filter byte per row); anything beyond is a bomb.
PNG_MAX_RAW_BYTES = PNG_MAX_DIMENSION * (PNG_MAX_DIMENSION * 4 + 1)


def _decode_png_pixels(data: bytes) -> tuple[int, int, list[list[tuple[int, ...]]]]:
    """Decode 8-bit non-interlaced RGB(A)/palette PNG with only the standard library, returning size and per-pixel RGBA.

    Only accept the format combinations scrot actually produces (color type 2/3/6, bit depth 8, no interlacing);
    other combinations fail closed directly, never treating an undecodable screenshot as verified evidence. Transparency must be
    parsed correctly rather than treated as opaque: palette reads tRNS for per-entry alpha (255 when missing), truecolor
    tRNS and 16-bit only reject that frame, without guessing approximations. Semi-transparent pixels keep real alpha, and
    _pixel_stats only counts alpha==255 as opaque samples. Both input and decompressed output have hard limits, so
    malformed PNGs are rejected at the decoding stage without consuming unbounded memory.
    """
    if len(data) > PNG_MAX_INPUT_BYTES:
        raise AcceptanceError(f"PNG input too large: {len(data)} bytes")
    if len(data) < 57 or data[:8] != b"\x89PNG\r\n\x1a\n":
        raise AcceptanceError("not a PNG signature")
    position = 8
    width = height = 0
    bit_depth = color_type = interlace = -1
    palette: list[tuple[int, int, int, int]] = []
    trns_seen = False
    idat = bytearray()
    while position + 8 <= len(data):
        length = int.from_bytes(data[position : position + 4], "big")
        chunk_type = data[position + 4 : position + 8]
        # The length itself is in the input; reject out-of-range lengths before slicing, avoiding inflated memory from forged lengths.
        if length > len(data) - position - 8:
            raise AcceptanceError("PNG chunk length exceeds input")
        chunk = data[position + 8 : position + 8 + length]
        if chunk_type == b"IHDR":
            # IHDR is fixed at 13 bytes; a shorter length means a forged chunk, and direct indexing would throw a bare IndexError
            # escaping the typed error boundary, so check the length before reading fields.
            if length < 13:
                raise AcceptanceError("PNG IHDR chunk is shorter than 13 bytes")
            width = int.from_bytes(chunk[0:4], "big")
            height = int.from_bytes(chunk[4:8], "big")
            bit_depth = chunk[8]
            color_type = chunk[9]
            interlace = chunk[12]
        elif chunk_type == b"PLTE":
            if len(chunk) % 3 != 0:
                raise AcceptanceError("PNG palette length is not a multiple of 3")
            palette = [
                (chunk[i], chunk[i + 1], chunk[i + 2], 255)
                for i in range(0, len(chunk), 3)
            ]
        elif chunk_type == b"tRNS":
            trns_seen = True
            if color_type == 3:
                # Palette tRNS: per-entry alpha; trailing entries shorter than the palette stay opaque.
                if len(chunk) > len(palette):
                    raise AcceptanceError("PNG tRNS longer than palette")
                for index, alpha in enumerate(chunk):
                    entry = palette[index]
                    palette[index] = (entry[0], entry[1], entry[2], alpha)
            elif color_type in (2, 6):
                # Truecolor tRNS only defines color-key transparency, not per-pixel alpha; the gate cannot treat it
                # as per-pixel transparency and cannot approximate it safely, so reject that frame explicitly.
                raise AcceptanceError(
                    "truecolor tRNS chroma-key transparency is not supported"
                )
        elif chunk_type == b"IDAT":
            idat.extend(chunk)
        elif chunk_type == b"IEND":
            break
        position += 12 + length
    if width <= 0 or height <= 0:
        raise AcceptanceError("PNG has no usable IHDR")
    if width > PNG_MAX_DIMENSION or height > PNG_MAX_DIMENSION:
        raise AcceptanceError(
            f"PNG dimensions {width}x{height} exceed the acceptance limit"
        )
    if bit_depth != 8 or interlace != 0:
        raise AcceptanceError(f"unsupported PNG depth/interlace: {bit_depth}/{interlace}")
    if color_type not in (2, 3, 6):
        raise AcceptanceError(f"unsupported PNG color type: {color_type}")
    if color_type == 3 and not palette:
        raise AcceptanceError("palette PNG has no PLTE chunk")
    try:
        import zlib as zlib_module

        # decompressobj + explicit output limit: malformed oversized data fails at the budget instead of holding
        # the whole decompressed result in memory before judging.
        decompressor = zlib_module.decompressobj()
        raw = decompressor.decompress(bytes(idat), PNG_MAX_RAW_BYTES + 1)
        if decompressor.unconsumed_tail or len(raw) > PNG_MAX_RAW_BYTES:
            raise AcceptanceError("PNG decompressed data exceeds the acceptance limit")
        raw += decompressor.flush()
        if len(raw) > PNG_MAX_RAW_BYTES:
            raise AcceptanceError("PNG decompressed data exceeds the acceptance limit")
    except AcceptanceError:
        raise
    except Exception as error:
        raise AcceptanceError(f"PNG idat decompression failed: {error}") from error
    channels = {2: 3, 3: 1, 6: 4}[color_type]
    stride = width * channels
    expected_raw = height * (stride + 1)
    if len(raw) < expected_raw:
        raise AcceptanceError("PNG scanline data is truncated")
    if color_type == 3 and trns_seen is False:
        pass  # A palette without tRNS is fully opaque; palette is already initialized to 255.
    pixels: list[list[tuple[int, ...]]] = []
    previous = [0] * stride
    offset = 0
    # Each row is prefixed by 1 filter byte; PNG filters are reversible, so restore row by row before taking raw channel values.
    for _ in range(height):
        filter_type = raw[offset]
        line = list(raw[offset + 1 : offset + 1 + stride])
        offset += 1 + stride
        if filter_type == 0:
            pass
        elif filter_type == 1:
            for i in range(channels, stride):
                line[i] = (line[i] + line[i - channels]) & 0xFF
        elif filter_type == 2:
            for i in range(stride):
                line[i] = (line[i] + previous[i]) & 0xFF
        elif filter_type == 3:
            for i in range(stride):
                left = line[i - channels] if i >= channels else 0
                line[i] = (line[i] + ((left + previous[i]) >> 1)) & 0xFF
        elif filter_type == 4:
            for i in range(stride):
                a = line[i - channels] if i >= channels else 0
                b = previous[i]
                c = previous[i - channels] if i >= channels else 0
                p = a + b - c
                pa, pb, pc = abs(p - a), abs(p - b), abs(p - c)
                predictor = a if pa <= pb and pa <= pc else (b if pb <= pc else c)
                line[i] = (line[i] + predictor) & 0xFF
        else:
            raise AcceptanceError(f"unsupported PNG filter type: {filter_type}")
        previous = line
        row: list[tuple[int, ...]] = []
        for x in range(width):
            if color_type == 3:
                index = line[x]
                if index >= len(palette):
                    raise AcceptanceError("PNG palette index out of range")
                row.append(palette[index])
            else:
                base = x * channels
                if channels == 3:
                    row.append((line[base], line[base + 1], line[base + 2], 255))
                else:
                    row.append(
                        (
                            line[base],
                            line[base + 1],
                            line[base + 2],
                            line[base + 3],
                        )
                    )
        pixels.append(row)
    return width, height, pixels


def _pixel_stats(
    pixels: list[list[tuple[int, ...]]],
    x0: int,
    y0: int,
    x1: int,
    y1: int,
) -> PixelStats:
    """Count fully opaque samples, distinct RGB count and luminance span in the region.

    Only alpha==255 counts as opaque: semi-transparent pixels' RGB are leftover values before blending with the background,
    and counting them as fully opaque would forge color and luminance span (a bypass path for the transparency gate). Aligns with
    the Windows-side PixelContentEvidence convention of skipping alpha==0, and is stricter.
    """
    colors: set[tuple[int, ...]] = set()
    opaque = 0
    total = 0
    luma_min = 255
    luma_max = 0
    for y in range(max(0, y0), min(len(pixels), y1)):
        row = pixels[y]
        for x in range(max(0, x0), min(len(row), x1)):
            sample = row[x]
            total += 1
            # Pixels are uniformly RGBA quadruples; alpha below 255 never counts as an opaque sample.
            if len(sample) < 4 or sample[3] != 255:
                continue
            opaque += 1
            colors.add(sample[:3])
            r, g, b = sample[0], sample[1], sample[2]
            # Integer luminance approximation to avoid dependencies; used only for uniformity judgment, not colorimetry claims.
            luma = (r * 299 + g * 587 + b * 114) // 1000
            luma_min = min(luma_min, luma)
            luma_max = max(luma_max, luma)
    return PixelStats(
        opaque_samples=opaque,
        total_samples=total,
        distinct_rgb=len(colors),
        luma_range=max(0, luma_max - luma_min) if opaque else 0,
    )


def _gate_pixel_stats(stats: PixelStats, label: str) -> None:
    """Reject transparent, mostly semi-transparent, pure black, solid-color and uniform frames; an anti-forgery gate that does not prove the right-rail target was seen."""
    if stats.total_samples <= 0:
        raise AcceptanceError(f"screenshot {label} has no pixels in the gated region")
    # Mostly semi-transparent (opaque samples under half) is rejected directly: pixels with alpha 1..254 do not take part in
    # color/luminance statistics, avoiding a barely visible layer being counted as a real frame.
    if stats.opaque_samples * 2 < stats.total_samples:
        raise AcceptanceError(
            f"screenshot {label} is mostly transparent "
            f"({stats.opaque_samples}/{stats.total_samples} fully opaque)"
        )
    if stats.distinct_rgb < PIXEL_MIN_DISTINCT_RGB:
        raise AcceptanceError(
            f"screenshot {label} looks blank or uniform: only "
            f"{stats.distinct_rgb} distinct RGB values (minimum {PIXEL_MIN_DISTINCT_RGB})"
        )
    if stats.luma_range < PIXEL_MIN_LUMA_RANGE:
        raise AcceptanceError(
            f"screenshot {label} looks flat: luma range {stats.luma_range} "
            f"(minimum {PIXEL_MIN_LUMA_RANGE})"
        )


def _real_home() -> pathlib.Path:
    """Read the real HOME from the system account, only used to reject placing the run root inside it, without reading content."""
    if pwd_module is not None:
        try:
            return pathlib.Path(pwd_module.getpwuid(os.getuid()).pw_dir).resolve()
        except (KeyError, OSError):
            pass
    return pathlib.Path.home().resolve()


def _is_within(child: pathlib.Path, parent: pathlib.Path) -> bool:
    """Resolve before path containment checks, avoiding symlinks or .. bringing writes back into the user directory."""
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except (OSError, ValueError):
        return False


def _repo_root() -> Optional[pathlib.Path]:
    """Return None when the script is copied outside the repository, without treating a parent-directory index failure as acceptance failure."""
    try:
        return pathlib.Path(__file__).resolve().parents[2]
    except IndexError:
        return None


def _sha256_file(path: pathlib.Path) -> str:
    """Read only this run's candidate binary and compute its fingerprint, without using caches or guessing the build identity."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _load_xlibs(
    report: DependencyReport,
) -> tuple[Optional[ctypes.CDLL], Optional[ctypes.CDLL]]:
    """Load system X11/XTest and declare function signatures explicitly, avoiding ctypes pointer truncation."""
    x11_name = ctypes.util.find_library("X11")
    xtst_name = ctypes.util.find_library("Xtst")
    if not x11_name:
        report.blocker("libX11 is not discoverable")
    if not xtst_name:
        report.blocker("libXtst is not discoverable")
    if not x11_name or not xtst_name:
        return None, None
    try:
        x11 = ctypes.CDLL(x11_name)
        xtst = ctypes.CDLL(xtst_name)
    except OSError as error:
        report.blocker(f"cannot load X11/XTest libraries: {error}")
        return None, None

    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = ctypes.c_void_p
    x11.XCloseDisplay.argtypes = [ctypes.c_void_p]
    x11.XCloseDisplay.restype = ctypes.c_int
    x11.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
    x11.XDefaultRootWindow.restype = ctypes.c_ulong
    x11.XDefaultScreen.argtypes = [ctypes.c_void_p]
    x11.XDefaultScreen.restype = ctypes.c_int
    x11.XQueryTree.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
        ctypes.POINTER(ctypes.c_uint),
    ]
    x11.XQueryTree.restype = ctypes.c_int
    x11.XFree.argtypes = [ctypes.c_void_p]
    x11.XFree.restype = ctypes.c_int
    x11.XFetchName.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.POINTER(ctypes.c_char_p),
    ]
    x11.XFetchName.restype = ctypes.c_int
    x11.XInternAtom.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_int]
    x11.XInternAtom.restype = ctypes.c_ulong
    x11.XGetWindowProperty.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_ulong,
        ctypes.c_long,
        ctypes.c_long,
        ctypes.c_int,
        ctypes.c_ulong,
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_int),
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.POINTER(ctypes.c_ubyte)),
    ]
    x11.XGetWindowProperty.restype = ctypes.c_int
    x11.XGetWindowAttributes.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.POINTER(XWindowAttributes),
    ]
    x11.XGetWindowAttributes.restype = ctypes.c_int
    x11.XMoveResizeWindow.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint,
        ctypes.c_uint,
    ]
    x11.XMoveResizeWindow.restype = ctypes.c_int
    x11.XMapRaised.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XMapRaised.restype = ctypes.c_int
    x11.XSetInputFocus.argtypes = [
        ctypes.c_void_p,
        ctypes.c_ulong,
        ctypes.c_int,
        ctypes.c_ulong,
    ]
    x11.XSetInputFocus.restype = ctypes.c_int
    x11.XGetInputFocus.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(ctypes.c_ulong),
        ctypes.POINTER(ctypes.c_int),
    ]
    x11.XGetInputFocus.restype = ctypes.c_int
    x11.XSync.argtypes = [ctypes.c_void_p, ctypes.c_int]
    x11.XSync.restype = ctypes.c_int
    x11.XStringToKeysym.argtypes = [ctypes.c_char_p]
    x11.XStringToKeysym.restype = ctypes.c_ulong
    x11.XKeysymToKeycode.argtypes = [ctypes.c_void_p, ctypes.c_ulong]
    x11.XKeysymToKeycode.restype = ctypes.c_uint
    x11.XkbKeycodeToKeysym.argtypes = [
        ctypes.c_void_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_int,
    ]
    x11.XkbKeycodeToKeysym.restype = ctypes.c_ulong

    xtst.XTestFakeMotionEvent.argtypes = [
        ctypes.c_void_p,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_ulong,
    ]
    xtst.XTestFakeMotionEvent.restype = ctypes.c_int
    xtst.XTestFakeButtonEvent.argtypes = [
        ctypes.c_void_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_ulong,
    ]
    xtst.XTestFakeButtonEvent.restype = ctypes.c_int
    xtst.XTestFakeKeyEvent.argtypes = [
        ctypes.c_void_p,
        ctypes.c_uint,
        ctypes.c_int,
        ctypes.c_ulong,
    ]
    xtst.XTestFakeKeyEvent.restype = ctypes.c_int
    report.libraries["libX11"] = x11_name
    report.libraries["libXtst"] = xtst_name
    return x11, xtst


def _sandbox_prefix(bwrap: str, run_root: Optional[pathlib.Path]) -> list[str]:
    """Build the unique sandbox mount shape so checks and real runs use the same isolation parameters.

    /tmp is a private tmpfs and the X socket never lands on the host; --unshare-all's PID namespace
    reclaims all descendants in the kernel when the controller exits. run_root None only does a read-only probe.
    """
    argv = [
        bwrap,
        "--unshare-all",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--tmpfs",
        "/",
        "--ro-bind",
        "/usr",
        "/usr",
        "--symlink",
        "usr/bin",
        "/bin",
        "--symlink",
        "usr/sbin",
        "/sbin",
        "--symlink",
        "usr/lib",
        "/lib",
        "--symlink",
        "usr/lib64",
        "/lib64",
        "--ro-bind",
        "/etc",
        "/etc",
        "--ro-bind",
        "/sys",
        "/sys",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]
    if run_root is None:
        argv.extend(["--chdir", "/"])
    else:
        argv.extend(["--bind", str(run_root), SANDBOX_ROOT, "--chdir", SANDBOX_ROOT])
    return argv


# Embedded Python program injected by the sandbox probe. It must be complete parsable source, not semicolon-joined
# statements -- a historical version wrote try/except as a semicolon line, causing --check to fail with SyntaxError on start,
# and pure unit tests only mocked _run without executing this code, so the program is lifted to a constant and ast.parse
# parses this actual data directly in unit tests, preventing another non-executable probe.
SANDBOX_PROBE_PROGRAM = '''\
import ctypes.util
import json
import os
import pathlib
import socket
import sys
import time

result = {
    "sandboxOk": True,
    "usernsIdentity": None,
    "usernsIdentityDetail": "",
    "loopback": "unmeasured",
    "loopbackDetail": "",
}

# Assert each isolation precondition item by item; any unmet item fails closed directly, and output never claims sandbox-ok.
assert not os.path.exists("/home"), "/home must be hidden"
assert not os.path.exists("/mnt"), "/mnt must be hidden"
assert os.access("/tmp", os.W_OK), "/tmp must be writable"
os.makedirs("/tmp/.X11-unix", mode=0o700, exist_ok=True)
assert ctypes.util.find_library("X11"), "libX11 must be visible"
assert ctypes.util.find_library("Xtst"), "libXtst must be visible"
assert os.path.isfile(
    "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json"
), "lavapipe ICD must be visible"

# User namespace determination: no uid_map shape guessing (each line always has 3 fields; the old logic split the full text
# into 4 fields, making the condition always false and userns always true), instead output this process's
# /proc/self/ns/user namespace identity (st_dev, st_ino), read by the host before starting bwrap
# and compared with its own identity: different proves a new user namespace, equal proves no isolation,
# unreadable on either side fails closed as unknown. Holds even when the host is itself inside a container or user namespace,
# because it compares namespace identity, not mapping shape.
try:
    ns_info = os.stat("/proc/self/ns/user")
    result["usernsIdentity"] = [ns_info.st_dev, ns_info.st_ino]
except OSError as error:
    result["usernsIdentity"] = None
    result["usernsIdentityDetail"] = str(error)

# Loopback must complete one full TCP self-connect: lo defaults to DOWN in a new netns, and bind/listen may both
# succeed while the interface is down; only connect+accept success proves the 127.0.0.1 startup path
# works. Each step is timed, and any step failure records the stage and errno, never reporting partial success as available.
listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
client = None
accepted = None
try:
    listener.bind(("127.0.0.1", 0))
    listener.settimeout(5.0)
    listener.listen(1)
    client = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    client.settimeout(5.0)
    client.connect(listener.getsockname())
    client.settimeout(5.0)
    client.sendall(b"kerminal-loopback-probe")
    accepted, _ = listener.accept()
    accepted.settimeout(5.0)
    echoed = accepted.recv(64)
    if echoed == b"kerminal-loopback-probe":
        result["loopback"] = "usable"
    else:
        result["loopback"] = "unverified-echo"
        result["loopbackDetail"] = f"echo mismatch: {echoed!r}"
except OSError as error:
    result["loopback"] = f"unavailable:{error.errno}"
    result["loopbackDetail"] = str(error)
finally:
    # Close each item and swallow close-time errors; cleanup failures do not affect the measured conclusion.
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

# Output only a single-line JSON marker; a host parse failure means missing evidence and fails closed.
print("SANDBOX_PROBE " + json.dumps(result, sort_keys=True))
'''

# Probe output prefix; missing prefix or invalid JSON means the probe did not complete.
SANDBOX_PROBE_MARKER = "SANDBOX_PROBE "

# End-to-end budget for the loopback self-connect; exceeding it means loopback is unusable, NO-GO rather than waiting longer.
SANDBOX_PROBE_TIMEOUT_SECONDS = 30.0


def _read_userns_identity() -> Optional[tuple[int, int]]:
    """Read the calling process's /proc/self/ns/user identity (st_dev, st_ino).

    Compare namespace identity rather than uid_map mapping shape: when the host is already inside a container or user namespace
    the mapping shape is unpredictable, but whether the probe's userns equals the host launcher's userns
    is always decidable. Unreadable (non-Linux, procfs unavailable) returns None meaning untested, and the caller
    must fail closed instead of guessing. Inode numbers are allocated globally per namespace type in nsfs,
    so using them to distinguish user namespaces is reliable.
    """
    try:
        info = os.stat("/proc/self/ns/user")
    except OSError:
        return None
    return (info.st_dev, info.st_ino)


def _parse_sandbox_probe_output(
    output: str,
) -> tuple[bool, Optional[tuple[int, int]], Optional[bool], str]:
    """Parse the probe's single-line JSON marker; return (probe completed, userns identity, loopback available, details).

    Missing marker, corrupt JSON or missing fields all count as incomplete -- missing evidence must fail
    closed, never treating not-seen as passed. Missing or malformed usernsIdentity returns None
    (untested), and the caller compares with the host identity to decide whether to block. Pure function for unit test coverage.
    """
    for line in reversed(output.splitlines()):
        stripped = line.strip()
        if not stripped.startswith(SANDBOX_PROBE_MARKER):
            continue
        payload = stripped[len(SANDBOX_PROBE_MARKER) :]
        try:
            data = json.loads(payload)
        except json.JSONDecodeError:
            return False, None, None, f"unparseable probe payload: {payload[:120]}"
        if not isinstance(data, dict) or data.get("sandboxOk") is not True:
            return False, None, None, f"probe did not pass: {payload[:120]}"
        loopback = data.get("loopback")
        usable = loopback == "usable"
        detail = str(data.get("loopbackDetail", ""))
        if not usable:
            detail = f"loopback={loopback} {detail}".strip()
        identity_raw = data.get("usernsIdentity")
        identity: Optional[tuple[int, int]] = None
        if (
            isinstance(identity_raw, list)
            and len(identity_raw) == 2
            and all(isinstance(value, int) and not isinstance(value, bool) for value in identity_raw)
        ):
            identity = (identity_raw[0], identity_raw[1])
        else:
            userns_detail = str(data.get("usernsIdentityDetail", ""))
            detail = f"userns identity missing/malformed {userns_detail}".strip() + (
                f"; {detail}" if detail else ""
            )
        return True, identity, usable, detail
    return False, None, None, "no sandbox probe marker in output"


def _sandbox_probe(bwrap: str, report: DependencyReport) -> None:
    """Run a read-only probe with the real mount shape, proving isolation preconditions instead of assuming them.

    Checks: /home and /mnt invisible, private /tmp writable, X11/XTest dependencies visible, lavapipe
    ICD visible; and measure (a) whether the user namespace is really established -- read the host's own
    /proc/self/ns/user identity before starting bwrap and compare with the probe's reported identity (different proves new,
    equal means not isolated, unreadable on either side means untested), (b) whether the 127.0.0.1 loopback
    TCP can fully self-connect in the new network namespace (bind/listen/connect/accept/echo).
    bind success does not count: bind also succeeds while lo is down, and only end-to-end loopback availability proves the app's
    127.0.0.1 startup path holds; if unavailable it is NO-GO, without weakening the network namespace or pretending it was verified.
    """
    # The host identity must be sampled before starting bwrap: this is the comparison baseline for
    # whether the probe's userns differs from the host, and still holds when the host is inside a container/userns.
    host_identity = _read_userns_identity()
    probe = _sandbox_prefix(bwrap, None)
    probe.extend(["--setenv", "PATH", "/usr/bin:/bin"])
    probe.extend(["/usr/bin/python3", "-I", "-c", SANDBOX_PROBE_PROGRAM])
    try:
        result = _run(probe, timeout=SANDBOX_PROBE_TIMEOUT_SECONDS)
    except (OSError, subprocess.TimeoutExpired) as error:
        report.blocker(f"bubblewrap sandbox probe failed: {error}")
        return
    output = result.stdout.strip()
    # Parse the probe output item by item; unparseable means missing evidence, fail closed rather than defaulting to pass.
    probe_completed, probe_identity, loopback_usable, probe_detail = (
        _parse_sandbox_probe_output(output)
    )
    userns_measured = host_identity is not None and probe_identity is not None
    # Only when both identities are measured and differ is it proven that bwrap really created a new user namespace.
    userns_proven = userns_measured and host_identity != probe_identity
    sandbox_checks_ok = probe_completed and userns_proven
    checks_text = (
        "/home and /mnt hidden, /tmp writable, private /tmp/.X11-unix creatable, "
        "libX11/libXtst and lavapipe ICD visible, user namespace identity compared "
        "against the host (must differ; unmeasurable identity fails closed), "
        "loopback TCP self-connect (bind/listen/connect/accept/echo) measured "
        "in the new network namespace"
    )
    report.sandbox = {
        "argv": probe,
        "exitCode": result.returncode,
        "output": output[:400],
        "checks": checks_text,
        "probeCompleted": probe_completed,
        "namespaceUnshareAccepted": sandbox_checks_ok,
        "privateTmpfs": sandbox_checks_ok,
        # Semantics: True only when the probe userns differs from the host; untested is None, equal is False.
        "userNamespaceMeasured": userns_proven if userns_measured else None,
        "userNamespaceIdentity": {
            "host": list(host_identity) if host_identity is not None else None,
            "probe": list(probe_identity) if probe_identity is not None else None,
        },
        "loopbackMeasured": probe_completed,
        "loopbackUsable": bool(loopback_usable) if probe_completed else False,
        # The probe only uses 127.0.0.1 self-connect (unprivileged loopback send/receive), never reaching external networks.
        "networkExercised": "loopback-only self-connect inside the probe namespace",
    }
    if not sandbox_checks_ok:
        if not probe_completed:
            report.blocker(
                "bubblewrap sandbox probe did not complete its isolation checks "
                f"({probe_detail}); refusing a weaker filesystem/namespace fallback"
            )
        elif not userns_measured:
            report.blocker(
                "user namespace identity could not be read on both sides "
                f"(host={host_identity}, probe={probe_identity}); unmeasurable "
                "isolation is NO-GO, refusing to guess from mapping shape"
            )
        else:
            report.blocker(
                "probe user namespace identity equals the host launcher's "
                f"({probe_identity}); bwrap did not create a new user namespace"
            )
        return
    # Loopback is a hard precondition for the app's 127.0.0.1 startup path; unmeasurable availability is NO-GO.
    if not loopback_usable:
        report.blocker(
            "loopback TCP is not proven usable inside the unshared network namespace "
            f"({probe_detail}); the app's 127.0.0.1 startup path cannot be satisfied "
            "without weakening network isolation, which this script refuses to do"
        )


def check_dependencies(*, need_app: Optional[pathlib.Path] = None) -> DependencyReport:
    """Static check of all run preconditions; starts no Xvfb, no app, creates no run root."""
    report = DependencyReport()
    if not sys.platform.startswith("linux"):
        report.blocker("native check must run on Linux (WSL2 Ubuntu-22.04)")
        return report
    if os.geteuid() == 0:
        report.blocker("run as the unprivileged acceptance user, not root")
    for tool in ("Xvfb", "bwrap", "scrot", "xdpyinfo", "xauth", "setxkbmap"):
        path = _which(tool)
        report.tools[tool] = path
        if not path:
            report.blocker(f"missing tool: {tool}")
    if report.tools.get("bwrap"):
        try:
            report.versions["bwrap"] = _run(
                [report.tools["bwrap"], "--version"], timeout=5.0
            ).stdout.strip()
        except (OSError, subprocess.TimeoutExpired) as error:
            report.blocker(f"cannot query bubblewrap version: {error}")
        _sandbox_probe(report.tools["bwrap"], report)
    if report.tools.get("scrot"):
        try:
            report.versions["scrot"] = _run(
                [report.tools["scrot"], "--version"], timeout=5.0
            ).stdout.strip().splitlines()[0]
        except (OSError, subprocess.TimeoutExpired, IndexError) as error:
            report.blocker(f"cannot query scrot version: {error}")

    _load_xlibs(report)

    icd = pathlib.Path("/usr/share/vulkan/icd.d/lvp_icd.x86_64.json")
    report.vulkan_icd = str(icd) if icd.is_file() else ""
    if not report.vulkan_icd:
        report.blocker("lavapipe Vulkan ICD (lvp_icd.x86_64.json) is missing")

    try:
        import sqlite3 as sqlite_module

        report.sqlite_version = sqlite_module.sqlite_version
    except Exception as error:  # pragma: no cover - environment specific
        report.blocker(f"Python sqlite3 is unavailable: {error}")

    report.parent_display_present = bool(os.environ.get("DISPLAY"))
    report.parent_wayland_present = bool(os.environ.get("WAYLAND_DISPLAY"))
    report.parent_dbus_present = bool(os.environ.get("DBUS_SESSION_BUS_ADDRESS"))

    if need_app is not None:
        app = need_app.resolve()
        if not app.is_file():
            report.blocker(f"app binary does not exist: {app}")
        elif not os.access(app, os.X_OK):
            report.blocker(f"app binary is not executable: {app}")
        else:
            report.versions["appSha256"] = _sha256_file(app)

    report.ready = not report.blockers
    return report


def _print_json(value: object) -> None:
    """Emit UTF-8 JSON uniformly, so the main agent can read and store evidence directly."""
    print(json.dumps(value, ensure_ascii=False, indent=2, sort_keys=True))


def _plan() -> dict[str, object]:
    """Print the execution plan and failure boundaries for review without triggering any native side effects."""
    return {
        "schemaVersion": SCHEMA_VERSION,
        "scope": "linux-native-right-rail-same-tab-split-switch",
        "executionRequiresApproval": True,
        "window": {
            "width": WINDOW_WIDTH,
            "height": WINDOW_HEIGHT,
            "depth": SCREEN_DEPTH,
            "dpi": SCREEN_DPI,
            "windowManager": "none (Xvfb root, GPUI client-side decorations)",
        },
        "isolation": {
            "outer": "one bubblewrap --unshare-all namespace runs controller, Xvfb and app",
            "filesystem": "tmpfs /; read-only /usr,/etc,/sys; private tmpfs /tmp; run root rw at /kerminal-run",
            "home": "hidden by sandbox; probe asserts /home and /mnt are absent",
            "display": "Xvfb inside the private mount namespace; socket lives in private tmpfs /tmp/.X11-unix",
            "displayNetwork": "-nolisten tcp",
            "displayAuthorization": "private MIT-MAGIC-COOKIE-1 Xauthority file under the run root",
            "pidNamespace": "unshared; --die-with-parent; descendants die with the controller by kernel design (not measured); inner controller proves it runs inside this launcher's bwrap via pid-1 comm/cmdline + run id before starting anything",
            "userNamespace": "proven by comparing /proc/self/ns/user identity (st_dev, st_ino) sampled from the host launcher before starting bwrap against the probe's own identity; they must differ, equality or an unreadable identity on either side is NO-GO rather than guessed from uid_map shape",
            "networkNamespace": "unshared; loopback TCP self-connect (bind/listen/connect/accept/echo) is measured in --check and must be fully usable, otherwise NO-GO; never bypassed; bind-only success is not accepted because lo can be DOWN",
            "environment": "bwrap --clearenv plus explicit allowlist",
            "configRoot": "KERMINAL_CONFIG_ROOT=<run-root>/config",
            "shell": "<run-root>/bin/bash wrapper exporting SHELL inside the run root",
            "limitations": [
                "read-only /usr,/etc,/sys remain shared system inputs; they are not a private copy",
                "the host launcher is not inside bubblewrap: it only creates the run root and never deletes it",
                "Xvfb is not a compositor; no WM, GPU, DPI or IME path is exercised",
            ],
        },
        "input": {
            "method": "ctypes libXtst XTestFakeMotionEvent/XTestFakeButtonEvent/XTestFakeKeyEvent",
            "shortcuts": {
                "newLocalTab": "Ctrl+Shift+T",
                "splitRight": "Ctrl+Alt+Right",
                "openLogs": "Alt+7",
                "quit": "Ctrl+Shift+Q",
            },
            "paneClickFractions": {"a": list(PANE_A_POINT), "b": list(PANE_B_POINT)},
            "failClosed": [
                "no Kerminal X11 window",
                "shell integration not producing command history",
                "marker history row missing, duplicated, or not user/local",
                "two markers not sharing one tab_id",
                "pane_id/session_id not distinct",
                "screenshot is blank, uniform, mostly transparent, or flat (pixel gate)",
                "right-rail assumed-region pixels fail the anti-blank gate",
                "no observable screen transition after Alt+7",
                "A/B screenshot hashes identical",
                "graceful quit did not finish before timeout",
                "sandbox controller exit code or report missing",
                "controller cannot prove pid-1 is this launcher's bwrap with --unshare-all and this run's id (--inner guard; NSpid depth is not usable because the inner procfs shows a single level)",
            ],
        },
        "markers": {
            "a": "echo kerminal_rr_split_a_<random hex>",
            "b": "echo kerminal_rr_split_b_<random hex>",
            "sensitive": False,
        },
        "sqlite": {
            "path": "<run-root>/config/data/command.sqlite",
            "access": "read-only URI mode=ro with PRAGMA query_only=ON",
            "schemaVersionRequired": 3,
            "assertions": [
                "exactly one row per marker command",
                "source=user and target=local",
                "both rows have non-empty pane_id/session_id/tab_id",
                "pane_id and session_id differ between A and B",
                "tab_id is identical for A and B",
                "A row precedes B row",
            ],
        },
        "screenshots": [
            "01-window-ready.png",
            "02-before-logs.png",
            "03-after-logs.png",
            "10-pane-a.png",
            "20-pane-b.png",
            "30-pane-a-return.png",
        ],
        "screenshotGate": {
            "signatureAndGeometry": "PNG signature + fixed 1600x1000",
            "antiBlank": (
                "per-pixel distinct-RGB >= 8 and luma-range >= 8 on the full frame "
                "and on the right-rail assumed region (fraction 0.72..0.98 x 0.02..0.98); "
                "rejects pure black, solid color, uniform, and mostly transparent frames"
            ),
            "notClaimed": (
                "the gate is anti-blank only; it does not prove right-rail presence, "
                "content, focus follow, or animation — full-frame hash differences are "
                "never reported as right-rail visual/animation pass"
            ),
        },
        "cleanup": {
            "sandbox": "SIGTERM/SIGKILL the outer bwrap process group; private PID namespace removes descendants",
            "xvfb": "inner controller stops only the Xvfb pid it started",
            "runRoot": "always retained, including on success; no auto-delete path exists in this script; human deletion is a manual filesystem action",
            "failure": "preserve the original stage error; cleanup failures are reported separately",
        },
        "claims": {
            "mechanicalPass": "sqlite identity + window presence + anti-blank pixel gate on frames and the assumed right-rail region",
            "notClaimed": [
                "visual focus or animation/opacity pass",
                "right-rail content verified by the script (selector/render scope unverified; screenshots require human review)",
                "fixed-region geometry/transition timing",
                "hardware GPU, DPI scaling, physical IME, compositor or OS WM behavior",
                "network behavior beyond the loopback-only TCP self-connect probe and namespace isolation",
            ],
            "humanReviewRequired": True,
            "evidenceRetention": "run root and all PNGs are never auto-deleted; host report maps sandbox paths to fileHost for human review",
        },
    }


class PrivateXvfb:
    """Owns only the Xvfb started by this process; display number, PID and log are confined to private /tmp."""

    def __init__(self, paths: RunPaths):
        self.paths = paths
        self.process: Optional[subprocess.Popen[bytes]] = None
        self.display = ""
        self.screen = 0
        self.log_handle = None

    def _pick_display(self) -> int:
        """Random start plus sequential probing, avoiding collisions with a second start in the same namespace."""
        start = random.SystemRandom().randint(120, 220)
        for offset in range(0, 80):
            number = 120 + ((start - 120 + offset) % 80)
            socket = pathlib.Path(f"/tmp/.X11-unix/X{number}")
            lock = pathlib.Path(f"/tmp/.X{number}-lock")
            if not socket.exists() and not lock.exists():
                return number
        raise PreflightError("no free private Xvfb display number in 120..199")

    def start(self) -> str:
        """Start a private Xvfb and wait for xdpyinfo success; on failure do not reuse a half-started process."""
        socket_dir = pathlib.Path("/tmp/.X11-unix")
        socket_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(socket_dir, 0o700)
        number = self._pick_display()
        self.display = f":{number}"
        self.screen = number
        xauth = _which("xauth")
        if not xauth:
            raise PreflightError("xauth is required to protect the private display")
        cookie = secrets.token_hex(16)
        env = {
            "PATH": BASE_ENVIRONMENT["PATH"],
            "HOME": str(self.paths.home),
            "XAUTHORITY": str(self.paths.xauthority),
            "LANG": "C.UTF-8",
            "LC_ALL": "C.UTF-8",
        }
        auth = _run(
            [
                xauth,
                "-f",
                str(self.paths.xauthority),
                "add",
                self.display,
                "MIT-MAGIC-COOKIE-1",
                cookie,
            ],
            env=env,
            timeout=5.0,
        )
        if auth.returncode != 0:
            raise PreflightError("cannot create the private Xauthority cookie")
        os.chmod(self.paths.xauthority, 0o600)
        self.log_handle = self.paths.xvfb_log.open("wb")
        argv = [
            _which("Xvfb") or "/usr/bin/Xvfb",
            self.display,
            "-screen",
            "0",
            f"{WINDOW_WIDTH}x{WINDOW_HEIGHT}x{SCREEN_DEPTH}",
            "-dpi",
            str(SCREEN_DPI),
            "-nolisten",
            "tcp",
            "-auth",
            str(self.paths.xauthority),
        ]
        try:
            self.process = subprocess.Popen(
                argv,
                stdin=subprocess.DEVNULL,
                stdout=self.log_handle,
                stderr=subprocess.STDOUT,
                env=env,
                cwd=str(self.paths.root),
                start_new_session=True,
            )
        except OSError as error:
            raise PreflightError(f"cannot start private Xvfb: {error}") from error
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise PreflightError(
                    f"private Xvfb exited before readiness (exit {self.process.returncode})"
                )
            try:
                probe = _run(
                    ["xdpyinfo", "-display", self.display], env=env, timeout=3.0
                )
            except (OSError, subprocess.TimeoutExpired):
                probe = None
            if probe is not None and probe.returncode == 0:
                return self.display
            time.sleep(0.2)
        raise PreflightError("private Xvfb did not answer xdpyinfo before timeout")

    def stop(self) -> dict[str, object]:
        """Terminate only this instance's PID and report its own uncleaned lock/socket remnants."""
        record: dict[str, object] = {"pid": self.process.pid if self.process else None}
        if self.process is not None and self.process.poll() is None:
            try:
                self.process.send_signal(signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                self.process.wait(timeout=PROCESS_TERM_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired:
                try:
                    self.process.kill()
                except ProcessLookupError:
                    pass
                try:
                    self.process.wait(timeout=PROCESS_KILL_TIMEOUT_SECONDS)
                except subprocess.TimeoutExpired:
                    raise CleanupError("private Xvfb did not exit after SIGKILL")
        record["exitCode"] = self.process.returncode if self.process else None
        if self.log_handle is not None:
            try:
                self.log_handle.close()
            except OSError:
                pass
            self.log_handle = None
        record["lockLeft"] = pathlib.Path(f"/tmp/.X{self.screen}-lock").exists()
        record["socketLeft"] = pathlib.Path(f"/tmp/.X11-unix/X{self.screen}").exists()
        record["display"] = self.display
        return record


class X11Session:
    """External X11/XTest operations; independent of app-internal selectors or render_to_image."""

    def __init__(self, x11: ctypes.CDLL, xtst: ctypes.CDLL, display: str):
        self.x11 = x11
        self.xtst = xtst
        self.dpy = x11.XOpenDisplay(display.encode())
        if not self.dpy:
            raise PreflightError(f"cannot open private display {display}")
        self.screen = x11.XDefaultScreen(self.dpy)
        self.root = x11.XDefaultRootWindow(self.dpy)
        self.net_wm_name = x11.XInternAtom(self.dpy, b"_NET_WM_NAME", 0)
        self.utf8_string = x11.XInternAtom(self.dpy, b"UTF8_STRING", 0)
        self.window: Optional[int] = None

    def close(self) -> None:
        """Close this instance's single display connection, avoiding late events landing in the next round."""
        if self.dpy:
            self.x11.XCloseDisplay(self.dpy)
            self.dpy = None

    def _children(self, window: int) -> list[int]:
        """Read and immediately free the child array allocated by XQueryTree."""
        root_return = ctypes.c_ulong()
        parent_return = ctypes.c_ulong()
        children = ctypes.POINTER(ctypes.c_ulong)()
        count = ctypes.c_uint()
        if not self.x11.XQueryTree(
            self.dpy,
            window,
            ctypes.byref(root_return),
            ctypes.byref(parent_return),
            ctypes.byref(children),
            ctypes.byref(count),
        ):
            return []
        try:
            return [int(children[index]) for index in range(count.value)]
        finally:
            if children:
                self.x11.XFree(children)

    def _title(self, window: int) -> str:
        """Prefer UTF-8 _NET_WM_NAME, fall back to WM_NAME; empty titles do not take part in matching."""
        actual_type = ctypes.c_ulong()
        actual_format = ctypes.c_int()
        nitems = ctypes.c_ulong()
        bytes_after = ctypes.c_ulong()
        prop = ctypes.POINTER(ctypes.c_ubyte)()
        status = self.x11.XGetWindowProperty(
            self.dpy,
            window,
            self.net_wm_name,
            0,
            256,
            0,
            self.utf8_string,
            ctypes.byref(actual_type),
            ctypes.byref(actual_format),
            ctypes.byref(nitems),
            ctypes.byref(bytes_after),
            ctypes.byref(prop),
        )
        if status == 0 and prop and actual_format.value == 8:
            try:
                return ctypes.string_at(prop, nitems.value).decode("utf-8", "replace")
            finally:
                self.x11.XFree(prop)
        name = ctypes.c_char_p()
        if self.x11.XFetchName(self.dpy, window, ctypes.byref(name)) and name.value:
            try:
                return name.value.decode("utf-8", "replace")
            finally:
                self.x11.XFree(ctypes.cast(name, ctypes.c_void_p))
        return ""

    def _attributes(self, window: int) -> Optional[XWindowAttributes]:
        """Read window visibility and geometry; failed windows are simply ignored."""
        attributes = XWindowAttributes()
        if not self.x11.XGetWindowAttributes(self.dpy, window, ctypes.byref(attributes)):
            return None
        return attributes

    def find_window(self, timeout: float = 60.0) -> WindowInfo:
        """Wait for a real visible Kerminal top-level window on the root subtree, choosing the largest by area."""
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            candidates: list[WindowInfo] = []
            stack = [(child, 0) for child in self._children(self.root)]
            while stack:
                window, depth = stack.pop()
                attributes = self._attributes(window)
                if attributes is None:
                    continue
                if attributes.map_state == IS_VIEWABLE:
                    title = self._title(window)
                    if "kerminal" in title.lower():
                        candidates.append(
                            WindowInfo(
                                window_id=window,
                                title=title,
                                width=attributes.width,
                                height=attributes.height,
                                x=attributes.x,
                                y=attributes.y,
                            )
                        )
                if depth < 3:
                    stack.extend((child, depth + 1) for child in self._children(window))
            if candidates:
                best = max(candidates, key=lambda item: item.width * item.height)
                self.window = best.window_id
                return best
            time.sleep(0.25)
        raise PreflightError("Kerminal X11 window was not observed before timeout")

    def prepare_window(self) -> WindowInfo:
        """Place the window at the fixed root geometry and grab X input focus so XTest events are attributable to this round's window."""
        if self.window is None:
            raise PreflightError("window must be discovered before prepare_window")
        self.x11.XMoveResizeWindow(
            self.dpy, self.window, 0, 0, WINDOW_WIDTH, WINDOW_HEIGHT
        )
        self.x11.XMapRaised(self.dpy, self.window)
        self.x11.XSetInputFocus(self.dpy, self.window, REVERT_TO_PARENT, CURRENT_TIME)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.8)
        attributes = self._attributes(self.window)
        if attributes is None or attributes.map_state != IS_VIEWABLE:
            raise PreflightError("prepared Kerminal window is no longer viewable")
        if (attributes.width, attributes.height) != (WINDOW_WIDTH, WINDOW_HEIGHT):
            raise PreflightError("Kerminal window did not accept the fixed geometry")
        if (attributes.x, attributes.y) != (0, 0):
            raise PreflightError(
                "Kerminal window is not at the Xvfb root origin; click coordinates would be ambiguous"
            )
        return WindowInfo(
            window_id=self.window,
            title=self._title(self.window),
            width=attributes.width,
            height=attributes.height,
            x=attributes.x,
            y=attributes.y,
        )

    def focus_window(self) -> None:
        """Re-confirm top-level X focus before each input stage, avoiding focus drifting to root in a WM-less environment."""
        if self.window is None:
            raise PreflightError("window is not prepared")
        self.x11.XSetInputFocus(self.dpy, self.window, REVERT_TO_PARENT, CURRENT_TIME)
        self.x11.XSync(self.dpy, 0)
        focused = ctypes.c_ulong()
        revert = ctypes.c_int()
        self.x11.XGetInputFocus(self.dpy, ctypes.byref(focused), ctypes.byref(revert))
        if focused.value != self.window:
            raise AcceptanceError(
                "X input focus did not remain on the prepared Kerminal window"
            )

    def click_fraction(self, x_fraction: float, y_fraction: float) -> None:
        """Click the terminal canvas proportionally to the window; independent of internal selectors or title text."""
        if not 0.0 < x_fraction < 1.0 or not 0.0 < y_fraction < 1.0:
            raise AcceptanceError("pane click fraction is outside the window")
        x = int(WINDOW_WIDTH * x_fraction)
        y = int(WINDOW_HEIGHT * y_fraction)
        self.xtst.XTestFakeMotionEvent(self.dpy, self.screen, x, y, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 1, 0)
        self.xtst.XTestFakeButtonEvent(self.dpy, 1, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.25)

    def _keycode(self, keysym: int) -> int:
        """The keysym must map to the current XKB keyboard, otherwise typing becomes an unattributable silent failure."""
        keycode = self.x11.XKeysymToKeycode(self.dpy, keysym)
        if not keycode:
            raise AcceptanceError("keysym has no keycode on the private XKB map")
        return int(keycode)

    def _tap(self, keycode: int, shift: bool = False) -> None:
        """Press/release a single key; Shift only wraps character keys and is not mixed with combo modifiers."""
        shift_code = self._keycode(KEY_SHIFT) if shift else 0
        if shift:
            self.xtst.XTestFakeKeyEvent(self.dpy, shift_code, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, keycode, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, keycode, 0, 0)
        if shift:
            self.xtst.XTestFakeKeyEvent(self.dpy, shift_code, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.012)

    def type_text(self, text: str) -> None:
        """Look up the XKB two-level mapping per character; require Shift or fail closed when unrepresentable instead of guessing the layout."""
        for character in text:
            name = CHAR_KEYSYMS.get(character, character)
            keysym = int(self.x11.XStringToKeysym(name.encode("utf-8")))
            if not keysym:
                raise AcceptanceError(f"X11 cannot resolve character {character!r}")
            keycode = self._keycode(keysym)
            level0 = int(self.x11.XkbKeycodeToKeysym(self.dpy, keycode, 0, 0))
            level1 = int(self.x11.XkbKeycodeToKeysym(self.dpy, keycode, 0, 1))
            if level0 == keysym:
                shift = False
            elif level1 == keysym:
                shift = True
            else:
                raise AcceptanceError(
                    f"character {character!r} is not representable on the current XKB map"
                )
            self._tap(keycode, shift=shift)

    def press_enter(self) -> None:
        """Use a separate Enter keycode to submit the command line, so the UI history capture path sees an explicit submission flow."""
        keysym = int(self.x11.XStringToKeysym(b"Return"))
        self._tap(self._keycode(keysym))

    def chord(self, modifiers: Iterable[int], key_name: str) -> None:
        """Press modifiers in order, click the primary button, release in reverse order, simulating real key combos instead of injecting text."""
        modifier_codes = [self._keycode(keysym) for keysym in modifiers]
        key_keysym = int(self.x11.XStringToKeysym(key_name.encode("utf-8")))
        if not key_keysym:
            raise AcceptanceError(f"X11 cannot resolve chord key {key_name!r}")
        key_code = self._keycode(key_keysym)
        for code in modifier_codes:
            self.xtst.XTestFakeKeyEvent(self.dpy, code, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, key_code, 1, 0)
        self.xtst.XTestFakeKeyEvent(self.dpy, key_code, 0, 0)
        for code in reversed(modifier_codes):
            self.xtst.XTestFakeKeyEvent(self.dpy, code, 0, 0)
        self.x11.XSync(self.dpy, 0)
        time.sleep(0.12)


# Assumed right-rail region: with GPUI client decorations and no WM, the window is full-screen on the Xvfb root, so the right rail is cut
# from the right by width (rightmost 28%, full height, with margin). This is a geometric assumption, not selector proof, and the report
# must keep the assumed-region wording; window geometry is forced to fixed values in prepare_window.
RIGHT_RAIL_REGION_FRACTION = (0.72, 0.02, 0.98, 0.98)


def _screenshot(
    display: str, paths: RunPaths, name: str
) -> dict[str, object]:
    """Capture the root frame with scrot on the private DISPLAY and apply signature, size and pixel content gates.

    A historical version had a fourth sandbox_root parameter, and six call sites swapped the sandbox root path constant with the
    screenshot file name in pairs, causing the scrot target path to land in the sandbox root instead of the evidence directory; that parameter
    was never used in the function body and was deleted, making directory from paths and file name the only variable a
    single source that cannot be swapped again.
    The whole frame and the assumed right-rail region are separately measured for distinct RGB / luminance span, rejecting pure black, solid, uniform
    and transparent frames; this is not proof of right-rail content, only ensures later hash comparisons happen on a real frame.
    file records the in-sandbox path, fileHost records the corresponding host-openable path for manual review.
    """
    path = paths.evidence / name
    env = {
        "DISPLAY": display,
        "PATH": BASE_ENVIRONMENT["PATH"],
        "HOME": str(paths.home),
        "XAUTHORITY": str(paths.xauthority),
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
    }
    try:
        result = _run(["scrot", "-o", str(path)], env=env, timeout=15.0, cwd=paths.root)
    except (OSError, subprocess.TimeoutExpired) as error:
        raise AcceptanceError(f"screenshot {name} failed: {error}") from error
    if result.returncode != 0 or not path.is_file():
        raise AcceptanceError(f"screenshot {name} failed (scrot exit {result.returncode})")
    data = path.read_bytes()
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        raise AcceptanceError(f"screenshot {name} is not a valid PNG")
    width = int.from_bytes(data[16:20], "big")
    height = int.from_bytes(data[20:24], "big")
    if (width, height) != (WINDOW_WIDTH, WINDOW_HEIGHT):
        raise AcceptanceError(
            f"screenshot {name} geometry is {width}x{height}, expected {WINDOW_WIDTH}x{WINDOW_HEIGHT}"
        )
    _, _, pixels = _decode_png_pixels(data)
    frame_stats = _pixel_stats(pixels, 0, 0, width, height)
    _gate_pixel_stats(frame_stats, name)
    fx0, fy0, fx1, fy1 = RIGHT_RAIL_REGION_FRACTION
    region_stats = _pixel_stats(
        pixels,
        int(width * fx0),
        int(height * fy0),
        int(width * fx1),
        int(height * fy1),
    )
    _gate_pixel_stats(region_stats, f"{name} right-rail region")
    # The mapping between in-sandbox paths and the host run root is rewritten uniformly by the host launcher (see launch_native),
    # the controller does not know host paths and should not.
    return {
        "file": str(path),
        "sha256": hashlib.sha256(data).hexdigest(),
        "width": width,
        "height": height,
        "frameStats": {
            "distinctRgb": frame_stats.distinct_rgb,
            "lumaRange": frame_stats.luma_range,
            "opaqueSamples": frame_stats.opaque_samples,
            "totalSamples": frame_stats.total_samples,
        },
        "rightRailRegionStats": {
            "regionFraction": list(RIGHT_RAIL_REGION_FRACTION),
            "regionKind": "assumed-geometry-not-selector-proven",
            "distinctRgb": region_stats.distinct_rgb,
            "lumaRange": region_stats.luma_range,
            "opaqueSamples": region_stats.opaque_samples,
            "totalSamples": region_stats.total_samples,
        },
        "pixelGate": "distinctRgb/lumaRange/opacity anti-blank guard; not a right-rail content proof",
    }


def _prepare_run_root(base: pathlib.Path) -> RunPaths:
    """Build the exclusive directory tree and verify each item stays inside the run root; any symlink escape fails directly."""
    if not base.is_absolute() or not base.is_dir():
        raise PreflightError("run base must be an existing absolute directory")
    if _is_within(base, _real_home()):
        raise PreflightError("run base must not be inside the real user HOME")
    repo_root = _repo_root()
    if repo_root is not None and _is_within(base, repo_root):
        raise PreflightError("run base must not be inside the repository worktree")
    base_text = str(base.resolve())
    if base_text == "/" or base_text == "/mnt" or base_text.startswith("/mnt/"):
        raise PreflightError(
            "run base must be on the Linux filesystem, not / or the Windows /mnt mount"
        )
    root = pathlib.Path(
        tempfile.mkdtemp(prefix="kerminal-rr-split-linux-", dir=str(base))
    )
    os.chmod(root, 0o700)
    if root.is_symlink() or root.resolve().parent != base.resolve():
        raise PreflightError("run root escaped the requested run base")
    paths = RunPaths(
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
        report_file=root / "evidence" / "right-rail-split-linux-native-report.json",
    )
    for directory in (
        paths.home,
        paths.home / "xdg" / "config",
        paths.home / "xdg" / "data",
        paths.home / "xdg" / "cache",
        paths.home / "xdg" / "state",
        paths.home / "runtime",
        paths.home / "tmp",
        paths.config,
        paths.evidence,
        paths.app,
        paths.shell.parent,
    ):
        directory.mkdir(parents=True, exist_ok=True)
        os.chmod(directory, 0o700)
        if directory.is_symlink() or not _is_within(directory, root):
            raise PreflightError(f"run directory escaped the run root: {directory}")
    paths.xauthority.write_bytes(b"")
    os.chmod(paths.xauthority, 0o600)
    # Only change the visible SHELL value, without copying the system shell; the wrapper lets the app pass pty args to /bin/bash verbatim.
    paths.shell.write_text('#!/bin/sh\nexec /bin/bash "$@"\n', encoding="utf-8")
    os.chmod(paths.shell, 0o700)
    return paths


def _prepare_existing_paths(root: pathlib.Path) -> RunPaths:
    """Rebuild the path view for an existing run root without creating directories; used by the in-sandbox controller and explicit deletion."""
    if root.is_symlink() or not root.is_dir():
        raise CleanupError(f"run root is not a verified directory: {root}")
    return RunPaths(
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
        report_file=root / "evidence" / "right-rail-split-linux-native-report.json",
    )


def _stage_app(source: pathlib.Path, paths: RunPaths) -> dict[str, str]:
    """Copy the candidate binary into the run root before executing, avoiding direct execution on /mnt and exposing only that file."""
    source = source.resolve()
    if not source.is_file() or not os.access(source, os.X_OK):
        raise PreflightError("app binary is missing or not executable")
    destination = paths.app / "kerminal-desktop"
    shutil.copy2(source, destination)
    os.chmod(destination, 0o700)
    source_hash = _sha256_file(source)
    staged_hash = _sha256_file(destination)
    if source_hash != staged_hash:
        raise PreflightError("staged app binary hash differs from the source binary")
    return {
        "sourcePath": str(source),
        "stagedPath": str(destination),
        "sha256": staged_hash,
    }


def _stage_controller(paths: RunPaths) -> str:
    """Copy this script into the run root so the in-sandbox controller only reads controlled files from this run."""
    shutil.copy2(pathlib.Path(__file__).resolve(), paths.controller)
    os.chmod(paths.controller, 0o700)
    return _sha256_file(paths.controller)


def _app_environment(display: str, paths: RunPaths) -> dict[str, str]:
    """Build the whitelisted environment for the app; inherits no host DISPLAY, DBUS, SSH or user XDG paths."""
    return {
        "DISPLAY": display,
        "HOME": str(paths.home),
        "XDG_CONFIG_HOME": str(paths.home / "xdg" / "config"),
        "XDG_DATA_HOME": str(paths.home / "xdg" / "data"),
        "XDG_CACHE_HOME": str(paths.home / "xdg" / "cache"),
        "XDG_STATE_HOME": str(paths.home / "xdg" / "state"),
        "XDG_RUNTIME_DIR": str(paths.home / "runtime"),
        "TMPDIR": str(paths.home / "tmp"),
        "SHELL": str(paths.shell),
        "HISTFILE": str(paths.home / ".bash_history"),
        "KERMINAL_CONFIG_ROOT": str(paths.config),
        "PATH": BASE_ENVIRONMENT["PATH"],
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "XAUTHORITY": str(paths.xauthority),
        "XDG_SESSION_TYPE": "x11",
        "LIBGL_ALWAYS_SOFTWARE": "1",
        "VK_ICD_FILENAMES": "/usr/share/vulkan/icd.d/lvp_icd.x86_64.json",
        "WGPU_BACKEND": "vulkan",
        "NO_AT_BRIDGE": "1",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_TERMINAL_PROMPT": "0",
        "RUST_BACKTRACE": "0",
    }


def _sandbox_environment(run_id: str) -> dict[str, str]:
    """The controller needs only the interpreter and isolated paths; root uses fixed in-sandbox paths and carries no host environment."""
    return {
        "HOME": f"{SANDBOX_ROOT}/home",
        "TMPDIR": f"{SANDBOX_ROOT}/home/tmp",
        "PATH": BASE_ENVIRONMENT["PATH"],
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
        "PYTHONNOUSERSITE": "1",
        "XAUTHORITY": f"{SANDBOX_ROOT}/xauthority",
        RUN_ID_ENV: run_id,
    }

def _read_db_rows(
    database: pathlib.Path, commands: tuple[str, str]
) -> tuple[int, list[dict[str, str]]]:
    """Open this run's command.sqlite via a read-only URI; never creates, migrates or cleans the history database.

    Measured limit of the read-only wording: when the database is in WAL mode, a mode=ro connection still creates
    -shm/-wal sidecar files next to the database (SQLite needs a shared-memory index to read WAL content),
    which is not a write by this function; this function does not use immutable=1 because that option ignores un-checkpointed
    WAL data and silently reads an old snapshot just after the marker is written, distorting the wait.
    The sidecars are cleaned up automatically by SQLite after the connection closes.
    """
    if not database.is_file():
        raise FileNotFoundError(str(database))
    uri = f"file:{quote(str(database))}?mode=ro"
    connection = sqlite3.connect(uri, uri=True, timeout=2.0)
    try:
        connection.execute("PRAGMA query_only = ON")
        version = int(connection.execute("PRAGMA user_version").fetchone()[0])
        cursor = connection.execute(
            "SELECT rowid, id, command, source, target, session_id, pane_id, tab_id, "
            "profile_id, created_at FROM command_history "
            "WHERE command IN (?, ?) ORDER BY rowid",
            commands,
        )
        columns = [description[0] for description in cursor.description]
        rows = [dict(zip(columns, row)) for row in cursor.fetchall()]
        return version, rows
    finally:
        connection.close()


def _wait_marker(
    database: pathlib.Path, marker: str, *, timeout: float
) -> dict[str, str]:
    """Wait for the unique user/local row for the exact marker; duplicate rows fail immediately, avoiding passing off the latest one as unique."""
    deadline = time.monotonic() + timeout
    last_error = ""
    while time.monotonic() < deadline:
        try:
            version, rows = _read_db_rows(database, (marker, marker))
        except (FileNotFoundError, sqlite3.OperationalError) as error:
            last_error = str(error)
            time.sleep(0.25)
            continue
        if version != 3:
            raise AcceptanceError(
                f"command.sqlite schema version is {version}, expected 3"
            )
        matching = [row for row in rows if row["command"] == marker]
        if len(matching) == 1:
            row = matching[0]
            if row["source"] != "user" or row["target"] != "local":
                raise AcceptanceError(
                    "marker history row is not a user/local terminal command"
                )
            return {key: "" if value is None else str(value) for key, value in row.items()}
        if len(matching) > 1:
            raise AcceptanceError("marker produced duplicate command history rows")
        time.sleep(0.25)
    raise AcceptanceError(
        f"marker history row was not observed before timeout ({last_error or 'no error'})"
    )


def _verify_history(a: dict[str, str], b: dict[str, str]) -> dict[str, bool]:
    """Check only mechanically provable identity relations; do not exaggerate equal tab_id into visual or animation pass."""
    return {
        "commandsDistinct": a.get("command") != b.get("command"),
        "sourceAndTarget": a.get("source") == b.get("source") == "user"
        and a.get("target") == b.get("target") == "local",
        "identitiesPresent": all(
            value
            for value in (
                a.get("pane_id"),
                a.get("session_id"),
                a.get("tab_id"),
                b.get("pane_id"),
                b.get("session_id"),
                b.get("tab_id"),
            )
        ),
        "sameTab": bool(a.get("tab_id")) and a.get("tab_id") == b.get("tab_id"),
        "distinctPane": bool(a.get("pane_id"))
        and bool(b.get("pane_id"))
        and a.get("pane_id") != b.get("pane_id"),
        "distinctSession": bool(a.get("session_id"))
        and bool(b.get("session_id"))
        and a.get("session_id") != b.get("session_id"),
        "aBeforeB": int(a.get("rowid", "0")) < int(b.get("rowid", "0")),
    }


def _write_report(path: pathlib.Path, report: dict[str, object]) -> pathlib.Path:
    """The report is always written to this run's evidence; failure paths keep the same file for main agent review."""
    payload = json.dumps(report, ensure_ascii=False, indent=2, sort_keys=True).encode(
        "utf-8"
    )
    temporary = path.parent / f".{path.name}.tmp"
    temporary.write_bytes(payload)
    os.chmod(temporary, 0o600)
    os.replace(temporary, path)
    return path


def _focus_and_click(
    session: X11Session, point: tuple[float, float]
) -> None:
    """Pin focus confirmation and the pane-center click into one external gesture, making failure logs locate the stage."""
    session.focus_window()
    session.click_fraction(*point)


def _parse_sandbox_identity(
    pid1_comm: str, pid1_cmdline: str, status_text: str, run_id: str
) -> dict[str, object]:
    """Extract sandbox identity evidence from pid-1's comm/cmdline and /proc/self/status (pure function).

    Rationale: in bwrap --unshare-all's new PID namespace pid 1 is bwrap itself, and
    /proc/1/comm and /proc/1/cmdline are kernel-maintained facts; on the host pid 1 is init and cannot
    match; cmdline also carries this run's unique run id injected by the host launcher, tightening in-some-isolation to
    in this bwrap launched by this script's launcher. Note the NSpid gate is explicitly abandoned: when procfs is mounted by the
    innermost PID namespace (as bwrap --proc /proc does), NSpid shows only a single level,
    measured on Linux 5.15 + bwrap 0.6.1, and a multi-level check would wrongly reject legitimate sandbox runs.
    CapEff must actually exist and be zero; missing fails closed and is never defaulted to 0.
    """
    identity: dict[str, object] = {}
    comm = pid1_comm.strip()
    if comm != "bwrap":
        raise PreflightError(
            "sandbox identity unproven: pid 1 is not bubblewrap "
            f"(comm={comm!r}); refusing to start Xvfb or the app outside the "
            "launcher's sandbox"
        )
    identity["pid1Comm"] = comm
    argv = [token for token in pid1_cmdline.split("\0") if token]
    if "bwrap" not in pathlib.PurePath(argv[0] if argv else "").name:
        raise PreflightError("sandbox identity unproven: pid 1 argv is not bwrap")
    if "--unshare-all" not in argv:
        raise PreflightError(
            "sandbox identity unproven: bwrap was not started with --unshare-all"
        )
    if not run_id:
        raise PreflightError(
            "sandbox identity unproven: run id is empty; the controller cannot "
            "attribute this namespace to its own launcher"
        )
    if run_id not in argv:
        raise PreflightError(
            "sandbox identity unproven: pid 1 cmdline does not carry this run's "
            "id; the namespace was not created by this run's launcher"
        )
    identity["pid1ArgvTokens"] = len(argv)
    identity["unshareAllProven"] = True
    identity["runIdMatchedOnPid1Cmdline"] = True
    fields: dict[str, str] = {}
    for line in status_text.splitlines():
        key, _, value = line.partition(":")
        fields[key.strip()] = value.strip()
    # Missing or unparseable CapEff fails closed: defaulting to 0 would treat unreadable capabilities as cleared capabilities.
    cap_eff = fields.get("CapEff")
    if not cap_eff:
        raise PreflightError(
            "sandbox identity unproven: CapEff is missing from /proc/self/status"
        )
    try:
        cap_zero = int(cap_eff, 16) == 0
    except ValueError as error:
        raise PreflightError(f"CapEff is not parseable: {error}") from error
    if not cap_zero:
        raise PreflightError(
            "sandbox identity unproven: capabilities were not dropped (CapEff != 0)"
        )
    identity["capEffZero"] = True
    # NSpid is only recorded as an observation for the report, not a gate: a single level from inner procfs is normal.
    nspid = fields.get("NSpid", "")
    identity["nspidObserved"] = nspid
    return identity


def _verify_sandbox_identity(run_id: str) -> dict[str, object]:
    """Prove with /proc kernel evidence that the current process runs in the bwrap namespace launched by this script's launcher.

    Read rather than assume: pid 1 must be bwrap with --unshare-all carrying this run's run id,
    CapEff must exist and be zero, /tmp must be a separate mount, /home and /mnt invisible. Any item
    unreadable or unmet raises PreflightError -- ensuring running --inner directly on the host fails closed first
    and does not start Xvfb or the app just because /kerminal-run happens to exist on the host. Measured limit: when procfs
    is mounted by the innermost PID namespace NSpid has only one level, so no NSpid depth check is made.
    """
    pid = os.getpid()
    identity: dict[str, object] = {"pid": pid}
    try:
        pid1_comm = pathlib.Path("/proc/1/comm").read_text(encoding="utf-8")
        pid1_cmdline = pathlib.Path("/proc/1/cmdline").read_bytes().decode(
            "utf-8", "replace"
        )
        status_text = pathlib.Path("/proc/self/status").read_text(encoding="utf-8")
    except OSError as error:
        raise PreflightError(f"procfs identity files are not readable: {error}") from error
    identity.update(_parse_sandbox_identity(pid1_comm, pid1_cmdline, status_text, run_id))
    try:
        root_stat = os.stat("/")
        tmp_stat = os.stat("/tmp")
        identity["tmpIsPrivateMount"] = tmp_stat.st_dev != root_stat.st_dev
    except OSError as error:
        raise PreflightError(f"/tmp is not statable: {error}") from error
    if not identity["tmpIsPrivateMount"]:
        raise PreflightError(
            "sandbox identity unproven: /tmp is not a separate mount; "
            "the X socket would land on a shared filesystem"
        )
    if pathlib.Path("/home").exists() or pathlib.Path("/mnt").exists():
        raise PreflightError("sandbox did not hide /home or /mnt")
    identity["homeHidden"] = True
    identity["mntHidden"] = True
    return identity


def run_inner() -> int:
    """In-sandbox controller: starts Xvfb and the app, runs the external input flow and writes the report.

    It runs in the single bubblewrap namespace started by the host, so /tmp is a private tmpfs and
    the X socket never lands on the host; the private PID namespace guarantees no surviving descendants after the controller exits.
    """
    run_id = os.environ.get(RUN_ID_ENV, "")
    if not run_id:
        print("run id is missing from the sandbox environment", file=sys.stderr)
        return 1
    # Run root path preparation explicitly catches typed failures: it happens before the main try, while the main try's
    # except/finally depend on the paths variable to write the report, so moving it inside would turn into
    # NameError on failure; previously calling it directly let CleanupError escape the controller as a bare traceback,
    # leaving neither an evidence report nor attributable exit information in the sandbox.
    try:
        paths = _prepare_existing_paths(pathlib.Path(SANDBOX_ROOT))
    except AcceptanceError as error:
        print(f"run root is not usable: {error}", file=sys.stderr)
        return 1
    report: dict[str, object] = {
        "schemaVersion": SCHEMA_VERSION,
        "scope": "linux-native-right-rail-same-tab-split-switch",
        "status": "running",
        "startedAt": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "runId": run_id,
        "humanReviewRequired": True,
        "claims": {
            "mechanicalPassOnly": True,
            "visualPass": False,
            "visualSplitVerified": False,
            "rightRailContentVerified": False,
            "animationObserved": False,
            "fixedRegionsVerified": False,
            "hardwareGpuVerified": False,
            "dpiScalingVerified": False,
            "physicalImeVerified": False,
        },
    }
    xvfb: Optional[PrivateXvfb] = None
    session: Optional[X11Session] = None
    app_process: Optional[subprocess.Popen[bytes]] = None
    app_log_handle = None
    stage = "inner-start"
    cleanup: dict[str, object] = {}
    original_error: Optional[BaseException] = None
    status = 1

    try:
        report["isolation"] = {
            "controllerInsideSandbox": True,
            "privateTmp": True,
            "displaySocketDirectory": "/tmp/.X11-unix (private tmpfs)",
            "environmentAllowlist": sorted(_sandbox_environment(run_id)),
            **_verify_sandbox_identity(run_id),
        }

        stage = "start-xvfb"
        xvfb = PrivateXvfb(paths)
        display = xvfb.start()
        os.environ["DISPLAY"] = display
        os.environ["XAUTHORITY"] = str(paths.xauthority)
        report["display"] = {
            "name": display,
            "screen": f"{WINDOW_WIDTH}x{WINDOW_HEIGHT}x{SCREEN_DEPTH}",
            "dpi": SCREEN_DPI,
            "network": "-nolisten tcp",
            "authorization": "MIT-MAGIC-COOKIE-1 under run root",
            "windowManager": "none",
            "socketPath": f"/tmp/.X11-unix/X{xvfb.screen}",
        }
        try:
            layout = _run(
                ["setxkbmap", "-display", display, "-query"],
                env={
                    "DISPLAY": display,
                    "PATH": BASE_ENVIRONMENT["PATH"],
                    "HOME": str(paths.home),
                    "XAUTHORITY": str(paths.xauthority),
                },
                timeout=5.0,
            )
            report["keyboardLayout"] = layout.stdout.strip()
        except (OSError, subprocess.TimeoutExpired):
            report["keyboardLayout"] = "unknown"

        stage = "start-app"
        app_log_handle = paths.app_log.open("wb")
        app_process = subprocess.Popen(
            [str(paths.app / "kerminal-desktop")],
            stdin=subprocess.DEVNULL,
            stdout=app_log_handle,
            stderr=subprocess.STDOUT,
            env=_app_environment(display, paths),
            cwd=str(paths.root),
            start_new_session=True,
        )
        report["appPid"] = app_process.pid

        stage = "find-window"
        time.sleep(1.0)
        if app_process.poll() is not None:
            raise AcceptanceError(
                f"application exited before opening a window (exit {app_process.returncode})"
            )
        x11, xtst = _load_xlibs(DependencyReport())
        if x11 is None or xtst is None:
            raise PreflightError("X11/XTest libraries disappeared after preflight")
        session = X11Session(x11, xtst, display)
        session.find_window(timeout=60.0)
        window = session.prepare_window()
        report["window"] = {
            "id": window.window_id,
            "title": window.title,
            "width": window.width,
            "height": window.height,
            "x": window.x,
            "y": window.y,
        }
        screenshots = [_screenshot(display, paths, "01-window-ready.png")]
        report["screenshots"] = screenshots

        marker_nonce = secrets.token_hex(6)
        marker_a = f"echo kerminal_rr_split_a_{marker_nonce}"
        marker_b = f"echo kerminal_rr_split_b_{marker_nonce}"
        report["markers"] = {"a": marker_a, "b": marker_b, "sensitive": False}
        database = paths.config / "data" / "command.sqlite"

        stage = "create-initial-tab"
        session.focus_window()
        session.chord([KEY_CTRL, KEY_SHIFT], "t")
        time.sleep(SHELL_SETTLE_SECONDS)

        stage = "type-marker-a"
        _focus_and_click(session, PANE_A_POINT)
        session.focus_window()
        session.type_text(marker_a)
        session.press_enter()
        row_a = _wait_marker(database, marker_a, timeout=MARKER_TIMEOUT_SECONDS)
        report["historyA"] = row_a

        stage = "split-right"
        session.focus_window()
        session.chord([KEY_CTRL, KEY_ALT], "Right")
        time.sleep(SPLIT_SETTLE_SECONDS)

        stage = "type-marker-b"
        _focus_and_click(session, PANE_B_POINT)
        session.focus_window()
        session.type_text(marker_b)
        session.press_enter()
        row_b = _wait_marker(database, marker_b, timeout=MARKER_TIMEOUT_SECONDS)
        report["historyB"] = row_b
        checks = _verify_history(row_a, row_b)
        report["historyChecks"] = checks
        if not all(checks.values()):
            failed = [name for name, passed in checks.items() if not passed]
            raise AcceptanceError(
                "command history identity checks failed: " + ", ".join(failed)
            )

        stage = "open-logs"
        session.focus_window()
        before_logs = _screenshot(display, paths, "02-before-logs.png")
        screenshots.append(before_logs)
        session.chord([KEY_ALT], "7")
        time.sleep(PANEL_SETTLE_SECONDS)
        after_logs = _screenshot(display, paths, "03-after-logs.png")
        screenshots.append(after_logs)
        if before_logs["sha256"] == after_logs["sha256"]:
            raise AcceptanceError(
                "screen did not change after Alt+7; no observable UI transition"
            )

        stage = "switch-a"
        _focus_and_click(session, PANE_A_POINT)
        time.sleep(PANEL_SETTLE_SECONDS)
        shot_a = _screenshot(display, paths, "10-pane-a.png")
        screenshots.append(shot_a)

        stage = "switch-b"
        _focus_and_click(session, PANE_B_POINT)
        time.sleep(PANEL_SETTLE_SECONDS)
        shot_b = _screenshot(display, paths, "20-pane-b.png")
        screenshots.append(shot_b)
        if shot_a["sha256"] == shot_b["sha256"]:
            raise AcceptanceError(
                "screen did not change between pane A and pane B clicks"
            )

        stage = "switch-a-return"
        _focus_and_click(session, PANE_A_POINT)
        time.sleep(PANEL_SETTLE_SECONDS)
        screenshots.append(_screenshot(display, paths, "30-pane-a-return.png"))

        stage = "quit"
        session.focus_window()
        session.chord([KEY_CTRL, KEY_SHIFT], "q")
        try:
            app_process.wait(timeout=QUIT_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired as error:
            raise AcceptanceError(
                "application did not finish graceful quit before timeout"
            ) from error
        if app_process.returncode != 0:
            raise AcceptanceError(
                f"application exited with {app_process.returncode} during graceful quit"
            )

        stage = "verify-persisted-history"
        final_version, final_rows = _read_db_rows(database, (marker_a, marker_b))
        if final_version != 3:
            raise AcceptanceError(
                f"persisted history schema version is {final_version}, expected 3"
            )
        final_by_command = {row["command"]: row for row in final_rows}
        if (
            final_by_command.get(marker_a, {}).get("id") != row_a.get("id")
            or final_by_command.get(marker_b, {}).get("id") != row_b.get("id")
        ):
            raise AcceptanceError("persisted marker history changed after graceful quit")

        report["status"] = "mechanical-pass-human-visual-review-required"
        report["mechanicalAssertions"] = {
            "windowObserved": True,
            "markersRecordedOnce": True,
            "sameTabDistinctPaneAndSession": True,
            "screenChangedAfterAlt7": True,
            "screenChangedBetweenPaneClicks": True,
            "hashChecksAreLivenessOnly": True,
            "gracefulQuit": True,
            "historyPersisted": True,
        }
        report["evidenceLimits"] = [
            "XTest clicks prove coordinates were dispatched; GPUI internal focus and right-rail content require human screenshot review",
            "command.sqlite proves same tab_id and distinct pane_id/session_id, not visual animation or opacity",
            "screenshot hash changes are liveness guards only; cursor blink or unrelated redraw can change pixels and do not prove logs content",
            "the right-rail pixel gate is an anti-blank/uniform-frame guard on an assumed geometry region (fraction 0.72..0.98 x 0.02..0.98), not a selector-based or content proof of the right rail",
            "screenshots come from Xvfb root via scrot; no compositor, OS window manager, or hardware GPU path is exercised",
            "client-side decorations, software Vulkan/lavapipe, C.UTF-8 locale, and unavailable system CJK fonts limit font/IME/DPI claims",
            "OS-level input is synthetic XTest against Xvfb, not a physical keyboard, IME, or compositor event stream",
            "bubblewrap unshares the network namespace; --check measured a loopback-only TCP self-connect inside a probe sandbox; the application's network behavior itself is not exercised by this run",
            "no in-process event or selector instrumentation is used; input is external XTest only",
            "app SHA-256 is recorded independently; binary-to-HEAD correspondence and debug/release mode are not proven",
            "fixed-region geometry, transition frames, fade duration, and system appearance following are not claimed",
            "the run root with all PNG evidence is retained; nothing is auto-deleted, including on success",
        ]
        report["humanReviewChecklist"] = [
            "10-pane-a.png and 30-pane-a-return.png show pane A focused and right rail history containing only the A marker",
            "20-pane-b.png shows pane B focused and right rail history containing only the B marker",
            "the window is genuinely split into two panes inside one tab; the right rail card/toolbar do not jump",
            "screenshots are raw evidence, not a visual pass; animation and fixed-region claims remain unverified",
            "review each screenshot's fileHost path on the host; screenshots have passed only an anti-blank pixel gate",
        ]
        status = 0
    except BaseException as error:  # keep the original stage error, append cleanup failures as evidence only
        original_error = error
        report["status"] = "failed"
        report["failure"] = {
            "stage": stage,
            "type": type(error).__name__,
            "message": str(error),
        }
        if paths.app_log.is_file():
            try:
                tail = paths.app_log.read_text(encoding="utf-8", errors="replace")[-2000:]
                if tail:
                    report["appLogTail"] = tail
            except OSError:
                pass
        status = 1
    finally:
        cleanup_errors: list[str] = []
        if app_process is not None and app_process.poll() is None:
            try:
                os.killpg(app_process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                app_process.wait(timeout=PROCESS_TERM_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(app_process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                try:
                    app_process.wait(timeout=PROCESS_KILL_TIMEOUT_SECONDS)
                except subprocess.TimeoutExpired:
                    cleanup_errors.append("application process survived SIGKILL")
        cleanup["appExitCode"] = (
            app_process.returncode if app_process is not None else None
        )
        if app_log_handle is not None:
            try:
                app_log_handle.close()
            except OSError as error:
                cleanup_errors.append(f"app log close: {error}")
        if session is not None:
            try:
                session.close()
            except BaseException as error:
                cleanup_errors.append(f"X11 close: {error}")
        if xvfb is not None:
            try:
                cleanup["xvfb"] = xvfb.stop()
            except BaseException as error:
                cleanup_errors.append(f"xvfb cleanup: {error}")
        cleanup["pidNamespaceDiesWithController"] = "by-kernel-design-not-measured"
        cleanup["evidenceRetained"] = True
        report["cleanup"] = cleanup
        report["finishedAt"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
        if cleanup_errors:
            report["cleanupErrors"] = cleanup_errors
            if original_error is None:
                report["status"] = "failed"
                report["failure"] = {
                    "stage": "cleanup",
                    "type": "CleanupError",
                    "message": "; ".join(cleanup_errors),
                }
            # On cleanup failure the exit code must agree with the failure report: previously the report was set to failed
            # while status=0 was kept, so the inner layer returned 0 with a failure report, self-contradictory evidence;
            # the host fails closed on the report anyway, but the return value itself must be equally faithful.
            status = 1
        # Failing to write the evidence report is missing evidence: the exit code must reflect it (the report is the host's
        # only machine-readable carrier for fail-closed and manual review), otherwise the inner layer returns success with no
        # readable evidence, as unacceptable as a body failure. It cannot simply be merged with the body failure to rewrite
        # status -- on body failure the exit code is already 1; only when the body succeeded (status==0) and the report
        # was not written does it need downgrading, avoiding overwriting more specific failure information.
        try:
            report["reportPath"] = str(_write_report(paths.inner_report_file, report))
        except OSError as error:
            print(f"failed to write evidence report: {error}", file=sys.stderr)
            if status == 0:
                status = 1
    # The exit code is decided uniformly after finally: 1 on body failure, downgraded to 1 when the body succeeded but cleanup failed,
    # always consistent with the status written into the report, avoiding inner return values contradicting a failure report.
    return status


def _remap_screenshot_paths(
    screenshots: object, host_root: pathlib.Path
) -> list[dict[str, object]]:
    """Rewrite sandbox screenshot paths in the inner report into host-openable run root paths.

    Every entry must appear in the return value: structurally abnormal entries are kept as-is and marked
    remapStatus=malformed-entry, never silently dropped; when rewriting sandbox paths the mapped result is checked
    to still be inside the host run root, and escapes are marked remapStatus=error without producing an openable
    out-of-bounds path; missing host files are marked fileHostExists=false. Manual review can therefore always see
    the original in-sandbox file path and tell successful mapping from suspicious entries at a glance.
    """
    if not isinstance(screenshots, list):
        # Non-list structure is abnormal as a whole: return an empty result with a status note, without pretending mapping succeeded.
        return [
            {
                "remapStatus": "error",
                "error": "screenshots value is not a list; nothing was remapped",
            }
        ]
    remapped: list[dict[str, object]] = []
    host_root_resolved = host_root.resolve()
    for entry in screenshots:
        if not isinstance(entry, dict):
            remapped.append(
                {
                    "remapStatus": "malformed-entry",
                    "originalEntry": entry,
                }
            )
            continue
        record = dict(entry)
        file_path = record.get("file")
        if not isinstance(file_path, str) or not file_path:
            record["remapStatus"] = "malformed-entry"
            remapped.append(record)
            continue
        if not file_path.startswith(SANDBOX_ROOT + "/"):
            record["remapStatus"] = "unmapped"
            remapped.append(record)
            continue
        relative = file_path[len(SANDBOX_ROOT) + 1 :]
        host_file = host_root_resolved / relative
        try:
            resolved = host_file.resolve()
        except OSError:
            record["remapStatus"] = "error"
            record["error"] = "host path cannot be resolved"
            remapped.append(record)
            continue
        if resolved != host_root_resolved and not _is_within(resolved, host_root_resolved):
            # A mapped result escaping the run root is an evidence anomaly: mark an error instead of giving an openable path.
            record["remapStatus"] = "error"
            record["error"] = "mapped path escapes the run root"
            remapped.append(record)
            continue
        record["fileHost"] = str(resolved)
        record["fileHostExists"] = resolved.is_file()
        record["remapStatus"] = "ok" if record["fileHostExists"] else "host-file-missing"
        remapped.append(record)
    return remapped


def launch_native(
    app_source: pathlib.Path, run_base: pathlib.Path
) -> tuple[int, dict[str, object]]:
    """Host-side launcher: only creates the run root, starts the single sandbox, reads the sandbox report and handles cleanup.

    The host does not start Xvfb or the app directly, so it never touches the user's DISPLAY, desktop or user config;
    every process touching the UI is inside the private mount/PID/network namespace.
    """
    report: dict[str, object] = {
        "schemaVersion": SCHEMA_VERSION,
        "scope": "linux-native-right-rail-same-tab-split-switch",
        "status": "running",
        "startedAt": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "humanReviewRequired": True,
    }
    paths: Optional[RunPaths] = None
    process: Optional[subprocess.Popen[bytes]] = None
    log_handle = None
    run_id = secrets.token_hex(16)
    stage = "preflight"
    status = 1

    try:
        dependencies = check_dependencies(need_app=app_source)
        report["dependencies"] = {
            "ready": dependencies.ready,
            "blockers": dependencies.blockers,
            "tools": dependencies.tools,
            "libraries": dependencies.libraries,
            "versions": dependencies.versions,
            "sandbox": dependencies.sandbox,
            "vulkanIcd": dependencies.vulkan_icd,
            "sqliteVersion": dependencies.sqlite_version,
        }
        if not dependencies.ready:
            raise PreflightError(
                "static preflight failed: " + "; ".join(dependencies.blockers)
            )

        stage = "prepare-run-root"
        paths = _prepare_run_root(run_base)
        app_info = _stage_app(app_source, paths)
        controller_hash = _stage_controller(paths)
        report["runRoot"] = str(paths.root)
        report["runId"] = run_id
        report["app"] = app_info
        report["controller"] = {
            "path": str(paths.controller),
            "sha256": controller_hash,
        }
        report["isolation"] = {
            "method": "bubblewrap",
            "outer": "one --unshare-all namespace runs controller, Xvfb and app",
            "filesystem": "tmpfs /; read-only /usr,/etc,/sys; private tmpfs /tmp; run root rw at /kerminal-run",
            "homeHidden": True,
            "privateDisplaySocket": True,
            "networkNamespace": "unshared; loopback TCP self-connect was measured once by the --check probe; the run itself never opens network connections",
            "userNamespace": "unshared; the --check probe compared /proc/self/ns/user identity between the host launcher and the probe sandbox and they differed (see dependencies.sandbox)",
            "pidNamespace": "unshared; --die-with-parent; descendants die with the controller by kernel design (not measured)",
            "hostParentDisplayPresent": dependencies.parent_display_present,
            "hostParentWaylandPresent": dependencies.parent_wayland_present,
            "hostParentDbusPresent": dependencies.parent_dbus_present,
            "launcherLimits": (
                "the host launcher is not inside bubblewrap; it only creates the run root "
                "(never deletes it) and passes an explicit argv"
            ),
            "environmentAllowlist": sorted(_sandbox_environment(run_id)),
        }

        stage = "start-sandbox"
        argv = _sandbox_prefix(dependencies.tools["bwrap"], paths.root)
        for key, value in sorted(_sandbox_environment(run_id).items()):
            argv.extend(["--setenv", key, value])
        argv.extend(["/usr/bin/python3", "-I", SANDBOX_CONTROLLER, "--inner"])
        report["sandboxArgv"] = argv
        log_handle = paths.sandbox_log.open("wb")
        process = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=log_handle,
            stderr=subprocess.STDOUT,
            env=dict(BASE_ENVIRONMENT),
            cwd=str(paths.root),
            start_new_session=True,
        )
        report["sandboxPid"] = process.pid
        try:
            returncode = process.wait(timeout=SANDBOX_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired as error:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raise AcceptanceError(
                f"sandbox did not finish within {int(SANDBOX_TIMEOUT_SECONDS)}s"
            ) from error
        report["sandboxExitCode"] = returncode
        if log_handle is not None:
            log_handle.close()
            log_handle = None
        stage = "read-report"
        inner: dict[str, object] = {}
        if paths.inner_report_file.is_file():
            inner = json.loads(paths.inner_report_file.read_text(encoding="utf-8"))
            for key in (
                "isolation",
                "display",
                "keyboardLayout",
                "appPid",
                "window",
                "markers",
                "historyA",
                "historyB",
                "historyChecks",
                "screenshots",
                "mechanicalAssertions",
                "evidenceLimits",
                "humanReviewChecklist",
                "cleanup",
                "cleanupErrors",
                "failure",
                "finishedAt",
                "appLogTail",
                "status",
            ):
                if key in inner:
                    report[key] = inner[key]
            # The screenshot file is an in-sandbox path; the host report must give a human-openable run root path.
            if "screenshots" in report:
                report["screenshots"] = _remap_screenshot_paths(
                    report["screenshots"], paths.root
                )
        if returncode != 0 or inner.get("status") == "failed":
            if "failure" not in report:
                report["failure"] = {
                    "stage": "sandbox",
                    "type": "AcceptanceError",
                    "message": f"sandbox exited with {returncode} and wrote no failure report",
                }
            report["status"] = "failed"
            status = 1
        elif inner.get("status") != "mechanical-pass-human-visual-review-required":
            report["status"] = "failed"
            report["failure"] = {
                "stage": "report",
                "type": "AcceptanceError",
                "message": "sandbox report did not reach the expected mechanical-pass status",
            }
            status = 1
        else:
            report["status"] = "mechanical-pass-human-visual-review-required"
            status = 0
    except BaseException as error:
        report["status"] = "failed"
        report["failure"] = {
            "stage": stage,
            "type": type(error).__name__,
            "message": str(error),
        }
        if paths is not None:
            try:
                tail = paths.sandbox_log.read_text(
                    encoding="utf-8", errors="replace"
                )[-2000:]
                if tail:
                    report["sandboxLogTail"] = tail
            except OSError:
                pass
        status = 1
    finally:
        if log_handle is not None:
            try:
                log_handle.close()
            except OSError:
                pass
        if process is not None and process.poll() is None:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            try:
                process.wait(timeout=PROCESS_KILL_TIMEOUT_SECONDS)
            except subprocess.TimeoutExpired:
                report["cleanupErrors"] = list(report.get("cleanupErrors", [])) + [
                    "outer sandbox process did not exit after SIGKILL"
                ]
                report["status"] = "failed"
                status = 1
        report["finishedAt"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
        if paths is not None:
            # Same as run_inner's evidence report: failing to write the host's final report is missing evidence,
            # and must be delivered with exit code 1 even if the sandbox judged success, honestly reflecting that evidence cannot be persisted;
            # the report object itself is still printed to stdout for the caller to keep (different from the inner layer: the host
            # report is the main output while the inner report is only written to disk, so the host need not merge failure details, only downgrade
            # the exit code and keep the stderr notice).
            try:
                _write_report(paths.report_file, report)
            except OSError as error:
                print(f"failed to write evidence report: {error}", file=sys.stderr)
                if status == 0:
                    status = 1
    return status, report


def main(argv: Optional[list[str]] = None) -> int:
    """Parse the four modes: plan, static check, host launcher, in-sandbox controller."""
    parser = argparse.ArgumentParser(
        description="Linux native acceptance for the right-rail same-tab split switch"
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--check",
        action="store_true",
        help="dependency check + one real bubblewrap --unshare-all probe (no GUI/app/run root; a loopback TCP self-connect must succeed fully or NO-GO)",
    )
    mode.add_argument("--plan", action="store_true", help="print the execution plan")
    mode.add_argument("--run", action="store_true", help="run the native acceptance")
    mode.add_argument("--inner", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--app", type=pathlib.Path, help="prebuilt kerminal-desktop binary")
    parser.add_argument(
        "--run-base",
        type=pathlib.Path,
        default=pathlib.Path("/tmp"),
        help="existing directory for the exclusive run root (default: /tmp)",
    )
    args = parser.parse_args(argv)

    if args.plan:
        _print_json(_plan())
        return 0

    if args.check:
        report = check_dependencies(need_app=args.app)
        _print_json(
            {
                "schemaVersion": SCHEMA_VERSION,
                "mode": "check",
                "sideEffects": "executes one bubblewrap --unshare-all probe (python3 -I inside); no GUI, no app, no run root",
                "ready": report.ready,
                "blockers": report.blockers,
                "tools": report.tools,
                "libraries": report.libraries,
                "versions": report.versions,
                "sandbox": report.sandbox,
                "vulkanIcd": report.vulkan_icd,
                "sqliteVersion": report.sqlite_version,
                "parentDisplayPresent": report.parent_display_present,
                "parentWaylandPresent": report.parent_wayland_present,
                "parentDbusPresent": report.parent_dbus_present,
            }
        )
        return 0 if report.ready else 2

    if args.inner:
        return run_inner()

    if not args.app:
        parser.error("--run requires --app with a prebuilt kerminal-desktop binary")
    status, report = launch_native(args.app, args.run_base)
    _print_json(report)
    # The run root (including all screenshot evidence) is always kept for manual review; deletion must be done manually at the filesystem level,
    # and the script provides no automatic or semi-automatic deletion path.
    return status


if __name__ == "__main__":
    sys.exit(main())
