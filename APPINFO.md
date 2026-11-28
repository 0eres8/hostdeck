# Hostdeck — what it is made of and how to build it

Everything Hostdeck uses, where its pieces live, and how to build, package, release and
update it. The user-facing guide is [README.md](README.md); this file is the technical one.

- **What it is:** a desktop connection manager for Linux that opens SSH terminals, RDP and
  VNC screens, and SFTP file transfers in tabs of one window.
- **Written in:** Rust (edition 2024), one binary, no runtime interpreter, no daemon.
- **Runs on:** Ubuntu 24.04 or newer and Debian-based systems with FreeRDP 3, on x86-64,
  under both X11 and Wayland.
- **Licence:** MIT (see [LICENSE](LICENSE)).

---

## 1. At a glance

| | |
|---|---|
| Source | `src/*.rs`, about 9,300 lines |
| Direct Rust dependencies | 19 crates (see §4) |
| Packages in `Cargo.lock` | 675, including Hostdeck itself |
| Programs it runs on your computer | `ssh`, and `xfreerdp3` only for RDP in a separate window |
| Services it talks to | SSH (22), RDP (3389), VNC/RFB (5900+) |
| Where settings live | `~/.config/hostdeck/` |
| Where passwords live | the desktop keyring (Secret Service), never on disk |
| Build output | one executable, `target/release/hostdeck`, symbols stripped |
| Package | `.deb` built with `cargo-deb` |

---

## 2. What the app does and does not need

### On your computer

| Needed for | What | Package on Ubuntu/Debian |
|---|---|---|
| SSH tabs and SFTP file transfer | the `ssh` client | `openssh-client` |
| RDP in a **separate window** | FreeRDP 3 | `freerdp3-x11` (or `sdl-freerdp3`) |
| RDP in a **tab** | nothing — the client is built in | — |
| VNC in a **tab** | nothing — the client is built in | — |
| Saving passwords | a Secret Service keyring | `gnome-keyring` or `kwalletmanager` |
| Drawing the window | OpenGL/EGL, X11 or Wayland client libraries | listed in §7 |

Without a keyring the app still runs; it says so in the status bar and asks for passwords
each time instead of saving them.

### On the machine you connect to

| Session type | What the other side needs |
|---|---|
| SSH | an SSH server (`sshd`) |
| SCP/SFTP | the same SSH server with its **SFTP subsystem** enabled (`Subsystem sftp …`, the default in OpenSSH) |
| RDP | Remote Desktop enabled; NLA with a local or domain account |
| VNC | a VNC server with standard VNC password authentication: x11vnc, TigerVNC, TightVNC, RealVNC, Vino. VeNCrypt/TLS-only servers are not supported directly — tunnel them over SSH |

---

## 3. Source layout

| File | What lives there |
|---|---|
| `src/main.rs` | start-up, command line, window creation |
| `src/model.rs` | sessions, folders, credentials, settings; the TOML file; quick-connect parsing |
| `src/secrets.rs` | passwords in the desktop keyring |
| `src/import.rs` | importers for MobaXterm, `~/.ssh/config` and Hostdeck exports, and the exporter |
| `src/launch.rs` | turns a session into an `ssh`, `sftp` or FreeRDP command line; supervises the FreeRDP process |
| `src/terminal.rs` | the terminal widget: a PTY plus `alacritty_terminal`, drawing, keys, mouse, scrollback |
| `src/screen.rs` | what the RDP and VNC clients share: the framebuffer the UI reads, how a session ended, texture upload, fit-to-window |
| `src/rdp.rs` | the built-in RDP client (IronRDP): connection, NLA, certificates, clipboard, input |
| `src/rdp_view.rs` | the RDP widget: scancodes, mouse, clipboard, resize |
| `src/vnc.rs` | the built-in VNC client (RFB): connection, authentication, screen updates |
| `src/vnc_view.rs` | the VNC widget: X11 keysyms, mouse and wheel, clipboard |
| `src/sftp.rs` | the file transfer engine: runs `ssh -s sftp`, speaks SFTP, lists, uploads, downloads |
| `src/sftp_view.rs` | the file browser: list, drag and drop, transfers, rename, delete |
| `src/ui/mod.rs` | application state, tabs, connecting, toasts, layout |
| `src/ui/sidebar.rs` | the session tree: folders, search, drag and drop, context menus |
| `src/ui/tabs.rs` | tab bar, home screen, and the content of every kind of tab |
| `src/ui/dialogs.rs` | session editor, credentials, settings, password prompt, import/export |
| `src/ui/theme.rs` | fonts, colours, widget styling |
| `assets/` | icon, desktop entry, bundled fonts |
| `install.sh` | one-command install and update from the latest GitHub release |
| `.github/workflows/release.yml` | builds, tests and publishes the `.deb` when a version tag is pushed |

---

## 4. Rust dependencies

Direct dependencies from `Cargo.toml`, and what each one is for.

