# Wire protocol, as implemented by the Python client and server

Source: `wire.py`, `wire_p2p.py`, `wire_webrtc.py`, `wire_voice.py`, `wire-server.py` and `tests/` at
`4785a98` (client 1.8.1, protocol 1.6.0). This describes what the code does. It is not a design proposal.

- **UNCLEAR** marks something the source does not settle.
- **NOTE** marks behaviour a second implementation can easily get wrong.
- Function names in brackets point at the Python source.
- `b64` = standard base64 with padding. `hex` = lower case. All integers are big-endian.

## 1. Layers

```
chat, files, images, voice, share signalling   JSON, one AES-256-GCM envelope per frame
signed v3 hello, session key                   Ed25519 + X25519 + HKDF-SHA256
length-prefixed frames                         4-byte length
SCTP data channel "wire"  (or a raw TCP socket for /listen + /connect)
DTLS / ICE / UDP          (TURN relay only when there is no direct path)

signalling, presence, friends, groups          JSON frames over TLS to the directory server
screen share media                             a second, separate WebRTC connection (section 9)
```

The directory never carries chat, files, images or voice.

## 2. Framing

`[u32 length][body]`, used on the directory TLS socket, the data channel and direct TCP.

| Case | Rule |
|---|---|
| JSON frame | top bit clear, body is UTF-8 JSON. The client accepts up to 4,000,000 bytes (`recv_frame`) |
| Binary frame | top bit (`0x80000000`) set, low 31 bits are the length, valid when `28 < length <= 4_000_000`. Only on a data channel, only when the peer advertised `file-bin` |
| Client to server | at most 262,144 bytes (`MAX_CLIENT_FRAME_BYTES`), else the server drops the connection |

Python writes compact JSON with non-ASCII escaped as `\uXXXX`. Readers must accept raw UTF-8 and escapes.

**NOTE** The data channel is used as a byte stream. The sender cuts the stream into messages of at most
16 KiB with no relation to frame boundaries, so one message can hold part of a frame or several frames.

## 3. Identity and passwords

An account has an X25519 key pair (`public`), an Ed25519 key pair (`sign_public`) and a password.

- Name: 3 to 24 characters, Python `str.isalnum()`, compared with `str.lower()`.
  **UNCLEAR** whether non-ASCII names are intended: `isalnum()` allows them. Rust and Python disagree on
  some rare characters. The Rust client creates ASCII names only and accepts others when reading.
- `secret = scrypt(password utf-8, salt, n, r, p, dkLen=32)`. The salt is 16 random bytes for new accounts.
  - `kdf` present: `n` in 2^14..2^17, `r` = 8, `p` 1..5. Anything else is refused. New accounts: 2^14, 8, 5.
    **NOTE** Python bug: 2^15 and up pass this check but `hashlib.scrypt` then fails with "memory limit exceeded"
    because `maxmem` is left at 32 MiB. Only 2^14 works in practice, so never create anything else.
  - `kdf` missing or not an object: 2^14, 8, 1 (old accounts).
- **NOTE** Fernet tokens never expire here. Some Fernet libraries refuse tokens dated in the future even without
  an expiry; the client must ignore the date, or a clock that was set back looks like a wrong password.
- `fernet_key = urlsafe_b64(secret)`: HMAC-SHA256 key = first 16 bytes, AES-128-CBC key = last 16 bytes.

`fingerprint(public)` = SHA-256 of the 32 bytes, upper-case hex, groups of 4 separated by spaces.

`safety_number`: `sides = sort([pubA||signA, pubB||signB])`,
`d = SHA256("wire-safety-number-v1\0" || sides[0] || sides[1])`, then six groups
`int(d[i..i+5]) % 100000` for i = 0, 5, .. 25, zero-padded to 5 digits, separated by spaces.

## 4. Files on disk

Folder: `$XDG_DATA_HOME/wire` or `~/.local/share/wire`; Windows `%LOCALAPPDATA%\Wire`.
Folders are 0700, files 0600, and writes go to a temporary file that is renamed.

