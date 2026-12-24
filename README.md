# dmc

Declarative Machine Config (`dmc`) is a single-binary cross-platform CLI for keeping Arch Linux and Windows 11 machines converged with declarative packages, dotfiles, and OS settings stored in a git **State Repository**.

See [docs/design.md](docs/design.md) for architecture and CLI details, [GLOSSARY.md](GLOSSARY.md) for canonical terminology, and [examples/](examples/README.md) for runnable **State Repository** examples covering every config feature.

## Background Drift Indicator (`dmc tray`)

Manage the read-only desktop tray icon and background drift checks under `dmc tray`:

- `dmc tray` — run the native tray icon (`--once` prints current status JSON and exits)
- `dmc tray install [--interval-minutes <N>] [--dry-run]` — register login autostart
  - **Windows 11**: creates `%APPDATA%\Microsoft\Windows\Start Menu\Programs\Startup\dmc-tray.lnk` (no Task Scheduler or `schtasks.exe`); run `dmc tray` to start it immediately or sign out and back in
  - **Arch Linux**: installs XDG autostart (`dmc-tray.desktop`) and `systemd --user` timer (`dmc-drift-check.{service,timer}`)
- `dmc tray uninstall` — remove registered autostart (and any legacy Windows Task Scheduler XML files)
- `dmc tray check` / `status` / `pause` / `resume` / `render --target <linux|windows>`

## Windows Defender & Unsigned Builds

Release binaries are intentionally unsigned (code signing is out of scope; see [ADR 0006](docs/adr/0006-unsigned-windows-hardening-and-tray-only-autostart.md)). Neither `dmc` nor `scripts/install.ps1` modifies Windows Defender exclusions automatically.

`dmc` avoids known Defender behavioral/static triggers directly (PE version metadata and `asInvoker` manifest, native Win32 Registry APIs instead of `reg.exe`, Startup-folder shortcut instead of Task Scheduler/`schtasks.exe`, and no PowerShell download-cradle bootstraps).

If an unsigned build (especially a nightly) is still flagged by Windows Defender on your machine:

1. Restore `dmc.exe` from **Windows Security → Protection history** (or reinstall).
2. Optionally add a manual **single-file** exclusion for `%LOCALAPPDATA%\Programs\dmc\bin\dmc.exe`. Avoid excluding the entire `bin` folder, `%LOCALAPPDATA%\dmc` (**Local State**), or `%USERPROFILE%\.dmc\repo` (**State Repository**).

If upgrading from an older version that used `dmc monitor install` on Windows, run `dmc tray uninstall` to remove legacy XML files, then delete any remaining `dmc-drift-check` / `dmc-tray` entries in Task Scheduler (`taskschd.msc`).
