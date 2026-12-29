# Compared with the Python client

Everything in Python's `/help`, menus and command table (compared by script on 2026-12-22: no command is missing). *done* means a test runs it; *written* means the code exists and nobody has run it.
Test files are in `crates/wire-cli/tests/`. This table is about Linux; other systems are at the end.

| Command | Status | Test or note |
|---|---|---|
| /open, /accept | done | python_chat.rs, terminal.rs |
| plain text | done | python_chat.rs |
| /room, /leave, /peers, /msg | done | commands.rs people_and_security |
| /history [ids], /search | done | commands.rs messages_* |
| /reply, /react, /edit, /delete | done | commands.rs messages_* (with Python and with Rust) |
| typing indicator, read and delivered marks | done | terminal.rs, commands.rs |
| an open room survives another network (not in Python) | done | moving.rs, in network namespaces; not between two real Wi-Fis |
| messages that did not arrive are marked (not in Python) | done | moving.rs, room.rs |
| a repeated message id is shown once | done | room.rs unit test |
| /send, /sendfile, /file accept, decline, resume | done | files.rs (both directions, 1 GB interrupted) |
| /image accept, decline; picture preview in the terminal | done | files.rs; how the preview looks was not judged |
| large images re-encoded as WebP | not done | images are sent as they are; Python accepts them |
| /preview <video> | written | needs a window, not run |
| /call, /acceptcall, /declinecall, /hangup, group calls | done | voice.rs; a real call laptop to Windows PC with real microphones on 2026-12-22, judged by numbers, by nobody's ears |
| /voice mute, deafen, volume, mode, talk, devices, input, output, echo, noise, gain, stats | done | voice.rs; input, output, mute, talk and noise with real devices on 2026-12-22 |
| microphone on from the start of a call, /mute, /unmute, Ctrl+T (push-to-talk was the default in Python) | done | voice.rs, virtual devices |
| push-to-talk key | different | a terminal cannot watch keys on Wayland: bind `wire talk on` and `off` in the desktop |
| /share with its options, stats, pause, resume, stop, leave | done | share.rs, made-up pictures |
| watching a share in VP8 (phones without H.264) | done | wire-media tests/vp8.rs, also with Python's libvpx; not yet with the app |
| /share --audio, --no-audio | done | voice.rs, both directions with Python, virtual devices; Linux only |
| /camera | done | share.rs, made-up camera; both real webcams at once between laptop and PC on 2026-12-22 |
| /group list, create, open, members, accept, invite, kick, admin, member, leave | done | python_chat.rs, commands.rs |
| /group pin, unpin, pins, jump | done | commands.rs pins_and_members_of_a_group |
| /discover, /friends, /friend | done | commands.rs, python_chat.rs |
| /block, /unblock, /blocked | done | commands.rs people_and_security |
| /identity, /fingerprint, /safety | done | commands.rs: same numbers as Python |
| /signup, /login, /logout | done | commands.rs |
| /settings menu | done | terminal.rs, menu.rs unit tests |
| "Share codec" in that menu | left out | there is only H.264 here; the choice of the Python client is kept in the file |
| "Latency mode" in that menu | left out | Python saves it but nothing reads it |
| settings follow the account to other computers | done | commands.rs settings_reach_the_other_computer |
| /settings delete | done | commands.rs servers_accounts_and_offline |
| /private, /public | done | /private in commands.rs; /public not run, it would reach the real server |
| /ping, /server stats | done | commands.rs |
| /diagnose [network] | done | commands.rs; network part without STUN and TURN there, the search itself with both in nat.rs |
| notifications, /testnotify | done | commands.rs, terminal.rs with a stand-in for notify-send |
| /checkupdate | written | only the signature check is tested; no request was made |
| /update | done | takes the signed program of a release; a wire in /usr is left to the package manager |
| /listen, /connect | not done | not in Python's /help; a direct TCP link without the directory |
| installer | done | install-wire.sh over a made-up Wire 1.x: scripts/test-installer.sh in five distributions; Arch package: packaging/arch |

## Systems (2026-12-22)

*real* = used on a real computer. *CI* = tests on GitHub's Windows, which has no screen for it, camera or sound device. *Wine* and *container* =
run there, without real devices. *compiled* = nobody has run it.

| | Hyprland | GNOME | KDE | X11 | Windows |
|---|---|---|---|---|---|
| chat, rooms, groups, files between two Rust clients | real | same code | same code | same code | CI; the tests with Python are left out there |
| share a screen or window | real | pictures: container; the dialog opens and cancels, choosing in it: never | container, with its dialog | container | real, up to 1440p60 and 1080p120 (2026-12-22) |
| choose what to share | list in wire | dialog of the desktop | dialog of the desktop | list in wire | list in wire |
| watch a share | real | not tried | not tried | **not possible yet** | real, up to 1440p60 and 1080p120 (2026-12-22) |
| camera | real | same code | same code | same code | real (2026-12-22) |
| voice | virtual devices | same code | same code | same code | real devices (2026-12-22) |
| installer | five distributions in containers | | | | CI: scripts/install-windows.ps1 under PowerShell 5 and 7 |

## Open after 2.0.0

- Call and share together on a real mobile line (only the lab so far). Sharing with the graphics card (opt-in) with 2.0's code.
- Watching a share on X11; GNOME and KDE on real computers, watching there not even in a container.
- Windows: sound of a share, notifications, ringing and the message sound with a real desktop (compiled and without a screen in CI).
- `turns:` and `/public` with the 2.0 program against the real server; the download and `/update` against a real release, which only exists after the first one.
- Wire 2 for Windows is not released. When it is: `release-manifest.json`, which every 1.x reads, may then name a 2.x, `wire_moved.py`
  has to become the package in `pyproject.toml`, and `scripts/install-windows.ps1` the `install-wire.ps1` for users.
- That Windows installer checks the checksum but not the signature: PowerShell has no Ed25519. `/update` does.
- Large images are sent as they are, not as WebP. `/preview` for videos was never run.
- A second caller during a call only shows up as text.
- A long call judged by ear, echo with loudspeakers, old computers.
