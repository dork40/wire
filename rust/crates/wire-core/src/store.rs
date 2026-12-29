//! The files in Wire's data folder, byte-compatible with the Python client.
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::crypto::{self, Key, Vault, b64};
use crate::identity::Account;
use crate::settings::Settings;
use crate::{Error, Result, harmless_name};

const MAX_HISTORY: usize = 500;

pub const DEFAULT_SERVER: (&str, u16) = ("wirecmd.ddns.net", 47666);

/// A server as people type it: an address or a name, with or without a port. No URLs.
pub fn parse_server(text: &str) -> Result<(String, u16)> {
    const BAD: Error = Error::Invalid("enter only a server IP or DNS name, optionally followed by :port");
    let text = text.trim();
    let (host, port) = match text.strip_prefix('[') {
        Some(rest) => {
            let (host, rest) = rest.split_once(']').ok_or(BAD)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| BAD)?;
            (host, if rest.is_empty() { None } else { Some(rest.strip_prefix(':').ok_or(BAD)?) })
        }
        None if text.parse::<std::net::Ipv6Addr>().is_ok() => (text, None),
        None => text.split_once(':').map_or((text, None), |(host, port)| (host, Some(port))),
    };
    let port = port.map_or(Ok(DEFAULT_SERVER.1), str::parse).ok().filter(|port| *port > 0);
    let port = port.ok_or(Error::Invalid("server port must be between 1 and 65535"))?;
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    let host = host.trim_end_matches('.');
    if host.parse::<std::net::IpAddr>().is_err() && (host.len() > 253 || !host.split('.').all(label)) {
        return Err(BAD);
    }
    Ok((host.to_owned(), port))
}

pub struct DataDir(PathBuf);

impl DataDir {
    pub fn new(path: impl Into<PathBuf>) -> DataDir {
        DataDir(path.into())
    }

