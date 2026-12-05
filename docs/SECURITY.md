# Campfire security model

What the current server does and does not protect against. "Self-hosted" does
not automatically mean "secure".

## Threat model

Campfire aims to protect a small, invite-only group against:

- anyone on the network path reading or altering traffic;
- someone impersonating the server to a friend who holds a genuine invite link;
- strangers creating accounts without an invite;
- automated password guessing;
- members doing things their role does not allow, or reading direct
  conversations they are not part of;
- images carrying hidden location or camera data;
- someone who gets hold of a backup file but not its passphrase.

It does **not** protect message contents from the server owner, or from anyone
who obtains the live data directory. Messages, including direct ones, are not
end-to-end encrypted. A compromised server, app, or device can read them.

## Implemented controls

### Transport and server identity

- QUIC with TLS 1.3 only (rustls with aws-lc-rs), preferring the X25519MLKEM768
  hybrid post-quantum key exchange.
- The server's certificate is self-signed. Apps accept only the certificate
  whose SHA-256 fingerprint matches the invite link, refuse chains with
  intermediates, and still verify the handshake signature.
- On Linux and macOS, the private key and certificate are created with mode
  0600 inside a data directory set to 0700. Windows has no such modes; there
  they get the permissions of the folder they are in. Each file is written
  in full before it takes its name, and the certificate last, so a crash on
  first start can't leave a half-made identity.

### Accounts and sessions

- Registering always needs an invite. A fresh server issues a one-time owner
  invite and replaces it on every start until it is used, so there is no "first
  visitor becomes the owner" race. The invite is checked first, so without a
  usable one, registering reveals nothing about which usernames exist and
  hashes no password.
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
  Revoking a session from the device list does the same for that session.
  Changing the password ends every other session. The server closes these
  connections itself, and takes them out of any call, so an app that stops
  reading can't stay connected.
- Removing or banning a member deletes their sessions, closes their
  connections, resets their role, and deletes invites they made, so a removed
  admin's links stop working. Moving an admin down to a role that can't
  invite deletes their invites too. Banned accounts can't log in or
  re-register.
- A removed member can only rejoin as their old account by proving its
  password. Without it, the name of a removed or banned account answers
  "username taken", like any other name; only the right password learns that
  the account is banned.
- At most 10 password logins or registrations per minute from one address
  (for IPv6, one /64 network). Reconnecting with a saved session has its own
  limit of 120 per minute, since session tokens can't be guessed, so a
  household or phones sharing a carrier's address can all reconnect after a
  restart. A login reveals that an account was removed or banned only after
  the right password.
- Changing the password or deleting the account checks the current password
  at most 5 times per 10 minutes per account, so a stolen session can't be
  used to guess it. At most two passwords are hashed or checked at once,
  which bounds the memory and CPU Argon2 can take.
- A connection that does not log in within 10 seconds is closed; a login
  still being checked at that point gets up to 20 seconds more.

### Authorization

