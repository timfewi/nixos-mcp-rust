"""Install the project's Git hooks without replacing existing Git hooks."""

import os
import subprocess
import sys
from pathlib import Path


def git(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(["git", *args], capture_output=True, text=True, check=False)


def main() -> int:
    root = git("rev-parse", "--show-toplevel")
    if root.returncode or Path(root.stdout.strip()).resolve() != Path.cwd().resolve():
        print("Run hook setup from the repository root.", file=sys.stderr)
        return 1
    if Path(".githooks").is_symlink() or Path(".git").is_symlink():
        print(
            "Symlinked hook or Git directories require manual integration.",
            file=sys.stderr,
        )
        return 1
    configured = git("config", "--get-all", "core.hooksPath")
    if configured.returncode not in (0, 1):
        print(configured.stderr, file=sys.stderr)
        return 1
    if configured.returncode == 0 and any(
        value != ".githooks" for value in configured.stdout.splitlines()
    ):
        print("Existing core.hooksPath requires manual integration.", file=sys.stderr)
        return 1
    default_hooks = git("rev-parse", "--git-common-dir")
    if default_hooks.returncode:
        print(default_hooks.stderr, file=sys.stderr)
        return 1
    git_dir = git("rev-parse", "--absolute-git-dir")
    common_dir = Path(default_hooks.stdout.strip()).resolve()
    if git_dir.returncode or Path(git_dir.stdout.strip()).resolve() != common_dir:
        print("Linked worktrees require manual hook integration.", file=sys.stderr)
        return 1
    hooks = common_dir / "hooks"
    if hooks.is_dir() and any(not p.name.endswith(".sample") for p in hooks.iterdir()):
        print("Existing Git hooks require manual integration.", file=sys.stderr)
        return 1
    hook = Path(".githooks/pre-commit")
    if hook.is_symlink() or not hook.is_file() or not os.access(hook, os.X_OK):
        print("Expected an executable pre-commit hook.", file=sys.stderr)
        return 1
    if any(
        p.name not in {"pre-commit", "checks", "setup.py", "just-shell", "__pycache__"}
        for p in hook.parent.iterdir()
    ):
        print("Additional hooks require manual integration.", file=sys.stderr)
        return 1
    return git("config", "--local", "core.hooksPath", ".githooks").returncode


if __name__ == "__main__":
    sys.exit(main())
