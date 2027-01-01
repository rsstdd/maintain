# maintain

One command to keep a macOS, Linux or WSL machine in shape: it updates every package manager and dev tool it finds, cleans up caches and old files, and then checks for anything that needs your attention (a restart, a full disk, memory pressure, a runaway process, failed services, a stale backup, and on WSL, Windows Defender, Windows Update, crashes and drive health). Run it by hand, or schedule it and forget about it.

## Install

```sh
cargo install --path .
```

Requires Rust 1.85 or newer.

## Quick start

```sh
maintain                     # update, clean up, check health
maintain --list              # what it found on this machine
maintain doctor              # health checks only

# set-and-forget
maintain sudoers install     # let scheduled runs do the steps that need sudo
maintain schedule install    # run weekly (systemd timer, launchd, or Task Scheduler)
maintain last                # what happened last time
maintain changes             # which packages changed this week
```

## Tasks

Tasks are grouped. Tools that aren't installed are skipped. Every task in the updates and dev groups except `softwareupdate` and `asdf` records which packages it changed; see [What changed](#what-changed).

### updates

| Task | Runs on | sudo | Steps |
| --- | --- | --- | --- |
| `apt` | Debian, Ubuntu and derivatives | yes | update, `upgrade --with-new-pkgs` (never removes packages), autoremove, autoclean. Waits for the dpkg lock and keeps your edited config files |
| `dnf` | Fedora, RHEL, CentOS | yes | upgrade --refresh, autoremove, clean packages |
| `pacman` | Arch and derivatives | yes | -Syu, -Sc |
| `zypper` | openSUSE, SUSE | yes | refresh, update |
| `brew` | macOS, Linux | no | update, upgrade, upgrade --cask (macOS), missing, cleanup, autoremove, doctor |
| `snap` | Linux | yes | refresh |
| `flatpak` | Linux | no | update, uninstall --unused |
| `mas` | macOS | no | upgrade (App Store apps) |
| `softwareupdate` | macOS | no | -l (lists OS updates; installing them stays manual) |

### dev

| Task | Steps |
| --- | --- |
| `rustup` | update |
| `cargo-update` | `cargo install-update -a` (needs the cargo-update crate) |
| `pipx` | upgrade-all |
| `uv-tools` | `uv tool upgrade --all`, skipping releases under 3 days old |
| `npm-global` | `npm update -g --ignore-scripts`, skipping releases under 3 days old (npm 11.10+) |
| `gh-extensions` | `gh extension upgrade --all` (**opt-in**: extensions come straight from git repos) |
| `mise` | `mise self-update` (unless a package manager such as Homebrew installed mise), upgrade |
| `asdf` | plugin update --all (**opt-in**: plugins come straight from git repos) |
| `nix` | `nix profile upgrade --all` (**opt-in**: Nix setups vary) |

Most attacks through npm or PyPI packages spread within hours of a bad release, before it's pulled. So dev tools that can skip brand-new releases do (`release_age_days`, default 3), and scheduled runs only install dev tools that can: npm, uv tools, and rustup (whose releases are signed). The rest (pipx, cargo-update, mise, and any opt-in ones) are left for runs you start yourself, and the scheduled run reports how many updates are waiting.

### cleanup

| Task | Runs on | sudo | Steps |
| --- | --- | --- | --- |
| `journal` | Linux with systemd | yes | `journalctl --vacuum-time=4w` |
| `snap-revisions` | Linux | yes | removes disabled (old) snap revisions |
| `uv-cache` | all | no | `uv cache prune` |
| `pip-cache` | all | no | `pip3 cache purge` |
| `npm-cache` | all | no | `npm cache verify` |
| `cargo-cache` | all | no | `cargo cache --autoclean` (needs the cargo-cache crate) |
| `docker-prune` | all | no | `docker image prune -f` and `docker builder prune -f` if Docker is running (never removes containers or volumes) |
| `fstrim` | WSL | yes | `fstrim -v /`, so the WSL disk image can give space back to Windows |