| Crate | Version | Used for |
|---|---|---|
| `eframe` | 0.36 | window, event loop and the egui GUI toolkit |
| `egui-phosphor` | 0.14 | the icon font used throughout the interface |
| `alacritty_terminal` | 0.26 | terminal emulation (escape sequences, grid, scrollback) behind the SSH tabs |
| `ironrdp` | 0.17 | the RDP protocol: connector, session, graphics, input, PDUs, static and dynamic channels, display control, clipboard |
| `ironrdp-tls` | 0.2 | TLS for RDP, on rustls with the `ring` backend |
| `ironrdp-tokio` | 0.10 | framing RDP over async I/O |
| `vnc-rs` | 0.6 | the VNC/RFB protocol: handshake, VNC authentication, ZRLE/CopyRect/Raw decoding |
| `russh-sftp` | 4.0 | the SFTP protocol, spoken over the pipes of the system `ssh` client |
| `tokio` | 1 | async runtime for the RDP, VNC and SFTP session threads, and child processes |
| `keyring` | 4.2 | passwords in the Secret Service keyring |
| `serde` | 1.0 | serializing sessions and settings |
| `toml` | 1.1 | the session file format |
| `uuid` | 1.28 | session and credential identifiers |
| `dirs` | 7.0 | config, home and downloads folders |
| `rfd` | 0.17 | the native file picker |
| `regex` | 1.13 | recognizing password prompts for automatic SSH login |
| `sha2` | 0.11 | fingerprints of RDP server certificates |
| `shlex` | 2.0 | splitting extra `ssh` and FreeRDP arguments the way a shell would |
| `anyhow` | 1.0 | error context for file and configuration handling |

Everything else in `Cargo.lock` is pulled in by these. Exact versions are pinned by
`Cargo.lock`, which is committed, so every build uses the same tree.

### Bundled fonts

`assets/fonts/` ships Inter (UI) and JetBrains Mono (terminal), compiled into the binary.
Both are under the SIL Open Font License; their licences are installed with the package.
CJK text falls back to a system Noto CJK font when one is installed.

---

## 5. What the app writes and reads

| Path | What |
|---|---|
| `~/.config/hostdeck/hostdeck.toml` | sessions, folders, credentials, settings. Owner-only (0600), written atomically |
| `~/.config/hostdeck/rdp_known_hosts` | fingerprints of RDP server certificates trusted on first use |
| `~/.config/hostdeck/hostdeck-askpass.sh` | helper `ssh` runs to ask for a password during a file transfer (0700, contains **no** password) |
| desktop keyring | every saved password, under the service name `hostdeck` |
| `~/.ssh/*` | read by `ssh` itself: `config`, keys, `known_hosts`. Hostdeck never writes there |
| `~/Downloads` | where SFTP downloads are saved (falls back to the home folder) |

Nothing else is touched, and nothing is sent anywhere except to the hosts you connect to.

---

## 6. Environment variables

| Variable | Effect |
|---|---|
| `HOSTDECK_RDP_CLIENT` | FreeRDP binary for RDP in a separate window (default: `xfreerdp3`, then `xfreerdp`) |
| `HOSTDECK_SSH_CLIENT` | `ssh` binary used for file transfers (default: `ssh` from `PATH`) |
| `HOSTDECK_SSH_PASSWORD` | set by Hostdeck **for the `ssh` child process only**, read by the askpass helper. Never set this yourself |
| `HOSTDECK_RDP_TEST`, `HOSTDECK_VNC_TEST` | targets for the optional live tests (§8) |

Command line: `hostdeck [--config <file>] [--version] [--help]`. `--config` points at another
session file, which is handy for a second set of hosts or for testing.

---

## 7. Building from source

### Build dependencies (Ubuntu/Debian)

```bash
sudo apt install build-essential pkg-config libxkbcommon-dev libwayland-dev libx11-dev \
    libxcursor-dev libxrandr-dev libxi-dev libgl1-mesa-dev libdbus-1-dev
```

Plus a Rust toolchain: stable 1.85 or newer (edition 2024). Install it with
[rustup](https://rustup.rs) if `cargo` is missing.

### Runtime libraries

The package depends on these explicitly, because they are loaded at runtime rather than
linked: `libxkbcommon0`, `libxkbcommon-x11-0`, `libx11-6`, `libxcursor1`, `libxrandr2`,
`libxi6`, `libgl1`, `libegl1`, `libwayland-client0`, `libwayland-egl1`, plus
`openssh-client` and `freerdp3-x11`.

### Build, test, run

```bash
cargo build --release          # the binary lands in target/release/hostdeck
cargo test                     # unit and integration tests
cargo clippy --all-targets     # lints
./target/release/hostdeck      # run it
```

A cold release build compiles the whole tree: expect several minutes and about **5 GB** in
`target/`. `cargo clean` gives that space back. For a lighter development build:

```bash
CARGO_PROFILE_DEV_DEBUG=0 cargo build   # no debug symbols, roughly a third of the size
```

The release profile strips symbols and uses `codegen-units = 4`.

### Building the .deb

```bash
cargo install cargo-deb --locked --version 3.8.0
cargo deb                      # reads [package.metadata.deb] in Cargo.toml
# result: target/debian/hostdeck_<version>_amd64.deb
```

---

## 8. Tests

`cargo test` runs everything that needs no network: session and folder handling, quick
connect, the importers, command-line building, RDP exit-code and certificate logic, VNC
drawing and keysyms, SFTP paths and sizes, terminal keys.

Two of them do real work locally:

- **`sftp::tests::transfers_files_through_a_real_sftp_server`** drives the whole transfer
  engine against OpenSSH's own `sftp-server` (listing, uploading a file and a folder,
  downloading, renaming, deleting). It skips itself when `sftp-server` is not installed.