    /// Where the Python client keeps its data on this system.
    pub fn default_path() -> Result<PathBuf> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
        let path = if cfg!(windows) {
            var("LOCALAPPDATA").map(|dir| dir.join("Wire"))
        } else {
            var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local/share"))).map(|dir| dir.join("wire"))
        };
        path.ok_or(Error::Invalid("no home folder is set"))
    }

    /// Wire 1.x and 2 use the same files. Before 2 changes anything of 1.x for the first time, everything is copied next to it, as
    /// the installers do. Returns where, if there is a new copy.
    pub fn copy_from_before(&self) -> Result<Option<PathBuf>> {
        let mark = self.0.join("wire-2");
        if mark.exists() {
            return Ok(None);
        }
        let name = |end: &str| {
            let mut name = self.0.clone().into_os_string();
            name.push(end);
            PathBuf::from(name)
        };
        let copy = name("-before-2.0");
        let needed = self.0.join("users.json").exists() && !copy.exists();
        if needed {
            // Under another name until it is complete.
            let part = name(&format!("-before-2.0.{}.part", hex::encode(crypto::random::<8>()?)));
            if let Err(error) = copy_folder(&self.0, &part).and_then(|()| fs::rename(&part, &copy)) {
                let _ = fs::remove_dir_all(&part);
                return Err(error.into());
            }
        }
        write_private(&mark, b"Wire 2 has used this folder.\n")?;
        Ok(needed.then_some(copy))
    }

    pub fn accounts(&self) -> Result<BTreeMap<String, Account>> {
        self.read_json("users.json").map(Option::unwrap_or_default)
    }

    pub fn save_account(&self, account: &Account) -> Result<()> {
        // Work on raw JSON: entries this version cannot parse must survive.
        let mut users: Map<String, Value> = self.read_json("users.json")?.unwrap_or_default();
        users.insert(account.name.to_lowercase(), serde_json::to_value(account)?);
        write_private(&self.0.join("users.json"), &serde_json::to_vec_pretty(&users)?)
    }

    pub fn server(&self) -> Result<Option<(String, u16)>> {
        #[derive(Deserialize)]
        struct Server {
            host: String,
            port: u16,
        }
        Ok(self.read_json("server.json")?.map(|server: Server| (server.host, server.port)))
    }

    pub fn save_server(&self, mode: &str, host: &str, port: u16) -> Result<()> {
        let value = json!({"mode": mode, "host": host, "port": port});
        write_private(&self.0.join("server.json"), value.to_string().as_bytes())
    }

    /// The settings both clients share, exactly as they are in the file. Python's defaults apply to what is missing.
    pub fn settings(&self) -> Result<Map<String, Value>> {
        self.read_json("settings.json").map(Option::unwrap_or_default)
    }

    /// The same, complete and checked.
    pub fn checked_settings(&self) -> Result<Settings> {
        self.settings().map(|saved| Settings::new(&saved))
    }

    /// As they come from another computer, with their own time.
    pub fn replace_settings(&self, settings: &Map<String, Value>) -> Result<()> {
        write_private(&self.0.join("settings.json"), &serde_json::to_vec(settings)?)
    }

    pub fn change_settings(&self, change: impl FnOnce(&mut Map<String, Value>)) -> Result<()> {
        let mut settings = self.settings()?;
        change(&mut settings);
        // Tells other computers that this is newer than what they have.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_nanos() as u64);
        settings.insert("_sync_updated".into(), now.into());
        write_private(&self.0.join("settings.json"), &serde_json::to_vec(&settings)?)
    }

    /// Choices for this computer that the Python client does not know. They have a file of their own because Python
    /// drops unknown entries from `settings.json`, and are not synchronised.
    pub fn local(&self) -> Result<Local> {
        self.read_json("wire-rs.json").map(Option::unwrap_or_default)
    }

    pub fn save_local(&self, local: &Local) -> Result<()> {
        // Entries of a newer version must survive.
        let mut all: Map<String, Value> = self.read_json("wire-rs.json")?.unwrap_or_default();
        if let Value::Object(ours) = serde_json::to_value(local)? {
            all.extend(ours);
        }
        write_private(&self.0.join("wire-rs.json"), &serde_json::to_vec_pretty(&all)?)
    }

    /// Where files from others go, the same folder as in the Python client.
    pub fn downloads() -> Result<PathBuf> {
        let home = std::env::home_dir().ok_or(Error::Invalid("there is no home folder"))?;
        Ok(home.join("Downloads").join("Wire"))
    }

    /// For folders that are packed before sending.
    pub fn scratch(&self) -> PathBuf {
        self.0.join("transfer-temp")
    }

    pub fn codec_folder(&self) -> PathBuf {
        self.0.join("codec")
    }

    /// Trust on first use for the directory's Ed25519 key.
    pub fn pin_directory(&self, host: &str, port: u16, key: &Key) -> Result<()> {
        let mut pins: BTreeMap<String, String> = self.read_json("directory-keys.json")?.unwrap_or_default();
        let endpoint = format!("{}:{port}", host.to_lowercase());
        match pins.get(&endpoint) {
            Some(known) if *known == b64(key) => Ok(()),
            Some(_) => Err(Error::DirectoryChanged),
            None => {
                pins.insert(endpoint, b64(key));
                write_private(&self.0.join("directory-keys.json"), &serde_json::to_vec_pretty(&pins)?)
            }
        }
    }

    pub fn contacts(&self, me: &str, vault: &Vault) -> Result<Contacts> {
        let path = self.contacts_path(me);
        match read_optional(&path)? {
            None => Ok(Contacts::default()),
            Some(token) => decrypt(vault, &token).ok_or_else(|| Error::Damaged(path.display().to_string())),
        }
    }

    pub fn save_contacts(&self, me: &str, vault: &Vault, contacts: &Contacts) -> Result<()> {
        write_private(&self.contacts_path(me), vault.seal(&contacts.to_bytes()).as_bytes())
    }

    pub fn history(&self, me: &str, peer: &str, vault: &Vault) -> Result<History> {
        if !harmless_name(peer) {
            return Err(Error::Invalid("there is no such name"));
        }
        let path = self.0.join("history").join(history_file_name(me, peer));
        let records = match read_optional(&path)? {
            None => Vec::new(),
            Some(token) => decrypt(vault, &token).ok_or_else(|| Error::Damaged(path.display().to_string()))?,
        };
        Ok(History { path, vault: vault.clone(), records })
    }

    /// Everything this account has saved: with whom, and what. Groups are called `group-<name>`.
    pub fn histories(&self, me: &str, vault: &Vault) -> Result<Vec<(String, Result<History>)>> {
        let folder = match fs::read_dir(self.0.join("history")) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            folder => folder?,
        };
        let mine = format!("{}--", me.to_lowercase());
        let with = |entry: std::io::Result<fs::DirEntry>| {
            Some(entry.ok()?.file_name().to_str()?.strip_prefix(&mine)?.strip_suffix(".wire")?.to_owned())
        };
        let mut names: Vec<String> = folder.filter_map(with).collect();
        names.sort();
        Ok(names.into_iter().map(|name| (name.clone(), self.history(me, &name, vault))).collect())
    }

    /// Takes the account with its history and contacts off this computer. The name stays taken on the server.
    pub fn delete_account(&self, me: &str) -> Result<()> {
        let mut users: Map<String, Value> = self.read_json("users.json")?.unwrap_or_default();
        users.shift_remove(&me.to_lowercase());
        write_private(&self.0.join("users.json"), &serde_json::to_vec_pretty(&users)?)?;
        let mine = format!("{}--", me.to_lowercase());
        for entry in fs::read_dir(self.0.join("history")).into_iter().flatten() {
            let entry = entry?;
            if entry.file_name().to_str().is_some_and(|name| name.starts_with(&mine) && name.ends_with(".wire")) {
                fs::remove_file(entry.path())?;
            }
        }
        match fs::remove_file(self.contacts_path(me)) {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }

    fn contacts_path(&self, me: &str) -> PathBuf {
        self.0.join("contacts").join(format!("{}.wire", me.to_lowercase()))
    }

    fn read_json<T: serde::de::DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        let path = self.0.join(name);
        let Some(text) = read_optional(&path)? else { return Ok(None) };
        serde_json::from_str(&text).map(Some).map_err(|_| Error::Damaged(path.display().to_string()))
    }
}

