# spotlight

Spotlight-style launcher for XFCE on Linux: press **Alt+Space**, type, hit Enter.
Searches applications, files and folders in one list.

Rust rebuild of an earlier Python/Gtk3 launcher. Behaviour is identical — same window, scoring, exclusions, socket
toggle protocol — with the per-keystroke scan running in native code instead of
Python (~100 ms/keystroke over ~130k items in Python; single-digit ms in Rust
release builds, and a much smaller idle footprint).

## How it works

- First invocation starts a persistent Gtk3 daemon; later invocations connect
  to `$XDG_RUNTIME_DIR/spotlight-$UID.sock`, send `toggle`, and exit — that's
  what the XFCE `Alt+Space` shortcut runs.
- Apps come from `Gio.AppInfo` (`.desktop` entries).
- Files/folders come from a background `fd` run
  (`fd --type f --type d --absolute-path --hidden`, HOME plus removable media),
  minus noise directories (`.git`, `node_modules`, `.cache`, …) and generated
  artifacts (`*.so`, `*.dll`, `*.o`, `*.cu`, …). The index rebuilds on startup
  and when it's more than 5 minutes old at show time.
- Search is tokenised (all tokens must match) with tiered scoring: exact name
  > prefix > word-boundary substring > name substring > path substring >
  subsequence. Top 60 results, `Up`/`Down` + `Enter`, `Esc`/`Alt+Space` closes.

## Build

System Gtk3 development files are required:

```sh
# Void
sudo xbps-install gtk+3-devel   # plus libglib-devel on newer Void

# Debian/Ubuntu
sudo apt install libgtk-3-dev
```

```sh
cargo build --release
cp target/release/spotlight ~/.local/bin/spotlight
cargo test
```

Then bind `Alt+Space` to `~/.local/bin/spotlight` in your XFCE keyboard
shortcuts (Settings → Keyboard → Application Shortcuts).
