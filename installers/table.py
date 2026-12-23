"""Write INSTALLERS.md from the results of run.py. Usage: table.py RESULTS_FOLDER"""

import datetime
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).parent.parent
HEAD = """# What install scripts do to your Mac

These are the official install commands of some popular tools, each [rehearsed](installers/run.py) with
dressrun on a clean Mac with {system} on {date}. The home folder had a `.zshrc` and a `.bash_profile`,
and nothing else.

Editing `.zshrc` is how most tools get onto your `PATH`, so there is nothing wrong with it. It is just
good to know.

| | Adds | Startup files it edits | Wanted, but was stopped |
|---|---|---|---|
"""
TAIL = """
A tool that was stopped has often not finished, so it may do more than you see here. {failed}

To add one, put its command into [`installers/list.tsv`](installers/list.tsv).
"""


def size(n):
    for limit, unit in [(1e9, "GB"), (1e6, "MB"), (1e3, "KB")]:
        if n >= limit:
            return f"{n / limit:.{0 if n >= 100 * limit else 1}f} {unit}"
    return f"{n} B"


def code(text):
    return "`" + text.replace("|", "\\|") + "`"


def row(r):
    short = lambda path: re.sub(f"^{re.escape(r['home'])}(?=/|$)", "~", path)
    added = [c for c in r["changes"] if c["change"] == "added"]
    files = sum(c["files"] for c in added) + r["caches"]["files"]
    total = sum(c["bytes"] for c in added) + r["caches"]["bytes"]
    startup = {n["path"] for n in r["notes"] if n["note"] in ["runs in every new shell", "starts when you log in"]}
    startup = sorted(short(p) for p in startup)
    stopped = [f"{s['action']} {code(short(s['target']))}" if s["target"] else s["action"] for s in r["stopped"]]
    more = f" and {len(stopped) - 3} more" if len(stopped) > 3 else ""
    adds = f"{size(total)} in {files} file{'s' * (files != 1)}" if files else "nothing"
    mark = "" if r["exit"] == 0 else " ¹"
    return f"| [{r['name']}]({r['url']}){mark} | {adds} | {', '.join(map(code, startup)) or 'none'} | {', '.join(stopped[:3])}{more} |"


def main():
    results = pathlib.Path(sys.argv[1])
    reports = [json.loads(p.read_text()) for p in results.glob("*.json")]
    done = sorted((r for r in reports if "error" not in r), key=lambda r: r["name"].lower())
    for r in reports:
        if "error" in r:
            print("left out:", r["name"], r["error"])
    system = (results / "system.txt").read_text().strip()
    failed = "¹ It ended with an error." if any(r["exit"] for r in done) else ""
    text = HEAD.format(system=system, date=datetime.date.today()) + "\n".join(map(row, done)) + "\n" + TAIL.format(failed=failed)
    (ROOT / "INSTALLERS.md").write_text(text)
    print(len(done), "installers")


main()
