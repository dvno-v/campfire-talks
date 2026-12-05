# Architecture

Campfire is one server process per friend group, and native apps that talk to
it over QUIC. There is no web server, reverse proxy, or browser involved.

```text
 Chat app (desktop / Android)          Server manager (desktop, planned)
   └── client-core                       ├── client-core
         │                               └── server (embedded, in-process)
         │  QUIC on one UDP port,
         │  pinned certificate
         ▼
 campfire-server ──► data directory: SQLite database + server identity
   └── server (library)
```

## Crates

| Crate | Uses | Responsibility |
| --- | --- | --- |
| `proto` | serde, postcard | Request, response, and event types; framing; invite links; shared limits |
| `server` | proto, quinn, rustls, rusqlite | Identity, storage, authentication, authorization, event fan-out |
| `serverd` | server, clap | Command line: flags, printing the owner link, signal handling |
| `client-core` | proto, quinn, rustls | Connecting with a pinned fingerprint, typed requests, event channel |
| `voice` | proto, aws-lc-rs, cpal, aec3, mousiki, openh264, image, qoi | Calls: media encryption, the audio engine, screen pictures, and video |
| `app` | client-core, voice, slint, tokio | The chat app: Slint UI, saved servers, one background worker per server, calls, screen capture |
| `host` | server, slint, igd-next, qrcode | Campfire Host: runs the server in-process, router port mapping (UPnP, PCP, NAT-PMP), invite links and QR codes |

Boundary rules:

- `proto` has no networking or storage code. It is the contract between server
  and apps.
- The server is a library. Anything the headless binary does, the manager app
  can do by calling the same functions in its own process.
- `client-core` has no UI code, so the desktop and Android apps share every line
  of protocol and connection logic.
- Validation limits (name lengths, message size, invite lifetimes) live in
  `proto`, so apps can check input before sending it and the server enforces the
  same numbers.

## Trust without a domain name

On first start the server creates a self-signed certificate and keeps it in the
data directory. It never expires, because invite links and saved server entries
pin its SHA-256 fingerprint. Apps replace certificate-authority validation with
that pin and still verify the TLS handshake signature. Only TLS 1.3 is offered,
through rustls with aws-lc-rs, preferring the X25519MLKEM768 post-quantum key
exchange.

Losing the data directory means a new identity, and everyone has to be invited
again. Backups therefore include the identity files.

## Connections

Each app keeps one QUIC connection per server:

- Every request opens its own bidirectional stream, so a slow request never
  holds up another.
- After login, the server opens one unidirectional stream and pushes events on
  it until the connection ends.
- A connection logs in once. After logging out it stays unauthenticated; the
  app reconnects to log in again.

Every request reloads the session and user from the database, so an ended
session or changed role applies to the very next request. The wire format is in
[PROTOCOL.md](PROTOCOL.md).

## Inside the app

The app has two kinds of threads. The Slint UI thread owns all state in one
controller: saved servers, snapshots, loaded messages, and the Slint models the
UI draws from. A small Tokio runtime runs one worker per server, which
connects, logs in, forwards events, and reconnects with backoff (1 second up to
30) when the connection drops. Workers never touch state directly; they post
updates to the UI thread, so there is no locking around app state.

After every reconnect the app refetches the snapshot and the open channel's
history rather than trying to work out what it missed. Lists are updated row
by row, so a list keeps its scroll position as messages arrive.

The UI is a handful of `.slint` files with a phone layout below 720px wide:
navigation and conversation take turns on the screen instead of sitting side
by side.

