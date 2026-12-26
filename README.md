# KamkmDirStat

A desktop app for Windows, Linux and macOS that shows what is using the disk, in the style of WinDirStat: a size-ordered folder list and a cushion treemap coloured by file type. It works on this computer or on an SSH server. It can also monitor CPU, memory, GPU, network and processes live, and end processes.

## Run

Download the package for your system from the [releases page](https://github.com/Kamkmgamer/KamkmDirStat/releases).

- **Windows** 10 or 11 (x64): run `KamkmDirStat-windows-x64-setup.exe`. The wizard installs the app for you alone, or for all users after administrator approval, adds it to the Start menu and, if you choose, the desktop, and adds an uninstaller to **Settings > Apps**. Uninstalling offers to remove the background indexer and to delete your settings, history and saved scans. To run without installing, download `KamkmDirStat-windows-x64-portable.exe` instead. Windows OpenSSH is needed only for SSH servers. The installer is not code-signed, so SmartScreen may warn before it runs: choose **More info**, then **Run anyway**.
- **Linux** (x64 or ARM64): on Debian, Ubuntu 22.04 or newer and their derivatives, open `KamkmDirStat-linux-*.deb` with your software installer or run `sudo apt install ./KamkmDirStat-linux-x64.deb`. On Fedora, openSUSE and other RPM distributions, use `KamkmDirStat-linux-*.rpm` (`sudo dnf install ./KamkmDirStat-linux-x64.rpm`). Both install the keyboard and Wayland libraries the app needs, a Vulkan driver when one is available, and Python 3, which monitoring this computer uses, and add KamkmDirStat to the applications menu. On other distributions, unpack `KamkmDirStat-linux-*.tar.gz` and run `./kamkmdirstat`; `INSTALL.txt` in the package lists the libraries and explains how to add it to the applications menu. Without a Vulkan driver the app draws in software.
- **macOS** 11 or newer (Apple Silicon and Intel): open `KamkmDirStat-macos-universal.pkg` and follow the installer, which puts KamkmDirStat in Applications. Or open `KamkmDirStat-macos-universal.dmg` and drag the app to Applications. Neither is notarized, so the first time macOS blocks it: open **System Settings > Privacy & Security** and choose **Open Anyway**. With the installer this is needed only for the installer itself; an app dragged from the disk image needs it once too, or run `xattr -dr com.apple.quarantine /Applications/KamkmDirStat.app`.

On Linux and macOS the local choice is called **This computer** and **This Mac**; the steps below apply the same way.

**This PC** and **SSH server** are two tabs rather than a choice between two machines. This PC is monitored from the moment the app starts, and connecting to a server adds a second monitor beside it. Switching tabs only changes what is shown: the machine you are not looking at keeps monitoring, keeps recording its history and keeps its scan, and is as you left it when you switch back.

### Explorer

Browse files without starting a scan. Switch between **List** and **Grid** at the bottom right of Explorer or press **Ctrl+Shift+1** and **Ctrl+Shift+2**. Click a column heading to sort. **Settings → Explorer** controls local thumbnails.

Hold **Ctrl** and scroll the mouse wheel over the files, or press **Ctrl+Plus** and **Ctrl+Minus**, to resize items. Explorer uses **List** from 70% to 100% and **Grid** from 115% to 225%. The minus and plus buttons beside the view controls do the same. Click the percentage or press **Ctrl+0** to reset to List at 100%.

Explorer and Storage update automatically when you connect or eject a drive. Tabs on a disconnected drive return to Home. Other tabs and the scan selections for drives still connected stay in place.

- **Ctrl+T** opens a new tab at Home with independent history. An SSH tab starts in the server account’s home directory, falling back to the server root. Middle-click a folder or press **Ctrl+Enter** to open that folder in a new tab.
- **Ctrl+Tab** cycles tabs, **Ctrl+W** closes a tab, **Ctrl+L** edits the address and **Ctrl+F** filters the folder. Use Alt+Left, Alt+Right and Alt+Up to navigate.
- On Windows, double-click a plain folder shortcut (`.lnk`) to browse its target in the app. Shortcuts to programs still require confirmation.
- **Ctrl+Shift+F1** through **Ctrl+Shift+F4** save four local Explorer macros. **Ctrl+F1** through **Ctrl+F4** reopen the saved folder and reapply its filter, sort order, layout and zoom. Manage the slots in **Settings → Explorer**.
- **Ctrl+Shift+T** reopens a recently closed tab with its navigation history. Each machine keeps up to 20 closed tabs during the session. **Settings → Explorer → Remember folder views** saves the layout and zoom of up to 128 local folders.
- Press **F6** to show a second local folder. Select a folder before pressing F6 or right-click it and choose **Open in second pane**. The arrows on the transfer buttons indicate the destination. **Swap** makes the other folder the main pane. Local listings follow directory changes while Explorer is visible. Press **F5** to refresh both panes manually.
- Right-click a selection for **Analyze folder**, **Pin folder**, **Rename**, **Copy path** and **Move to trash**. **Ctrl+Shift+C** copies paths. Select several files and press **F2** to preview a rename pattern. For example, `Trip-{n}` produces `Trip-01.jpg` and `Trip-02.jpg`. Use `{name}` for the original name without its extension. Explorer checks the destination names before it begins.
- **Ctrl+C**, **Ctrl+X** and **Ctrl+V** work on local files and folders. Windows shares file selections with the system clipboard. Other platforms use the app clipboard. Drop files from another app onto a local folder, tab or pane to queue a copy. The eject button beside a removable Windows drive asks Windows for safe removal. Windows can refuse if the device is busy.
- Pause, resume or cancel local transfers in Explorer. Copies preserve ordinary file contents and modification times. They stop if they encounter links, unsupported files or existing destinations. Custom permissions and alternate data streams are outside the copy scope. Moves require the same filesystem. Cancelling leaves completed items in place.
- **Ctrl+Z** and **Ctrl+Y** undo and redo the last 16 local file operations, one item at a time. This covers copies, moves and renames. Undoing a copy moves the unchanged copy to the system trash. Restore deleted files through the system trash.
- Double-click or press **Space** on a local image to view it. Left and Right step through pictures, + and − zoom, and 0 fits the image. On Windows and macOS, supported audio and video open in the built-in player. Space toggles playback, Left and Right seek, Up and Down adjust volume, and M mutes. Press **Esc** to return to the folder. Codec support depends on the system. **Open externally** uses the default app. Linux uses the system player for audio and video.
- SSH listings do not fetch media for thumbnails. Choose **Download copy** to save a temporary local file.
- Use your mouse’s Back and Forward buttons anywhere in the window to revisit pages, Settings sections and machines. Explorer and Storage follow the active folder history first. In the media viewer, the buttons move to the previous or next item.
- The toolbar shows clipboard and file operation results beside the action you used.

### Player

On Windows and macOS, **Q** opens the queue for audio and video in the current folder view. **P** and **N** move between files. **R** cycles between stopping after the queue, repeating the queue and repeating one file. Use **F** for fullscreen. **Esc** closes the open panel, exits fullscreen or returns to the folder.

- **J** and **L** jump ten seconds. **0** through **9** seek to a percentage of the duration. Use **,** and **.** to step through video frames.
- **[** and **]** adjust playback speed from 0.25× to 3×. **=** returns to 1×. Press **B** at the start and end of a passage to loop it, then once more to clear the loop.
- **V** opens subtitles and tracks. Load a UTF-8 SRT or WebVTT file and adjust synchronization in 100 ms steps. The playback panel also offers fit and crop modes.
- With FFprobe and FFmpeg on the system PATH, the tracks panel can read chapters, extract text subtitles and switch audio tracks in compatible local videos. Switching audio prepares a temporary MP4 with the selected audio encoded as AAC. It requires free disk space, an MP4-compatible video stream and a source up to 8 GiB. Closing the player cancels preparation and leaves the original file unchanged.

### This PC

After a local scan, open **Storage → Insights**. **Scan timeline** compares files by path and size across up to eight scans of the same folders. A rename appears as a removal and an addition. Changes that preserve the file size are invisible to this comparison. The default history lasts until you quit. Enable **Settings → General → Keep scan history after quitting** to retain paths and sizes for future scans on this computer. Turning the setting off leaves previous saved scans intact.

**Exact duplicates** reads candidate files and verifies their contents byte for byte. The estimate accounts for hard links and reports logical bytes. Review the files before deciding what to keep. This check leaves files in place.

Choose **This PC**, then under **Open** choose the disk usage scan, the live activity monitor, or both. Tick one, some or all drives, or enter one folder to scan instead. Fixed drives are ticked at first; removable, network and optical drives are not. Nothing leaves the computer. Scanning or monitoring this PC happens beside anything already running on a server.

Local sizes are file sizes, as in Explorer. Junctions, symbolic links and volumes mounted in a folder are not followed, so nothing is counted twice through them.

**Run as administrator for fast scans of whole NTFS drives.** **Restart as administrator**, under **Scan**, opens the app again with administrator rights after Windows asks for approval; results in the current window are closed. The app then reads the drive's master file table (MFT) directly in large sequential reads instead of opening every folder. On a test system drive with 3.5 million files this took about 10 seconds, against about 75 seconds listing folders. Reading the table also sees folders that are closed even to administrators, such as `System Volume Information`, and counts each hard-linked file once, at its first name, so totals are close to the drive's used space. The footer says "read from the NTFS file table" when this was used.

Without administrator rights, for folders rather than whole drives, and for other file systems, the app lists folders instead and says how to get the faster scan. Listing counts hard-linked files at each of their names, so a whole system drive can total more than its used space, mostly because of `C:\Windows\WinSxS`, and folders Windows does not let you read are marked incomplete.

### SSH server

Use **Settings → SSH** to manage saved connection details and scan preferences. In the connection form, type a profile name or hostname and press **Tab** to accept the suggestion, or pick a profile from the dropdown. Choose **Connect** to use it. Activity shows the saved profile name. Hover over it to see the address. If no profile can be identified, Activity shows the address directly. Profiles exclude passwords, passphrases and private key paths.

After connecting, enable **SFTP file transfers** for that connection in **Settings → SSH**. In the server panel, enter an absolute remote file path, including the file name, then choose **Upload** or **Download** and select the local file or destination. Both actions require a new destination name. A failed upload can leave a partial file on the server. SSH Explorer remains read-only.

Choose **SSH server**. Enter an SSH config alias or hostname and an absolute remote path. Leave the username and port blank to use the values from your SSH config. The default authentication mode uses keys loaded in the SSH agent and unencrypted `IdentityFile` keys from your config. You can also choose password or a specific private key with its passphrase.

Connecting does not stop this PC's monitor and does not discard its scan. Each machine keeps its own monitor, its own history, its own scan and its own folder; switching tabs brings the other one back as it was.

Under **Open**, choose the disk usage scan, the live activity monitor, or both. Select **Connect**. A server whose host key you already trust, in `~/.ssh/known_hosts` or through **Always trust**, connects at once. Otherwise the app asks first: **Trust once** connects this time, and **Always trust** also saves the key, with the host name hashed, in `known_hosts` beside the app settings. If a server presents a different key from the one trusted, the app warns before connecting. Credentials are not saved and an agent never signs an authentication request until after the host key is checked.

The report appears when the remote scan is complete. Click a folder in the list or the map to open it, use the path at the top to go back up, and hover over the map to see what each block is. Switch back to **This PC** at any time: the server scan, and the server monitor, carry on in the background.

### Map, search and opening files

The storage map labels each folder with a band across its top, such as `Users\ (120.8 GB)`, and puts its contents below; large files show their names too. **Names** in the map's title bar turns the labels off. Click a block to open its folder. The arrows in the map's title bar go **Back**, **Forward** and **Up** a folder. Alt+Left and Alt+Right, Alt+click and Alt+right-click, and the mouse's back and forward buttons go back and forward too, and Backspace or Alt+Up goes up.

The folder list, the map, the search results and opening files all belong to the tab selected in the panel on the left, so browsing the server's folders leaves this PC's scan untouched, and the other way round.

Double-click a file in the list or the map to open it with its usual program, or right-click for **Open with…** (Windows), **Show in Explorer** (Finder, or the file manager) and **Copy path**. Programs and scripts, such as `.exe`, `.bat` or `.sh` files, are run only after you confirm. On an SSH server, pictures, videos and music can be opened too: after you confirm, the file is copied over SFTP to a temporary folder on this computer and opened there. Other server files stay on the server.

Type in the search box, or press Ctrl+F, to search every file and folder in the scan. Matching is fuzzy: the letters you type must appear in order, so `pkgjsn` finds `pnpmPkgJson.ts`, and whole words and word starts rank first. Several words must all match. **All**, **Folders**, **Images**, **Videos**, **Audio**, **Documents** and **Archives** narrow the list, as does the list of extensions, largest first. With nothing typed, the largest files are listed. Double-click a result to open it, or use the arrow at its end to show it in its folder. Esc returns to the folder list.

Searching a scan of a million files takes well under a tenth of a second. The search index is kept on disk with the scan and leaves memory when you stop searching. On SSH servers the scan itself is searched on the server, so only the results cross the network.

### Deleting files and cleaning up

In a finished scan of this PC, right-click a file or folder for **Move to Recycle Bin** (Trash on macOS and Linux) or **Delete permanently**, or select its row and press Delete (Shift+Delete for permanently). The app asks first. What is deleted leaves the list, the map and search results straight away, and the folders above it shrink, without scanning again. A scanned drive or folder itself, anything reached through a junction or link, and files on SSH servers are never deleted.

**Clean up**, beside the search box, lists what the scan holds that programs download or build again, sized and grouped, in place of the folder list:

- `node_modules`, Rust `target` folders, `.next`, `.nuxt`, `.svelte-kit`, `.turbo`, `.parcel-cache` and `.angular` folders, and Python virtual environments, in projects anywhere in the scan except programs' and the system's own folders
- Worktrees of T3 Code, Codex, Cursor, Conductor, Claude Code and other coding agents that have no changes, are on a branch and were not used for 3 days (their branches stay), and worktrees whose repository no longer lists them
- Package caches (npm, pnpm, Yarn, bun, Go, Cargo, uv, pip, Gradle, Maven, NuGet, Deno, Composer, pub, Homebrew, CocoaPods, Electron), build and editor caches (Go, Bazel, ccache, sccache, JetBrains, VS Code, TypeScript), Xcode data and Android emulators that are not running, browser caches and browsers downloaded for tests, and downloaded AI models (Hugging Face, Ollama, LM Studio, PyTorch)
- Temporary files, crash dumps, installers in Downloads unchanged for 30 days, Docker's build cache and unused images (never volumes or containers), and the Recycle Bin

Caches are looked for in your user folder, so scan the drive or folder that holds it to see them. Choose items, or **Recommended** for everything without a warning, then **Clear**. Cleared items are deleted permanently rather than moved to the Recycle Bin, since that would free nothing. A folder nothing has open is renamed to `.kamkm-deleting-…` beside where it was and deleted in the background, so clearing, or deleting a folder permanently, finishes at once even with hundreds of thousands of files; the space comes free as the files go, and deleting carries on the next time the app starts if it was closed first. Expand an item to see each folder and show it in Explorer.

### Searching every drive (Windows)

The search box also searches every drive in and plugged into this PC, without a scan: with no scan open it searches all drives, and after a scan **This scan** and **All drives** switch between the two. Each drive gets an index of every file and folder name, which is saved and reused, so it is made only once. The bar under the filters shows each drive's index:

- **live**: the app runs as administrator, so the index of an NTFS drive is read straight from its file table (seconds, even for millions of files) and then kept current from the drive's change journal. Files created, renamed, moved or deleted show up within a second, also after the app was closed for a while.
- **read … ago**: without administrator rights, or on drives that are not NTFS, the index is made by reading every folder, like a scan. It is read again after a day, or when you click **Refresh**. A drive's first index can be searched while it is being made.

**Restart as administrator** turns snapshots into live indexes for as long as the window is open. **Set up background indexer** does so permanently: after Windows asks for administrator approval, the app is copied to `Program Files\KamkmDirStat Index` and runs as a Windows service under the system account. The service keeps live indexes of every drive and answers searches over a named pipe that only you and administrators can open, so the app searches instantly without administrator rights. Because it reads drives directly, its results include the names of files in every account's folders on this PC. Its indexes are kept in the system account's own folder, which other users cannot open. **Update background indexer** appears when the app has changed since it was set up, and **Remove background indexer** deletes the service, its copy and its indexes.

The app's own indexes are kept in `%LOCALAPPDATA%\KamkmDirStat\drives` and leave memory five minutes after the last search. An index takes about 20 bytes plus the name per file, roughly 150 MB for a drive with four million files.

## Activity monitor

Use **Pause charts** to inspect the last minute while sampling continues. Under **Settings → General → Chart smoothing**, choose **Raw**, **Balanced** or **Smooth** for new points. Existing points keep their values. Select a process name to start CPU and memory charts for that process. The panel also totals reported processes with the same name. On a partial process list, those totals cover only the reported entries.

Open **History** to select a time range. The **History source** picker identifies the computer being charted and whether it is currently being monitored. It can show a different machine from the main workspace. The GPU tab appears when the selected period contains GPU utilization readings, including measured 0% values. When there are no readings, a previously selected GPU chart switches to CPU.

The **Activity** tab (Ctrl+2) shows CPU, memory, GPU and network use. The charts refresh every second by default and always show the last minute. The lines smooth rapid fluctuations, and hovering shows the plotted values. The numeric readouts show the latest readings. Below are per-core CPU use, a memory breakdown (used, cache and free, plus swap), each GPU, each network interface, and the busiest processes by CPU and memory. The Processes section updates at most every 2 seconds (averaging CPU use over the interval) so rows stay readable and clickable even at faster refresh rates such as 0.1 seconds. Filter the process list or sort it by any column. Choose a machine in the panel on the left. The other machine keeps monitoring in the background.

On this PC the monitor uses the same system information as Task Manager. Memory is split into in use, standby (cached file data) and free, with the commit charge below. GPU use comes from the Windows GPU performance counters, which cover NVIDIA, AMD and Intel graphics; `nvidia-smi` adds temperature and power when installed. Process memory is the private working set, as in Task Manager.

On an SSH server, the monitor runs Python 3 over its own SSH connection and reads `/proc`, so it needs a Linux server. GPUs are read with `nvidia-smi` for NVIDIA cards and from sysfs for AMD cards. Nothing is installed or written to disk.

The monitor stops when you select **Stop monitoring**, start again, or exit the app. On Windows, closing the window hides it in the notification area and monitoring and history keep running; click the icon to bring the window back, or right-click it and choose **Exit** to quit. Starting the app again while it runs in the background reopens the existing window. Switching between **This PC** and **SSH server** does not stop either monitor: both keep sampling, both keep their own history and their own process list, and the numbers are waiting when you switch back.

Select **Settings → Appearance → Customize layout** to change the layout. Drag a section by its handle to move it, or drag any edge or corner to resize it on a grid of 12 columns. The other sections adjust so no gaps are left: those in the same row shrink or widen, sections that no longer fit move to a row of their own, and a section taller than its neighbours has the next sections stack up beside it. Dragging an edge past the opposite one grows the section the other way. Hold Shift while resizing to change only that section. From the keyboard, the arrow keys move the focused section's handle and Shift with the arrow keys resizes it. Hidden sections are listed in the bar at the top, and **Reset** restores the default. The layout is saved with the other settings.

On this PC, what you can change depends on whether the app runs as administrator:

- **Any user** can end their own processes. **End** asks the program's windows to close, as Task Manager's End task does, so it can save its work; programs without a window must be force-ended. **Force end** stops the process immediately.
- **As administrator** you can also end other users' processes and **Free cache**, which writes modified memory to disk and clears the standby list. Windows frees standby memory by itself whenever programs need it, so this is rarely needed. Select **Restart as administrator** on the Activity tab to reopen the app with administrator rights; current results are not kept.
- Windows' own critical processes, and the processes running this app and its window, cannot be ended.

On an SSH server, what you can change depends on the account:

- **Any account** can end its own processes. **End** sends SIGTERM so the program can save its work; **Force end** sends SIGKILL.
- **root, or a sudo user**, can also end other users' processes and **Free cache**, which writes pending data to disk and clears the page cache (`drop_caches`). Linux frees cache by itself when programs need memory, so this is rarely needed.
- If sudo needs a password, the app asks for it each time and passes it to `sudo` on the server for that action only. It is never saved. Sudo access is detected only for members of the `sudo`, `wheel` or `admin` groups, so that ordinary accounts do not cause sudo to report "not in sudoers".

Every action asks for confirmation. On servers, init, kernel threads and the processes running the monitor session cannot be ended. A process is only ended if its start time still matches, so a PID reused by a new process is left alone.

## Settings

Select the sliders in the title bar or press **Ctrl+,** (⌘, on macOS).

Press **Ctrl+K** to find an app command. Type part of its name, use the arrow keys to choose a result and press **Enter**. Change app shortcuts in **Settings → Shortcuts**. Clipboard, editing and Explorer shortcuts are reserved.

**General → Restore local session** reopens local folders and filters after quitting. It is off by default. On Windows, turn off **Close to system tray** to quit when you close the window. **Frame rate** displays the most recent active presentation rate on supported renderers. It uses compositor timestamps and leaves the app idle when the view is still.

**General** controls startup at sign-in, the renderer and refresh intervals. Startup is per user and off until enabled. macOS login registration requires a packaged app on macOS 13 or newer. **Balanced** is the default performance profile. The profiles adjust how often Activity and live History refresh. The renderer, background recording and alerts have independent settings.

| Performance profile | Activity | Live History |
| --- | ---: | ---: |
| Power saver | 5 s | 10 s |
| Balanced | 1 s | 5 s |
| Performance | 0.1 s | 0.1 s |

Select a profile to apply both rates immediately. Drag either slider or use the arrow keys to adjust it from **0.1 to 10 seconds** in 0.1-second steps. A combination outside the presets appears as **Custom**. You can switch to a preset and return to Custom later, even after restarting.

**Auto** lets Rune use hardware acceleration where available. Use **Restart now** to apply a renderer change and reopen local tabs. CPU mode can still use graphics hardware for video. GPU mode requires a compatible adapter. If GPU startup fails, set `RUNE_CPU_FIRST=only` to open the app and change the setting back.

**Updates** checks the project’s public GitHub releases on launch and daily in tagged builds. The default is **Notify**. Choose **Off** for manual checks or **Automatic** to install newer stable releases in the background on Windows x64 and portable Linux x64 or ARM64. The updater checks the asset size and SHA-256 digest reported by GitHub before replacing the executable. A writable install folder is required. The new executable takes over with a brief restart and restores the active view, local Explorer tabs and filters. Choose **Later** in Updates to postpone. The app defers restarting during scans, active SSH sessions, playback and editing. If you have scan results open, quit when you are done with them. On Windows, use **Exit** in the notification area. For macOS, system-managed Linux packages and locations that require administrator rights, use **View releases** or the package manager. Untagged development builds only check manually and never replace themselves.

### Appearance

Open **Settings → Appearance** to choose a theme and whether the app is light, dark or follows the system. Graphite is the default. Mono, Grove, Ocean, Ember and Iris are built in. On Windows the title bar takes the theme's colours too (Windows 10 only switches between light and dark).

**New theme** starts from the current one. Pick a background for light and dark and an accent colour; the app works out every other colour from them, keeping text readable against each background. **Export** shows the theme as a file you can copy or save to your Downloads folder, and **Import** reads one back. Theme files use the same format as T3 Code's, so T3 Code themes can be imported; colours this app does not use are skipped.

Preferences, including custom themes and Explorer macros, are stored in `settings-rune.json` in the `KamkmDirStat` configuration directory under `%AppData%` on Windows, `~/.config` on Linux and `~/Library/Application Support` on macOS. Startup registration is managed by the operating system.

## How scanning works

The app runs the scan and calculates folder totals on the remote machine.

**Fast server scan** (on by default) uses a small native scanner on Linux servers (x64 and ARM64). The first scan stores it, about 1 MB compressed, in `~/.cache/kamkmdirstat` (or `$XDG_CACHE_HOME/kamkmdirstat`), checked against its SHA-256 checksum; later scans reuse it, and a new version of the app replaces it. It reads folders on every processor core, which on test servers with 1.7 to 2.2 million files took about 3 seconds instead of 24 to 30. Turn the switch off to keep anything from being stored, or delete that folder to remove it. When the scanner cannot be used, because the server is not a Linux x64 or ARM64 machine, has no home folder, or does not allow programs to run from it (a `noexec` mount), the app uses the standard scan and remembers that server for the rest of the session.

The standard scan uses GNU `find` and Python 3 through the SSH session; nothing is installed and no scan files are written to disk. Progress counts are sent during the scan. When it finishes, the server sends a compressed overview rather than downloading the complete file list. Clicking a folder retrieves that folder's finished report from the same scan, without rescanning it.

A test scan of roughly 560,000 files completed in about 6 seconds and downloaded about 38 KB for the overview. Performance depends on the server and network. The detailed tree remains in memory on the server until the app closes or the server is scanned again; scanning this PC does not replace it. Keep the SSH connection open to browse folders that have not been loaded yet. Recently loaded views remain cached locally if the connection closes.

Sizes are disk usage, as reported by `du`. Hard-linked files are counted once and symbolic links are not followed or counted.

**Stay on this file system** (on by default) works like `du -x`: other mounts such as `/proc`, `/sys`, `/dev`, `/boot` and network shares are not scanned. Scan a mount point directly to see it. When the scanned folder is the root of a file system, the app shows an estimated percentage from the file system's inode count.

If Python 3 is unavailable, the app falls back to streaming a compressed `find` listing and calculating the tree locally. That fallback shows partial results while it runs. If the account cannot run commands (for example, an SFTP-only account) or the server lacks GNU `find`, it falls back to listing folders over SFTP. That is much slower on distant servers because each folder needs several network round trips. In that mode, sizes are file sizes rather than disk usage, and only `/proc`, `/sys` and `/dev` are skipped when scanning `/`.

Folders the account cannot read are marked incomplete and counted in the status line. Use an account that can read them, such as root, for complete totals. File contents are never read. You can cancel a scan. A remote scan publishes its report only after completion, so cancelling it does not download partial results; streamed and SFTP fallbacks retain their partial results.

OpenSSH resolves the config through `ssh -G`, including `Host`, `Match`, and `Include` rules. The app uses the resolved host, user, port, identity files, `IdentitiesOnly`, and `IdentityAgent`. Connections requiring `ProxyJump` or `ProxyCommand` are rejected with an error. Encrypted keys must be loaded into the agent or selected manually with a passphrase. On Windows the default agent is the OpenSSH agent service. If it is stopped, start it and add your key with `ssh-add`, or use an unencrypted identity file or manual login. **Always trust** saves the host key beside the app settings.

## Build

The Rust desktop app lives in `rune-app/` and uses [Rune](https://github.com/anomalyco/rune) for CPU and GPU rendering. Install a current stable Rust toolchain with [rustup](https://rustup.rs). Pushing a version tag such as `v0.3.0` runs the release workflow, which builds every package and attaches them to a draft release. The updater sees a release after you publish it as stable.

First build the native server scanner, which the app embeds; it is written in Go, so install the Go version specified in `go.mod`. Without it the app uses the standard server scan:

```
go run ./tools/buildhelper
```

Then build the app:

```
cargo build --release --manifest-path rune-app/Cargo.toml
```

The executable is `rune-app/target/release/kamkmdirstat` (`kamkmdirstat.exe` on Windows). Set `KAMKM_VERSION` (such as `v1.2.3`) to stamp the version into the Windows executable, whose icon, version information and manifest come from `winres/` through `rune-app/build.rs`. On Windows the Microsoft C++ build tools are needed; on Linux, a C compiler and the keyboard, Wayland and OpenSSL development packages (`sudo apt install build-essential libxkbcommon-dev libwayland-dev libssl-dev` on Debian and Ubuntu); on macOS, the Xcode command line tools. The release workflow shows how to make a universal macOS app bundle.

After changing the icon design in `tools/makeicons`, run `go run ./tools/makeicons`.

The Go module contains the optional Linux scanner, its supporting packages and build tools. The website uses `ui/` with simulated data. Run `node site/tools/demo.mjs` to build the browser demo in `site/demo/`.

### Checking UI performance

On Windows, run `powershell -File tools/measure-ui.ps1` from the repository root. It builds an optimized executable with Rune tooling and runs two seconds of frames per view at 1320 × 850. Settings exercises slider drags and page switches. Explorer switches between List and Grid and resizes the items. Activity and History use demo data. The check fails if a CPU frame after the first exceeds 16.67 ms. It measures headless frame work. Actual display timing also depends on the graphics driver, compositor, display and workload.

Use `-SkipBuild` with the same tooling build to repeat the check. Pass `-Fps 120` to exercise the 8.33 ms budget. Add `-Live` to replay continuous scrolling in a separate desktop window over the build directory. This check requires presentation timestamps from a display running at the target refresh rate and exits the temporary instance when the replay ends. For manual profiling, launch the tooling build with `KAMKM_FRAME_TIMINGS=1` and redirect standard error to a file. The optional log includes CPU frame work and, on supported displays, presentation intervals and dropped frames. The app skips redraws while idle, so measure intervals during continuous motion.

### Installers

The release workflow makes the installers too; to make them by hand:

- **Windows**: install [Inno Setup 6](https://jrsoftware.org/isdl.php), build the app as above and copy `rune-app/target/release/kamkmdirstat.exe` to `KamkmDirStat.exe` in the repository root, then run `iscc /DAppVersion=1.2.3 packaging\windows\KamkmDirStat.iss`. The installer is written to `dist\`. `/DAppExeSource=` and `/DOutputFolder=` choose another executable and output folder.
- **Linux**: with the app built as above and `rune-app/target/release/kamkmdirstat` copied to the repository root, run `VERSION=1.2.3 ARCH=amd64 go run github.com/goreleaser/nfpm/v2/cmd/nfpm@v2.49.0 package -f packaging/linux/nfpm.yaml -p deb -t dist/`, and again with `-p rpm`. `ARCH` is `amd64` or `arm64`.
- **macOS**: make and sign `KamkmDirStat.app` as the release workflow does, then run `sh packaging/macos/make-installers.sh KamkmDirStat.app 1.2.3 dist`, which writes the `.pkg` installer and the `.dmg` disk image.

## Test

Run `cargo test --locked --manifest-path rune-app/Cargo.toml` for the desktop app, `go test ./...` for the server scanner and tools, and `node ui_test.cjs` for the browser demo. The tests use local test servers and temporary folders.

The direct NTFS reader is also tested against a real NTFS image: on Linux, run `sudo sh testdata/make_ntfs_image.sh DIR` (needs `ntfs-3g`) and set `KAMKM_NTFS_IMAGE_DIR=DIR`; CI does this on every push. `KAMKM_DRIVE_TEST=1` (or a drive such as `C:\`) times making the folder-walk index of this PC's drives. The drive index tests check the master-file-table index, change-journal records, saving and reloading, and the background indexer's requests and pipe permissions without installing it. On Windows they also sample this PC, end a test process, and check that protected processes and reused process IDs are refused. The Linux monitor tests run the activity monitor over SSH, check its samples, end a process, and check that stale PIDs, protected processes and unprivileged cache requests are refused. Tests marked Linux verify the remote Python report against the existing tree builder, on-demand folder views, remote permission errors and cancellation, and run the streamed `find` script with zstd, gzip and no compression, plus the SFTP fallback, permission errors, progress and cancellation. They also cover SFTP latency, channel limits, agent authentication, OpenSSH config resolution and host-key rejection.

To test an actual server, first trust its host key in the app. Set `SSE_LIVE_HOST` and `SSE_LIVE_PATH`, then run `cargo test --manifest-path rune-app/Cargo.toml live_server -- --ignored`.
