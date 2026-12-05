# Hosting a Campfire server

This guide covers the headless `campfire-server`, for a VPS or an always-on
machine. To host from your own desktop, Campfire Host does all of this for you;
see the [README](../README.md#host-a-server). Campfire Host can also set up a
VPS over SSH. The first time it connects, it shows the server's SSH key
fingerprint and waits for you to confirm it: if your provider's control panel
shows a fingerprint for the server, check that they match.

No domain name, HTTPS certificate, reverse proxy, or Docker is needed.

## What you need

- A computer that stays on: a home PC, a small single-board computer, or a
  cheap VPS. Linux, Windows, and macOS all work.
- One UDP port friends can reach: 7443 unless you choose another.

## 1. Install

Download `campfire-server` from the
[latest release](https://github.com/dvno-v/campfire-talks/releases) and check
it before running it. With the [GitHub CLI](https://cli.github.com), logged in:

```bash
gh release download --repo dvno-v/campfire-talks --clobber \
  --pattern 'campfire-server-*-linux-x86_64.tar.gz' --pattern SHA256SUMS
gh attestation verify SHA256SUMS --repo dvno-v/campfire-talks
sha256sum -c SHA256SUMS --ignore-missing
tar -xzf campfire-server-*-linux-x86_64.tar.gz --strip-components=1
```

`gh attestation verify` shows that `SHA256SUMS` was made by this repository's
release workflow, and `sha256sum -c` then shows the download matches it.
Without the GitHub CLI, download both files from the releases page and run only
the `sha256sum` line: that catches a damaged download, but not a swapped one.

The result is `campfire-server`, a single self-contained file. Copy it wherever
you like.

Use `linux-aarch64` instead of `linux-x86_64` on ARM machines, such as an ARM
VPS or a Raspberry Pi running a 64-bit system. The Linux builds need Ubuntu
24.04, Debian 13, or another system at least as new; on anything older, build
from source instead. Windows and macOS builds are in the release too.

### Or build from source

You need [Rust](https://rustup.rs) (stable):

```bash
git clone https://github.com/dvno-v/campfire-talks.git
cd campfire-talks
cargo build --release -p campfire-serverd
```

The result is `target/release/campfire-server`.

## 2. Choose the address friends will use

Invite links contain the address given to `--advertise`. Use whichever fits:

- a VPS: its public IP address;
- a home connection: your public IP address, as shown on your router's status
  page, or a dynamic DNS name if that address changes;
- everyone on the same network: the server's LAN address.

## 3. Start it

```bash
./campfire-server --advertise 203.0.113.5 --name "Friends"
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--data-dir` | `campfire-data` | Database and server identity. Back this up. |
| `--listen` | `0.0.0.0:7443` | UDP address to listen on; `[::]:7443` for IPv6 |
| `--advertise` | `localhost` | Host or IP address written into invite links |
| `--name` | `Campfire` | Server name, used only when the server is first created |

On first start it prints something like:

```text
Campfire is running on UDP 0.0.0.0:7443
Server fingerprint: 6Biy9EWiyY2bL_om10IRugaItGVLpdlX2hCQGj0X-ho

Create the owner account with this one-time link:

    campfire://203.0.113.5:7443/5fNNVxl11poyOsdT5P8e#6Biy9EWiyY2bL_om10IRugaItGVLpdlX2hCQGj0X-ho
```

Open that link in the app and create your account; you are now the owner. The
link works once. Until someone uses it, every restart prints a new link and the
previous one stops working. Treat it like a password until it has been used:
anyone who has it first can claim the server.

## 4. Let friends reach it

### At home

Forward **UDP** port 7443 on your router to the server's LAN address. Router
pages call this "port forwarding", "virtual server", or "NAT rules". It must be
UDP; forwarding only TCP will not work.

If your router is plugged into another router or modem, often one from your
internet provider, the port must be forwarded on both: on the outer one to your
router's WAN address, and on your router to the server. A sign is a WAN address
on your router's status page starting with 192.168., 10., or 172.16. to 172.31.
Some provider modems have a "bridge" or "modem only" mode that removes the
second router instead.

Some internet providers use carrier-grade NAT, especially on mobile broadband
and some fibre plans. Then no port forward can work, because the public address
belongs to the provider. A sign is that the WAN address on your router's status
page is different from the address the outside world sees, often in the range
100.64.0.0–100.127.255.255. Ask the provider for a public IPv4 address, or use
a VPS.

Campfire Host recognises both cases from the router's WAN address and says
which one applies.

To test, connect from a phone on mobile data rather than from the same Wi-Fi.

### On a VPS

Allow inbound UDP 7443 in the provider's firewall panel and on the host, for
example `sudo ufw allow 7443/udp`.

## 5. Run it as a service (Linux)

```bash
sudo install -m 0755 campfire-server /usr/local/bin/   # target/release/campfire-server if you built it
sudo systemctl edit --force --full campfire.service
```

Paste this, changing the address and name:

```ini
[Unit]
Description=Campfire chat server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/campfire-server --data-dir /var/lib/campfire --advertise 203.0.113.5 --name "Friends"
DynamicUser=yes
StateDirectory=campfire
StateDirectoryMode=0700
Restart=on-failure
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
CapabilityBoundingSet=
SystemCallFilter=@system-service
MemoryMax=512M

[Install]
WantedBy=multi-user.target
```

Then:

```bash
sudo systemctl enable --now campfire
journalctl -u campfire        # the owner link is printed here on first start
```

The service runs as an unprivileged throwaway user that can write only to its
data directory. Port 7443 needs no special privileges.

## Backups

The data directory is the whole server: every account, message, image, and its
identity. `campfire-server backup` writes an encrypted copy, safe to take while
the server runs:

```bash
CAMPFIRE_BACKUP_PASSPHRASE='a long passphrase' \
  campfire-server backup --data-dir /var/lib/private/campfire --to friends-$(date +%F).campfire-backup
```

Without `CAMPFIRE_BACKUP_PASSPHRASE` it asks for the passphrase. The file is
encrypted in the [age](https://age-encryption.org) format, so `age -d` can also
open it if Campfire is ever unavailable. Without the passphrase, nobody can,
including you: write it down somewhere safe.

To restore, stop the server, then:

```bash
sudo systemctl stop campfire
sudo campfire-server restore friends-2026-12-05.campfire-backup --data-dir /var/lib/private/campfire
sudo systemctl start campfire
```

Restore checks the passphrase and the backup before changing anything, and
keeps the data it replaces in a folder beside it. The identity comes back too,
so existing apps and unused invite links keep working. Anything newer than the
backup is lost.

Campfire Host does the same from its window, and can back up every day. Daily
backups are named `<server>-automatic-<date>-<time>.campfire-backup`, and it
keeps the newest seven of those; it never deletes backups made by hand, backups
downloaded from a VPS, or other servers' backups.

## Upgrading

Download and check the new release as in step 1 (or pull the new source and
rebuild), replace the binary, and restart. The database upgrades itself on
start, and there is no downgrade path, so take a backup first.

During the rewrite the protocol changes without notice: upgrade the server and
the apps together.

## Troubleshooting

- **"listening on UDP … Address already in use"**: something else has the port,
  possibly another Campfire. Pick another with `--listen 0.0.0.0:7444` and
  forward that instead.
- **The app cannot reach the server**: check the UDP port forward, the host and
  provider firewalls, and the `--advertise` address. Test from outside your
  network.
- **The app refuses the server because its fingerprint changed**: the data
  directory was lost or replaced, so the server has a new identity. Restore the
  backup, or invite everyone again with new links.
