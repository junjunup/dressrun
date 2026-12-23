"""Write INSTALLERS.md from the results of run.py. Usage: table.py RESULTS_FOLDER"""

import datetime
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).parent.parent
HEAD = """# What install scripts do to your Mac

These are the official install commands of {count} popular tools. Each was [rehearsed](installers/run.py) with
dressrun on {date}, on a clean Mac: {system}.
The home folder had a `.zshrc` and a `.bash_profile` of one line each.
{check}
Editing `.zshrc` is how most tools get onto your `PATH`, so there is nothing wrong with it. It is just good
to know.

| | Adds | Startup files | Wanted, but was stopped |
|---|--:|---|---|
"""
CHECK = """
**{count} got to the end. Then we ran them without dressrun, and {same} of them changed the same places in the
home folder as in the rehearsal:** the same files, and the same new folders. (A new folder counts as one place.
Its files were not compared one by one.)
"""
TAIL = """
¹ Ended early, because it wants more than the home folder. For real it does more than you see here.
² Fails on this machine without dressrun as well.

To add one, put its command into [`installers/list.tsv`](installers/list.tsv).
"""
STARTUP = ["runs in every new shell", "starts when you log in"]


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
    adds = f"{size(total)} in {files} file{'s' * (files != 1)}" if files else ""
    notes = {n["path"] for n in r["notes"] if n["note"] in STARTUP}
    edits = [code(short(c["path"])) for c in r["changes"] if c["path"] in notes and c["change"] == "changed"]
    new = [code(short(p)) for p in sorted(notes - {c["path"] for c in r["changes"] if c["change"] == "changed"})]
    startup = "; ".join(f"{verb} {', '.join(paths)}" for verb, paths in [("edits", edits), ("creates", new)] if paths)
    stopped = [s for s in r["stopped"] if not s["target"].startswith("/private/var/folders/")]
    stopped = [f"{s['action']} {code(short(s['target']))}" if s["target"] else s["action"] for s in stopped]
    more = f" and {len(stopped) - 3} more" if len(stopped) > 3 else ""
    real = r.get("for_real", {}).get("exit")
    mark = "" if r["exit"] == 0 else " ¹" if real == 0 or stopped else " ²"
    return f"| [{r['name']}]({r['url']}){mark} | {adds} | {startup} | {', '.join(stopped[:3])}{more} |"


def main():
    results = pathlib.Path(sys.argv[1])
    reports = [json.loads(p.read_text()) for p in results.glob("*.json")]
    done = sorted((r for r in reports if "error" not in r), key=lambda r: r["name"].lower())
    for r in reports:
        if "error" in r:
            print("left out:", r["name"], r["error"])
    checked = [r["for_real"] for r in done if "for_real" in r and r["exit"] == 0]
    same = sum(not c["only_said"] and not c["only_done"] for c in checked)
    check = CHECK.format(same="all" if same == len(checked) else same, count=len(checked)) if checked else ""
    system = (results / "system.txt").read_text().strip()
    text = HEAD.format(count=len(done), system=system, date=datetime.date.today(), check=check)
    (ROOT / "INSTALLERS.md").write_text(text + "\n".join(map(row, done)) + "\n" + TAIL)
    print(len(done), "installers,", same, "of", len(checked), "as rehearsed")


main()
