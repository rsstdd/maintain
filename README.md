# maintain

One command to update everything on a macOS, Linux or WSL machine. It detects the platform, finds the package managers that are installed, and runs each one's upkeep steps with a progress bar.

## Package managers

| Name | Runs on | sudo | Steps |
| --- | --- | --- | --- |
| `apt` | Debian, Ubuntu and derivatives | yes | update, upgrade, dist-upgrade, autoremove, autoclean |
| `dnf` | Fedora, RHEL, CentOS | yes | upgrade --refresh, autoremove, clean packages |
| `pacman` | Arch and derivatives | yes | -Syu, -Sc |
| `zypper` | openSUSE, SUSE | yes | refresh, update |
| `brew` | macOS, Linux | no | update, upgrade, upgrade --cask (macOS), missing, cleanup, autoremove, doctor |
| `snap` | Linux | yes | refresh |
| `flatpak` | Linux | no | update, uninstall --unused |
| `mas` | macOS | no | upgrade (App Store apps) |
| `softwareupdate` | macOS | no | -l (lists OS updates; installing them stays manual) |
| `rustup` | everywhere | no | update |
| `winget` | WSL, **opt-in** | no | upgrade --all (Windows apps, via `winget.exe`) |

Managers that aren't installed are skipped. Run `maintain --list` to see what was found on this machine.

## Install

```sh
cargo install --path .
```

Requires Rust 1.85 or newer.

## Usage

```sh
maintain                    # run everything that's installed
maintain --list             # show detected managers and their paths
maintain --dry-run          # print the commands without running them
maintain -v                 # stream each command's output live
maintain --only apt,snap    # run just these
maintain --skip brew        # run everything except these
maintain --only winget      # WSL: update Windows apps too (opt-in)
```

If any step needs sudo, you're asked for your password once at the start. A failed step is logged and the rest still run. At the end you get a summary.

Exit codes: `0` everything succeeded, `1` a step failed or a manager was skipped because sudo failed, `2` bad flags or config.

## WSL

WSL adds Windows folders such as `/mnt/c/...` to `PATH`, so a plain lookup can find Windows programs like a Windows `npm`. Inside WSL, `maintain` only looks for Linux package managers outside `/mnt/<drive>/`, and only looks for Windows ones (`winget.exe`) inside it.

Updating the Windows side is opt-in because it can raise UAC prompts and upgrades every Windows app. Use `--only winget`, or enable it in the config.

## Config

Optional, at `$XDG_CONFIG_HOME/maintain/config.toml` (default `~/.config/maintain/config.toml`, on macOS too). Use `--config <path>` to point elsewhere. Manager names valid on any platform are accepted, so one file can be shared across machines.

```toml
[managers.brew]
enabled = false

[managers.winget]
enabled = true               # always include Windows apps on WSL

[managers.apt]
steps = [["update"], ["full-upgrade", "-y"]]

[[custom]]
name = "npm"
program = "npm"
steps = [["update", "-g"]]
# sudo = false, enabled = true, windows_side = false are the defaults
```

## Logging

| Variable | Default | Purpose |
| --- | --- | --- |
| `MY_LOG_LEVEL` | `info` | Log filter (`error`, `warn`, `info`, ...) |
| `MY_LOG_STYLE` | `always` | Color output (`always`, `auto`, `never`) |