| File | Content |
|---|---|
| `users.json` | `{ lower_name: account }`, plain JSON, indent 2 |
| `server.json` | `{"mode":"public"\|"private","host","port"}`. Missing or invalid means the public server |
| `directory-keys.json` | `{ "host_lower:port": b64(server Ed25519 public) }`, pinned on first use |
| `settings.json` | plain JSON, see `load_settings` |
| `contacts/<me>.wire` | Fernet token of `{"friends":[],"blocked":[],"identities":{lower_name:{"public","sign_public"}}}` |
| `history/<me>--<peer>.wire` | Fernet token of a JSON list of records, newest last, at most 500 |
| `history/<me>--group-<group>.wire` | the same for a group |
| `transfer-temp/`, `wire-diagnostics.log` | scratch space, log |

Account: `{"name","salt":b64,"kdf":{"name":"scrypt","n","r","p"},"private":fernet(raw 32),
"public":b64,"sign_private":fernet(raw 32),"sign_public":b64}`. An old account without `sign_*` gets a signing
key at login. An old `check` field is deleted on load.

History record: `{"id":32 hex,"at":"YYYY-MM-DD HH:MM" local time,"from","text","reply_to":id|null,
"reactions":["name:reaction"]}` plus optional `edited`, `deleted`, `delivered`, `read` (all `true`).

**NOTE** `id` must be the first key of a record. Python finds records by the byte prefix `{"id":"..."`
(`update_history_record`), so another key order makes later edits and receipts silently miss.

`_sync_updated` in the settings is `time.time_ns()`, larger than 2^53, so it must be handled as a 64-bit integer.

## 5. Directory connection

TCP, then TLS 1.2 or newer. The server certificate is self-signed Ed25519, CN "Wire Directory". Normal
certificate checks are off; the client instead:

1. takes the raw Ed25519 public key out of the certificate;
2. compares it with `WIRE_DIRECTORY_KEY` (b64) when that is set;
3. compares it with the pin in `directory-keys.json`, or stores it on first use. A changed key is refused.

**NOTE** The TLS handshake signature must still be verified, otherwise the pinned key proves nothing.

Login:

```
C {"type":"hello","version":"1.6.0","name","public":b64,"sign_public":b64}
S {"type":"challenge","nonce":b64(32),"server_sign_public":b64,"server_signature":b64}
C {"type":"prove","signature":b64}
S {"type":"ready","name","version","turn"?:{"urls":[..],"username","credential","expires_in":3600}}
```

- `server_signature` covers `"wire-directory-v1\0" || lower(name) || "\0" || public || sign_public || nonce`.
  `server_sign_public` must equal the TLS key.
- `signature` covers `"wire-login-v1\0" || lower(name) || "\0" || nonce`.
- The server refuses `version` below 1.6.0, a name owned by other keys, and a name already online.
- The first login with a free name registers it. There is no separate signup on the server.
- Login steps time out after 15 s on the server. After `ready` there is no timeout and no keepalive.
- More than 500 commands in 10 s drops the connection. 32 connections per address, 256 in total.

### Dead sessions

The server keeps a session until its socket fails. There is no ping timeout and no TCP keepalive, so after a
network drop the old session stays online until the server next writes to it, and the owner is refused with
`username is already online`. This check runs **before** the login proof. Seen on a phone (ledger section 11).

Clients can only retry with backoff today. Proposal for the server, **not implemented**:

1. Turn on TCP keepalive (about 15 s idle, 3 probes 5 s apart) so dead sockets go away by themselves.
2. Move the online check after the proof. Whoever passes the proof owns the account keys, so nobody else can
   use a takeover to throw a user out.
3. The client may send `"device"`, a random id per installation. If the online session has the same id,
   replace it at once: it is the same client coming back.
4. Another or no id: refuse as today, unless `prove` contains `"takeover":true`, sent only after the user
   confirmed it. The replaced client gets `{"type":"session_replaced"}` and must not reconnect by itself.

Replacing without points 3 and 4 is unsafe: two computers signed in to one account would keep throwing each
other out, because current clients reconnect automatically. The clean-up in `handle` already compares the
socket, so ending the old session cannot remove the new one.

After `ready` the client sends `sync_fetch`, `preferences` and `identity_backup`.

`signed identity` below means `{"name","public","sign_public","identity_signature"}`, where the server signs
`"wire-directory-identity-v1\0" || lower(name) || "\0" || public || sign_public`. The client verifies it with
the pinned server key and then applies trust-on-first-use from `contacts` (section 7).

### Client to server

