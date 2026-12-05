# Campfire

Campfire is a self-hosted chat app for a small group of friends. One person
runs a server, on their own PC or a cheap VPS, and everyone else joins from the
app on their desktop or Android phone.

It is built around a few refusals: no advertising, no analytics, no telemetry,
no public discovery, and no third-party services between you and your friends.
It collects only the data a feature actually needs.

> **Status: early rewrite.** Campfire is being rebuilt from a Python web app
> into native Rust apps. Text chat, images, voice calls, screen sharing, and
> server hosting work. The Android app builds but hasn't been tried on phones
> yet. Nothing is compatible with the old version, which lives on in git
> history at `94b5155`. See the [roadmap](ROADMAP.md).

## What it does

- Channels, direct messages, and small group chats
- Voice channels and calls in direct conversations, encrypted from end to end
  so the server passes the sound along without being able to listen
  ([how](docs/CALLS.md))
- Screen sharing in calls from the desktop apps, watchable on desktop and
  Android: pixel-sharp stills for code and documents, or 720p and 1080p
  video at 30 frames a second, with the computer's sound if you like
- Replies, reactions, edits, @mentions, spoilers, links, and simple
  formatting (`**bold**`, `*italic*`, `` `code` ``, `~~struck~~`, `||spoiler||`)
- An emoji picker with search and skin tones, `:shortcode:` completion, and
  emoticons such as `:D` or `<3` turned into emoji when you send
- Images and animated GIFs, with camera metadata stripped on the server
- A GIF library on each server: save GIFs from the chat, find them by tag,
  and send them again, without any GIF website seeing it
- Unread markers, mention badges, typing indicators, search, and
  notifications you can tune per channel or mute
- Roles (owner, admin, moderator, member), removing and banning,
  announcement channels, and slow mode
- Your account under your control: change the password, see and log out
  devices, download your data, or delete the account with everything it posted
- For whoever hosts: invites with QR codes, retention windows, a storage
  limit, encrypted backups, and a tray icon that keeps the server running

## The pieces

| Piece | What it is | State |
| --- | --- | --- |
| `campfire-server` | The server: one binary, one UDP port, no domain name, no Docker | Working |
| Chat app | Desktop (Linux, Windows, macOS) and Android, built with Slint | Working on desktop; Android builds, untried on phones |
| Campfire Host | Desktop app that hosts a server on your own PC in a few clicks | Working |

## Invite links

Everything needed to join a server fits in one link:

```text
campfire://203.0.113.5:7443/5fNNVxl11poyOsdT5P8e#6Biy9EWiyY2bL_om10IRugaItGVLpdlX2hCQGj0X-ho
           └── address ──┘ └── one-time code ─┘ └────────── server fingerprint ──────────┘
```

The fingerprint identifies the server's own certificate, and the app refuses to
talk to anything else at that address. There is no domain to buy and no
certificate authority involved: whoever sends you the link vouches for the
server, so send links over something you trust.

## Downloads

