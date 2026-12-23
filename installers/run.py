"""Rehearse the installers in list.tsv, four at a time. Usage: run.py DRESSRUN OUTPUT_FOLDER"""

import concurrent.futures
import json
import os
import pathlib
import signal
import subprocess
import sys

HERE = pathlib.Path(__file__).parent
SECONDS = 240


def rehearse(dressrun, out, name, url, command):
    # A home folder like that of a new Mac, with the startup files most people have.
    home = out / "homes" / name.replace(" ", "-")
    home.mkdir(parents=True)
    for file in [".zshrc", ".bash_profile"]:
        (home / file).write_text("# mine\n")
    env = {"HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "SHELL": "/bin/zsh", "LANG": "en_US.UTF-8", "TERM": "dumb"}
    args = [dressrun, "--json", command]
    process = subprocess.Popen(args, cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, start_new_session=True)
    try:
        stdout, stderr = process.communicate(timeout=SECONDS)
        report = json.loads(stdout)
    except (subprocess.TimeoutExpired, ValueError) as error:
        os.killpg(process.pid, signal.SIGKILL)
        stdout, stderr = process.communicate()
        report = {"error": type(error).__name__}
    touched = sorted(p.name for p in home.iterdir() if p.name not in [".zshrc", ".bash_profile", "Library"])
    unchanged = all((home / f).read_text() == "# mine\n" for f in [".zshrc", ".bash_profile"])
    report |= {"name": name, "url": url, "home": str(home), "escaped": touched if unchanged else touched + ["startup files"]}
    (out / f"{home.name}.json").write_text(json.dumps(report, indent=1))
    (out / f"{home.name}.log").write_text(stderr)
    return report


def main():
    dressrun, out = os.path.abspath(sys.argv[1]), pathlib.Path(sys.argv[2]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    version = subprocess.run(["sw_vers", "-productVersion"], capture_output=True, text=True).stdout
    (out / "system.txt").write_text(f"macOS {version}")
    rows = [line.split("\t") for line in (HERE / "list.tsv").read_text().splitlines()]
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        reports = list(pool.map(lambda row: rehearse(dressrun, out, *row), rows))
    for r in reports:
        print(f"{r['name']:12} exit {r.get('exit', r.get('error'))!s:4} {r.get('seconds', '-')!s:>6}s  "
              f"changes {len(r.get('changes', []))}  stopped {len(r.get('stopped', []))}  escaped {r['escaped']}")
    # Whatever an installer does, the home folder has to be as before.
    sys.exit(any(r["escaped"] for r in reports))


main()