- **`screen`, `vnc` and `rdp` unit tests** cover the framebuffer maths without a server.

Three tests are marked `#[ignore]` because they need a real server:

```bash
HOSTDECK_RDP_TEST=host:3389:user:password cargo test -- --ignored live_server
HOSTDECK_RDP_TEST=host:3389:user:password cargo test -- --ignored live_view
HOSTDECK_VNC_TEST=host:5900:password      cargo test -- --ignored live_vnc
```

---

## 9. Releasing a new version

The GitHub Actions workflow builds and publishes; pushing a version tag is the trigger.

```bash
# 1. bump the version
vim Cargo.toml                 # version = "0.3.0"
cargo check                    # updates Cargo.lock with the new version
git commit -am "Release 0.3.0"

# 2. tag and push
git tag v0.3.0
git push origin main v0.3.0
```

The tag must match `version` in `Cargo.toml` or the workflow stops. It then builds on
Ubuntu 24.04, runs `cargo test --release`, builds the `.deb`, installs and smoke-tests it
on Ubuntu 24.04 and 26.04, and publishes a release with:

- `hostdeck_<version>_amd64.deb` and its `.sha256`
- `hostdeck_amd64.deb` and its `.sha256` — the stable names `install.sh` downloads

Watch it with `gh run watch`, or on the Actions tab of the repository.

---

## 10. Installing and updating

### First install, and every update after it

```bash
curl -fsSL https://raw.githubusercontent.com/0eres8/hostdeck/main/install.sh | bash
```

No curl? `wget -qO- https://raw.githubusercontent.com/0eres8/hostdeck/main/install.sh | bash`

The script checks that this is a 64-bit Debian-based system, downloads the newest release,
**verifies its SHA-256 checksum**, and installs it with `apt`, which also pulls in
OpenSSH, FreeRDP and the graphics libraries. Installing over an existing version is exactly
how you update: apt replaces the package in place. Your sessions, folders and saved
passwords are untouched, because they live in `~/.config/hostdeck/` and the keyring.

```bash
hostdeck --version             # what you have now
sudo apt remove hostdeck       # uninstall (settings stay)
rm -rf ~/.config/hostdeck      # remove settings as well
```

A newly installed version only shows up when you restart the app: close every Hostdeck
window first, then start it again from the applications menu or with `hostdeck`.

### From a local build

```bash
cargo deb && sudo apt install ./target/debian/hostdeck_*_amd64.deb
```

---

## 11. Security notes

- **Passwords** are kept in the desktop keyring through the Secret Service API, never in
  `hostdeck.toml` and never in a command line. Exports leave passwords out.
- **RDP**: the server certificate is checked before the password is sent. The first one is
  remembered; if it ever changes you are shown the new fingerprint and asked.
- **SSH and SFTP**: host keys are checked by `ssh` itself against `~/.ssh/known_hosts`. A
  host that is not known yet is refused rather than trusted silently.
- **FreeRDP** receives the password on standard input, never as an argument.
- **SFTP**: the password is handed to `ssh` by the askpass helper through an environment
  variable of that child process, which only your own user (and root) can read. The helper
  script itself contains no secret.
- **VNC** is unencrypted by design: its password handshake hides the password, but the
  screen itself is in the clear. On an untrusted network, tunnel it over SSH.

---

## 12. Troubleshooting

| Symptom | Cause and fix |
|---|---|
| "FreeRDP not installed" in the status bar | `sudo apt install freerdp3-x11`, or open RDP sessions in a tab, which needs nothing |
| "Keyring unavailable: passwords are not saved" | install and unlock `gnome-keyring` or KWallet |
| File transfer says the host key is not known | open an SSH tab to that host once and accept the key |
| File transfer refuses the login | check the user name, the saved password or the key; the connection log in the tab shows what `ssh` said |
| VNC says the security type is not supported | the server wants VeNCrypt/TLS; turn on VNC password authentication or tunnel over SSH |
| RDP in a tab fails but the separate window works | that server only offers the legacy RDP security protocol; use **RDP options → Open in → Separate FreeRDP window** |
| Nothing is drawn / the window is black | force software rendering with `LIBGL_ALWAYS_SOFTWARE=1 hostdeck` |
