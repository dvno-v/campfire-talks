# Calls

How voice calls and screen sharing work, what they protect, and what they
cost. The code is in `crates/voice` (encryption, audio, screen pictures, and
video), `crates/server/src/calls.rs` (forwarding), `crates/app/src/capture.rs`
(taking pictures of the screen), `crates/app/src/sound.rs` (capturing the
computer's sound for a share), and `crates/proto` (messages and datagram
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
| Unplugged devices | A microphone or speaker that reports an error, or goes quiet for two seconds, is closed and opened again: the chosen one if it's back, otherwise the system's default. The call panel says so until sound flows again |
| Reconnecting | When the connection drops, the app joins the call again on the new one, as muted or deafened as before, and goes back to the screen it was watching. A screen share stops, and the app says so |

Wideband speech mode (16 kHz audio) is what phone networks call "HD voice";
it keeps Opus in its speech coder.

## Screen sharing

Anyone in a call on a desktop can share their screen; anyone in the call,
on a desktop or a phone, can watch. Sharing starts with a small dialog that
asks how to send the screen and whether to send its sound too. The app
remembers both answers for next time.

| Choice | Suits | Sent as | Pictures a second | Largest size |
| --- | --- | --- | --- | --- |
| Sharp text | Documents, code, slides, apps | Still tiles, lossless where it matters | up to 10 | 1920×1200 |
| 720p video (the default) | Videos, games, anything that moves | H.264 at 3 Mbit/s | 30 | 1280×720 |
| 1080p video | The same, sharper | H.264 at 6 Mbit/s | 30 | 1920×1080 |

Whichever is picked:

| Step | What |
| --- | --- |
| Picking what to share | On Wayland, the desktop's own picker (the ScreenCast portal), which offers a screen or a window; on X11, Windows, and macOS, Campfire's own picker with a small picture of each screen when there's more than one |
| Capture | PipeWire on Wayland, `xcap` elsewhere. Each picture is converted and scaled down to the chosen size in one pass (about 4 ms from 1080p to 720p, 10 ms from 1440p to 1080p) |
| Who gets it | Only the people watching that screen. The server learns who is watching whom but not what's on the screen. It tells a sharer how many are watching, and with nobody watching the app sends nothing |
| Requests | Only someone watching a screen can ask its sharer for a whole picture or for pieces again; the server drops such requests from anyone else. The sharer takes at most 64 requests waiting at once, gives each viewer a whole picture at most every 250 ms, and sends pieces again for each viewer at up to a quarter of the share's rate, for all of them together at up to half |

Stopping a share on Wayland closes the portal session, so the desktop's
"being shared" indicator goes away with it.

### Sharp text

| Step | What |
| --- | --- |
| Picture format | 64-pixel tiles. Only tiles that changed are sent, each as one colour, lossless QOI (sharp text and interfaces), or JPEG when that's far smaller (photos) |
| Loss | Tiles don't depend on each other, so a lost datagram leaves one tile stale. A few unchanged tiles are resent every frame, so the whole screen is sent again about every five seconds |
| Newcomers | A new watcher sends a keyframe request and gets every tile at once |
| Pace | At most 250 kB/s (2 Mbit/s) per share; when the screen changes faster than that allows, pictures are skipped rather than queued |

Text stays pixel-sharp, but fast motion looks choppy: it's a picture of the
screen, not a video stream.

### Video

| Step | What |
| --- | --- |
| Encoder | OpenH264, built from source into the app, in its real-time screen-content mode with a constant bitrate. When a picture won't fit the bitrate, the encoder skips it rather than falling behind. Encoding takes about 6 ms a picture at 720p and 15 ms at 1080p on one core of a recent x86 desktop |
| Datagrams | Each encoded picture is cut into pieces of at most 1,100 bytes, numbered so the watcher can put them back together |
| Loss | Each picture builds on the one before, so a watcher shows pictures only in order. When a piece is missing for 60 ms, the watcher asks the sharer to send those pieces again; the sharer keeps its last 64 pictures (at most 16 MB) for this. Later pictures wait meanwhile, so the screen pauses briefly rather than smearing. If a piece still hasn't come after four asks, or is too old to be resent, the watcher keeps showing the last whole picture and asks for a keyframe (a picture that stands alone) instead. The sharer sends one at once, at most one every 300 ms. A watcher that's still stuck asks again |
| Newcomers | A new watcher asks for a keyframe and starts from it, asking again every second until a picture arrives |
| Pace | Sent at most 1.4 times as fast as the bitrate, so a keyframe after a cut doesn't go out in one burst |

### Sound

With "Share sound" on, watchers also hear what the sharer's computer plays:
a video, a game, music. The call's own voices are left out, so nobody hears
themselves echoed back.

| Step | What |
| --- | --- |
| Capture, Linux | PipeWire: Campfire connects every other program's sound output to a capture stream of its own. Needs PipeWire (the default on current desktops), not PulseAudio alone |
| Capture, Windows | WASAPI process loopback, leaving out Campfire's own process. Needs Windows 10 version 2004 or later |
| Capture, macOS | ScreenCaptureKit, leaving out Campfire's own sound. Needs macOS 13 or later, and the Screen & System Audio Recording permission |
| Codec | Opus (`mousiki`) in music mode, stereo, 48 kHz, 128 kbit/s, 20 ms frames. Silence isn't sent |
| Playback | Watchers hear it in stereo alongside the call, with the same jitter buffer as voices. The echo canceller is fed it too, so a watcher on speakers doesn't send it back into the call |
| Volume | Each watcher sets how loud it plays with the slider above the shared screen, or mutes it with the speaker button beside it. It starts at 70% and the app remembers the setting; it only changes what that watcher hears |

If the sound can't be captured, the share goes on without it and the app
says why.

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

Each device seals its key to everyone already present when it joins. Whenever
someone joins or leaves, every other device makes a new media key (the next
epoch) and hands it out again: someone who leaves can't follow what's said
afterwards, and someone who joins gets only keys made after they arrived, so
a recording of the call's traffic from before then stays closed to them.

Receivers keep a sender's previous key for three seconds after its next one
arrives, so packets in flight during the change still play, and then forget
it. A key numbered before the sender's current one is refused, as is a
different key under the current number, so a server handing over an old
sealed key again can't bring the old key back.

### Media

Each audio datagram's payload is epoch ‖ ChaCha20-Poly1305(media key, Opus
packet), and each screen datagram's is the same around one piece of a tile,
one piece of a video picture, or one packet of shared sound. The nonce is the
packet's sequence number and kind, unique under each key. The associated data
is the protocol version, kind, sender slot, sequence number, and channel id,
so the server can't relabel who sent a packet, reorder it as another sequence
number, or replay it into another call without the receiver noticing.

