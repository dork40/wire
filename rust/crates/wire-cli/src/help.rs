//! `/help`, in the order and the words of the Python client.
use crate::screen::{Style, fold};

type Section = (&'static str, &'static [(&'static str, &'static str)]);

const SECTIONS: [Section; 6] = [
    (
        "CHAT",
        &[
            ("/open <name>", "Open a private chat (/accept <name> answers a request)."),
            ("<text>", "Inside a chat, anything without a / is sent as a message."),
            ("/room <name>", "Switch to another connected chat."),
            ("/msg <name> <text>", "Write to someone without switching."),
            ("/leave", "Close the current chat or group."),
            ("/peers", "People you are connected to right now."),
            ("/history <name> [ids]", "Saved messages; add ids to see message codes."),
            ("/search <words>", "Search your saved messages on this device."),
            ("/reply <code> <text>", "Reply to a message."),
            ("/react <code> <emoji>", "Add or change your reaction."),
            ("/edit <code> <text>", "Change one of your messages."),
            ("/delete <code>", "Delete one of your messages."),
        ],
    ),
    (
        "FILES & MEDIA",
        &[
            ("/send <path>", "Send an image, video, file or folder (/sendfile works too)."),
            ("/file accept|decline <code>", "Answer a file transfer."),
            ("/file resume <code>", "Go on after an interruption."),
            ("/image accept|decline <code>", "Answer an image."),
            ("/preview <video>", "Play the first five seconds locally."),
        ],
    ),
    (
        "CALLS & SCREEN SHARE",
        &[
            ("/call", "Voice call the person or group in the current chat."),
            ("/acceptcall <name>", "Answer a call (/declinecall <name> to refuse)."),
            ("/hangup", "End the call. /call ann adds people to it."),
            ("/mute / /unmute", "Your microphone in a call; Ctrl+T does both."),
            ("/voice", "Mute, deafen, volume, devices, push-to-talk, stats."),
            ("/share", "Share your screen with the current chat."),
            ("/share --fps 60", "Pick the frame rate: 15, 24, 30 or 60."),
            ("/share windows", "List windows you can share, numbered."),
            ("/share --window <n|title>", "Share one window instead of the whole screen."),
            ("/share --monitor <n|name>", "Share another display."),
            ("/share --audio", "Include system sound (--no-audio to leave it out)."),
            ("/share accept|decline <code>", "Answer a screen-share request."),
            ("/share pause|resume", "Freeze or continue your outgoing picture."),
            ("/share stats", "fps, encoder, bitrate, loss and latency."),
            ("/share stop", "End your share, not the one you watch (/share close works too)."),
            ("/share leave", "Stop watching."),
            ("/share outline on|off", "The line Windows draws around what you share."),
            ("/camera on|off", "Offer your camera; it goes on when they accept."),
            ("/camera list|pick <n>", "Choose a camera."),
            ("/camera accept|decline <code>", "Answer someone else's camera; /camera leave stops watching."),
        ],
    ),
    (
        "GROUPS",
        &[
            ("/group list", "Your groups and who is online."),
            ("/group create <name> <people...>", "Start a group."),
            ("/group open|members <name>", "Open a group or list its members."),
            ("/group accept <group>", "Accept an invitation."),
            ("/group invite|kick <group> <person>", "Manage who is in it."),
            ("/group admin|member <group> <person>", "Change someone's role."),
            ("/group pin|unpin <group> <code>", "Pin a message; /group pins <group> lists them."),
            ("/group jump <group> <code>", "Show one saved message."),
            ("/group leave <group>", "Leave a group."),
        ],
    ),
    (
        "PEOPLE & SECURITY",
        &[
            ("/discover [name]", "Find a Wire username."),
            ("/friends", "Friends, who is online, pending requests."),
            ("/friend add|accept|decline|remove <name>", "Manage friends."),
            ("/block|unblock <name>", "Block someone; /blocked lists them."),
            ("/identity", "Your own safety fingerprint."),
            ("/fingerprint <name>", "Someone else's fingerprint."),
            ("/safety <name>", "Safety number shared with a connected friend."),
        ],
    ),
    (
        "ACCOUNT & SETTINGS",
        &[
            ("/signup [name] / /login [name]", "Create an account or sign in."),
            ("/logout", "Sign out but keep Wire open."),
            ("/settings", "Arrow-key settings menu; changes save automatically."),
            ("/dnd on|off", "Do Not Disturb: no notifications, no sounds."),
            ("/settings delete", "Delete this device's local account data."),
            ("/private <server>", "Use a self-hosted Wire server (port 47666)."),
            ("/public", "Go back to the public directory."),
            ("/ping", "Round trip to the directory server."),
            ("/diagnose [network]", "Check audio, codecs, encoder, ICE/TURN."),
            ("/codec", "The video codec for computers without a video engine."),
            ("/testnotify", "Send a test notification."),
            ("/server stats", "Directory health totals (no personal data)."),
            ("/checkupdate / /update", "Look for, or install, a newer version."),
            ("/exit", "Close the active chat but keep Wire open."),
            ("/quit", "Close Wire."),
        ],
    ),
];

