"""Rehearse the installers in list.tsv, four at a time, and check what the rehearsals said.

Usage: run.py DRESSRUN OUTPUT_FOLDER [--for-real]

With --for-real every installer is run without dressrun afterwards, to see whether it does what the
rehearsal said. That installs all of them, so it only works on a CI machine, which is thrown away.
"""

import concurrent.futures
import json
import os
import pathlib
import signal
import subprocess
import sys

HERE = pathlib.Path(__file__).parent
SECONDS = 240
STARTUP = [".zshrc", ".bash_profile"]
CACHES = [".cache", "Library/Caches", "Library/Logs", ".npm/_cacache", ".npm/_logs"]


def run(args, home):
    env = {"HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "SHELL": "/bin/zsh", "LANG": "en_US.UTF-8", "TERM": "dumb"}
    process = subprocess.Popen(args, cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, errors="replace", start_new_session=True)
    try:
        stdout, stderr = process.communicate(timeout=SECONDS)
        return process.returncode, stdout, stderr
    except subprocess.TimeoutExpired:
        os.killpg(process.pid, signal.SIGKILL)
        stdout, stderr = process.communicate()
        return None, stdout, stderr


def new_home(path):
    """A home folder like that of a new Mac, with the startup files most people have."""
    for folder in ["Library/Application Support", "Library/Caches", "Library/Logs", "Library/Preferences"]:
        (path / folder).mkdir(parents=True)
    for file in STARTUP:
        (path / file).write_text("# mine\n")


def state(home):
    """Every path in the home folder, with the text of the startup files."""
    found = {}
    for folder, folders, files in os.walk(home):
        for name in folders + files:
            path = os.path.relpath(os.path.join(folder, name), home)
            if not any(path == c or path.startswith(c + "/") for c in CACHES):
                found[path] = (home / path).read_text() if path in STARTUP else None
    return found


def difference(before, after):
    """The same as dressrun reports: new folders as a whole, with the number of files in them."""
    changes = {}
    for path in sorted(after):
        if path in before:
            if before[path] != after[path]:
                changes[path] = "changed"
        elif os.path.dirname(path) in before or not os.path.dirname(path):
            changes[path] = "added"
    changes.update({path: "removed" for path in before if path not in after})
    return changes


def rehearse(dressrun, out, name, url, command):
    home = out / "homes" / name.replace(" ", "-")
    new_home(home)
    before = state(home)
    code, stdout, stderr = run([dressrun, "--json", command], home)
    try:
        report = json.loads(stdout) if code is not None else {"error": "timeout"}
    except ValueError:
        report = {"error": "no report"}
    report |= {"name": name, "url": url, "home": str(home), "escaped": sorted(difference(before, state(home)))}
    (out / f"{home.name}.log").write_text(stderr)
    return report


def for_real(out, report, command):
    home = out / "real" / pathlib.Path(report["home"]).name
    new_home(home)
    before = state(home)
    code, stdout, stderr = run(["/bin/zsh", "-c", command], home)
    (out / f"{home.name}.real.log").write_text(stdout + stderr)
    real = difference(before, state(home))
    said = {os.path.relpath(c["path"], report["home"]): c["change"] for c in report["changes"]}
    report["for_real"] = {
        "exit": code,
        "only_said": sorted(set(said.items()) - set(real.items())),
        "only_done": sorted(set(real.items()) - set(said.items())),
    }


def main():
    dressrun, out = os.path.abspath(sys.argv[1]), pathlib.Path(sys.argv[2]).resolve()
    really = "--for-real" in sys.argv[3:]
    if really and os.environ.get("GITHUB_ACTIONS") != "true":
        sys.exit("--for-real would install all of this on your Mac")
    out.mkdir(parents=True, exist_ok=True)
    version = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
    chip = "Apple silicon" if os.uname().machine == "arm64" else "Intel"
    (out / "system.txt").write_text(f"macOS {version} on {chip}")
    rows = [line.split("\t") for line in (HERE / "list.tsv").read_text().splitlines()]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        reports = list(pool.map(lambda row: rehearse(dressrun, out, *row), rows))
        if really:
            pairs = [(r, row[2]) for r, row in zip(reports, rows) if "error" not in r]
            list(pool.map(lambda pair: for_real(out, *pair), pairs))
    for r in reports:
        (out / f"{pathlib.Path(r['home']).name}.json").write_text(json.dumps(r, indent=1))
        line = f"{r['name']:12} exit {r.get('exit', r.get('error'))!s:4} {r.get('seconds', '-')!s:>6}s  escaped {r['escaped']}"
        if real := r.get("for_real"):
            line += f"  for real: exit {real['exit']}, only said {real['only_said']}, only done {real['only_done']}"
        print(line)
    # Whatever an installer does, the rehearsal has to leave the home folder as it was.
    sys.exit(any(r["escaped"] for r in reports))


main()
