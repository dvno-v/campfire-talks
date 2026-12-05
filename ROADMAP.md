# Campfire roadmap

Campfire is for a small, trusted group of friends who want their own chat
server without becoming system administrators. Privacy, easy hosting, and
recoverability come before growth features.

## Product principles

1. No advertising, analytics, behavioural telemetry, public discovery, or
   third-party services in the path between friends.
2. Collect only data required to deliver a feature someone asked for.
3. Invite-only and least privilege by default.
4. Hosting must be easy enough for someone who is not an administrator: one
   binary, one port, no domain name, and eventually no terminal at all.
5. Make retention, backups, and what the owner can see explicit.
6. Treat voice, screen sharing, and encryption as security projects, not UI
   checkboxes.

## Why the rewrite

The first Campfire was a Python web app behind Caddy and LiveKit. It worked,
but hosting it took two domain names, five open ports, Docker, and an 870-line
runbook. The rewrite replaces it with native Rust apps talking to a
single-binary server over QUIC. Nothing is carried over from the old version;
its code remains in git history (`94b5155`) as a reference when porting
features.

Platforms: desktop (Linux, Windows, macOS) and Android. iOS is out of scope
unless someone needs it.

## Milestone 1 — Server core

Status: complete

- [x] QUIC on one UDP port; TLS 1.3 with post-quantum key exchange
- [x] Self-signed server identity pinned by invite links; no domain or CA
- [x] One-time owner invite on a fresh server
- [x] Accounts with Argon2id, digest-only session tokens, login rate limit
- [x] Expiring, limited-use invites stored only as digests
- [x] Channels, messages, paged history, live events
- [x] Logout that ends the session on every device
- [x] Expired sessions, spent invites, and rate-limit entries are deleted
- [x] Headless `campfire-server` binary
- [x] End-to-end tests over real QUIC connections

## Milestone 2 — Chat app

Status: complete apart from testing on real phones

- [x] Slint app for desktop and Android from one codebase
- [x] Join with an invite link, log in, stay logged in with a saved session
- [x] Server list, channel list, message view with history paging, composer
- [x] Reconnect automatically and resync after a dropped connection
- [x] Phone layout below 720px wide
- [x] Android APK built in CI
- [ ] Android APK tested on real phones
- [x] Open `campfire://` links straight into the app on desktop and Android
- [x] Multi-line composer, day dividers, unread markers
- [x] Session tokens in the platform credential store on desktop (Android
      keeps them in app-private storage)
- [x] Colour emoji in the picker, reactions, and emoji-only messages. Emoji
      inside mixed text use the system's font fallback, which on some Linux
      setups picks an outline font.
- [x] Emoji picker: categories, search by name, recently used, skin tones, and
      `:shortcode:` completion in the composer. The emoji list ships inside the
      app; nothing is fetched.
- [x] A design system shared by both apps: Inter, Lucide icons, one palette

## Milestone 3 — Server manager

Status: complete

- [x] Desktop app that runs the server in-process: "host on this PC"
- [x] Automatic router port forwarding over UPnP, with a plain explanation when
      the router refuses or the connection is behind carrier-grade NAT
- [x] Invite links with QR codes
- [x] Start and stop; who is online
- [x] NAT-PMP / PCP for routers without UPnP
- [x] Tray icon, keep running with the window closed, start on login
- [x] Storage used and an activity log
- [x] One-click and daily encrypted backups (age format), and restore

## Milestone 4 — Community features

Status: complete

- [x] Roles: owner, admin, moderator, member; remove and ban; hand over
      ownership
- [x] Message edit and delete
- [x] Image sharing (PNG, JPEG, GIF, WebP) with metadata stripping and a
      storage ceiling; animated GIFs play in the app
- [x] Unread markers, mention counts, and notification preferences
- [x] Per-channel posting rules and slow mode
- [x] Retention windows for messages and images
- [x] Password change, session list, and remote session revocation
- [x] Account export and deletion
- [x] Invite list and revocation

## Milestone 5 — Voice and screen sharing

Status: done, apart from trying calls on real phones and a review of the
call encryption

- [x] Voice channels carried over the same QUIC connection, no separate media
      server; calls in direct conversations too
- [x] Opus audio with echo cancellation and noise suppression on desktop and
      Android, all in Rust (cpal, the WebRTC AEC3 chain via `aec3`, Opus via
      `mousiki`)
- [ ] Android calls tried on real phones
- [x] Screen sharing from desktop; watching shares on desktop and Android
      (the desktop's own picker on Wayland; lossless tiles for text, JPEG for
      photos; 2 Mbit/s at most)
- [x] Video screen sharing: H.264 (OpenH264) at 720p or 1080p and 30 frames
      a second, with keyframes on loss, and the computer's sound without the
      call's own voices (PipeWire, WASAPI process loopback, ScreenCaptureKit)
- [x] End-to-end encrypted media with a written key-distribution design
      ([docs/CALLS.md](docs/CALLS.md)), with a call code to compare out loud
- [ ] An independent review of the call encryption
- [x] Measured bandwidth budget for a home upload connection

## Milestone 6 — Hosting anywhere and releases

Status: in progress

- [x] Server manager installs and manages a server on a VPS over SSH: install
      from the matching release (checked against its SHA256SUMS), a hardened
      systemd service, firewall rules, start/stop/restart, update, invites,
      logs, and encrypted backups downloaded to this computer
- [x] Release builds of the desktop apps, Android APK, and server binaries,
      with SHA-256 sums and Sigstore build provenance; APK signed with the
      project key
- [ ] A first published release

## Done early

These were planned for later and are in place:

- [x] Direct messages and small group chats
- [x] Reactions (using the emoji picker), replies, search, spoiler markup
- [x] GIFs: a library on each server that members add GIFs to and search by
      tag, so sending a GIF never leaves your server. Searching Tenor or Giphy
      instead would tell Google or Giphy what everyone searches for and from
      which address, which breaks principle 1, so it would only ever be
      something an owner switches on knowingly; it isn't built.

## Security gate for every feature

Before a feature is marked complete, document its stored data, authorization
rules, size and rate limits, deletion path, backup effect, hostile-input
handling, and tests. Any cryptographic claim needs a written protocol and
external review.