const DETAILS: [(&str, &str); 10] = [
    (
        "share",
        "\
/share - share your screen with the person in the current chat

  /share                         automatic quality (default; see below)
  /share --quality auto          pick and keep adjusting the best resolution/fps
  /share --quality manual        use the resolution/fps from /settings
  /share --res 1080p             fixed resolution (360p-2160p or WxH); turns auto off
  /share --fps 60                15, 24, 30 or 60 frames per second; turns auto off
  /share windows                 numbered list of windows you can share
  /share --window 3              share window number 3 from that list
  /share --window \"notepad\"      or any part of its title, or the program
  /share --monitor 2             share display 2
  /share --audio                 send system sound with the picture
  /share --no-audio              leave system sound out
  /share stats                   what is sent and shown, bitrate, encoder
  /share pause | resume | stop
  /share leave                   stop watching the other person's screen

Options can be combined: /share --window 2 --fps 60 --audio
Both of you can share at the same time. /share stop ends only your own.
Automatic quality starts with the size of the screen at up to 60 fps and steps
down when the network or the processor cannot keep up, and up again later.
The graphics card does the video work when it can, otherwise the processor.",
    ),
    (
        "camera",
        "\
/camera - show your camera to the person in the current chat

  /camera on                     offer it; it goes on only when they accept
  /camera on 2                   the same with camera number 2
  /camera list                   cameras of this computer
  /camera off                    switches it off
  /camera accept 3f2a            watch theirs; /camera leave stops that",
    ),
    (
        "send",
        "\
/send <path> - send an image, video, file or folder

  /send ~/Pictures/cat.png       images go through the image flow
  /send report.pdf               anything else is an encrypted file transfer
  /file accept 3f2a              the receiver answers with the code shown
  /file resume 3f2a              go on after the connection was lost",
    ),
    (
        "group",
        "\
/group - group chats

  /group list                    your groups
  /group create band ann bob     create \"band\" with ann and bob
  /group open band               chat in it; plain text goes to everyone
  /group invite band carol       invite, accept, kick, admin, member
  /group pin band 9c1e           pin a message; /group pins band lists them
  /group leave band
  /history group-band ids        saved messages with their codes",
    ),
    (
        "call",
        "\
/call - voice calls (Opus 48 kHz, echo/noise cancelling)

  /call                          call the person or group in the current chat; your
                                 microphone is on as soon as they accept
  /mute | /unmute                nobody hears you; Ctrl+T switches between both
  /call ann bob                  add people: group voice, everyone hears everyone
  /acceptcall ann                answer; /declinecall ann refuses
  /hangup                        end the call; /hangup ann drops one person
  /voice                         see /help voice for mute, devices, push-to-talk",
    ),
    (
        "voice",
        "\
/voice - during and around calls

  /voice stats                   codec, loss, jitter, round trip, buffer
  /mute | /unmute                stop sending your microphone, or press Ctrl+T
  /voice deafen | undeafen       silence everyone (also mutes you)
  /voice volume ann 150          per-person volume, 0-200 %
  /voice mode ptt                push-to-talk; /voice talk on|off, or bind keys in your
                                 desktop to \"wire talk on\" and \"wire talk off\"
  /voice mode open               the default: on in calls, sends only while you speak
  /voice devices                 list microphones and speakers
  /voice input 3 | output 5      choose devices, 0 for what the system uses
  /voice echo on|off, noise 0-3, gain on|off",
    ),
    (
        "history",
        "\
/history <name> [ids]

  /history ann                   saved messages with ann
  /history ann ids               same, with codes for /reply /react /edit /delete",
    ),
    (
        "friend",
        "\
/friend add|accept|decline|remove <name>

  /friend add ann                send a request
  /friends                       see who is online and pending requests",
    ),
    (
        "settings",
        "\
/settings - arrow-key menu, changes save automatically

  Up/Down choose, Left/Right change, Enter or Esc leaves.
  Screen share defaults live here: source (monitor or window), resolution,
  frame rate, bitrate and system audio.
  /settings delete removes this device's local account data.",
    ),
    (
        "diagnose",
        "\
/diagnose [network]

  /diagnose                      client, codecs, GPU encoder, audio devices
  /diagnose network              also tests real ICE, STUN and TURN candidates",
    ),
];

