# Campfire

Campfire is a self-hosted chat app for a small group of friends. One person
runs a server, on their own PC or a cheap VPS, and everyone else joins from the
app on their desktop or Android phone.

It is built around a few refusals: no advertising, no analytics, no telemetry,
no public discovery, and no third-party services between you and your friends.
It collects only the data a feature actually needs.

> **Status: early rewrite.** Campfire is being rebuilt from a Python web app
> into native Rust apps. The server, the desktop chat app, and the server
> manager work for text chat; the Android app builds but is untested on
> phones. Nothing is compatible with the old version, which lives on in git
> history at `94b5155`. See the [roadmap](ROADMAP.md).

## The pieces

| Piece | What it is | State |
| --- | --- | --- |
| `campfire-server` | The server: one binary, one UDP port, no domain name, no Docker | Working |
| Chat app | Desktop (Linux, Windows, macOS) and Android, built with Slint | Text chat works on desktop; Android APK builds in CI, untested on phones |
| Campfire Host | Desktop app that hosts a server on your own PC in a few clicks | Works; no tray icon or backups yet |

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

## Host a server

The easy way is Campfire Host, a desktop app:

```bash
cargo run --release -p campfire-host
```

Name the server and press **Start hosting**. The app runs the server, asks your
router to open the port (UPnP, or PCP and NAT-PMP for routers without UPnP),
and shows a one-time owner link plus invite links with QR codes. If your router
can't open ports automatically, or your internet provider shares one public
address between customers (carrier-grade NAT), it says so and explains what to
do instead. The server runs while the app is open. Set
`CAMPFIRE_HOST_NO_UPNP=1` to keep it from touching your router; despite the
name, it switches off all three protocols.

## Run a headless server

For a VPS or an always-on machine. You need [Rust](https://rustup.rs) (stable).

```bash
cargo run --release -p campfire-serverd -- --advertise YOUR.PUBLIC.IP --name "Friends"
```

On first start the server prints a one-time link for the owner account. Open it
in the app, pick a username and password, and the server is yours. Friends need
to reach UDP port 7443 on that machine; the
[self-hosting guide](docs/SELF-HOSTING.md) covers port forwarding, running it as
a service, backups, and upgrades.

## Use the app

On desktop:

```bash
cargo run --release -p campfire-app
```

Paste an invite link, pick a username and a password, and you're in. The app
remembers the server and logs back in on its own next time. Set
`CAMPFIRE_APP_DIR` to keep data somewhere else, for example to run two copies
side by side as two different people.

On Android, download the `campfire-android` APK from the latest successful
[CI run](https://github.com/dvno-v/campfire-talks/actions/workflows/rust.yml)
and install it (Android will ask you to allow installs from that source). Until
the project has a fixed signing key, uninstall the previous build before
installing a new one.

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
| `crates/app` | The Slint chat app; one crate builds the desktop binary and the Android library |
| `crates/host` | Campfire Host, the desktop server manager |
| `ui/` | Slint colours and controls shared by both apps |

On Linux the app needs the fontconfig development package to build
(`libfontconfig-dev` on Debian and Ubuntu).

## Documentation

- [Roadmap](ROADMAP.md)
- [Architecture](docs/ARCHITECTURE.md)
- [Protocol](docs/PROTOCOL.md)
- [Self-hosting](docs/SELF-HOSTING.md)
- [Security model](docs/SECURITY.md) and [reporting a vulnerability](SECURITY.md)
- [Privacy and data inventory](docs/PRIVACY.md)
