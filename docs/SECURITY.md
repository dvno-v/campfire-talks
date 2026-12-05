# Campfire security model

What the current server does and does not protect against. "Self-hosted" does
not automatically mean "secure".

## Threat model

Campfire aims to protect a small, invite-only group against:

- anyone on the network path reading or altering traffic;
- someone impersonating the server to a friend who holds a genuine invite link;
- strangers creating accounts without an invite;
- automated password guessing;
- members doing things their role does not allow.

It does **not** protect message contents from the server owner, or from anyone
who obtains the data directory. Text messages are not end-to-end encrypted. A
compromised server, app, or device can read them.

## Implemented controls

### Transport and server identity

- QUIC with TLS 1.3 only (rustls with aws-lc-rs), preferring the X25519MLKEM768
  hybrid post-quantum key exchange.
- The server's certificate is self-signed. Apps accept only the certificate
  whose SHA-256 fingerprint matches the invite link, refuse chains with
  intermediates, and still verify the handshake signature.
- The private key and certificate are created with mode 0600 inside a data
  directory set to 0700.

### Accounts and sessions

- Registering always needs an invite. A fresh server issues a one-time owner
  invite and replaces it on every start until it is used, so there is no "first
  visitor becomes the owner" race.
- Passwords (12–1024 characters) are hashed with Argon2id (19 MiB, 2 passes,
  1 lane) and a random salt.
- A login for an unknown username is checked against a dummy hash, so it takes
  as long as a wrong password.
- Session tokens are 256-bit random values; only their SHA-256 is stored.
  Sessions last 30 days from the last login or resume.
- Invite codes are 120-bit random values; only their SHA-256 is stored. Each
  allows 1–100 uses and lasts 5 minutes to 30 days.
- Every request reloads the session and the user's role, so an ended session
  or changed role applies immediately.
- Logout deletes the session and closes every other connection using it.
- At most 10 login, register, or resume attempts per minute per IP address.
- A connection that does not log in within 30 seconds is closed.

### Authorization

- Creating channels and invites needs the owner or admin role.
- Every member can read every channel. Per-channel read restrictions do not
  exist yet.

### Input and resource limits

- Requests and responses are at most 1 MiB, event frames 256 KiB.
- At most 256 connections and 32 concurrent requests per connection. Apps
  cannot open unidirectional streams.
- Usernames, channel names, and messages are validated as described in
  [PROTOCOL.md](PROTOCOL.md#input-rules), including a ban on control
  characters in messages.
- Malformed requests are answered with `InvalidInput`. Internal failures are
  logged on the server and reported to the app only as a generic error.
- Campfire's own crates contain no `unsafe` code, apart from the
  `#[unsafe(no_mangle)]` attribute Android needs on the app's entry point.

### Release builds

- Releases are built by GitHub Actions from the tagged commit, without a build
  cache, with `cargo build --locked`. Third-party actions are pinned to commit
  hashes.
- Every release file, and the `SHA256SUMS` file listing them, has a SLSA build
  provenance attestation signed through Sigstore with a short-lived
  certificate tied to the release workflow. `gh attestation verify FILE --repo
  dvno-v/campfire-talks` checks that a file came from that workflow in this
  repository and has not changed.
- The jobs that compile code can only read the repository. Signing the
  attestations and creating the release happen in a separate job that compiles
  nothing.
- Release APKs are signed with the project's Android key, and the release
  workflow stops rather than sign one with anything else.

## Known gaps

- No independent audit or penetration test.
- **Trust starts with the invite link.** Anyone who can alter a link before it
  reaches you, through a compromised chat account or a swapped message, can
  point you at a different server. Send links over something you trust.
- Messages and the data directory are not encrypted at rest. The owner, and
  anyone with access to the machine or a backup, can read everything.
- The owner link is printed to the terminal or service journal. Anyone who can
  read that output before it is used can claim the server.
- The rate limit is per IP address, held in memory, and reset on restart. There
  is no per-account lockout, so an attacker with many addresses is slowed only
  by Argon2's cost.
- There is no per-user limit on how fast messages can be sent (slow mode is
  planned).
- Password change, session list, remote session revocation, kick, ban, account
  deletion, and export are not implemented yet (Milestone 4).
- Backups are a manual, unencrypted copy of the data directory.
- Campfire Host opens a UDP port on the home router over UPnP, PCP, or
  NAT-PMP while it runs. None of these protocols is authenticated, and any
  program on the local network can use them the same way; switch them off on
  the router if that matters to you, set `CAMPFIRE_HOST_NO_UPNP=1`, and forward
  the port by hand.
- The app keeps session tokens in a plain file (owner-only on Linux and macOS,
  app-private on Android), not in the platform's credential store.
- Release APKs are signed with the project's key. APKs from CI runs fall back
  to a throwaway key when the repository has no key configured, and such a
  build cannot prove it came from the same place as the last one.
- The Android signing key is a GitHub Actions secret. It is available to the
  APK build, including the build scripts of every dependency, so it is only as
  safe as the GitHub account and those dependencies.
- Windows and macOS builds are not signed with a Microsoft or Apple
  certificate. Their origin can be checked with `gh attestation verify`, but
  both systems may warn before running them.
- A build provenance attestation shows where and from which commit a file was
  built. It says nothing about whether that code, or any dependency, is safe.
- Losing the data directory loses the server's identity; everyone must be
  invited again.

## Reporting a vulnerability

Follow the repository's [security policy](../SECURITY.md). Do not publish a
working exploit, credentials, or private server data in a public issue.