Each packet opens at most once. For every sender, key, and kind of media, the
receiver keeps the highest sequence number seen and which of the ones before
it have arrived: 64 back for audio (about 1.3 seconds), 1,024 for screen
pictures. Anything already seen, or further back than that, is dropped. This
record outlasts the jitter buffer, so the server can't play someone's old
audio again once they go quiet; what it can still do is hold packets back and
deliver them late, within those windows.

A malformed packet that makes a decoder panic costs that packet and a fresh
decoder, not the call.

### Call code

Every member's app shows four words. Everyone sees the same words when
everyone sees the same people with the same keys; reading them out loud at
the start of a sensitive call catches a server that added a hidden listener
or swapped someone's key.

Four words are 32 bits, few enough that a server could search for keys
whose words match if the words came from the public keys alone. So the words
come from a commit-then-reveal exchange, as in ZRTP:

1. The server numbers the call's *rounds* and starts a new one whenever
   someone joins or leaves (not for muting or sharing). Each member's entry
   in the member list carries the round.
2. On seeing a new round *r*, a device makes a fresh random 32-byte value
   *n* (never used for another round) and sends the commitment
   SHA-256(`campfire call code commit v2` ‖ channel id ‖ *r* ‖ its slot ‖
   its public key ‖ *n*). The server keeps each member's latest commitment
   and value for the current round in the member list, and ignores steps for
   any other round.
