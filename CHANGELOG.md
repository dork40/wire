# Changelog

## 1.5.0

- Direct rooms: each connection adds a fresh X25519 key, signed with the
  Ed25519 identity (handshake v3). The session key is HKDF-SHA256 over the
  long-term and ephemeral secrets, salted with both handshake nonces.
  Forward secrecy for direct rooms; packets from one connection fail in any other.
- Peers on older Wire still connect with the v1 key, and Wire says so.
- `/safety <name>` prints a safety number both friends see the same.
- Rooms relayed through the directory are unchanged (long-term key only).
- Pillow 13.0.0, cryptography 51.0.1, aiortc 1.17.2, mss 10.2.0,
  prompt_toolkit 3.0.53, pynput 1.8.2, sounddevice 0.5.6.
  `osv-scanner scan source -r .` is clean.
- Server image: Python 3.14.
- TrueNAS app: library 2.3.23 (2.3.17 was removed upstream); test values fixed.
- README: "What the server sees".