| type | fields | answer |
|---|---|---|
| `open` | `to` | target gets `request`; sender gets `waiting` or `error` |
| `accept` | `from` | both sides get `accepted` |
| `p2p_signal` | `to`,`id` (32 hex),`kind`,`sdp` | forwarded with `from` instead of `to` |
| `discover` | `query` | `discover` `{users:[{name,online}]}`, at most 50 |
| `status` | `users` | `status` `{users:[{name,online}]}` |
| `friends_list` | | `friends` `{users:[{name,online,dnd}],requests:[name]}` |
| `friend_request` | `to` | `friend_request_sent` `{to}`; target gets `friend_request` `{from}` |
| `friend_accept`, `friend_decline` | `from` | `friend_added` `{name}` to both, or `friend_declined` `{name}` |
| `friend_remove` | `name` | `friend_removed` `{name}` to both |
| `ping` | `id` | `pong` `{id}` |
| `preferences` | `allow_group_invites`,`dnd` | none |
| `sync_put_settings` | `blob` (at most 64 KiB) | `sync_saved` `{kind:"settings"}` |
| `sync_fetch` | | `sync_state` `{settings:blob\|null,messages:[],done:true}` |
| `server_stats` | | `server_stats` `{version,uptime,online,accounts,groups,queued_packets,turn}` |
| `identity_backup` | `backup` | `identity_backup_saved` |
| `group_create` | `name`,`members` | `group_list`; invitees get `group_invite` `{group,from}` |
| `group_list` | | `group_list` `{groups:[group]}` |
| `group_invite`, `group_add`, `group_kick` | `group`,`member` | `group_invite` / `group_list` / `group_kicked` |
| `group_accept_invite`, `group_leave` | `group` | `group_list` / `group_left` |
| `group_admin` | `group`,`member`,`enabled` | `group_list` |
| `group_pin`, `group_unpin` | `group`,`id` | `group_list` |
| `share_offer`, `share_answer`, `share_stop` | `to`,... | legacy share signalling; current clients use section 9 |

Every refusal is `{"type":"error","message"}` with no link to the request that caused it.

`request` is `{"type":"request","from", ...signed identity}`. `group` is `{"name","owner","pins":[id],
"members":[signed identity + "online","role":"owner"|"admin"|"member"]}`; `owner` is a lower-case key.

**UNCLEAR** `group_add` exists on the server but the Python client never sends it.

### Settings sync

`blob` = Fernet token of `{"updated":ns,"settings":{...}}`. The client applies it only when `updated` is newer
than its own `_sync_updated`, and keeps its own values for `voice_input`, `voice_output`, `voice_input_name`,
`voice_output_name`, `stream_monitor`, `stream_window`, `stream_source`.

### Identity backup and restore

Backup: `{"salt","kdf","ciphertext":fernet(account JSON),"recovery_verifier":hex,"recovery_proof":hex}` with
`recovery_verifier = HMAC-SHA256(secret,"wire-v2-identity-recovery")` and
`recovery_proof = HMAC-SHA256(secret,"wire-v1-identity-recovery")` (only for old servers).

Restore, on a fresh connection instead of `hello`:

```
C {"type":"identity_fetch","name"}
S {"type":"identity_recovery_challenge","salt","challenge":b64(32),"kdf"}
C {"type":"identity_fetch_prove","proof":hex(HMAC-SHA256(verifier, challenge))}
S {"type":"identity_backup","backup":{...}}
```

Without `challenge` (old backups) the proof is `recovery_proof` itself. The client checks that the salt did
not change and that the account name matches. Five attempts per address in 15 minutes.

## 6. Peer-to-peer connection

1. A sends `open`, B gets `request`, B's user accepts, B sends `accept`, both get `accepted`.
2. Both sides verify the signed identity and remember the expected X25519 key.
3. The side with the lower `lower(name)` creates the offer. The other side waits. For group links the higher
   name sends `kind:"ring"` with an empty `sdp`, which asks the lower one to offer.
4. Offer and answer go through `p2p_signal` with the same 32-hex `id`. `sdp` starts with `v=0` and is at most
   64 KiB. **There is no trickle ICE**: all candidates are inside the SDP.
5. The offerer creates the data channel `wire` (ordered, reliable).
6. Both sides send their signed hello at once, then read the other's.

An offer is answered only when that person is expected (`accepted` seen) or shares a group, and is not
blocked. Timeouts: 30 s for the answer, 40 s when dialling, 45 s for the room, 20 s for the hello.

