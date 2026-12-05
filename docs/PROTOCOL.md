# Protocol

The source of truth is `crates/proto`. This page explains how the pieces fit;
when the two disagree, the code wins and this page is a bug.

## Transport

- QUIC on one UDP port (7443 by default), TLS 1.3 only.
- ALPN `campfire/1`. The number changes whenever the protocol changes
  incompatibly, so an old app and a new server fail at the handshake rather
  than misreading each other.
- TLS server name `campfire`. It carries no meaning: trust comes from the pinned
  fingerprint.
- The client accepts exactly one certificate: the one whose SHA-256 over its DER
  encoding equals the fingerprint from the invite link. A chain with
  intermediates is refused.

## Invite links

```text
campfire://HOST:PORT/CODE#FINGERPRINT
```

| Part | Format |
| --- | --- |
| `HOST` | DNS name or IPv4 address, or an IPv6 address in brackets: `[2001:db8::1]` |
| `PORT` | 1–65535 |
| `CODE` | 8–64 characters of `A-Z a-z 0-9 - _`; the server issues 20 |
| `FINGERPRINT` | 32 bytes, base64url without padding (43 characters) |

The owner link printed by a fresh server uses the same format.

## Encoding

Messages are Rust enums encoded with [postcard](https://docs.rs/postcard).
Postcard is not self-describing: field order and variant order *are* the
format. Appending a variant keeps the newer side able to read everything the
older side sends, but the older side cannot read the new variant. Any other
change to these types is incompatible. Until the first release the protocol
changes freely; after it, incompatible changes bump the ALPN.

## Requests

The client opens a bidirectional stream, writes one encoded `Request`, and
finishes its side. The server writes one encoded `Response` and finishes. A
request or response larger than 1 MiB is refused.

| Request | Needs login | Success response |
| --- | --- | --- |
| `Register { invite, username, password }` | no | `Session` |
| `Login { username, password }` | no | `Session` |
| `Resume { token }` | no | `Session` |
| `Logout` | yes | `Ok` |
| `Snapshot` | yes | `Snapshot` |
| `CreateChannel { name }` | owner or admin | `Channel` |
| `History { channel, before, limit }` | yes | `Messages` |
| `SendMessage { channel, body }` | yes | `Message` |
| `CreateInvite { max_uses, ttl_secs }` | owner or admin | `Invite` |

Notes:

- `Register`, `Login`, and `Resume` log the connection in and start the event
  stream. A connection can log in once; another attempt gets `Conflict`.
- `Session { token, user }`: save `token` to reconnect later with `Resume`.
  Sessions last 30 days from the last login or resume.
- `Snapshot` includes the server name, your account, all members, all channels,
  and which members are online right now.
- `History` returns up to `limit` messages (clamped to 1–100), newest first, all
  older than `before` when it is set. Page backwards by passing the oldest id
  received.
- `CreateInvite` returns the code and its expiry; the app turns it into a link
  with the server address it already knows. 1–100 uses, 5 minutes to 30 days.
- `Logout` ends the session. Every other connection using it is closed with
  `SESSION_ENDED`; this one stays open, logged out.

### Input rules

| Field | Rule |
| --- | --- |
| Username | 2–32 characters of `A-Z a-z 0-9 _ - .`, unique ignoring case |
| Password | 12–1024 characters |
| Channel name | Lowercased, spaces become `-`; 1–32 characters of `a-z 0-9 - _` |
| Message | 1–4000 characters, not only whitespace, no control characters except newline and tab |

## Errors

A failed request returns `Response::Error(ApiError { code, message })`. The
message is human-readable English; apps should branch on `code`.

| Code | Meaning |
| --- | --- |
| `Unauthenticated` | Log in first |
| `InvalidCredentials` | Wrong username or password, ended session, or unusable invite |
| `Forbidden` | Your role does not allow this |
| `NotFound` | No such channel |
| `InvalidInput` | Malformed request or a value outside the rules above |
| `Conflict` | Name taken, or the connection is already logged in |
| `RateLimited` | Too many login attempts from this address; wait a minute |
| `Internal` | Server-side failure; details are in the server log only |

## Events

After login the server opens one unidirectional stream and writes frames: a
4-byte big-endian length, then an encoded `Event`. Frames are at most 256 KiB.

| Event | When |
| --- | --- |
| `MessageCreated(Message)` | Someone posted, including you |
| `ChannelCreated(Channel)` | A channel was added |
| `MemberJoined(User)` | Someone registered with an invite |
| `PresenceChanged { user, online }` | A member's first connection logged in, or their last one closed. A connection gets no event about itself |
| `Resync` | You fell behind and events were dropped: fetch `Snapshot` and history again |

Events can arrive just before or after the response to the request that caused
them, so apps should de-duplicate by id.

## Close codes

When the server closes a connection it uses one of these application codes:

| Code | Name | Meaning |
| --- | --- | --- |
| 0 | `NORMAL` | Ordinary close |
| 1 | `SERVER_SHUTDOWN` | The server is stopping; reconnect later |
| 2 | `SESSION_ENDED` | This session was logged out, possibly from another device |
| 3 | `AUTH_TIMEOUT` | The connection did not log in within 30 seconds |
