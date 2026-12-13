#!/usr/bin/env python3
"""Check commit messages and added lines against the rules in AGENTS.md.

Usage:
    check_commits.py <revision range>      e.g. origin/main..HEAD
    check_commits.py --message-file <path> for a commit-msg hook

Extra private patterns, one regular expression per line, may be kept in
.git/info/private-patterns. That file never leaves the clone.
"""

import re
import subprocess
import sys
import unicodedata
from pathlib import Path

TYPES = ("feat", "fix", "perf", "refactor", "docs", "test", "build", "ci", "chore")
SCOPES = ("cli", "tui", "network", "wecom", "usage", "vpn", "installer", "release")
TITLE = re.compile(rf"^({'|'.join(TYPES)})(\(({'|'.join(SCOPES)})\))?: \S")
TITLE_MAX_CHARS = 50
BODY_MAX_COLUMNS = 72
PUBLIC_PATTERNS = (r"/Users/[A-Za-z0-9._-]+", r"/home/[A-Za-z0-9._-]+")
LOCAL_PATTERNS = ".git/info/private-patterns"


def git(*args):
    return subprocess.run(["git", *args], capture_output=True, text=True,
                          check=True).stdout


def columns(line):
    return sum(2 if unicodedata.east_asian_width(c) in "WF" else 1 for c in line)


def private_patterns():
    patterns = list(PUBLIC_PATTERNS)
    try:
        local = Path(git("rev-parse", "--git-common-dir").strip()).resolve()
        lines = (local / "info" / "private-patterns").read_text().splitlines()
        patterns += [p for p in lines if p.strip() and not p.startswith("#")]
    except (OSError, subprocess.CalledProcessError):
        pass
    return [re.compile(p) for p in patterns]


def message_problems(message):
    lines = message.rstrip("\n").splitlines() or [""]
    title = lines[0]
    problems = []
    if not TITLE.match(title):
        problems.append(f"标题格式应为 <type>(<scope>): <摘要>：{title}")
    if len(title) > TITLE_MAX_CHARS:
        problems.append(f"标题超过 {TITLE_MAX_CHARS} 个字符：{title}")
    if title.endswith(("。", ".")):
        problems.append(f"标题结尾不加句号：{title}")
    if len(lines) > 1 and lines[1].strip():
        problems.append("标题和正文之间要空一行")
    for line in lines[2:]:
        if "://" not in line and columns(line) > BODY_MAX_COLUMNS:
            problems.append(f"正文每行不超过 {BODY_MAX_COLUMNS} 列：{line}")
    return problems


def private_problems(text, patterns):
    return [f"含私有内容（{p.pattern}）：{m.group(0)}"
            for p in patterns for m in p.finditer(text)]


def added_lines(sha):
    diff = git("show", "--format=", "--unified=0", "--no-color", sha)
    return "\n".join(line[1:] for line in diff.splitlines()
                     if line.startswith("+") and not line.startswith("+++"))


def check_range(revisions, patterns):
    report = []
    for sha in git("rev-list", "--no-merges", "--reverse", revisions).split():
        message = git("log", "-1", "--format=%B", sha)
        problems = message_problems(message)
        problems += private_problems(message, patterns)
        problems += private_problems(added_lines(sha), patterns)
        report += [f"{sha[:7]} {problem}" for problem in problems]
    return report


def main(argv):
    patterns = private_patterns()
    if len(argv) == 2 and argv[0] == "--message-file":
        text = Path(argv[1]).read_text()
        message = "\n".join(l for l in text.splitlines() if not l.startswith("#"))
        report = message_problems(message) + private_problems(message, patterns)
    elif len(argv) == 1:
        report = check_range(argv[0], patterns)
    else:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    for line in report:
        print(line)
    return 1 if report else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