ICE servers: `stun.l.google.com:19302`, plus `WIRE_TURN_URL`/`_USERNAME`/`_CREDENTIAL` or the `turn` object
from `ready` (1 to 4 urls, `turn:` or `turns:`, UDP or TCP).

**NOTE** The offer can be lost: the Python answerer handles `accepted` on a worker thread and drops offers that
arrive before that thread has noted the expected peer. A fast offerer loses this race (seen in the Rust tests),
so repeat the same offer (same `id` and `sdp`) until an answer comes.

**NOTE** aiortc uses only the first STUN and the first TURN url and never offers 127.0.0.1 or ::1. An answer
may carry a candidate whose address differs from the one the peer finally uses (peer reflexive).

Backpressure in Python: stop at 1 MiB buffered, continue at 256 KiB.

**NOTE** The Python client starts closing its connections on exit but does not wait, so its goodbye is often not
sent (3 of 11 test runs). The other side then notices only when ICE times out, about 35 s with the Rust client.

### Second channel

When both hellos carry `voice-dc`, the **offerer** opens channel `wire-voice` (unordered, 0 retransmits)
after the handshake. Messages are whole JSON packets of at most 8 KiB **without** the length prefix, and only
`type:"audio"` is accepted there. Old answerers take the first channel they see as the main one, so
`wire-voice` must never be opened first.

## 7. Peer handshake (v3)

```
{"type":"hello","name","public":b64(32),"sign_public":b64(32),"ephemeral":b64(32),
 "nonce":b64(16),"timestamp":unix seconds,"signature":b64(64),"caps":["voice-dc","file-bin"]}
```

`signature` covers `"wire-peer-hello-v3\0" || lower(name) || "\0" || public || sign_public || ephemeral ||
nonce || i64 timestamp`. The clock may differ by at most 120 s. `caps` is not signed. The Rust client adds `camera`: it
shows offers with `"source": "camera"` as a camera next to a screen share (not known to Python 1.8.1), and `moves`: it goes on
sending to whatever address the peer's last valid ICE check came from, and keeps the connection for 120 s without a path.

Checks: name as expected, signature, `ephemeral` present (older clients are refused), identity equal to the
stored one in `contacts` or stored now, X25519 key equal to the one from the directory.

```
ikm  = X25519(my static, their static) || X25519(my ephemeral, their ephemeral)
salt = SHA256( sort(nonce_a, nonce_b) || sort(eph_a, eph_b) )      # sorted as bytes, each pair joined
key  = HKDF-SHA256(ikm, salt, info="wire-v3-session", 32 bytes)
```

The old derivation HKDF(static, no salt, info `wire-v1`) exists in the source but current clients refuse it.

### Capability flags

| cap | meaning | desktop 1.8.1 | Android |
|---|---|---|---|
| `voice-dc` | audio on the `wire-voice` channel | yes | no |
| `file-bin` | binary file chunks (section 8) | yes | yes |
| `moves` | keeps the connection when an address changes (DECISIONS.md, section 18) | no | yes |

At most 32 entries of at most 32 characters are read and unknown ones are ignored, so new flags are safe to
add. Opus is negotiated per call (`codecs`), not here. There is no flag for the camera yet.

## 8. Encrypted frames

```
{"type":T, "nonce":b64(12), "data":b64(AES-256-GCM(key, nonce, plaintext, aad))}
```

| T | aad | plaintext |
|---|---|---|
| `msg` | `wire-v1-message` | UTF-8 text, at most 32,000 characters |
| `control` | `wire-v1-control` | JSON |
| `image` | `wire-v1-image` | JSON |
| `voice` | `wire-v1-voice` | JSON, call signalling |
| `audio` | `wire-v1-audio` | binary voice packet (section 10) |
| `file_relay` | `wire-v1-file-relay` | JSON |
| binary frame | `wire-v1-file-bin` | body = `nonce(12) \|\| AES-GCM(u16 header length \|\| header JSON \|\| bytes)` |

`msg` also has `id` (32 hex) and `reply_to` (id or null) **outside** the encryption.

**NOTE** The Android app resends messages whose `message_read` never arrived, with the same `id`. A receiver
should confirm a known id again but not show it twice. The Python client shows it twice.

Replay: the nonce must be the canonical base64 of 12 bytes and not among the last 4096 received ones.
A frame that fails to decrypt is dropped; the room stays open. Nonces are random and one key serves both
directions.

### Control kinds

