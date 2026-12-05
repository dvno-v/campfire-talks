# Protocol

The source of truth is `crates/proto`. This page explains how the pieces fit;
when the two disagree, the code wins and this page is a bug.

## Transport

- QUIC on one UDP port (7443 by default), TLS 1.3 only.
- ALPN `campfire/3`. The number changes whenever the protocol changes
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

The owner link printed by a fresh server uses the same format. The desktop and
Android apps register themselves as the handler for `campfire://`.

## Encoding

Messages are Rust enums encoded with [postcard](https://docs.rs/postcard).
Postcard is not self-describing: field order and variant order *are* the
format. Appending a variant keeps the newer side able to read everything the
older side sends, but the older side cannot read the new variant. Any other
change to these types is incompatible. Until the first release the protocol
changes freely; after it, incompatible changes bump the ALPN.

## Streams

**Requests.** The client opens a bidirectional stream and writes one frame: a
big-endian `u32` length, then the encoded `Request` (at most 1 MiB, or
64 KiB before logging in). For
`Upload` it then writes exactly `size` bytes of the file. It finishes its side.
The server answers with one `Response` frame and, after `Payload { size, .. }`,
exactly `size` bytes, then finishes.

**Events.** After a successful `Register`, `Login`, or `Resume`, the server
opens one unidirectional stream and writes `Event` frames (same framing, at
most 256 KiB each) until the connection ends. Each event has an audience:
events in a direct conversation go only to its members, and `ReadMarker` and
`NotifyChanged` only to the reader's own connections.

A connection that falls more than 1,024 events behind receives `Resync`
instead of what it missed, and should fetch a new `Snapshot`.

## Requests

"Needs" is the lowest role allowed; members can act only on people with a
lower role than their own (see [roles](#roles)).

### Sessions

| Request | Needs | Response |
| --- | --- | --- |
| `Register { invite, username, password, device }` | — | `Session` |
| `Login { username, password, device }` | — | `Session` |
| `Resume { token }` | — | `Session` |
| `Logout` | member | `Ok` |
| `Snapshot` | member | `Snapshot` |

- `Register`, `Login`, and `Resume` log the connection in and start the event
  stream. A connection can log in once; another attempt gets `Conflict`.
- `device` is a label such as "Android phone", shown in the account's device
  list.
- A member who was removed comes back by registering with a new invite and
  their old username and password; the account is reactivated.
- Sessions last 30 days from the last login or resume.
- `Snapshot` holds the server's name, settings, and storage use; your account;
  every account including removed and banned ones (so old messages keep their
  names); text channels plus your direct conversations; your read position,
  unread count, mention count, and notification choice per channel; and who is
  online.

### Channels and conversations

| Request | Needs | Response |
| --- | --- | --- |
| `CreateChannel { name, voice }` | admin | `Channel` |
| `UpdateChannel { channel, changes }` | admin (text); member of it (direct) | `Channel` |
| `DeleteChannel { channel }` | admin | `Ok` |
| `OpenDirect { members }` | member | `Channel` |
| `LeaveDirect { channel }` | member of it | `Ok` |

- `changes` sets any of name, topic, the lowest role allowed to post, and slow
  mode in seconds. Direct conversations only have a name.
- A server keeps at least one text channel. Deleting one deletes its messages.
- With `voice`, the channel is a voice channel: it has a call and no
  messages, so history and posting requests for it are refused.
- `OpenDirect` returns the existing conversation with exactly those people
  (plus you) or starts one: 2–10 people in all. One-to-one conversations can't
  be left.

### Messages

| Request | Needs | Response |
| --- | --- | --- |
| `History { channel, before, limit }` | can read it | `Messages` |
| `SendMessage { channel, body, reply_to, attachments }` | can post there | `Message` |
| `EditMessage { message, body }` | author | `Message` |
| `DeleteMessage { message }` | author, or moderator above the author | `Ok` |
| `React { message, emoji, add }` | can read it | `Ok` |
| `Typing { channel }` | can post there | `Ok` |
| `MarkRead { channel, message }` | can read it | `Ok` |
| `Search { query, channel, before }` | member | `Messages` |

- `History` returns up to `limit` messages (1–100), newest first, older than
  `before` when set. A page stops early rather than pass 900 KiB, so it can
  hold fewer than `limit` messages while older ones remain: ask again with
  `before` set to the oldest one received. Only an empty page means there is
  nothing older. Search pages work the same way.
- `attachments` are uploads you made in the last hour that aren't attached
  yet, or images in the GIF library.
- Slow mode applies to members; moderators and above are exempt.
- `MarkRead` only moves the marker forward.
- `Search` matches every word, or the start of a word, in channels you can
  read; at most 50 results per page, newest first.

### Members and invites

| Request | Needs | Response |
| --- | --- | --- |
| `SetRole { user, role }` | moderator above them and above `role` | `Ok` |
| `RemoveMember { user, ban }` | moderator above them | `Ok` |
| `Unban { user }` | moderator | `Ok` |
| `CreateInvite { max_uses, ttl_secs }` | admin | `Invite` |
| `ListInvites` | admin | `Invites` |
| `RevokeInvite { id }` | admin | `Ok` |

- Only the owner can make someone else owner; they become an admin.
- A role below admin can't invite, so moving an admin down deletes the
  invites they made.
- Removing or banning ends the person's sessions (closed with `REMOVED` or
  `BANNED`), resets their role to member, and deletes invites they made. Their
  messages stay.
- Invites allow 1–100 uses and last 5 minutes to 30 days. Codes are stored only
  as digests, so `ListInvites` shows uses and expiry but never the code.

### Account

| Request | Needs | Response |
| --- | --- | --- |
| `ChangePassword { current, new }` | member | `Ok` |
| `ListSessions` | member | `Sessions` |
| `RevokeSession { id }` | member | `Ok` |
| `SetNotify { channel, mode }` | member | `Ok` |
| `ExportAccount` | member | `Payload` + JSON |
| `DeletionPlan` | member | `DeletionPlan` |
| `DeleteAccount { password }` | member | `Ok` |

- Changing the password ends every other session.
- `SetNotify` with no channel sets the account default (all messages, mentions
  only, or nothing); with a channel it overrides the default, or clears the
  override when `mode` is empty.
- `DeleteAccount` erases the account with its messages, reactions, uploads,
  and the GIFs it added. Images other people uploaded stay wherever else they
  are used. A direct conversation left with one person ends, with its call.
  If it owns the server, ownership passes to the member `DeletionPlan` names:
  the highest role, then the longest there.

### Server

| Request | Needs | Response |
| --- | --- | --- |
| `UpdateServer { changes }` | admin (storage limit: owner) | `Server` |

`changes` sets any of the name, how many days to keep messages and images (0
keeps them), and the image storage limit (at least 64 MB).

### Images and the GIF library

| Request | Needs | Response |
| --- | --- | --- |
| `Upload { name, size }` + bytes | member | `Attachment` |
| `Download { media, thumbnail }` | can see it | `Payload` + bytes |
| `SearchGifs { query }` | member | `Gifs` |
| `AddGif { media, tags }` | your upload, or posted in a text channel | `Gif` |
| `RemoveGif { id }` | whoever added it, or moderator | `Ok` |

- Uploads are PNG, JPEG, GIF, or WebP, at most 16 MB. The server decodes and
  re-encodes them, which drops metadata such as camera details and location,
  applies the photo's rotation, shrinks anything over 4096 pixels, and makes a
  480-pixel preview. GIF frames are rewritten without loss; comments and other
  extras are dropped.
- Still images can have at most 50 megapixels. GIFs can be at most 2048
  pixels a side with 1,000 frames, every frame inside the GIF's size, and
  width × height × frames (counting at most 300, the frames apps keep) at
  most 16,777,216, so an app holds one in at most 64 MiB.
- Uploads refused when the server's image storage is full get `StorageFull`.
- You can see an image you uploaded, one in the GIF library, or one attached
  to a message in a channel you can read.
- Only animated GIFs go in the library. Tags are 1–8 words; search matches the
  start of tags and lists the most used first.

### Calls

| Request | Needs | Response |
| --- | --- | --- |
| `JoinCall { channel, public_key }` | can see a voice channel or direct conversation | `Call { slot, participants }` |
| `LeaveCall` | in a call | `Ok` |
| `CallState { muted, deafened, sharing_screen }` | in a call | `Ok` |
| `ShareKeys { keys }` | in a call | `Ok` |
| `WatchScreen { slot }` | in a call | `Ok` |
| `CallCode { round, step }` | in a call | `Ok` |

- A connection is in at most one call; joining another leaves the first, and
  closing the connection leaves too, as does leaving the group conversation
  the call is in. A call holds at most 16 people. Each member gets a *slot*,
  a small number naming that device in the call.
- `public_key` is the device's X25519 key for this call. `ShareKeys` passes
  each sealed media key (at most 128 bytes) to the one member in its
  `to_slot`, who receives `KeyShared`. See [CALLS.md](CALLS.md) for what is
  inside.
- `WatchScreen { slot: Some(n) }` asks for the screen shared from slot `n`;
  `None` stops.
- Each member in the list (`VoiceParticipant`) carries the call code's
  `round`, the same for everyone and new whenever someone joins or leaves,
  and the member's `commitment` and `reveal` for that round once sent.
  `CallCode` sends them: `step` is `Commit(hash)` and then `Reveal(value)`.
  A step for another round is ignored; a different commitment or value for
  the same round, or a value before a commitment, is refused (`Conflict`).
  [CALLS.md](CALLS.md) has the exchange.
- Everyone who can see the channel receives `CallChanged` with the full list
  of members whenever it changes, and the snapshot lists the calls going on.
- Each person's call requests may cause at most 128 events a second, 512 at
  once (a `ShareKeys` counts one per key); beyond that they're refused with
  `RateLimited`.

**Media datagrams.** Audio and screen pictures travel as QUIC datagrams on
the same connection, never on streams. What an app sends:

```text
version (1) | kind (1) | sequence (u32, big-endian) | payload
```

The server checks the sender is in a call, adds the sender's slot, and
forwards:

```text
version (1) | kind (1) | slot (u16) | sequence (u32) | payload
```

| Kind | Goes to | Payload |
| --- | --- | --- |
| 1 audio | everyone else in the call who isn't deafened | encrypted Opus |
| 2 video | those watching the sender, while the sender says it is sharing | encrypted screen tile piece ("sharp text") |
| 3 keyframe request | the member in the slot named by the payload, if the sender is watching that member's screen | that slot (u16) |
| 4 screen video | those watching the sender, while the sender says it is sharing | encrypted piece of an H.264 picture |
| 5 screen sound | those watching the sender, while the sender says it is sharing | encrypted stereo Opus |
| 6 resend request | the member in the slot named by the payload, if the sender is watching that member's screen | that slot (u16), a picture number (u32), and up to 256 piece numbers (u16 each); no piece numbers means the whole picture |

The version is 1. Datagrams over 1,200 bytes, of unknown kinds, or from
connections not in a call are dropped. Each connection may send at most
1.25 MB of media per second, of which 16 kB of audio and 32 kB of requests
for pictures, and the server passes
on at most 6.25 MB per second from each member, counting every copy; what's
over is dropped.

## Roles

From highest to lowest: owner, admin, moderator, member.

| | Member | Moderator | Admin | Owner |
| --- | --- | --- | --- | --- |
| Read, post, react, start conversations | ✓ | ✓ | ✓ | ✓ |
| Delete others' messages, remove and ban | | ✓ | ✓ | ✓ |
| Exempt from slow mode | | ✓ | ✓ | ✓ |
| Channels, invites, server settings | | | ✓ | ✓ |
| Storage limit, hand over the server | | | | ✓ |

Acting on someone always needs a higher role than theirs.

## Events

| Event | When |
| --- | --- |
| `MessageCreated`, `MessageEdited`, `MessageDeleted` | A message changed |
| `ReactionChanged` | Someone added or removed a reaction |
| `Typing` | Someone is typing; show it for a few seconds |
| `ChannelUpdated`, `ChannelDeleted` | A channel or conversation changed |
| `MemberJoined`, `MemberUpdated`, `MemberDeleted` | Accounts changed |
| `PresenceChanged` | Someone's first connection opened or last one closed |
| `ReadMarker`, `NotifyChanged` | Your own read position or notification choice, from another device |
| `ServerUpdated` | Name or settings changed |
| `CallChanged` | Someone joined or left a call, muted, deafened, started or stopped sharing, or sent a call-code step |
| `KeyShared` | A call member handed you their media key |
| `ScreenWatchers` | While you share your screen: how many are watching |
| `GifAdded`, `GifRemoved` | The GIF library changed |
| `Resync` | Events were dropped; fetch a new snapshot |

## Errors

`Error(ApiError { code, message })`. `message` is fit to show to a person.

| Code | Meaning |
| --- | --- |
| `Unauthenticated` | Log in first |
| `InvalidCredentials` | Wrong password, ended session, or unusable invite |
| `Forbidden` | Your role doesn't allow it, or you were removed or banned |
| `NotFound` | No such thing, or not one you can see |
| `InvalidInput` | Breaks an [input rule](#input-rules) |
| `Conflict` | Name taken, or already done |
| `RateLimited` | Too fast: logins, messages, edits, reactions, or slow mode |
| `StorageFull` | The server's image storage is full |
| `Internal` | The server failed; details are in its log only |

## Close codes

| Code | Meaning |
| --- | --- |
| 0 `NORMAL` | The client closed the connection |
| 1 `SERVER_SHUTDOWN` | The server is stopping |
| 2 `SESSION_ENDED` | The session was logged out or revoked |
| 3 `AUTH_TIMEOUT` | No login within 10 seconds |
| 4 `REMOVED` | A moderator removed this account |
| 5 `BANNED` | A moderator banned this account |
| 6 `ACCOUNT_DELETED` | The account was deleted |

## Input rules

These live in `campfire_proto::validate`, shared by the server and the apps.

| Field | Rule |
| --- | --- |
| Username | 2–32 characters of `A-Z a-z 0-9 _ - .`, unique ignoring case |
| Password | 12–1024 characters |
| Channel name | 1–32 characters of `a-z 0-9 - _` after lowercasing and joining words with `-` |
| Topic | One line, at most 200 characters, no invisible characters |
| Group or server name | One line, at most 40 characters, no invisible characters |
| Message | At most 4000 characters, no control characters except newline and tab, no direction overrides or isolates; may be empty only with attachments; at most 10 attachments |
| Reaction | One emoji from the shared list; at most 20 different reactions per message |
| GIF tags | 1–8 words of letters, digits, and `-`, up to 24 characters each |
| Search | 1–100 characters |

Invisible characters are direction overrides, isolates, and marks,
zero-width spaces, line and paragraph separators, blank-looking fillers, and
similar formatting codes; `validate::is_invisible` lists them. The joiners and
variation selectors that emoji are built from are allowed.
Device labels and upload names have such characters removed rather than
refused.

## Limits

| Limit | Value |
| --- | --- |
| Logins and registrations per address (IPv6: one /64) | 10 per minute |
| Resumes per address | 120 per minute |
| Password checks (`ChangePassword`, `DeleteAccount`) per account | 5 per 10 minutes |
| Messages per member, across channels | 20 per 10 seconds |
| Edits, and changes to conversations or the GIF library, per member | 20 per 10 seconds |
| Reactions per member | 30 per 10 seconds |
| Messages in one `History` or `Search` page | up to 900 KiB encoded |
| Upload size | 16 MB |
| Still image size | 50 megapixels |
| Animation width × height × frames (at most 300 counted) | 16,777,216 |
| Images decoded at once | 2 |
| Open connections | 256 |
| Open connections from one address (IPv6: one /64) | 16 |
| Concurrent requests per connection | 32; 4 before logging in |
| Uploads one member sends at once | 2 |
| People in one call | 16 |
| Media datagram size | 1,200 bytes |
| Media sent per connection | 1.25 MB per second, of which 16 kB of audio and 32 kB of requests for pictures |
| Media passed on from one call member, every copy counted | 6.25 MB per second |
| Events caused by one person's call requests | 128 per second, 512 at once |