fn decrypt<T: serde::de::DeserializeOwned>(vault: &Vault, token: &str) -> Option<T> {
    serde_json::from_slice(&vault.open(token.trim()).ok()?).ok()
}

/// See `DataDir::local`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Local {
    /// Whether the system draws a line around what is being shared.
    pub share_outline: bool,
    /// Whether Cisco's OpenH264 may be fetched and used where there is no video engine.
    pub cisco_codec: bool,
    /// Whether the graphics card encodes what is shared. Off unless asked for: some of them hang.
    pub share_with_gpu: bool,
    /// Ringing for a call, and a short sound for a new message.
    pub ring_sound: bool,
    pub message_sound: bool,
    /// Names of the sound devices, empty for what the system uses. Python numbers and names them differently.
    pub microphone: String,
    pub speaker: String,
}

impl Default for Local {
    fn default() -> Local {
        Local {
            share_outline: true,
            cisco_codec: true,
            share_with_gpu: false,
            ring_sound: true,
            message_sound: true,
            microphone: String::new(),
            speaker: String::new(),
        }
    }
}

pub fn history_file_name(me: &str, peer: &str) -> String {
    format!("{}--{}.wire", me.to_lowercase(), peer.to_lowercase())
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Owner-only, and never half written: a new file replaces the old one.
/// Only for its owner from the first moment on: there are keys in it.
fn copy_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    #[allow(unused_mut)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        // The key that signs releases, on the computer of whoever makes them, is not data of Wire.
        if entry.file_name() == "release-signing-key" {
            continue;
        }
        let target = to.join(entry.file_name());
        let copied = match fs::metadata(entry.path()) {
            Ok(kind) if kind.is_dir() => copy_folder(&entry.path(), &target),
            Ok(kind) if kind.is_file() => fs::copy(entry.path(), &target).map(drop),
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        };
        match copied {
            // A temporary file of a Wire that is still running.
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            other => other?,
        }
    }
    Ok(())
}

