# What install scripts do to your Mac

These are the official install commands of 22 popular tools. Each was [rehearsed](installers/run.py) with
dressrun on 2026-12-23, on a clean Mac: macOS 26.7.3 on Apple silicon.
The home folder had a `.zshrc` and a `.bash_profile` of one line each.

**17 got to the end. Then we ran them without dressrun, and all of them changed the same places in the
home folder as in the rehearsal:** the same files, and the same new folders. (A new folder counts as one place.
Its files were not compared one by one.)

Editing `.zshrc` is how most tools get onto your `PATH`, so there is nothing wrong with it. It is just good
to know.

| | Adds | Startup files | Wanted, but was stopped |
|---|--:|---|---|
| [Atuin](https://atuin.sh) | 56.2 MB in 14 files | edits `~/.bash_profile`, `~/.zshrc`; creates `~/.bashrc`, `~/.config/fish/conf.d/atuin.env.fish`, `~/.profile` |  |
| [Bun](https://bun.sh) | 139 MB in 3 files | edits `~/.zshrc` |  |
| [Claude Code](https://claude.com/claude-code) | 340 MB in 4 files |  |  |
| [Cursor CLI](https://cursor.com/cli) | 580 MB in 374 files |  |  |
| [Deno](https://deno.com) | 85.3 MB in 14 files | edits `~/.bash_profile`, `~/.zshrc`; creates `~/.profile` |  |
| [Fly.io](https://fly.io) | 111 MB in 7 files |  |  |
| [Foundry](https://getfoundry.sh) | 5.4 MB in 1 file |  |  |
| [Homebrew](https://brew.sh) ¹ |  |  |  |
| [mise](https://mise.jdx.dev) | 194 MB in 1 file |  |  |
| [nvm](https://github.com/nvm-sh/nvm) | 3.6 MB in 715 files | edits `~/.zshrc` |  |
| [Oh My Zsh](https://ohmyz.sh) | 12.2 MB in 1289 files | edits `~/.zshrc` |  |
| [Ollama](https://ollama.com) ¹ |  |  | write `/Applications/Ollama.app` |
| [OpenCode](https://opencode.ai) | 235 MB in 2 files | edits `~/.zshrc` |  |
| [Pixi](https://pixi.sh) | 65.9 MB in 2 files | edits `~/.zshrc` |  |
| [pnpm](https://pnpm.io) | 53.0 MB in 504 files | edits `~/.zshrc` |  |
| [Poetry](https://python-poetry.org) ² | 1.8 MB in 110 files |  |  |
| [Rustup](https://rustup.rs) | 1.2 GB in 66187 files | edits `~/.bash_profile`; creates `~/.profile`, `~/.zshenv` |  |
| [SDKMAN!](https://sdkman.io) ² |  |  |  |
| [Starship](https://starship.rs) ¹ |  |  | run `sudo`, write `/usr/local/bin/test.txt` |
| [uv](https://docs.astral.sh/uv) | 29.0 MB in 7 files | edits `~/.bash_profile`, `~/.zshrc`; creates `~/.config/fish/conf.d/uv.env.fish`, `~/.profile` |  |
| [Volta](https://volta.sh) | 30.4 MB in 13 files | edits `~/.bash_profile`; creates `~/.profile`, `~/.zshenv` |  |
| [zoxide](https://github.com/ajeetdsouza/zoxide) | 1.0 MB in 7 files |  |  |

¹ Ended early, because it wants more than the home folder. For real it does more than you see here.
² Fails on this machine without dressrun as well.

To add one, put its command into [`installers/list.tsv`](installers/list.tsv).
