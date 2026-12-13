"""Tests for scripts/check_commits.py."""

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

CHECKER = Path(__file__).resolve().parents[1] / "check_commits.py"


class CheckCommitsTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.repo = Path(temporary.name)
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Tester")
        self.git("config", "user.email", "tester@example.test")
        self.commit("chore: 初始化", "README.md", "start\n")

    def git(self, *args):
        return subprocess.run(["git", *args], cwd=self.repo, capture_output=True,
                              text=True, check=True).stdout

    def commit(self, message, name="file.txt", content="x\n"):
        path = self.repo / name
        path.write_text(path.read_text() + content if path.exists() else content)
        self.git("add", name)
        self.git("commit", "-q", "-m", message)

    def check(self, *args):
        return subprocess.run([sys.executable, "-B", str(CHECKER), *args], cwd=self.repo,
                              capture_output=True, text=True, timeout=30)

    def test_accepts_scoped_and_unscoped_titles_with_wrapped_body(self):
        self.commit("fix(usage): 账本不再漏记长连接尾部\n\n原因和验证写在这里。")
        self.commit("docs: 说明设备流量的统计范围")
        result = self.check("HEAD~2..HEAD")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(result.stdout, "")

    def test_reports_each_title_and_body_rule(self):
        self.commit("修了一个问题")
        self.commit("fix(router): 改动")
        self.commit("fix: 结尾带句号。")
        self.commit("fix: " + "很长的标题" * 10)
        self.commit("fix: 正文太宽\n\n" + "宽" * 37)
        result = self.check("HEAD~5..HEAD")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count("标题格式应为"), 2, result.stdout)
        self.assertIn("标题结尾不加句号", result.stdout)
        self.assertIn("标题超过 50 个字符", result.stdout)
        self.assertIn("正文每行不超过 72 列", result.stdout)

    def test_body_line_with_url_may_exceed_width(self):
        self.commit("docs: 引用资料\n\nhttps://example.test/" + "a" * 80)
        self.assertEqual(self.check("HEAD~1..HEAD").returncode, 0)

    def test_reports_home_path_in_added_lines_but_not_in_removed_ones(self):
        # Joined at run time so this file passes the checker it tests.
        home = "/".join(["", "Users", "alice"])
        self.commit("chore: 加路径", "notes.txt", f"see {home}/project\n")
        self.git("rm", "-q", "notes.txt")
        self.git("commit", "-q", "-m", "chore: 删路径")
        result = self.check("HEAD~2..HEAD")
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout.count(home), 1, result.stdout)

    def test_local_private_patterns_extend_the_check(self):
        (self.repo / ".git/info").mkdir(exist_ok=True)
        (self.repo / ".git/info/private-patterns").write_text("# 本机\n192\\.0\\.2\\.7\n")
        self.commit("chore: 加地址", "hosts.txt", "router 192.0.2.7\n")
        result = self.check("HEAD~1..HEAD")
        self.assertEqual(result.returncode, 1)
        self.assertIn("192.0.2.7", result.stdout)

    def test_message_file_mode_ignores_comment_lines(self):
        message = self.repo / "MSG"
        message.write_text("feat(tui): 订阅页显示设备排行\n\n# 这一行是 git 的注释\n")
        self.assertEqual(self.check("--message-file", str(message)).returncode, 0)
        message.write_text("update stuff\n")
        self.assertEqual(self.check("--message-file", str(message)).returncode, 1)


if __name__ == "__main__":
    unittest.main()