fn write_private(target: &Path, data: &[u8]) -> Result<()> {
    let folder = target.parent().ok_or(Error::Invalid("invalid data path"))?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder.create(folder)?;
    let temporary = folder.join(format!(".{}.tmp", hex::encode(crypto::random::<16>()?)));
    let written = options.open(&temporary).and_then(|mut file| {
        file.write_all(data)?;
        file.sync_all()?;
        fs::rename(&temporary, target)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    Ok(written?)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Contacts {
    #[serde(default)]
    friends: Vec<String>,
    #[serde(default)]
    blocked: Vec<String>,
    #[serde(default)]
    identities: BTreeMap<String, StoredIdentity>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct StoredIdentity {
    public: String,
    sign_public: String,
}

impl Contacts {
    /// Trust on first use. `true` means the identity is new and has to be saved.
    pub fn trust(&mut self, name: &str, public: &Key, sign_public: &Key) -> Result<bool> {
        let seen = StoredIdentity { public: b64(public), sign_public: b64(sign_public) };
        match self.identities.get(&name.to_lowercase()) {
            Some(known) if *known == seen => Ok(false),
            Some(_) => Err(Error::IdentityChanged(name.to_owned())),
            None => {
                self.identities.insert(name.to_lowercase(), seen);
                Ok(true)
            }
        }
    }

    pub fn is_blocked(&self, name: &str) -> bool {
        self.blocked.iter().any(|blocked| blocked.to_lowercase() == name.to_lowercase())
    }

    pub fn blocked(&self) -> &[String] {
        &self.blocked
    }

    pub fn set_blocked(&mut self, name: &str, blocked: bool) {
        let other = |known: &String| known.to_lowercase() != name.to_lowercase();
        self.blocked.retain(other);
        if blocked {
            self.friends.retain(other);
            self.blocked.push(name.to_owned());
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("contacts always serialize")
    }
}

fn is_false(value: &bool) -> bool {
    !value
}

/// One line of history. `id` must stay the first field: the Python client finds records
/// by the byte prefix `{"id":"..."`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub at: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub reactions: Vec<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub edited: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub delivered: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub read: bool,
    /// The connection ended before it arrived. The Python client keeps this but does not show it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub undelivered: bool,
    #[serde(flatten)]
    other: Map<String, Value>,
}

impl Record {
    pub fn new(id: String, from: &str, text: &str, reply_to: Option<String>) -> Record {
        Record {
            id,
            at: jiff::Zoned::now().strftime("%Y-%m-%d %H:%M").to_string(),
            from: from.to_owned(),
            text: text.to_owned(),
            reply_to,
            reactions: Vec::new(),
            edited: false,
            deleted: false,
            delivered: false,
            read: false,
            undelivered: false,
            other: Map::new(),
        }
    }
}

/// The one message whose id begins with `code`, or an error when there are none or several.
pub fn find_message<'a>(records: &'a [Record], code: &str, from: Option<&str>) -> Result<&'a Record> {
    let code = code.to_lowercase();
    let mut found = records.iter().filter(|record| {
        !code.is_empty() && record.id.starts_with(&code) && from.is_none_or(|from| record.from == from)
    });
    match (found.next(), found.next()) {
        (Some(record), None) => Ok(record),
        _ => Err(Error::Invalid("message code did not match exactly one saved message")),
    }
}

pub fn encode_records(records: &[Record]) -> Vec<u8> {
    serde_json::to_vec(records).expect("records always serialize")
}

/// The saved conversation with one person or group.
pub struct History {
    path: PathBuf,
    vault: Vault,
    records: Vec<Record>,
}

impl History {
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    pub fn add(&mut self, record: Record) -> Result<()> {
        self.records.push(record);
        let extra = self.records.len().saturating_sub(MAX_HISTORY);
        self.records.drain(..extra);
        self.save()
    }

    /// Runs `change` on the record with this id and saves if it returns true.
    pub fn update(&mut self, id: &str, change: impl FnOnce(&mut Record) -> bool) -> Result<bool> {
        let changed = self.records.iter_mut().find(|record| record.id == id).is_some_and(change);
        if changed {
            self.save()?;
        }
        Ok(changed)
    }

    /// Notes that these messages did not arrive. Returns how many: what was confirmed is left out.
    pub fn undelivered(&mut self, ids: &[String]) -> Result<usize> {
        let mut count = 0;
        for record in self.records.iter_mut().filter(|record| ids.contains(&record.id)) {
            record.undelivered = !record.delivered && !record.read;
            count += usize::from(record.undelivered);
        }
        if count > 0 {
            self.save()?;
        }
        Ok(count)
    }

    fn save(&self) -> Result<()> {
        write_private(&self.path, self.vault.seal(&encode_records(&self.records)).as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, DataDir, Vault) {
        let folder = tempfile::tempdir().unwrap();
        let data = DataDir::new(folder.path().join("wire"));
        (folder, data, Vault::new(&[1; 32]))
    }

    #[test]
    fn what_1_x_left_is_copied_once_before_anything_changes() {
        let (folder, data, _) = setup();
        let (home, copy) = (folder.path().join("wire"), folder.path().join("wire-before-2.0"));
        fs::create_dir_all(home.join("history")).unwrap();
        for (file, text) in [("users.json", "{}"), ("history/a", "old"), ("release-signing-key", "no")] {
            fs::write(home.join(file), text).unwrap();
        }
        assert_eq!(data.copy_from_before().unwrap(), Some(copy.clone()));
        assert_eq!(fs::read_to_string(copy.join("history/a")).unwrap(), "old");
        assert!(!copy.join("release-signing-key").exists() && !copy.join("wire-2").exists());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&copy).unwrap().permissions()) & 0o777, 0o700);
        // Later changes stay out of it, and it may be deleted.
        fs::write(home.join("history/a"), "new").unwrap();
        assert_eq!(data.copy_from_before().unwrap(), None);
        assert_eq!(fs::read_to_string(copy.join("history/a")).unwrap(), "old");
        fs::remove_dir_all(&copy).unwrap();
        assert_eq!(data.copy_from_before().unwrap(), None);
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1, "nothing is left");
    }

    #[test]
    fn a_new_account_and_the_copy_of_an_installer_are_left_alone() {
        let (folder, data, _) = setup();
        assert_eq!(data.copy_from_before().unwrap(), None);
        fs::write(folder.path().join("wire/users.json"), "{}").unwrap();
        assert_eq!(data.copy_from_before().unwrap(), None, "made by Wire 2");

        let (folder, data, _) = setup();
        for (file, text) in [("wire", "now"), ("wire-before-2.0", "then")] {
            fs::create_dir(folder.path().join(file)).unwrap();
            fs::write(folder.path().join(file).join("users.json"), text).unwrap();
        }
        assert_eq!(data.copy_from_before().unwrap(), None);
        assert_eq!(fs::read_to_string(folder.path().join("wire-before-2.0/users.json")).unwrap(), "then");
    }

    #[test]
    fn changed_settings_keep_the_others_and_become_newer() {
        let folder = tempfile::tempdir().unwrap();
        let data = DataDir::new(folder.path());
        fs::write(folder.path().join("settings.json"), r#"{"stream_fps": 2, "_sync_updated": 5}"#).unwrap();
        data.change_settings(|settings| drop(settings.insert("voice_mode".into(), "open".into()))).unwrap();
        let settings = data.settings().unwrap();
        assert_eq!((&settings["stream_fps"], &settings["voice_mode"]), (&json!(2), &json!("open")));
        assert!(settings["_sync_updated"].as_u64().unwrap() > 1_000_000_000_000_000_000);
    }

    #[test]
    fn choices_for_this_computer_are_kept_next_to_unknown_ones() {
        let folder = tempfile::tempdir().unwrap();
        let data = DataDir::new(folder.path());
        assert!(data.local().unwrap().share_outline, "on unless switched off");
        fs::write(folder.path().join("wire-rs.json"), r#"{"later": 5}"#).unwrap();
        data.save_local(&Local { share_outline: false, ..Local::default() }).unwrap();
        assert!(!data.local().unwrap().share_outline);
        assert!(fs::read_to_string(folder.path().join("wire-rs.json")).unwrap().contains("later"));
        assert!(!folder.path().join("settings.json").exists());
    }

    #[test]
    fn history_keeps_the_last_500_and_puts_the_id_first() {
        let (_folder, data, vault) = setup();
        let mut history = data.history("Me", "Bob", &vault).unwrap();
        history.records = (0..499).map(|i| Record::new(format!("{i:032}"), "Me", "x", None)).collect();
        for i in 499..502 {
            history.add(Record::new(format!("{i:032}"), "Me", "x", None)).unwrap();
        }
        let again = data.history("me", "bob", &vault).unwrap();
        assert_eq!(again.records().len(), 500);
        assert_eq!(again.records()[0].id, format!("{:032}", 2));
        assert!(encode_records(again.records()).starts_with(br#"[{"id":""#));
    }

    #[test]
    fn a_message_is_found_by_the_beginning_of_its_id() {
        let record = |id: &str, from: &str| Record::new(id.repeat(16), from, "x", None);
        let records = [record("a1", "me"), record("a2", "bob"), record("b1", "bob")];
        assert_eq!(find_message(&records, "A1", None).unwrap().id, "a1".repeat(16));
        assert_eq!(find_message(&records, "a", Some("bob")).unwrap().id, "a2".repeat(16));
        for (code, from) in [("a", None), ("c", None), ("", Some("me")), ("b1", Some("me"))] {
            assert!(find_message(&records, code, from).is_err(), "{code:?} {from:?}");
        }
    }

    #[test]
    fn a_deleted_account_takes_its_files_with_it_and_leaves_the_others() {
        let (folder, data, vault) = setup();
        for me in ["Ann", "ann2"] {
            let (account, _) = Account::create(me, "pw").unwrap();
            data.save_account(&account).unwrap();
            data.history(me, "bob", &vault).unwrap().add(Record::new("1".repeat(32), me, "x", None)).unwrap();
            data.save_contacts(me, &vault, &Contacts::default()).unwrap();
        }
        assert_eq!(data.histories("ANN", &vault).unwrap().iter().map(|(name, _)| name).collect::<Vec<_>>(), ["bob"]);
        data.delete_account("ANN").unwrap();
        assert!(data.histories("ann", &vault).unwrap().is_empty());
        assert_eq!(data.accounts().unwrap().keys().collect::<Vec<_>>(), ["ann2"]);
        assert_eq!(fs::read_dir(folder.path().join("wire/history")).unwrap().count(), 1);
        assert_eq!(fs::read_dir(folder.path().join("wire/contacts")).unwrap().count(), 1);
    }

    #[test]
    fn blocking_ends_a_friendship_and_can_be_undone() {
        let mut contacts: Contacts = serde_json::from_value(json!({"friends": ["Bob"], "blocked": ["carl"]})).unwrap();
        contacts.set_blocked("bob", true);
        contacts.set_blocked("BOB", true);
        assert!(contacts.is_blocked("Bob") && contacts.friends.is_empty());
        assert_eq!(contacts.blocked(), ["carl", "BOB"]);
        contacts.set_blocked("bob", false);
        assert_eq!(contacts.blocked(), ["carl"]);
    }

    #[test]
    fn servers_are_names_or_addresses() {
        for (text, host, port) in [
            ("wire.example.org", "wire.example.org", 47666),
            (" 10.0.0.5:99 ", "10.0.0.5", 99),
            ("[::1]:5", "::1", 5),
            ("fe80::1", "fe80::1", 47666),
            ("nas.", "nas", 47666),
        ] {
            assert_eq!(parse_server(text).unwrap(), (host.to_owned(), port), "{text}");
        }
        for bad in ["", "http://x", "a b", "x:0", "x:70000", "x:", "-x", "a..b", "[::1", "[x]:5", "me@x", "x/y", "a_b"]
        {
            assert!(parse_server(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn unreadable_files_are_reported_and_never_replaced() {
        let (folder, data, vault) = setup();
        data.history("me", "bob", &vault).unwrap().add(Record::new("1".repeat(32), "me", "keep", None)).unwrap();
        let mut contacts = Contacts::default();
        contacts.trust("bob", &[1; 32], &[2; 32]).unwrap();
        data.save_contacts("me", &vault, &contacts).unwrap();
        let other = Vault::new(&[2; 32]);
        assert!(matches!(data.history("me", "bob", &other), Err(Error::Damaged(_))));
        assert!(matches!(data.contacts("me", &other), Err(Error::Damaged(_))));
        assert_eq!(data.history("me", "bob", &vault).unwrap().records()[0].text, "keep");
        fs::write(folder.path().join("wire/users.json"), "{ broken").unwrap();
        let (account, _) = Account::create("carol", "pw").unwrap();
        assert!(matches!(data.save_account(&account), Err(Error::Damaged(_))));
    }

    #[test]
    fn changed_keys_are_refused() {
        let (_folder, data, _) = setup();
        data.pin_directory("Host", 1, &[1; 32]).unwrap();
        data.pin_directory("host", 1, &[1; 32]).unwrap();
        data.pin_directory("host", 2, &[2; 32]).unwrap();
        assert!(matches!(data.pin_directory("host", 1, &[2; 32]), Err(Error::DirectoryChanged)));
        let mut contacts = Contacts::default();
        assert!(contacts.trust("Bob", &[1; 32], &[2; 32]).unwrap());
        assert!(!contacts.trust("bob", &[1; 32], &[2; 32]).unwrap());
        assert!(contacts.trust("bob", &[1; 32], &[3; 32]).is_err());
    }

    #[test]
    fn saving_one_account_keeps_the_others_as_they_were() {
        let (folder, data, _) = setup();
        fs::create_dir_all(folder.path().join("wire")).unwrap();
        fs::write(folder.path().join("wire/users.json"), r#"{"future": {"format": 9}}"#).unwrap();
        data.save_account(&Account::create("Carol", "pw").unwrap().0).unwrap();
        let users: Value = data.read_json("users.json").unwrap().unwrap();
        assert_eq!(users["future"]["format"], 9);
        assert_eq!(users["carol"]["name"], "Carol");
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (folder, data, _) = setup();
        data.save_server("private", "h", 5).unwrap();
        let mode = |path: &str| fs::metadata(folder.path().join(path)).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode("wire"), mode("wire/server.json")), (0o700, 0o600));
        assert_eq!(data.server().unwrap(), Some(("h".into(), 5)));
    }
}
