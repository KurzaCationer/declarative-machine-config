# Use a read-only drift monitor with native zero-dependency tray icons

Out-of-sync visibility is provided by a lightweight read-only background check paired with a built-in native desktop tray icon (Win32 on Windows 11, pure-Rust D-Bus `StatusNotifierItem` on Arch Linux) plus machine-readable CLI status output for bars and shell prompts. Keeping background checks strictly read-only avoids unexpected `sudo`/UAC prompts or mid-session disruption, and using D-Bus SNI instead of GTK/libappindicator preserves a zero-external-library single binary on minimal Arch Linux systems.

## Considered Options

- **Background auto-sync daemon**: Eliminates manual `sync` invocations, but risks breaking active development or gaming sessions and struggles cleanly with interactive elevation and merge conflicts.
- **Cross-platform GUI tray toolkit (GTK3 / Electron / Tauri)**: Requires system C libraries or heavy runtimes that break single-binary deployment on fresh or minimal Arch installs.
- **Shell-prompt indicator only**: Works well in terminals, but fails to surface **Drift** visibly on desktop-first workflows (especially Windows 11).
