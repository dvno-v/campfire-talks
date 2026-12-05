# Calls

How voice calls and screen sharing work, what they protect, and what they
cost. The code is in `crates/voice` (encryption, audio, and screen pictures),
`crates/server/src/calls.rs` (forwarding), `crates/app/src/capture.rs`
(taking pictures of the screen), and `crates/proto` (messages and datagram
layout).

## Shape

Calls happen in voice channels and in direct conversations. Media rides the
same QUIC connection the app already has, as unreliable datagrams; there is
no separate media server, port, or relay.

The server is a forwarder: it receives each member's datagrams, stamps them
with the sender's *slot* (a small number naming that device in the call), and
sends them to everyone else in the call. It does not decode, mix, or store
anything, and it cannot read the audio.

```text
 Alice's app ──datagram──► server ──datagram (+ Alice's slot)──► Bob's app
                                 └─────────────────────────────► Cara's app
```

## Audio

| Step | What |
| --- | --- |
| Capture and playback | cpal, at the device's own rate, resampled to 48 kHz mono. On Windows and macOS you can pick the microphone and speaker in Settings → Calls; on Linux and Android calls follow the system's sound settings. The same page has a microphone test, which only shows a level and sends nothing |
| Echo cancellation, noise suppression, gain | `aec3`, a Rust port of WebRTC's AEC3 chain, fed with what the speaker plays |
| Codec | Opus (`mousiki`, a Rust port of libopus) in wideband speech mode, 24 kbit/s, 20 ms frames, in-band forward error correction |
| Cues | Two soft notes going up when someone joins (or you do), down when someone leaves; they go through the echo canceller, so only you hear them |
| Loss and jitter | A buffer per speaker starts after 3 packets (60 ms), conceals or rebuilds lost packets, and skips ahead if it falls more than 12 packets behind |

Wideband speech mode (16 kHz audio) is what phone networks call "HD voice";
it keeps Opus in its speech coder.

## Screen sharing

Anyone in a call on a desktop can share their screen; anyone in the call,
on a desktop or a phone, can watch.

| Step | What |
| --- | --- |
| Picking what to share | On Wayland, the desktop's own picker (the ScreenCast portal), which offers a screen or a window; on X11, Windows, and macOS, Campfire's own picker with a small picture of each screen when there's more than one |
| Capture | PipeWire on Wayland, `xcap` elsewhere; at most 10 pictures a second, scaled down to fit 1920×1200 |
| Picture format | 64-pixel tiles. Only tiles that changed are sent, each as one colour, lossless QOI (sharp text and interfaces), or JPEG when that's far smaller (photos) |
| Loss | Tiles don't depend on each other, so a lost datagram leaves one tile stale. A few unchanged tiles are resent every frame, so the whole screen is sent again about every five seconds |
| Newcomers | A new watcher sends a keyframe request and gets every tile at once |
| Pace | At most 250 kB/s (2 Mbit/s) per share; when the screen changes faster than that allows, pictures are skipped rather than queued |

This suits documents, code, slides, and apps. Fast motion, such as a game or
a video, looks choppy: it is a picture of the screen, not a video stream.

Screen pictures go only to the people watching that screen; the server
learns who is watching whom but not what's on the screen. The server tells
a sharer how many are watching, and with nobody watching the app sends
nothing. Stopping a share
on Wayland closes the portal session, so the desktop's "being shared"
indicator goes away with it.

## Encryption

### Keys

When a device joins a call it makes:

- an X25519 key pair used only for this call, whose public half the server
  shows to the other members;
- a random 32-byte **media key**, numbered by an *epoch* (a counter that
  wraps at 256).

### Handing out media keys

For every other member, the device seals its media key:

1. X25519 agreement between its call key and theirs.
2. HKDF-SHA256 over the shared secret, with salt `campfire call key v1` and
   info = channel id ‖ sender slot ‖ recipient slot ‖ sender public key ‖
   recipient public key. Binding the route means a sealed key can't be
   replayed to a different person or call.
