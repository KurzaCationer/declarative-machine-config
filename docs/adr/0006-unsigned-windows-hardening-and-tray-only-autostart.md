# Harden unsigned Windows binaries and use tray-only Startup autostart

Windows releases remain unsigned (code signing is out of scope), and neither `dmc` nor its bootstrap script will ever modify Windows Defender exclusions programmatically. Instead, `dmc` minimizes behavioral and static AV triggers directly—embedding Windows PE metadata and an `asInvoker` manifest, replacing `reg.exe` subprocesses with native Win32 Registry APIs, removing PowerShell download-cradle bootstraps for `scoop` and `choco`, and consolidating background **Drift** monitoring under `dmc tray` where Windows autostart uses only a Startup-folder `.lnk` shortcut (`IShellLinkW`, `SW_SHOWMINNOACTIVE`, `FreeConsole()`) rather than Task Scheduler or `schtasks.exe`.

## Considered Options

- **Authenticode code signing (SignPath OSS / Microsoft Trusted Signing)**: Eliminates unsigned-binary reputation penalties, but adds external certificate/CI overhead that is out of scope for a personal/power-user tool.
- **Programmatic Windows Defender exclusion (`Add-MpPreference`)**: Violates unprivileged bootstrap ([ADR 0005](./0005-unprivileged-main-with-batched-elevation.md)), weakens security on user-writable `%LOCALAPPDATA%` paths, and itself triggers Defender tamper/defense-evasion alerts.
- **Windows Task Scheduler (`schtasks.exe` or `ITaskService` COM)**: Triggered `Behavior:Win32/Persistence.A!ml` on unsigned `%LOCALAPPDATA%` binaries and flashes console windows on periodic runs of a console-subsystem binary.
- **Separate GUI-subsystem `dmc-tray.exe` binary**: Eliminates even the brief login console blink, but breaks single-binary distribution ([ADR 0001](./0001-rust-single-binary-native-dotfiles.md)).

## Consequences

- On Windows, background **Drift** checks run exclusively inside `dmc tray`; Linux continues to install both XDG autostart (`dmc-tray.desktop`) and `systemd --user` timers under `dmc tray install`.
- Users who run unsigned nightly builds and still encounter a Defender false positive can optionally add a manual single-file exclusion on `%LOCALAPPDATA%\Programs\dmc\bin\dmc.exe`.
- `scoop` and `choco` **Providers** never auto-bootstrap and are omitted from `dmc doctor` unless installed on `PATH` or declared in the active **Machine** manifest.