- Roles are owner, admin, moderator, and member. Acting on someone (deleting
  their message, changing their role, removing or banning them) needs a
  higher role than theirs; the [protocol](PROTOCOL.md#roles) lists what each
  role may do.
- Every member can read every text channel. Direct conversations, their
  messages, their images, and their events reach only their members; a
  channel someone can't read looks the same as one that doesn't exist, and
  so does a message in it.
- Only the author can edit a message.
- An upload can be attached only by whoever uploaded it, within an hour,
  unless it's in the GIF library.
- Only the uploader can put a GIF that was shared in a direct conversation
  into the GIF library; anyone can add one posted in a text channel.

### Input and resource limits

- Requests and responses are at most 1 MiB, event frames 256 KiB.
- At most 256 connections, 16 of them from one address (for IPv6, one /64
  network), and 32 concurrent requests per connection. Before logging in, a
  connection may have 4 requests open, of at most 64 KiB each. Once an
  address has a connection, or the server is half full, new connections must
  first prove their address with a QUIC retry. Apps cannot open
  unidirectional streams.
- Each member can send two uploads at a time; more wait their turn, so
  nobody can make the server hold many 16 MB files at once.
- Usernames, channel names, messages, reactions, tags, and searches are
  validated as described in [PROTOCOL.md](PROTOCOL.md#input-rules), by the same
  code in the server and the apps.
- Each member may send 20 messages per 10 seconds across all channels; slow
  mode can lower that per channel. Edits (including renaming, starting, or
  leaving conversations and changing the GIF library) are limited to 20 and
  reactions to 30 per 10 seconds, so one member can't flood everyone's
  events.
- Pages of messages stop before 900 KiB, so long messages can't make a
  channel too big to load.
- Search terms are quoted before they reach SQLite's full-text search, so its
  query syntax can't be injected.
- The apps escape everything people type before drawing it, then apply only
  the formatting they recognise; links open only for `http` and `https`.
- Malformed requests are answered with `InvalidInput`. Internal failures are
  logged on the server and reported to the app only as a generic error.
- Campfire's own crates contain no `unsafe` code, apart from the
  `#[unsafe(no_mangle)]` attribute Android needs on the app's entry point and
  the two calls in `crates/app/src/android.rs` that wrap the Java VM and
  activity pointers handed over by Android.

### Images

- Uploads are at most 16 MB and must be PNG, JPEG, GIF, or WebP, judged by
  their content, not their name.
- The server decodes every image and encodes it again, so EXIF, GPS, and other
  metadata never get stored. It applies the photo's rotation first. GIFs are
  rewritten frame by frame without loss, dropping comments and extensions.
- Decoding has limits on size (12,000 pixels a side and 50 megapixels,
  checked before decoding), memory (256 MiB per image, 64 MiB per GIF frame),
  and frame count (1,000), and at most two images decode at once. Big photos
  are shrunk by averaging, which needs no memory beyond the result.
- Every GIF frame must lie inside the GIF's size, and an animation's width ×
  height × frames (counting at most the 300 frames apps keep) can be at most
  16,777,216 pixels, so holding one in an app takes at most 64 MiB.
- Total image storage has a ceiling the owner sets (2 GB by default).
- Deleting a message, a channel, or an account deletes its image files at
  once, as does a direct conversation that ends because an account was
  deleted. Images still used elsewhere, such as GIF library entries others
  added, stay. Unsent uploads are deleted after an hour.

### Backups

- Backups are encrypted with a passphrase in the [age](https://age-encryption.org)
  format (scrypt), so the file alone reveals nothing useful.
- While a backup is being made, the unencrypted copy of the database sits
  in a private folder inside the data directory, never beside the backup
  file, which may be in a synced folder. A copy left behind by a crash is
  deleted by the next backup.
- Restoring checks the passphrase, the format, and the database's integrity
  before touching the server, and keeps the replaced data. It unpacks only
  plain files and folders, and refuses a backup holding links.
- Campfire Host keeps the backup passphrase in the system password store, or
  failing that in an owner-only file beside the server's data, so daily
  backups can run.

### Hosting on a VPS

- Campfire Host connects with SSH (russh, preferring a post-quantum key
  exchange), logs in with a key or a password, and remembers each server's
  host key the first time, refusing a different one later.
- Passwords are never saved. A password given for sudo reaches the server on
  standard input, never on a command line.
- The server binary is downloaded on the VPS from the GitHub release matching
  Campfire Host's version and checked against that release's `SHA256SUMS`.
- The service runs as a throwaway system user that can write only to its own
  data directory, with the hardening in the [self-hosting
  guide](SELF-HOSTING.md#5-run-it-as-a-service-linux).

### Apps

- Desktop apps keep session tokens in the system password store (Keychain,
  Windows Credential Manager, or the Secret Service); without one, in an
  owner-only file. Android keeps them in app-private storage.
- A second copy of an app hands invite links to the first over a loopback
  socket guarded by a random secret in an owner-only file.

### Calls and screen sharing

- Call audio and screen pictures are encrypted end to end with keys the
  server can't open; the design is in [CALLS.md](CALLS.md). Everyone in a
  call sees the same four-word call code when everyone sees the same people
  with the same keys. The words come from a commit-then-reveal exchange, so
  a server can't search for keys that happen to give matching words; a check
  that fails shows a warning instead.
- When someone joins or leaves, the others switch to new keys, so a newcomer
  can't read what came before and the one who left can't follow what comes
  after. A replaced key stops working three seconds later, an older key is
  never taken back, and each packet opens at most once, so the server can't
  play old audio again.
- The server forwards media only within a call, screen pictures and shared
  sound only to those watching, and requests for pictures only from those
  watching. Each connection may send at most 1.25 MB/s, of which 16 kB/s of
  audio, and the server passes on at most 6.25 MB/s from one member, every
  copy counted. Call requests that would flood others with events are
  refused.
- A screen tile that claims a size other than its place in the picture is
  refused before it is decoded, so another call member can't make a viewer
  allocate a huge image. A video picture is put together from at most 4,096
  pieces, a watcher holds at most eight unfinished ones, and a decoded
  picture over 4096 pixels wide or tall is dropped.
- Sharing a screen always starts with a click, and on Wayland with the
  desktop's own picker. On X11, Windows, and macOS a whole screen is shared,
  whatever is on it; with several screens Campfire asks which.
- Sharing the computer's sound is a separate choice in the same dialog. It
  sends everything the computer plays apart from Campfire itself, including
  notification sounds from other apps.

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
  anyone with access to the machine, can read everything, direct messages
  included.
- The owner link is printed to the terminal or service journal. Anyone who can
  read that output before it is used can claim the server.
- Rate limits are per address, held in memory, and reset on restart. Logins
  have no per-account lockout, so an attacker with many addresses is slowed
  only by Argon2's cost and the two-at-a-time limit on password checks, which
  also means such an attacker can slow down everyone's password logins.
  Reconnecting with a saved session doesn't check a password and isn't
  slowed.
- A backup is only as safe as its passphrase. Campfire Host stores the
  passphrase on the hosting computer, which already holds the unencrypted
  data; the encryption protects copies kept elsewhere.
- Search indexes message text in the database, so deleted messages leave the
  index immediately but SQLite may keep old pages on disk until they are
  reused.
- Campfire Host opens a UDP port on the home router over UPnP, PCP, or
  NAT-PMP while it runs. None of these protocols is authenticated, and any
  program on the local network can use them the same way; switch them off on
  the router if that matters to you, set `CAMPFIRE_HOST_NO_UPNP=1`, and forward
  the port by hand.
- On Android, session tokens are in app-private storage, not the Android
  Keystore. Without a system password store on desktop, they are in an
  owner-only file.
- The call encryption has not had an independent review, and a malicious
  server can listen in by handing out its own keys unless people compare the
  call code.
- Every call member holds every other member's media key, so who sent a
  packet rests on the slot the server stamps on it: a member working with the
  server could send audio or a screen that others take as someone else's.
- Watching a screen decodes QOI and JPEG from other call members with the
  `qoi` and `image` crates, and H.264 with OpenH264, which is C++, inside
  the app. Only call members can send it (it is encrypted with their media
  keys), but a flaw in OpenH264 could let one of them affect a watcher's
  app.
- Image decoding uses the `image` and `gif` crates. A flaw in a decoder could
  affect the server, which is why decoding is limited as above.
- Release APKs are signed with the project's key. APKs from ordinary CI runs
  are signed with a key made for that run alone, so they can't install as an
  update to a release, and can't prove they came from the same place as the
  last one.
- The Android signing key is a GitHub Actions secret that only the release
  workflow uses. It is available to that APK build, including the build
  scripts of every dependency, so it is only as safe as the GitHub account and
  those dependencies.
- Windows and macOS builds are not signed with a Microsoft or Apple
  certificate. Their origin can be checked with `gh attestation verify`, but
  both systems may warn before running them.
- A build provenance attestation shows where and from which commit a file was
  built. It says nothing about whether that code, or any dependency, is safe.
- Losing the data directory loses the server's identity; everyone must be
  invited again.
- When installing on a VPS, the first connection trusts whatever host key the
  server presents (as `ssh` does). Compare it with your provider's console if
  that matters; Campfire Host logs it.
- The release download on a VPS is checked against `SHA256SUMS` from the same
  release, which catches damage but not a release replaced as a whole; the
  attestation check (`gh attestation verify`) isn't run there.
- A remote backup passes the backup passphrase to the server inside a script
  on standard input; it is briefly in that root shell's environment.

## Reporting a vulnerability

Follow the repository's [security policy](../SECURITY.md). Do not publish a
working exploit, credentials, or private server data in a public issue.