const ALIASES: [(&str, &str); 14] = [
    ("mute", "voice"),
    ("deafen", "voice"),
    ("sendfile", "send"),
    ("file", "send"),
    ("image", "send"),
    ("acceptcall", "call"),
    ("declinecall", "call"),
    ("hangup", "call"),
    ("friends", "friend"),
    ("setting", "settings"),
    ("reply", "history"),
    ("react", "history"),
    ("edit", "history"),
    ("delete", "history"),
];
const WIDTH: usize = 34;
/// Where explanations begin below their command.
const NARROW: usize = 6;

fn row(usage: &str, text: &str, width: usize) -> String {
    if usage.len() > width {
        format!("  {usage}\n  {:width$}  {text}", "")
    } else {
        format!("  {usage:width$}  {text}")
    }
}

/// Narrower than this, the explanation goes below the command.
const TWO_COLUMNS: usize = 68;

/// The column where the second part of a line begins, if it has two.
fn second_column(line: &str) -> Option<usize> {
    let start = line.len() - line.trim_start().len();
    let gap = start + line[start..].find("  ")?;
    Some(gap + line[gap..].find(|c| c != ' ')?)
}

/// The text of `render` for a screen of this width, with its headings in bold.
pub fn show(topic: &str, width: usize, style: Style) -> String {
    let text = render(topic);
    let whole = topic.trim().is_empty();
    let mut lines: Vec<String> = Vec::new();
    let mut paragraph = false;
    for (number, line) in text.lines().enumerate() {
        let start = line.len() - line.trim_start().len();
        let heading = if whole { start == 0 && line == line.to_uppercase() } else { number == 0 && start == 0 };
        // Sentences broken for a wide screen are put together again.
        if paragraph && start == 0 && !line.is_empty() && width < TWO_COLUMNS {
            let before = lines.pop().unwrap_or_default();
            lines.extend(fold(&format!("{before} {line}"), width, 0));
            paragraph = line.len() >= TWO_COLUMNS;
            continue;
        }
        paragraph = start == 0 && !heading && line.len() >= TWO_COLUMNS;
        let rows = match second_column(line) {
            _ if width < TWO_COLUMNS && start > NARROW => {
                fold(&format!("{:NARROW$}{}", "", line.trim_start()), width, NARROW)
            }
            Some(at) if width < TWO_COLUMNS => {
                let (usage, text) = line.split_at(at);
                [fold(usage.trim_end(), width, 4), fold(&format!("{:NARROW$}{text}", ""), width, NARROW)].concat()
            }
            Some(at) => fold(line, width, at),
            None => fold(line, width, start),
        };
        lines.extend(rows.iter().map(|row| if heading { style.bold(row) } else { row.clone() }));
    }
    lines.join("\n")
}

