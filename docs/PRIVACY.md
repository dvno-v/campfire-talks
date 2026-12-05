# Privacy and data inventory

Campfire contains no analytics, advertising, tracking, telemetry, crash
reporting, update checks, or third-party identity provider. The server talks
only to the apps that connect to it, and the apps talk only to the servers you
join.

## Stored by the server

| Data | Why | How long |
| --- | --- | --- |
| Username, Argon2id password hash, role, creation time | Logging in and permissions | Until removed (account deletion arrives in Milestone 4) |
| Session token digest, account, creation and expiry time | Staying logged in | 30 days after the last login or resume; deleted at logout or within a minute of expiring |
| Invite code digest, role, creator, creation time, expiry, use count | Invite-only joining | Deleted within a minute of expiring or being used up |
| Channel names and creation times | Conversation structure | Until removed |
| Messages: channel, author, text, sent and edited time | Conversation history | Indefinitely, until retention settings arrive in Milestone 4 |
| Server name | Shown in the app | Life of the server |
| Server certificate and private key | Proving the server's identity | Life of the server |
| Schema version | Upgrading the database | Life of the server |

Never stored: raw passwords, raw session tokens, raw invite codes, IP
addresses, device details, locations, or a history of who was online when.

## Held only in memory

- IP addresses of recent login attempts, for the rate limit: forgotten within
  about a minute.
- Which connection belongs to which account: gone when the connection closes.
- Who is online right now, which every member of the server can see: updated
  as people connect and disconnect, never written down.
- The network address of each open connection, which QUIC needs to send
  packets: gone when the connection closes.

## Logs

The server logs its listening address at startup and internal errors. It does
not log requests, usernames, IP addresses, or message contents. The one
sensitive thing it prints is the one-time owner link on a fresh server.

## What the app stores

One file, `servers.json`, listing each server you joined: its address,
certificate fingerprint, name, your username, and your session token. Messages
are not saved on the device; they are fetched from the server each time.

| Platform | Location |
| --- | --- |
| Linux | `~/.local/share/campfire/`, file mode 0600 |
| macOS | `~/Library/Application Support/campfire/`, file mode 0600 |
| Windows | `%APPDATA%\campfire\`, inside your user profile |
| Android | The app's private storage |

The session token is as good as your password for that server until it expires
or you log out, so anyone who can read that file can act as you. Moving tokens
into the platform's credential store is planned. When the server ends a
session, the app deletes its token from the file.

## What Campfire Host stores

`host.json` (server name, port, and any address you typed for invite links) and
the server's data directory, both under `campfire-host/` in the same per-user
data folder as the app. To find its public address and open the port it talks
only to your router, over UPnP, PCP, or NAT-PMP on the local network.

## Honest boundary

The server owner can read every message and see who is connected and when.
"No data collection" means Campfire does no secondary collection or tracking;
it does not mean a server can work without storing the conversations you ask it
to keep. Your internet provider, the server's provider, and anyone watching the
network can see that your device talks to the server's address, how much, and
when, though not what is said.