Each [release](https://github.com/dvno-v/campfire-talks/releases) has builds
made by GitHub Actions from the tagged commit:

| File | What it is |
| --- | --- |
| `campfire-VERSION-PLATFORM` | The chat app |
| `campfire-host-VERSION-PLATFORM` | Campfire Host |
| `campfire-server-VERSION-PLATFORM` | The headless server |
| `campfire-VERSION-android-aarch64.apk` | The chat app for Android |
| `SHA256SUMS` | The SHA-256 of every file above |

`PLATFORM` is `linux-x86_64`, `windows-x86_64`, or `macos-aarch64` (Apple
silicon); the server also comes as `linux-aarch64` for ARM machines. Windows
files are `.zip`, the others `.tar.gz`.

The Linux builds need Ubuntu 24.04, Debian 13, or another system at least as
new; on older systems, build from source. The Windows and macOS builds are not
signed with a Microsoft or Apple certificate, so both may warn before running
them the first time.

Every file has a signed build provenance attestation. To check that a file was
built by this repository's release workflow and not changed since, use the
[GitHub CLI](https://cli.github.com), logged in:

```bash
gh attestation verify campfire-server-v0.2.0-linux-x86_64.tar.gz --repo dvno-v/campfire-talks
```

Or check `SHA256SUMS` that way once, then the other files against it:

```bash
gh attestation verify SHA256SUMS --repo dvno-v/campfire-talks
sha256sum -c SHA256SUMS --ignore-missing    # macOS: shasum -a 256 -c …
```

`sha256sum -c` without the attestation check catches a damaged download, but
not a file swapped together with its `SHA256SUMS`.

## Host a server

The easy way is Campfire Host, a desktop app. Download `campfire-host` for your
system from a [release](#downloads), or build and run it from source:

```bash
cargo run --release -p campfire-host
```

Name the server and press **Start hosting**. The app runs the server, asks your
router to open the port (UPnP, or PCP and NAT-PMP for routers without UPnP),
and shows a one-time owner link plus invite links with QR codes. If your router
can't open ports automatically, or your internet provider shares one public
address between customers (carrier-grade NAT), it says so and explains what to
do instead.

Campfire Host can also put the server on a Linux machine you rent (a VPS),
so it keeps running when your computer is off: choose **On a server I rent**,
enter its address and login (an SSH key or a password), and press **Install**.
It downloads the matching `campfire-server` release there, checks it, sets it
up as a system service, opens the firewall, and then shows the owner link,
invites, the server's log, and backups, just as for a server at home. This
needs a published release of the same version as Campfire Host.

When hosting on your own computer, the server runs while Campfire Host does. Closing the window leaves it running
in the system tray, and it can start when you log in. It also makes encrypted
backups, on demand or daily, and restores them. Set `CAMPFIRE_HOST_NO_UPNP=1`
to keep it from touching your router; despite the name, it switches off all
three protocols. `CAMPFIRE_HOST_DIR` keeps its data somewhere else, which also
leaves the system password store alone.

## Run a headless server

For a VPS or an always-on machine. Download `campfire-server` from a
[release](#downloads) and run it:

```bash
./campfire-server --advertise YOUR.PUBLIC.IP --name "Friends"
```

Or build and run it from source with [Rust](https://rustup.rs) (stable):

```bash
cargo run --release -p campfire-serverd -- --advertise YOUR.PUBLIC.IP --name "Friends"
```

On first start the server prints a one-time link for the owner account. Open it
in the app, pick a username and password, and the server is yours. Later,
`campfire-server invite --advertise YOUR.PUBLIC.IP` prints invite links,
`campfire-server backup --to FILE` writes an encrypted backup, and
`campfire-server restore FILE` brings one back. Friends need
to reach UDP port 7443 on that machine; the
[self-hosting guide](docs/SELF-HOSTING.md) covers port forwarding, running it as
a service, backups, and upgrades.

## Use the app

On desktop, download `campfire` for your system from a [release](#downloads),
or build and run it from source:

```bash
cargo run --release -p campfire-app
```

Click an invite link, or paste it into the app, pick a username and a
password, and you're in. The app registers itself for `campfire://` links, so
clicking one opens it. It remembers the server and logs back in on its own next
time, keeping the login in the system's password store.

Set `CAMPFIRE_APP_DIR` to keep data somewhere else, for example to run two
copies side by side as two different people; such copies keep logins in that
folder and don't register for links.

On Android, download the APK from a [release](#downloads) and install it
(Android will ask you to allow installs from that source). Release APKs are
signed with the project's key, so a newer release installs as an update.
Untested builds of the latest code are attached to
[CI runs](https://github.com/dvno-v/campfire-talks/actions/workflows/rust.yml)
as `campfire-android`. If Android refuses to install one over the copy you
have, the two were signed with different keys; uninstalling first works, but
deletes the app's saved servers and logins.

## Develop

```bash
cargo test --workspace                      # unit tests plus end-to-end tests over real QUIC
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

| Crate | Purpose |
| --- | --- |
| `crates/proto` | Wire types, framing, invite links, and limits shared by the server and every app |
| `crates/server` | The server as a library, so the manager app can embed it |
| `crates/serverd` | The headless `campfire-server` binary |
| `crates/client-core` | Connection logic shared by the desktop and Android apps |
| `crates/voice` | Calls: end-to-end media encryption, the audio engine, and screen sharing |
| `crates/app` | The Slint chat app; one crate builds the desktop binary and the Android library |
| `crates/host` | Campfire Host, the desktop server manager |
| `ui/` | The design system shared by both apps: colours, the Inter font, Lucide icons, controls |

On Linux the chat app needs a few development packages to build: fontconfig
and ALSA, plus PipeWire, libclang, GBM, EGL, XCB, and Wayland for screen
sharing (`libfontconfig-dev libasound2-dev libpipewire-0.3-dev libclang-dev
libgbm-dev libegl-dev libxcb1-dev libwayland-dev` on Debian and Ubuntu).
Install NASM too (`nasm` on most systems, Windows included) when building on
an x86 computer: the screen-share video encoder builds without it but runs
nearly three times slower. Building the
Android APK needs the Android SDK and NDK, a JDK, and `cargo install
cargo-apk2`; see the `android` job in `.github/workflows/rust.yml`.

`CAMPFIRE_APP_PREVIEW=emoji` (or `gifs`, `invite`, `settings:devices`,
`server-settings:invites`, `profile:2`, `search:word`, `direct`) opens that
view once the app connects, which helps when checking a screen.

## Documentation

- [Roadmap](ROADMAP.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Protocol](docs/PROTOCOL.md)
- [Calls](docs/CALLS.md)
- [Self-hosting](docs/SELF-HOSTING.md)
- [Security model](docs/SECURITY.md) and [reporting a vulnerability](SECURITY.md)
- [Privacy and data inventory](docs/PRIVACY.md)
