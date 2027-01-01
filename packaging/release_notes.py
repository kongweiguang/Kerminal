#!/usr/bin/env python3
# @author kongweiguang
"""Generate GPUI release notes sections (new features, improvements, fixes) from conventional commits.

The release notes body is generated from code rather than hand-written fixed text in the workflow, because each beta's actual changes
come from commits between the previous release tag and the current tag, and hand-written text easily drifts from the real output. Classification relies only on commit
titles, avoiding an extra change list file duplicating git history.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from pathlib import Path

# Section order also determines the display order of the release notes, keeping the "new features, improvements, fixes" reading order.
SECTION_ORDER = ("新功能", "改进", "修复")

# Mapping from conventional commit types to sections. chore only records version bumps and repository chores; the changes readers care about are in
# other types; remaining non-fix types represent behavior, quality or engineering improvements, all grouped under "improvements".
CATEGORY_BY_TYPE = {
    "feat": "新功能",
    "fix": "修复",
    "perf": "改进",
    "refactor": "改进",
    "docs": "改进",
    "build": "改进",
    "test": "改进",
    "ci": "改进",
    "style": "改进",
    "revert": "改进",
}

# Matches "type(scope)!: summary". Scope and breaking markers add no value for release notes readers, so only the summary is kept.
SUBJECT_PATTERN = re.compile(r"^(?P<type>[a-z]+)(?:\([^)]*\))?!?:\s*(?P<summary>\S.*)$")

# Titles not written as conventional commits cannot be typed, so they are collected under "improvements" to avoid silently dropping real changes.
FALLBACK_SECTION = "改进"

DOWNLOAD_SECTION = (
    "### 下载",
    "",
    "- Windows x64：NSIS 安装包（当前用户安装）",
    "- Linux x64：AppImage / DEB",
    "- macOS x64 / arm64：DMG",
)

NOTICE_SECTION = (
    "### 注意",
    "",
    "- 所有包均为未签名构建。macOS 可能需要在 Finder 中右键“打开”，Windows 可能触发 SmartScreen 提示。",
    "- 本 beta 未配置更新器签名和更新 feed，不会自动更新。",
    "- 预发布构建使用 `~/.kerminal-gpui`，与正式版 `~/.kerminal` 隔离；数据格式与恢复规则见仓库 README。",
    "- 下载后可用 `SHA256SUMS.txt` 校验安装包。",
)

STABLE_NOTICE_SECTION = (
    "### 注意",
    "",
    "- 更新包已使用更新器密钥签名；系统安装包未做平台代码签名，macOS 和 Windows 可能显示安全提示。",
    "- 正式版使用 `~/.kerminal`（当前格式 `data_format = 4` / SQLite v4 WAL）；检测到旧版或未知格式目录时绝不覆盖原文件，将进入原生恢复窗口（支持归档至 `.kerminal-recovery/` 并初始化，或使用隔离工作区）。",
    "- 安装或升级前请先完全退出正在运行的旧版 Kerminal（含托盘进程）并确认个人数据备份。",
    "- 下载后可用发布资产中的 `SHA256SUMS.json` 校验文件。",
)


def classify(subject: str) -> tuple[str, str] | None:
    """Map a single commit title to (section, description); returning None means the commit is omitted from the release notes.

    Only the title is read, not the body, because commit bodies often contain internal debugging details unsuitable for publication;
    when returning a description, strip the type and scope prefix so each entry in a section reads as one complete sentence.
    """
    subject = subject.strip()
    if not subject:
        return None
    match = SUBJECT_PATTERN.match(subject)
    if match is None:
        return (FALLBACK_SECTION, subject)
    section = CATEGORY_BY_TYPE.get(match.group("type"))
    if section is None:
        return None
    return (section, match.group("summary").strip())


def collect_sections(subjects: list[str]) -> dict[str, list[str]]:
    """Aggregate commit summaries by section, preserving commit order and dropping duplicates.

    Rebuilding a release tag may pick up the same commits as the first publication, and duplicate entries would make the notes look like a repeated release,
    so deduplicate within each section in first-appearance order without sorting, letting readers follow changes chronologically.
    """
    sections: dict[str, list[str]] = {section: [] for section in SECTION_ORDER}
    for subject in subjects:
        classified = classify(subject)
        if classified is None:
            continue
        section, summary = classified
        entries = sections.setdefault(section, [])
        if summary not in entries:
            entries.append(summary)
    return sections


def render(version: str, sections: dict[str, list[str]], source_commit: str) -> str:
    """Render the full release notes body; sections without entries are omitted to avoid empty headings.

    The body keeps a fixed order: change sections first, download and caveats after, so readers first see "what changed in this release"
    and then "how to get it and what the limits are".
    """
    beta = "-" in version
    lines = [f"**Kerminal GPUI {version}{' beta' if beta else ''}**", ""]
    if beta:
        lines.append("这是 Kerminal 原生 GPUI 重写分支的 beta 测试包。功能迁移和原生验收仍在进行中，请勿用于生产环境。")
    else:
        lines.append("这是 Kerminal 原生 GPUI 正式版。")

    populated = [section for section in SECTION_ORDER if sections.get(section)]
    if populated:
        for section in populated:
            lines.extend(["", f"### {section}", ""])
            lines.extend(f"- {entry}" for entry in sections[section])
    else:
        lines.extend(["", "本次发布没有可归类的变更提交。"])

    lines.extend(["", *DOWNLOAD_SECTION, "", *(NOTICE_SECTION if beta else STABLE_NOTICE_SECTION)])
    lines.extend(["", f"提交：`{source_commit}`"])
    return "\n".join(lines) + "\n"


def _git(arguments: list[str], repository: Path) -> subprocess.CompletedProcess[str]:
    """Run git in the given repository; the caller decides whether a non-zero return code is a failure.

    git output feeds public release notes, so decode as UTF-8 explicitly to avoid the Windows default code page
    turning Chinese commit titles into mojibake.
    """
    return subprocess.run(
        ["git", *arguments],
        cwd=repository,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )


def resolve_previous_tag(tag: str, repository: Path) -> str | None:
    """Return the nearest release tag before the current tag; returns None for a first release or shallow clones.

    `git describe` picks the nearest tag by graph distance, so beta.N hits beta.N-1 and
    the first beta hits the previous stable release, with no need to pass the last release tag through the workflow.
    """
    result = _git(
        ["describe", "--tags", "--abbrev=0", "--match", "v*", f"{tag}^"],
        repository,
    )
    if result.returncode != 0:
        return None
    return result.stdout.strip() or None


def collect_subjects(tag: str, previous_tag: str | None, repository: Path) -> list[str]:
    """Read the titles of non-merge commits in the release range; use the full history when there is no previous tag."""
    revision = f"{previous_tag}..{tag}" if previous_tag else tag
    result = _git(
        ["log", "--no-merges", "--pretty=format:%s", revision],
        repository,
    )
    if result.returncode != 0:
        raise SystemExit(
            f"git log 失败：{revision}\n{result.stderr.strip()}"
        )
    return [line for line in result.stdout.splitlines() if line.strip()]


def resolve_commit(tag: str, repository: Path) -> str:
    """Take the full commit hash the tag points to, written into the release notes for cross-checking the source snapshot."""
    result = _git(["rev-parse", f"{tag}^{{commit}}"], repository)
    if result.returncode != 0:
        raise SystemExit(f"git rev-parse 失败：{tag}\n{result.stderr.strip()}")
    return result.stdout.strip()


def build_notes(tag: str, version: str, repository: Path) -> str:
    """Generate the release notes body from the real commit history, shared by the workflow and manual rebuilds."""
    previous_tag = resolve_previous_tag(tag, repository)
    subjects = collect_subjects(tag, previous_tag, repository)
    sections = collect_sections(subjects)
    return render(version, sections, resolve_commit(tag, repository))


def main(argv: list[str] | None = None) -> int:
    """CLI entry: write to a file or print to stdout, convenient for CI and local preview."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", required=True, help="发布 tag，例如 v0.4.0-beta.4")
    parser.add_argument("--version", help="发布版本号，缺省去掉 tag 的 v 前缀")
    parser.add_argument("--repository", default=".", help="仓库根目录，缺省当前目录")
    parser.add_argument("--out", help="输出文件路径，缺省写到标准输出")
    arguments = parser.parse_args(argv)

    repository = Path(arguments.repository).resolve()
    version = arguments.version or arguments.tag.lstrip("v")
    notes = build_notes(arguments.tag, version, repository)
    if arguments.out:
        output = Path(arguments.out)
        output.write_text(notes, encoding="utf-8", newline="\n")
    else:
        sys.stdout.write(notes)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