| kind | fields |
|---|---|
| `message_read`, `message_delivered` | `id`. Sent once per shown message; `message_read` implies delivered |
| `message_edit` / `message_delete` / `message_react` | `id`,`text` / `id` / `id`,`reaction` (1 to 24 characters) |
| `typing` | sent at most every 2 s, shown for 5 s |
| `group_message` | `group`,`id`,`text`. One copy per online member over that pair's own link |
| `file_offer` | `offer:{id,token,name,size,sha256,contents:[names]}` |
| `file_relay_accept` | `id`,`offset`? (resume point) |
| `file_relay_decline`, `file_relay_complete`, `file_relay_abort` | `id` |
| `image_abort` | `id` |
| `webrtc_offer` / `webrtc_answer` | `id`,`offer` / `id`,`answer` (section 9) |
| `webrtc_stop`, `webrtc_decline` | `id` |

`token` in `file_offer` is random and nothing reads it. **UNCLEAR** if an older client did.

### Files (at most 2 GiB)

`start {id,name,size,sha256,offset}`, then chunks of at most 128 KiB, then `end {id,size}`, all as
`file_relay`. A chunk is `{"kind":"chunk","id","offset","sha256":hex,"data":b64}`, or with `file-bin` a binary
frame whose header is the same object without `data`. Offsets must be contiguous. The receiver checks each
chunk hash, the total size and the full SHA-256, then sends `file_relay_complete`. After a disconnect the
partial file stays and `file_relay_accept` with `offset` continues it.

### Images (at most 20 MiB)

`offer {id,name,size,sha256}`, `accept` or `decline {id}`, `start {id,name,size,sha256}`,
`chunk {id,index,data}` (40 KiB of data), `end {id}`, all as `image`. Allowed: png, jpg, jpeg, gif, bmp, webp.

### Voice signalling

`offer {codecs:["opus"],mesh?:true}`, `accept {codecs}`, `end`, `roster {names}`, `ping {t}`, `pong {t}`,
`report {loss,jitter}`. Group calls are a mesh: with two or more partners each side sends a `roster`, and the
lower name dials missing members with `mesh:true`, which is accepted without asking only when that name came
in a roster from someone already in the call.

## 9. Screen share

A separate `RTCPeerConnection` per share. The SDP travels inside encrypted `control` frames, not through the
directory. No trickle.

`offer` = `{"id","sdp","type":"offer","resolution":[w,h],"fps","codec":"H264"|"VP8"|..,"bitrate",
"system_audio":bool,"source":"monitor"|"window"}`; PR #6 adds `"engine":"native"|"legacy"`.
`answer` = `{"sdp","type":"answer"}`.

The receiver checks: id is 32 hex and equal to the outer one, width and height 240..8192, fps 1..240, sdp at
most 2,000,000 characters, codec at most 16 characters. Unknown fields are ignored.

Media: one `sendonly` video track, H.264 preferred, plus one Opus stereo track when `system_audio` is on.
The Android app offers VP8, VP9 and AV1, and H.264 only on phones with a suitable encoder. The Rust client answers with H.264 when it is
offered, else with VP8, else it declines.

**UNCLEAR** which H.264 profiles and levels older viewers really decode above 1080p. This needs a media test.

## 10. Voice packets

Plaintext of an `audio` frame: `A5 57 32 || u16 seq || u32 frame index || u8 flags || opus payload`, 20 ms,
48 kHz mono. Flags: 1 = speech, 2 = last packet of a talk spurt (payload may be empty). `seq` and the frame
index wrap. A plaintext of exactly 1920 bytes is raw s16le PCM from an old client, whatever it starts with.

## 11. Weak points to carry forward knowingly

Read in the source, not demonstrated as attacks. All of them need someone who already controls the directory
**and** sits inside the DTLS connection
(it hands out the DTLS fingerprints), because the frames are otherwise protected by DTLS.

1. `id` and `reply_to` of `msg` are outside the AEAD, so they are not authenticated end to end.
2. One key for both directions and only *received* nonces are remembered: a frame reflected to its sender
   decrypts there and looks like it came from the peer. The Rust client also remembers the nonces it sent and
   refuses them, which needs no protocol change.
3. The replay window is the last 4096 frames, so an older frame of the same session is accepted again.
4. `caps` is unsigned. Removing flags only falls back to slower paths (the source says so on purpose).

A future protocol version should use per-direction keys and counters and put `id`/`reply_to` in the AEAD.
