# maintain

Runs routine package-manager upkeep with a progress bar:

- **Homebrew**: `update`, `upgrade`, `upgrade --cask`, `missing`, `cleanup`, `autoremove`, `doctor`
- **apt-get**: `update`, `upgrade -y`, `dist-upgrade -y`, `autoremove -y`, `autoclean`

A package manager that isn't on `PATH` is skipped. A failing step is logged and the rest still run. apt-get runs through `sudo` unless you are already root, so expect a password prompt.

## Install

```sh
cargo install --path .
```

Requires Rust 1.85 or newer.

## Logging

| Variable        | Default  | Purpose                                   |
| --------------- | -------- | ----------------------------------------- |
| `MY_LOG_LEVEL`  | `info`   | Log filter (`error`, `warn`, `info`, ...) |
| `MY_LOG_STYLE`  | `always` | Color output (`always`, `auto`, `never`)  |
