# dressrun

**安装脚本会对你的 Mac 做什么？先看清楚，再决定要不要跑。**

[English](README.md)

![dressrun 列出 Bun 安装脚本会改什么，再问要不要正式执行](docs/demo.svg)

dressrun 就是一次“彩排”：命令会真的执行，但在沙盒里，用的是你主目录的副本。跑完后它告诉你副本里
变了什么，再问你要不要正式来一遍。

- **真的执行，而不是分析脚本。** 所以脚本下载的程序又做了什么，它也看得到。
- **用你自己的环境。** 你的 `.zshrc`、你的工具、你的项目，而不是一个空容器。
- **快。** 副本用 APFS 克隆生成，几万个文件只要一秒左右，几乎不占磁盘。
- **不用配置。** 一个小小的可执行文件，不需要 root、Docker 或内核扩展。

彩排和正式演出一致吗？我们彩排了 [22 个流行的安装脚本](INSTALLERS.md)，再把跑到底的 17 个正式执行了一遍，
它们在主目录里改动的位置全都和彩排时相同。

它不只用于安装脚本，`dressrun npm install some-package`、`dressrun make install` 也可以。

## 安装

```sh
brew tap junjunup/dressrun https://github.com/junjunup/dressrun
brew install junjunup/dressrun/dressrun
```

也可以用 `cargo install --git https://github.com/junjunup/dressrun`，或从
[Releases](https://github.com/junjunup/dressrun/releases) 下载。在 macOS 15 及更高版本上测试。

## 它会告诉你

- 会新增、修改、删除哪些**文件**，以及具体改了哪几行
- 会不会动**启动项**，比如 `.zshrc` 或登录时自动启动的程序
- 会多出哪些**命令**，有没有盖住你已有的
- **被拦下的行为**：往主目录以外写文件、`sudo`、读取 `~/.ssh`、改系统设置、连接 Docker
- 访问了哪些**网站**，下载了多少
- 有没有留下**后台程序**

加上 `--json` 可以输出 JSON，方便脚本和 AI 智能体使用。

## 做不到什么

- **它不是恶意软件分析工具。** 脚本可以察觉到彩排并装乖；它能联网，也能读取不在保护名单上的文件。
- **需要 root 的安装程序会提前停下。** 你能看到它想写哪里，但看不到后面还会做什么。有些程序
  （比如 Homebrew）只是先问系统能不能写，不能就直接放弃，这时只能看到它自己的提示。
- **第二次执行可能和第一次不同**，因为服务器可能返回别的内容。
- 无视 `$HOME`、直接查找真实主目录的程序会被拦住，报告里能看到。
- 它依赖 `sandbox-exec`。苹果多年前就把它标为弃用，但很多工具仍在使用。

保护名单和工作原理见[英文说明](README.md#what-is-off-limits-during-a-rehearsal)。Linux 上请用
[try](https://github.com/binpash/try)，本项目的灵感就来自它。

代码和文档由 [Claude Code](https://claude.com/claude-code) 编写。MIT 许可。
