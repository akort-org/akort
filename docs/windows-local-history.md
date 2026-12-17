# Windows local history

The optional history bridge reads an existing T3 Code database; it does not import or write conversations. The normal daemon-backed desktop continues to use its Akort state and workspace. The history view requires Node.js 22.13 or newer on `PATH`, with `node:sqlite` available, and a compatible T3 `statev2.sqlite` database.

From the repository root, with Rust, MSVC build tools, `protoc`, and the .NET Framework C# compiler installed, build the binaries and launcher in PowerShell:

```powershell
cargo build --locked -p akort-daemon -p akort-desktop --bins
& "$env:WINDIR\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe /out:scripts\windows\Akort.exe /reference:System.Management.dll /reference:System.Windows.Forms.dll scripts\windows\AkortLauncher.cs
.\scripts\windows\Akort.cmd
```

The launcher expects the debug binaries in `target\debug` and the bridge beside the launcher source. It starts or verifies an authenticated daemon on `127.0.0.1:50051`, then opens `akort-desktop.exe` with the bridge. `Akort.exe --check` checks or starts the daemon without opening the desktop. The launcher and bridge can be used from any working directory, but must remain in this repository layout.

Set `AKORT_STATE_DIR` and `AKORT_CHAT_WORKSPACE` to override the default `%LOCALAPPDATA%\Akort\state` and `%LOCALAPPDATA%\Akort\workspace` directories. Set `AKORT_PORT` to change the loopback port. Set `T3_HISTORY_DIR` to the directory containing `statev2.sqlite`; it defaults to `%USERPROFILE%\.t3\userdata`. Set these variables before launching; the daemon and desktop inherit their environment. Existing daemon-backed usage without history remains available through `scripts\Launch-AkortWindows.cmd` as described in the README.

Select a history thread to populate the native control panel. Tree shows the thread hierarchy in Canvas or Outline, and Grid lists the same threads. Plan provides Plan DAG and Plan Tree views with status colors, zoom, pan, fit-to-view, Hide done, and status and kind filters. Selecting a node opens its inspector with ownership, inputs, outputs, spec, notes, and status details; findings and decisions are listed with the plan. PRs, Needs you, and Details show linked pull requests, unresolved requests, and thread metadata and todos when available. Use `Akort.exe --t3-thread <id>` to open a thread by its T3 ID. Older histories can show conversation data without the optional `fork/orchestration.sqlite` plan and todo database.

To package the launcher outside the source tree, put `Akort.exe` beside `target\debug` and copy `history.cjs` and `workspace.cjs` into a sibling `AkortBridge` directory. Keep the desktop and daemon executables in `target\debug`.

The desktop invokes the bridge with `node --disable-warning=ExperimentalWarning history.cjs --stdin` and sends one JSON request on stdin. `projects` lists projects, `list` pages through thread summaries, and `messages` pages through transcript messages. List and message queries return an extra row to signal another page. `workspace` accepts a thread ID and offset and returns scoped thread relationships, a continuation flag, and panel sections on the first page. Its page 0 response also includes `plans`, with DAG plan metadata, nodes, dependency edges, findings, and decisions, plus any thread step plan. Later pages return an empty `plans` array. The bridge opens databases read-only and uses read transactions. It returns a nonzero exit status on errors.
