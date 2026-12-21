"""Check the first line of a proposed commit or each non-merge commit in history."""

import argparse
import re
import subprocess
import sys
from pathlib import Path

HEADER = re.compile(
    r"(?:feat|fix|docs|style|refactor|perf|test|build|ci|chore|revert)"
    r"(?:\([a-zA-Z0-9._/-]+\))?!?: \S.*"
)


def messages(args):
    if args.message:
        yield "commit", Path(args.message).read_bytes()
        return
    history = subprocess.check_output(
        ["git", "log", "--no-merges", "-z", "--format=%H%n%B", args.revision, "--"]
    )
    for record in history.split(b"\0"):
        if record:
            oid, message = record.split(b"\n", 1)
            yield oid[:12].decode("ascii"), message


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument("--message", type=Path)
    source.add_argument("revision", nargs="?")
    failed = False
    for reference, raw in messages(parser.parse_args()):
        title = raw.partition(b"\n")[0].rstrip(b"\r").decode("utf-8", "replace")
        if not HEADER.fullmatch(title):
            print(f"{reference} has an invalid commit title: {ascii(title)}", file=sys.stderr)
            failed = True
    if failed:
        sys.exit("Use Conventional Commits, e.g. fix(engine): preserve savepoint rollback. See CONTRIBUTING.md.")


if __name__ == "__main__":
    main()