**windows** (WSL only, **opt-in**)

| Task | Steps |
| --- | --- |
| `winget` | `winget.exe upgrade --all` (Windows apps; may show UAC prompts) |
| `wsl-update` | `wsl.exe --update` (WSL itself) |
| `store-apps` | `store.exe updates --apply true` (Microsoft Store apps, which winget doesn't update) |
| `defender-signatures` | `Update-MpSignature` (Microsoft Defender virus definitions) |
| `defender-scan` | a Defender quick scan, only if the last one is a week old (takes a few minutes) |
| `windows-temp` | deletes files in your Windows temp folder untouched for 7 days, and old folders left empty; skips files in use and never follows junctions or links out of the folder |

All of these run as your Windows user without admin rights. `maintain --with windows` runs them all.

## Usage

```sh
maintain --dry-run             # print the commands without running them
maintain -v                    # stream each command's output live
maintain --only apt,cleanup    # just these tasks or groups
maintain --with windows,nix    # defaults plus these opt-in ones
maintain --skip docker-prune   # everything except these
maintain --json                # machine-readable run record on stdout
maintain --unattended          # never prompt (what the schedule runs)
```

If a step needs sudo, you're asked for your password once at the start. A failed step is logged and the rest still run. The summary shows how long each task took, and a **Needs attention** list from the health checks.

Exit codes: `0` all tasks succeeded, `1` a task failed or was skipped (for `doctor`: a warning was found), `2` bad flags/config or unsafe state paths, `3` another run is already in progress.

## Health checks

Run after every run, or on their own with `maintain doctor` (`--json`, `--notify`).

| Check | Where |
| --- | --- |
| Restart needed | Debian/Ubuntu (`/var/run/reboot-required`), Fedora (`needs-restarting -r`), Arch (running kernel removed). On WSL it suggests `wsl.exe --shutdown` |
| Disk space | `/`, your home, and `C:` on WSL; warns at 85% |
| Failed services | system and user systemd units |
| Firmware updates | `fwupdmgr` on Linux (not WSL) |
| Time Machine | macOS; warns if the last backup is over 7 days old |
| WSL disk image | warns when `ext4.vhdx` is much larger than the data in it, and how to compact it |
| Docker volumes | warns at 50+ unused anonymous volumes (a sign something removes containers without `-v`); maintain never deletes volumes itself |
| Memory | warns when under 10% of RAM is available or swap is over half full (Linux, WSL, macOS) |
| CPU load | warns when the 15-minute load average is over 1.5× the CPU count |
| Processes | warns about processes averaging 80%+ CPU for over an hour (stuck dev servers, watchers, builds), processes holding over a quarter of RAM, and 5+ zombies |
| Containers | lists running containers; warns when one holds over a quarter of RAM, or 10+ stopped containers or dangling images pile up |
| Ollama | lists loaded models; warns when one is kept in memory forever |
| VMs | lists running VirtualBox, libvirt, Multipass, Parallels and UTM VMs |
| Windows side (WSL) | Windows free memory and how much WSL is using; running Hyper-V VMs (warns after a week); other running WSL distros |
| Windows Defender (WSL) | warns when real-time or tamper protection is off, definitions are over 3 days old, there's been no quick scan in 7 days, or a threat was found in the last 30 days; if another antivirus has replaced Defender, says so instead |
| Windows Update (WSL) | warns when Windows needs a restart to finish updates, nothing has installed in 40 days, or Windows has been up over 14 days (Shut down doesn't fully restart with Fast Startup on) |
| Windows stability (WSL) | from the last 7 days of event logs: blue screens, repeated unexpected shutdowns, any app crashing 5+ times, and disk or file system errors |
| Windows drives (WSL) | space on every fixed drive besides `C:`, and drives whose health isn't "Healthy" |
| Windows processes (WSL) | like Processes above, for Windows apps; otherwise lists the largest |
| Windows services (WSL) | automatic services that stopped with an error |
| Windows clutter (WSL) | how much the Recycle Bin holds, and a leftover `Windows.old` |
| Battery (WSL) | warns when the battery holds under 70% of its original capacity |
| Last run | warns if maintain hasn't run in 14 days |
| Sudoers coverage | warns if scheduled runs can't do some sudo steps |

## Scheduling

```sh
maintain schedule install                 # weekly, Sunday ~10:00
maintain schedule install --every daily   # or monthly
maintain schedule install --print         # show what would be installed
maintain schedule status
maintain schedule remove
```

| Platform | Uses |
| --- | --- |
| Linux, WSL with systemd | user timer in `~/.config/systemd/user/` (catches up after downtime, randomized by up to 1h) |
| macOS | LaunchAgent `~/Library/LaunchAgents/com.github.rsstdd.maintain.plist`; output goes to `~/.local/state/maintain/scheduled.log` |
| WSL without systemd | Windows Task Scheduler job running `wsl.exe -d <distro> -- maintain --unattended` |

The schedule runs the installed binary with the `PATH` you had at install time, so install with `cargo install --path .` first. On Linux, user timers only fire while you're logged in unless you run `loginctl enable-linger`. On WSL, the timer only fires while the distro is running.

`maintain schedule status` checks the installed schedule and exits `0` when it's healthy, `1` when it's missing, disabled, has drifted, or the latest maintain run failed, and `2` when the scheduler can't be asked. It shows:

- **State**: whether the scheduler has the job loaded and enabled.
- **Next run, last attempt, last result**: as the scheduler reports them. launchd doesn't report run times, so those show as unavailable.
- **Executable and PATH**: what the schedule runs, compared with the `maintain` you ran status from and your current `PATH`. A difference is drift; run `maintain schedule install` again to update it. Task Scheduler doesn't store a `PATH`.
- **Frequency**: drift only when `schedule.frequency` is set in the config, so a schedule installed with `--every` isn't flagged.
- **Latest run**: when it ran, whether it failed, which tasks failed and the warnings it found. "No run recorded yet" doesn't fail the status.
- **Logs**: `journalctl --user -u maintain.service` (systemd), the agent's log file (launchd), or the task's History tab in Task Scheduler (WSL). `maintain last` and `maintain history` show run details.

Scheduled runs send a desktop notification when something fails or needs attention (notify-send on Linux, Notification Center on macOS, a Windows toast on WSL).

### sudo for scheduled runs

A scheduled run can't type a password. `maintain sudoers install` writes `/etc/sudoers.d/maintain`, which allows exactly the commands maintain runs, with the same paths and arguments, and nothing else. The file is checked with `visudo -c` before it's installed. See it first with `maintain sudoers print`, and remove it with `maintain sudoers remove`. Re-run `install` after maintain or your installed tools change.

Steps whose arguments are only known at run time (removing specific old snap revisions) aren't covered, so they only happen when you run maintain yourself.

## History

Each run is saved to `~/.local/state/maintain/runs/` (or `$XDG_STATE_HOME/maintain/runs/`). The last 50 are kept.

```sh
maintain last            # the most recent run (--json for the raw record)
maintain last --log      # its full command output
maintain history -n 20   # one line per run
```

### What changed

Before and after each update task, maintain lists what that package manager has installed (`dpkg-query`, `rpm`, `pacman -Q`, `brew info --installed`, `npm ls -g`, `cargo install --list` and so on; all read-only, no sudo), and saves the difference with the run. The run summary shows a count per task and the first changes:

```
Changes
  apt
    openssl 3.0.13 → 3.0.15
    + linux-image-6.8.0-51-generic 6.8.0-51.52
```

To answer "what changed, and when?" later:

```sh
maintain changes                                # the last 7 days
maintain changes --since 30d --package openssl  # when did openssl change?
maintain changes --json
```

If a listing fails, the task still runs and its changes show as unavailable, with the reason. Scheduled-run notifications include how many packages changed.

Each run's full command output is saved next to its record as `run-<time>.log`, readable only by you (`0600`) and pruned along with the run. A log stops at 10 MiB. With `--verbose`, output goes to the terminal instead and the log notes that.

## WSL notes

WSL adds Windows folders such as `/mnt/c/...` to `PATH`, so a plain lookup can find Windows programs like a Windows `npm`. Inside WSL, maintain only looks for Linux tools outside `/mnt/<drive>/`, and only looks for Windows tools (`winget.exe`, `wsl.exe`, `powershell.exe`) inside it.

Windows checks and tasks run through `powershell.exe` as your Windows user, without admin rights. The checks only read; together they add a few seconds to `maintain doctor`, run alongside the other checks.

If a Windows health probe cannot run or returns incomplete output, `doctor` reports a warning instead of treating the missing results as healthy.

## Config

Optional, at `$XDG_CONFIG_HOME/maintain/config.toml` (default `~/.config/maintain/config.toml`, on macOS too). Use `--config <path>` to point elsewhere. Task names from any platform are accepted, so one file can be shared across machines.

```toml
notify = "failure"          # always | failure | never (default: failure when scheduled, never by hand)
disk_warn_percent = 85
stale_after_days = 14
docker_volume_warn = 50
history_keep = 50

release_age_days = 3        # dev tools skip releases younger than this (0: off)
npm_ignore_scripts = true   # npm global updates run no install scripts

[schedule]
frequency = "weekly"        # daily | weekly | monthly

[managers.docker-prune]
enabled = false

[managers.winget]
enabled = true              # always include Windows apps on WSL

[managers.uv-cache]
steps = [["cache", "clean"]]  # tasks that run as root (apt, snap, journal...) can be turned off, not changed

[[custom]]
name = "tldr"
program = "tldr"
group = "dev"               # updates (default) | dev | cleanup | windows
steps = [["--update"]]
# enabled = true, windows_side = false are the defaults; custom tasks can't use sudo
```

## Security

maintain runs unattended and sometimes as root, so it's built so that nothing your user account can write decides what runs as root, and text from other programs is never run as code.

- **sudo only for root-owned programs.** Tasks that need sudo, and `sudo` itself, are found only in `/usr/sbin`, `/usr/bin`, `/sbin`, `/bin` and `/snap/bin`, whatever your `PATH` says, and only if the program and every folder above it are owned by root and writable only by root. A copy found only somewhere else (say a fake `apt-get` in `~/.local/bin`) is skipped with the reason. `maintain doctor` warns when such a copy comes first on your `PATH`.
- **A tight sudoers rule.** `maintain sudoers install` allows exactly the commands maintain runs and refuses programs that aren't root-owned. `maintain doctor` warns if the installed rule allows anything more.
- **The config can't widen root.** It can turn tasks that run as root off, but not change their steps, and custom tasks can't use sudo. maintain refuses a config file or folder that another user owns or can write.
- **Private run state.** The state and history directories are owned by your user and restricted to that user (`0700` directories); lock and run history files use `0600`. maintain tightens permissions on owned paths and refuses symlinks, paths owned by another user, or filesystems that cannot enforce private permissions.
- **Dev tools wait for releases to settle.** npm and uv tools skip releases under 3 days old, and npm runs no install scripts; see [Tasks](#tasks). Scheduled runs install only dev tools that can do this, and report the rest.
- **Windows system programs at fixed paths.** `powershell.exe`, `wsl.exe` and `schtasks.exe` are used only from `C:\Windows\System32`, which needs admin to change. `winget` and `store.exe` live in your own `WindowsApps` folder by design.
- **Untrusted text stays text.** Notifications get their text as data, never as part of a script, and control characters in findings (from process, container or app names) are replaced before they're printed. `maintain last --log` drops terminal escape sequences from saved output before printing it.

## Logging

| Variable | Default | Purpose |
| --- | --- | --- |
| `MY_LOG_LEVEL` | `info` | Log filter (`error`, `warn`, `info`, ...) |
| `MY_LOG_STYLE` | `auto` | Color output (`always`, `auto`, `never`) |