/// The whole list, or what there is to know about one command.
pub fn render(topic: &str) -> String {
    let topic = topic.trim().trim_start_matches('/').to_lowercase();
    if topic.is_empty() {
        let mut lines = vec!["WIRE HELP".to_owned(), String::new()];
        for (title, entries) in SECTIONS {
            lines.push(title.into());
            lines.extend(entries.iter().map(|(usage, text)| row(usage, text, WIDTH)));
            lines.push(String::new());
        }
        lines.push("/help <command> shows examples, for example: /help share".into());
        return lines.join("\n");
    }
    let key = ALIASES.iter().find(|(alias, _)| *alias == topic).map_or(topic.as_str(), |(_, key)| key);
    if let Some((_, details)) = DETAILS.iter().find(|(name, _)| *name == key) {
        return (*details).to_owned();
    }
    let named = |usage: &str| usage.split([' ', '/', '|', '<', '>', '[', ']']).any(|word| word == topic);
    let entries = SECTIONS.iter().flat_map(|(_, entries)| entries.iter()).filter(|(usage, _)| named(usage));
    let found: Vec<String> = entries.map(|(usage, text)| row(usage, text, usage.len().max(WIDTH))).collect();
    if found.is_empty() { format!("no help for {topic}; type /help for the full list") } else { found.join("\n") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_can_be_looked_up() {
        assert!(render("").contains("/safety <name>"));
        assert!(render("/share").contains("--quality manual"));
        assert!(render("mute").contains("/voice deafen"));
        assert!(render("unblock").contains("/block|unblock <name>"));
        assert!(render("nonsense").starts_with("no help for nonsense"));
        for (alias, topic) in ALIASES {
            assert!(DETAILS.iter().any(|(name, _)| *name == topic), "{alias}");
        }
    }

    #[test]
    fn a_wide_screen_shows_the_text_as_it_is() {
        for topic in DETAILS.iter().map(|(name, _)| *name).chain(["", "unblock", "nonsense"]) {
            assert_eq!(show(topic, 200, Style(false)), render(topic), "{topic}");
            assert_eq!(show(topic, usize::MAX, Style(false)), render(topic), "{topic}");
        }
    }

    #[test]
    fn a_narrow_screen_loses_no_word() {
        use unicode_width::UnicodeWidthStr;
        for width in [30, 40, 60, 80, 100] {
            for topic in DETAILS.iter().map(|(name, _)| *name).chain(["", "unblock"]) {
                let text = show(topic, width, Style(false));
                assert!(text.lines().all(|line| line.width() <= width), "{topic} {width}:\n{text}");
                let letters = |text: &str| text.chars().filter(|c| !c.is_whitespace()).collect::<String>();
                assert_eq!(letters(&text), letters(&render(topic)), "{topic} {width}");
            }
        }
        assert!(show("", 40, Style(false)).contains("\n  /reply <code> <text>\n      Reply to a message.\n"));
    }

    #[test]
    fn headings_are_bold() {
        let text = show("", 100, Style(true));
        assert!(text.starts_with("\x1b[1mWIRE HELP\x1b[0m\n") && text.contains("\n\x1b[1mFILES & MEDIA\x1b[0m\n"));
        assert_eq!(text.matches("\x1b[1m").count(), SECTIONS.len() + 1);
        assert_eq!(show("share", 100, Style(true)).matches("\x1b[1m").count(), 1);
    }
}