A call adds threads of its own: one owns the microphone and speaker (some
platforms don't let audio streams move between threads), one rebuilds the
screen being watched, and, while sharing, one encodes and paces screen
pictures, one captures them, and, when sharing sound, one captures it and
one encodes and sends it. A Tokio task sorts incoming datagrams among them. The UI thread
holds the keys, hands them out, checks on speaking levels ten times a
second, and, while watching a screen, looks for new pictures every 15 ms. [CALLS.md](CALLS.md) has the
details.

## Inside Campfire Host

The manager links the server library and runs it in its own process; there is
no second program to install or supervise. One background task owns the
running server and the router mapping, and the UI sends it commands (start,
stop, new invite, change the advertised address). Backups run in a task of
their own. The backup passphrase lives in the system's password store, which
may wait for someone to unlock it, so it is only ever read off the UI thread
and outside the hosting loop: the server starts, renews its mapping, and stops
while the store waits.

To choose the address in invite links, it asks the router over UPnP for its WAN
address and to forward the UDP port to this computer. Any device on the network
can answer a UPnP search, so where the system names the default gateway, only
that address counts; if another device answers first, the gateway is asked
directly. If nothing answers UPnP, or the router refuses, it asks the default
gateway again with PCP (RFC 6887) and then NAT-PMP (RFC 6886). Both are one
small UDP request to port 5351, written by hand in `natpmp.rs`. A router that
only speaks NAT-PMP answers the PCP request with "unsupported version"; one
that ignores PCP gets the NAT-PMP request after three tries (250 ms, 500 ms,
1 s). On Linux the gateway comes from the default route in `/proc/net/route`;
on other systems it is guessed as the .1 address of this computer's network,
and UPnP answers are not filtered.

The router's WAN address decides what invite links carry:

| WAN address | Meaning | Invite links carry |
| --- | --- | --- |
| Public | The port is open to everyone | The WAN address |
| 100.64.0.0/10 | Carrier-grade NAT: no mapping can help | The LAN address |
| 10/8, 172.16/12, 192.168/16 | Another router or modem in front; the port must be forwarded there too | The LAN address |
| None, or nothing usable | Not reachable from outside as far as the app can tell | The LAN address |

An address the person enters replaces the LAN address. PCP and NAT-PMP may
grant a different external port than the one asked for; invite links carry the
server's own port, so the app removes such a mapping and reports the port as
refused. The mapping is leased for an hour, renewed every half hour (or at half
the lease, if the router grants less) with the protocol that created it, and
removed when the server stops. Each renewal reads the WAN address again, so a
new address from the provider reaches new invite links. A router that only
accepts UPnP mappings without an expiry gets one, recorded in `host.json`, and
removed on the next start if the app did not stop cleanly.
`CAMPFIRE_HOST_NO_UPNP=1` switches off all three protocols. Nothing outside the
local network is contacted to find the public address.

Daily backups are named `<server>-automatic-<date>-<time>.campfire-backup`.
Only files with that name, for that server, are ever deleted, the oldest first,
keeping seven; backups made by hand or downloaded from a VPS are never deleted.

For a server on a VPS, Campfire Host keeps one SSH connection open while it
runs and drives the machine with shell scripts sent on standard input, as root
or through `sudo -k -S`, so the password never appears in a command line and
cached sudo credentials are never relied on. The first connection to an
address shows the server's SSH key fingerprint and logs in only once the
person confirms it; the key is then pinned in `vps-known-hosts.json`, and a
different key later is refused until the server is forgotten and set up again.
The server runs as a systemd service with a dynamic user. A VPS backup is
written under `/var/tmp` there, streamed into a `.partial` file here, and
renamed only once the command reported success and the file starts like an
age file.

## Events

The server fans events out through one in-memory broadcast channel. Each
logged-in connection has a task forwarding events to its event stream. A
connection that falls more than 1,024 events behind receives `Resync` instead
of the events it missed, and the app refetches state.

Ending sessions doesn't use that channel. The server keeps a list of
logged-in connections, and logging out, revoking a session, changing the
password, removing or banning someone, and deleting an account close the
affected connections directly and take them out of their calls, whether or
not they are reading their events.

## Storage

SQLite in WAL mode, one connection behind a mutex, every call on Tokio's
blocking thread pool. Schema changes are an ordered list of SQL steps tracked by
`PRAGMA user_version`; a released step is never edited, only followed by new
ones.

```text
data directory (0700)
├── campfire.db, -wal, -shm   accounts, sessions, invites, channels, messages
├── server-cert.der (0600)    the pinned identity
└── server-key.der  (0600)
```

The modes apply on Linux and macOS; on Windows the files get the
permissions of the folder they are in.

A housekeeping task runs every minute: it deletes expired sessions and spent or
expired invites, and forgets rate-limited addresses whose window has passed.

## One server, one community

The old version hosted several communities per server. Now a server *is* the
community, and the app keeps a list of servers, much like Discord's server rail.
Whoever uses the owner link first owns the server.

## Limits

Built on Tokio, so an idle connection costs a little memory rather than a
thread. Explicit limits refuse work beyond them instead of degrading. When an
address already has a connection open, or the server is half full, a new
connection first has to show it can receive packets at its address (a QUIC
retry), so forged addresses can't use up anyone's share. The constants are
at the top of `crates/server/src/lib.rs`.

| Limit | Value |
| --- | --- |
| Open connections | 256 |
| Open connections from one address (IPv6: one /64 network) | 16 |
| Concurrent requests per connection | 32; 4 before logging in |
| Request or response size | 1 MiB; requests 64 KiB before logging in |
| Data on its way to the server before logging in | 256 KiB |
| Uploads one member sends at once | 2 |
| Event frame size | 256 KiB |
| Time allowed to log in after connecting | 10 s, plus up to 20 s for a login still being checked |
| Idle timeout (apps send keep-alives every 10 s) | 30 s |
| Password logins and registrations per address (IPv6: one /64) | 10 per minute |
| Reconnections with a saved session per address | 120 per minute |
| Password checks for one account while logged in | 5 per 10 minutes |
| Passwords hashed or checked at once | 2 |

## Why not microservices

For a handful of friends, splitting chat, identity, storage, and media into
separate network services adds secrets, failure modes, and setup steps without
improving privacy. Calls run in the same process, over the same QUIC
connection, for the same reason: the server forwards encrypted datagrams and
needs no separate media server.
