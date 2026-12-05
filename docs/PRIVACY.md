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
- The network address of each open connection, which QUIC needs to send
  packets: gone when the connection closes.

## Logs

The server logs its listening address at startup and internal errors. It does
not log requests, usernames, IP addresses, or message contents. The one
sensitive thing it prints is the one-time owner link on a fresh server.

## What the apps store

Documented once the apps exist (Milestone 2). The plan: the list of servers
you joined with their fingerprints, and a session token per server, kept in the
platform's credential store where one is available.

## Honest boundary

The server owner can read every message and see who is connected and when.
"No data collection" means Campfire does no secondary collection or tracking;
it does not mean a server can work without storing the conversations you ask it
to keep. Your internet provider, the server's provider, and anyone watching the
network can see that your device talks to the server's address, how much, and
when, though not what is said.
