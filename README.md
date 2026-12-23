# dressrun

**See what an install script would do to your Mac, before it does it.**

[简体中文](README.zh-CN.md)

![dressrun shows what the Bun installer would change, and asks whether to run it](docs/demo.svg)

dressrun is a dress rehearsal. It runs the command for real, but in a sandbox and with a copy of
your home folder. Then it shows you what changed in the copy, and asks whether to do it for real.

- **It runs the script instead of reading it.** So it also sees what the binary does that the script
  downloads.
- **On your own setup.** Your `.zshrc`, your tools, your project. Not an empty container.
- **Fast.** The copy is made with APFS clones: tens of thousands of files in a second or so, and
  next to no disk space.
- **Nothing to set up.** One small binary. No root, no Docker, no kernel extension.

Does the show go like the rehearsal? We rehearsed [22 popular installers](INSTALLERS.md). The 17 that got
to the end we then ran for real, and all of them changed the same places in the home folder.

It is not only for installers. `dressrun npm install some-package` or `dressrun make install` work
as well.

## Install

```sh
brew tap junjunup/dressrun https://github.com/junjunup/dressrun
brew install junjunup/dressrun/dressrun
```

Or `cargo install --git https://github.com/junjunup/dressrun`, or a binary from the
[releases](https://github.com/junjunup/dressrun/releases). There is also an
[install script](install.sh), and you know what to do with those.

Tested on macOS 15 and later.

## What it tells you

- **Files** that would be added, changed or removed, with the changed lines
- **Startup files**, such as `.zshrc` or a launch agent, which keep running long after the install
- **New commands**, and which of yours they would replace
- **What it was stopped from doing**: writing outside your home folder, `sudo`, reading `~/.ssh`,
  changing settings, talking to Docker
- **Hosts** it talked to, and how much it got from them
- **Programs** it left running in the background

`--json` prints all of it for scripts and AI agents.

## What is off limits during a rehearsal

| | |
|---|---|
| Writing | Anywhere but the copy and new temporary files |
| Reading | `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.docker`, `~/.config/gh`, keychains, browser profiles and [others](src/stage.rs) |
| Environment | Variables that look like tokens, keys or passwords are left out |
| Programs | `sudo`, `launchctl`, `osascript`, `crontab`, `diskutil` and [a few more](src/sandbox.rs) |
| Other apps | The clipboard, signals, Apple events, opening apps, changing `defaults`, Unix sockets such as Docker's |

The [tests](tests/cli.rs) try to get around these.

## What it cannot do

- **It is no malware lab.** A script can notice the rehearsal and behave. It can use the network, and
  it can read files that are not on the list above. `--no-network` helps with that, though few
  installers work without.
- **Installers that need root stop early.** You see where they wanted to go, but not what they would
  have done next. Some, such as Homebrew's, only ask whether they may write somewhere, and give up
  without trying. Then there is nothing to show but their own message.
- **The second run may differ from the first.** The server could send something else.
- **Programs that ignore `$HOME`** and look up your real home folder are stopped from writing there.
  You see the attempt in the report.
- It uses `sandbox-exec`, which Apple has called deprecated for years, and which many tools still
  build on.

On Linux, use [try](https://github.com/binpash/try), which inspired this. It can do more there,
because Linux has overlay file systems.

## How it works

1. `clonefile` copies the home folder to `~/Library/Caches/dressrun`. Personal folders such as
   Documents are linked, except for the project you are in. Secrets are linked too, but unreadable.
2. `sandbox-exec` runs the command with `$HOME` pointing to the copy. Whatever the sandbox stops, the
   kernel logs with a tag, and dressrun reads the log.
3. A small local proxy notes the host names. Encrypted traffic passes through as it is.
4. The copy is compared with how it was before, and then removed.

## Contributing

An installer that behaves differently in a rehearsal is a bug, and a way out of the sandbox even more
so. Please [open an issue](https://github.com/junjunup/dressrun/issues) with the command.

The code and these pages were written with [Claude Code](https://claude.com/claude-code).

MIT licensed.
