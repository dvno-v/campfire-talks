# Privacy and data inventory

Campfire contains no analytics, advertising, tracking, telemetry, crash
reporting, update checks, or third-party identity provider. The server talks
only to the apps that connect to it, and the apps talk only to the servers you
join.

## Stored by the server

| Data | Why | How long |
| --- | --- | --- |
| Username, Argon2id password hash, role, status (active, removed, banned), default notification choice, creation time | Logging in, permissions, moderation | Until the account is deleted; a removed or banned account stays so its messages keep their author |
| Session token digest, account, device label (such as "Android phone"), creation, last use, and expiry time | Staying logged in; the device list | 30 days after the last login or resume; deleted at logout, revocation, password change, removal, or within a minute of expiring |
| Invite code digest, role, creator, creation time, expiry, use count | Invite-only joining | Deleted when revoked, used up, expired, or its creator is removed |
| Channel names, topics, posting rules, slow mode | Conversation structure | Until the channel is deleted |
| Direct conversation members and optional group name | Who can read it | Until everyone has left or deleted their account |
| Messages: channel, author, text, sent and edited time, the message replied to | Conversation history | Until deleted by the author or a moderator, removed by the retention window, or the author deletes their account |
| A full-text index of message text | Search | Updated with every change to a message |
| Reactions: message, emoji, who, when | Reactions | With the message, or until taken back |
| Read position and notification choice per channel, per account | Unread markers and notifications | Until the account or channel is deleted |
| Images: the re-encoded file, a preview, name, type, size, dimensions, uploader, time | Sharing images | With the message they're attached to, the retention window, or the account; unsent uploads after an hour |
| GIF library entries: tags, who added them, how often used | Finding GIFs again | Until removed by whoever added them or a moderator, or that account is deleted |
| Server name, retention windows, storage limit | Settings | Life of the server |
| Server certificate and private key | Proving the server's identity | Life of the server |
| Schema version | Upgrading the database | Life of the server |

Never stored: raw passwords, raw session tokens, raw invite codes, IP
addresses, locations, image metadata (camera, GPS, and the like are removed
before an image is saved), or a history of who was online when.

You can download everything stored about your account (Settings → Privacy and
data) and delete the account, which erases its messages, reactions, images,
and the GIFs it added. Messages someone else wrote in reply to you stay.

## Held only in memory

- IP addresses (IPv6 by their /64 block) of recent logins, sign-ups, and
  reconnections, for the rate limits: forgotten within about a minute.
- How many times each account's password was checked in the last ten minutes
  (changing the password or deleting the account), for that rate limit.
- Which connection belongs to which account: gone when the connection closes.
- Who is online right now, which every member of the server can see: updated
  as people connect and disconnect, never written down.
- Who is typing, shown to the others in a conversation for a few seconds.
- Who is in which call, muted or not, and each call's public keys, while the
  call lasts. The server forwards call audio without being able to decrypt it,
  and keeps none of it; it does see when each person sends and how much.
- The network address of each open connection, which QUIC needs to send
  packets: gone when the connection closes.

## Logs

The server logs its listening address at startup and internal errors. It does
not log requests, usernames, IP addresses, or message contents. The one
sensitive thing it prints is the one-time owner link on a fresh server.
Campfire Host's activity log adds starting, stopping, the router's answer, and
backups; it lives in memory only.

## What the app stores

- `servers.json`: each server you joined, with its address, certificate
  fingerprint, name, and your username.
- Your session token for each server, in the system password store
  (Keychain, Windows Credential Manager, or the Secret Service on Linux). Where
  there is none, and on Android, it goes in `servers.json` instead.
- `prefs.json`: recently used emoji, your skin tone choice, your call
  devices, and how you last shared your screen and set its volume.
- `instance`: a port number and a random secret, so a second copy of the app
  can hand an invite link to the first.

Messages and images are not saved on the device; they are fetched from the
server each time and kept in memory while the app runs.

| Platform | Location |
| --- | --- |
| Linux | `~/.local/share/campfire/`, file mode 0600 |
| macOS | `~/Library/Application Support/campfire/`, file mode 0600 |
| Windows | `%APPDATA%\campfire\`, inside your user profile |
| Android | The app's private storage |

A session token is as good as your password for that server until it expires
or you log out, so anyone who can read it can act as you. When the server ends
a session, the app deletes its token.

On desktop the app also registers itself as the handler for `campfire://`
links: a `.desktop` file on Linux, a per-user registry entry on Windows.
Notifications go through the system's own notification service and show the
sender, the place, and the start of the message.

## What Campfire Host stores

`host.json` (server name, port, any address you typed for invite links, the
backup folder and schedule, the time of the last backup, and whether to stay
in the tray) and the server's data directory, both under `campfire-host/` in
the same per-user data folder as the app. The backup passphrase goes to the
system password store, or an owner-only file there. Backups go where you
choose, `Documents/Campfire backups` by default. Starting on login adds an
autostart entry (Linux), a `Run` registry value (Windows), or a launch agent
(macOS). To find its public address and open the port it talks
only to your router, over UPnP, PCP, or NAT-PMP on the local network.

## Honest boundary

The server owner can read every message and see who is connected and when.
"No data collection" means Campfire does no secondary collection or tracking;
it does not mean a server can work without storing the conversations you ask it
to keep. Your internet provider, the server's provider, and anyone watching the
network can see that your device talks to the server's address, how much, and
when, though not what is said.