3. A device reveals *n* only once it holds a round-*r* commitment from every
   other member it sees. It keeps the first commitment it saw from each slot
   in a round.
4. When every other member's value matches the commitment it kept, the
   device shows the first four bytes of SHA-256(`campfire call code v2` ‖
   channel id ‖ *r* ‖ slot, public key, and value of every member including
   itself, sorted by slot) as words from a list of 256.

Until then the app shows that it's working out the code. It shows a warning
instead of words if, within a round, a member's commitment changes, a value
doesn't match its commitment, or members appear, vanish, or change keys
without a new round, since an honest server never does any of these. A
device starts a new round at most once a second.

Why this holds: everything the server shows a device about the others (their
keys and commitments) is fixed before that device's own value is revealed.
To put itself between two honest members, the server must give them
different views; whichever of them reveals second gets words from a hash
over a fresh value the server couldn't know when it fixed that view, so the
two sets of words match by chance only, one time in 2^32 per round. Each new
round costs the server a real round trip, at most one a second, and visibly
changes everyone's words.

### What this protects, and what it doesn't

- A server, or anyone who copies its traffic or data, can't hear calls,
  provided it hands out the real public keys.
- A server that is actively malicious *can* put itself in the middle by
  handing out its own keys. The call code exposes this when people compare
  it out loud; nothing does if they don't. A code check that fails shows a
  warning instead of words.
- Every member holds every other member's media key, since that's what lets
  them hear each other. So which member sent a packet rests only on the slot
  the server stamps on it: a member working with the server could send
  audio or a screen that others take as coming from someone else in the
  call. This is a limit of the design, not something the call code checks.
- The server can drop, delay (within the replay windows above), or cut off
  anyone's media, and can refuse to pass on keys or call-code steps; a call
  code that never appears is a sign of that too.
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

The server also limits what it accepts and passes on, dropping what's over:

| Limit | Value |
| --- | --- |
| Media each connection may send | 1.25 MB/s (10 Mbit/s): room for a 1080p share with its sound |
| Voice each member may send | 16 kB/s, about four times what speech needs |
| Requests for pictures each member may send | 32 kB/s, several times what repairing a lossy 1080p share needs |
| What the server passes on from one member, counting every copy | 6.25 MB/s (50 Mbit/s): a 720p share to about a dozen people |
| Events each person's call requests may cause (keys, mute, watching, call code) | 128 a second, 512 at once |

The last one keeps anyone from flooding everyone else's event streams; well
past what a full call needs as people come and go.

On the receiving side, the app holds at most 256 forwarded datagrams for the
audio thread and 1,024 for the screen being watched, and at most 16 MB of
unfinished screen tiles. A device that can't keep up drops what doesn't fit
and asks again for what it misses, rather than falling further behind.

### Screen sharing

What one share costs the sharer's upload to the server, and the server's
upload for each person watching it:

| Choice | Typical | At most |
| --- | --- | --- |
| Sharp text | tens of kB/s while typing or scrolling | 250 kB/s (2 Mbit/s) |
| 720p video | 375 kB/s (3 Mbit/s) | 525 kB/s (4.2 Mbit/s) |
| 1080p video | 750 kB/s (6 Mbit/s) | 1.05 MB/s (8.4 Mbit/s) |
| Sound, added to any of these | 17 kB/s (0.14 Mbit/s) while something plays | the same |

The server sends a share to each watcher separately, so a server on a home
connection with 10 Mbit/s of upload carries a 720p share to two or three
people, or a 1080p share to one, alongside the call's audio. A server on a
VPS has room for far more.

Sharp text only sends what changed. Measured whole-screen sizes
(`crates/voice/src/screen.rs`, release build):

| Screen | Whole picture | Time at the full pace |
| --- | --- | --- |
| The Campfire app, 1291×832 | 73 kB | 0.3 s |
| A busy collage of app windows, scaled to 1920×1176 | 289 kB | 1.2 s |
| A full-screen photo, 1920×803 | 425 kB | 1.7 s |