3. ChaCha20-Poly1305 with a random 96-bit nonce, sealing epoch ‖ media key.

The sealed key (61 bytes) goes to the server in `ShareKeys`, which passes it
to that one connection only. The server can't open it.

Each device seals its key to everyone already present when it joins, and to
each newcomer as they arrive. When someone leaves, every remaining device
makes a new media key (the next epoch) and hands it out again, so whoever left
can't follow what's said afterwards. Receivers keep a sender's previous key
briefly so packets in flight during the change still play.

### Media

Each audio datagram's payload is epoch ‖ ChaCha20-Poly1305(media key, Opus
packet), and each screen datagram's is the same around one piece of a tile. The nonce is the packet's sequence number and kind, unique under
each key. The associated data is the protocol version, kind, sender slot,
sequence number, and channel id, so the server can't relabel who sent a
packet, reorder it as another sequence number, or replay it into another
call without the receiver noticing.

### Call code

Every member's app shows four words derived from SHA-256 over the call's
public keys, sorted. Everyone sees the same words exactly when everyone sees
the same set of people. Reading them out loud at the start of a sensitive call
catches a server that added a hidden listener or swapped someone's key.

### What this protects, and what it doesn't

- A server, or anyone who copies its traffic or data, can't hear calls,
  provided it hands out the real public keys.
- A server that is actively malicious *can* put itself in the middle by
  handing out its own keys. The call code exposes this when people compare
  it; nothing does if they don't.
- The server sees who is in which call, when, for how long, who is muted,
  who shares and who watches, and roughly when each person talks and how much
  a shared screen changes (from packet sizes and timing).
- A compromised device hears everything that device hears.
- This design has not had an independent review. Until it has, treat it as
  a written-down intention backed by tests, not a proven guarantee.

## Bandwidth

Measured with `cargo test -p campfire-voice measured_bitrate` on a
speech-like signal: **4,200 bytes per second** of datagrams per speaker
(about 34 kbit/s: Opus near 24.5 kbit/s plus 23 bytes of Campfire header and
authentication per packet, 50 packets per second). QUIC, UDP, and IP add
roughly 50 more bytes per packet, so about **56 kbit/s per speaker on the
wire**.

The server sends every speaker to every other member, so its upload is about
56 kbit/s × speakers × (members − 1), and each member downloads 56 kbit/s per
speaker. People who aren't talking still send (no silence suppression yet).

| People in the call, all with their microphone on | Server upload | Each member's download |
| --- | --- | --- |
| 2 | 0.11 Mbit/s | 0.06 Mbit/s |
| 4 | 0.67 Mbit/s | 0.17 Mbit/s |
| 6 | 1.7 Mbit/s | 0.28 Mbit/s |
| 8 | 3.1 Mbit/s | 0.39 Mbit/s |
| 16 (the maximum) | 13.4 Mbit/s | 0.84 Mbit/s |

A home connection with 10 Mbit/s of upload handles calls of up to about 12
people with every microphone on; muting when not talking stops a member from
sending at all. A VPS has far more upload than this.

The server also limits each connection to 600 kB/s of media, which leaves room
for screen sharing.

### Screen sharing

A share sends at most 250 kB/s (2 Mbit/s), and usually far less: only
changed tiles go out, plus the slow rolling refresh. Measured whole-screen
sizes (`crates/voice/src/screen.rs`, release build):

| Screen | Whole picture | Time at the full pace |
| --- | --- | --- |
| The Campfire app, 1291×832 | 73 kB | 0.3 s |
| A busy collage of app windows, scaled to 1920×1176 | 289 kB | 1.2 s |
| A full-screen photo, 1920×803 | 425 kB | 1.7 s |

Typing or scrolling changes a fraction of the tiles, so a share of a
document mostly costs tens of kB/s. The server sends a share to each
watcher, so its upload for a share is up to 2 Mbit/s per watcher: a home
connection with 10 Mbit/s of upload handles a share to four people alongside
the call's audio.
