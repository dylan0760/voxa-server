//! Persistent storage (redb). Chat messages are encrypted at rest with
//! XChaCha20-Poly1305 under the server master key; each record is bound to its
//! (channel, message id) position through the AEAD associated data.

use std::path::Path;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use voxa_proto::*;

const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const CHANNELS: TableDefinition<u64, &[u8]> = TableDefinition::new("channels");
const GROUPS: TableDefinition<u64, &[u8]> = TableDefinition::new("groups");
const CLIENTS: TableDefinition<&str, &[u8]> = TableDefinition::new("clients");
const CHANNEL_GROUPS: TableDefinition<(&str, u64), u64> = TableDefinition::new("channel_groups");
const BANS: TableDefinition<u64, &[u8]> = TableDefinition::new("bans");
const PRIVKEYS: TableDefinition<&str, &[u8]> = TableDefinition::new("privilege_keys");
const CHAT: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("chat");
/// Per-user permission bits granted on top of the user's groups.
const CLIENT_PERMS: TableDefinition<&str, u64> = TableDefinition::new("client_perms");
/// Chat images (1.5.0+): small sealed metadata and the sealed image bytes, kept apart
/// so clean-ups never have to decrypt whole images.
const IMAGE_META: TableDefinition<u64, &[u8]> = TableDefinition::new("image_meta");
const IMAGE_DATA: TableDefinition<u64, &[u8]> = TableDefinition::new("image_data");
/// Video note id -> (creation time, accounted bytes).
const CLIPS: TableDefinition<u64, (u64, u64)> = TableDefinition::new("video_notes");
/// Pinned messages (1.8.0+): (chat, message) -> sealed PinMeta.
const PINS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("pins");
/// Direct messages waiting for an offline recipient: (recipient uid, id) -> sealed message.
const OFFLINE: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("offline_messages");
/// Edited chat messages (1.15.0+): (chat, message) -> when it was last edited.
const EDITS: TableDefinition<(u64, u64), u64> = TableDefinition::new("chat_edits");
/// People's pictures and colours (1.15.0+): uid -> AvatarRecord. Shown to everyone, so
/// not encrypted.
const AVATARS: TableDefinition<&str, &[u8]> = TableDefinition::new("avatars");
/// Web admin page settings per identity (1.15.0+): uid -> WebPrefs.
const WEB_PREFS: TableDefinition<&str, &[u8]> = TableDefinition::new("web_prefs");
/// Hardware tokens banned along with a ban (1.16.0+): ban id -> Vec<String>.
const HW_BANS: TableDefinition<u64, &[u8]> = TableDefinition::new("hardware_bans");
/// Group chats (1.19.0+): id -> sealed GroupChatRec. Their messages are not stored.
const GROUP_CHATS: TableDefinition<u64, &[u8]> = TableDefinition::new("group_chats");
/// Group chat messages waiting for members who are offline: (uid, id) -> sealed message.
const GROUP_QUEUE: TableDefinition<(&str, u64), &[u8]> = TableDefinition::new("group_queue");
/// Channel id -> the channel's calendars and events (encrypted).
const CALENDARS: TableDefinition<u64, &[u8]> = TableDefinition::new("calendars");
/// Encrypted event references per recipient, separate from shared calendar records.
const INVITATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("event_invitations");
/// Polls (1.33.0+): (channel, the message that announces it) -> sealed PollRec.
const POLLS: TableDefinition<(u64, u64), &[u8]> = TableDefinition::new("polls");
/// Encrypted poll invitations per recipient. They decide who may use a poll from outside
/// its channel, so they are kept apart from the poll everyone in the channel reads.
const POLL_INVITATIONS: TableDefinition<&str, &[u8]> = TableDefinition::new("poll_invitations");
/// Accounts (1.25.0+): identity uid -> sealed AccountRec.
const ACCOUNTS: TableDefinition<&str, &[u8]> = TableDefinition::new("accounts");
/// Lower-case username -> identity uid (usernames are unique on a server).
const USERNAMES: TableDefinition<&str, &str> = TableDefinition::new("usernames");

/// An account (1.25.0+): a username and password on top of an identity, optionally an
/// authenticator app. Stored encrypted.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AccountRec {
    pub username: String,
    /// Argon2id.
    pub password_hash: String,
    /// The authenticator app's secret (20 bytes) once confirmed.
    pub totp: Option<Vec<u8>>,
    /// A secret being set up (until a code from the app confirms it).
    pub totp_pending: Option<Vec<u8>>,
    /// The last time step a code was accepted for (a code works once).
    pub totp_last_step: u64,
    /// SHA-256 (hex) of the unused recovery codes.
    pub recovery: Vec<String>,
    /// Unused: email resets were in the 1.25.0 test build only. The slots stay so its
    /// records keep their layout; they are always empty now.
    pub legacy_email: Option<String>,
    pub legacy_reset: Option<(String, u64, u32)>,
    pub legacy_reset_sent: (u32, u64),
    /// Remembered devices: (SHA-256 hex of the token, valid until).
    pub tokens: Vec<(String, u64)>,
    /// Wrong passwords / codes in a row, and the lock that follows too many.
    pub failures: u32,
    pub locked_until: u64,
    pub created: u64,
    /// An administrator reset the password (1.25.1+): it must be changed after signing in.
    pub must_change: bool,
}

/// An account as the 1.25.0 test build stored it (no `must_change`).
#[derive(Deserialize)]
struct AccountRecV0 {
    username: String,
    password_hash: String,
    totp: Option<Vec<u8>>,
    totp_pending: Option<Vec<u8>>,
    totp_last_step: u64,
    recovery: Vec<String>,
    _email: Option<String>,
    _reset: Option<(String, u64, u32)>,
    _reset_sent: (u32, u64),
    tokens: Vec<(String, u64)>,
    failures: u32,
    locked_until: u64,
    created: u64,
}

impl From<AccountRecV0> for AccountRec {
    fn from(a: AccountRecV0) -> Self {
        AccountRec {
            username: a.username,
            password_hash: a.password_hash,
            totp: a.totp,
            totp_pending: a.totp_pending,
            totp_last_step: a.totp_last_step,
            recovery: a.recovery,
            tokens: a.tokens,
            failures: a.failures,
            locked_until: a.locked_until,
            created: a.created,
            ..Default::default()
        }
    }
}

/// Where the server calendar's meeting places are kept in `CALENDARS` (no channel has
/// this id).
const MEET_KEY: u64 = u64::MAX;
const MEET_AAD: &[u8] = b"voxa-calendar-meet";

/// A channel's calendar: its calendars (tabs) and events.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ChannelCalendar {
    pub calendars: Vec<voxa_proto::CalendarInfo>,
    pub events: Vec<voxa_proto::CalendarEvent>,
    pub next_id: u64,
}

/// A poll and everyone's votes.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PollRec {
    pub question: String,
    pub options: Vec<String>,
    pub multiple: bool,
    pub anonymous: bool,
    pub created_uid: String,
    pub created_by: String,
    pub created: u64,
    pub ends: Option<u64>,
    pub closed: bool,
    /// One entry per person. The identity is needed for anonymous polls too (one vote
    /// each, and people can change it); their names are not stored then.
    pub votes: Vec<PollVoter>,
}

/// A group chat: who is in it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct GroupChatRec {
    pub name: String,
    pub owner: String,
    pub members: Vec<String>,
    pub created: u64,
}

/// A group chat message waiting for someone who is offline.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct QueuedGroupMessage {
    pub group: u64,
    pub from_uid: String,
    pub from_name: String,
    pub ts: u64,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredSettings {
    pub name: String,
    pub welcome_message: String,
    pub host_message: String,
    pub max_clients: u32,
    pub password_hash: Option<String>,
    pub default_server_group: GroupId,
    pub default_channel_group: GroupId,
    pub channel_admin_group: GroupId,
    pub chat_retention_days: u32,
    pub created: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredChannel {
    pub info: ChannelInfo,
    pub password_hash: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ClientRecord {
    pub uid: String,
    pub nickname: String,
    pub description: String,
    pub server_groups: Vec<GroupId>,
    pub first_seen: u64,
    pub last_seen: u64,
    pub connections: u64,
    pub last_ip: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PrivKey {
    pub group: GroupId,
    pub channel: Option<ChannelId>,
    pub description: String,
    pub created: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StoredMessage {
    pub from_uid: String,
    pub from_name: String,
    pub ts: u64,
    pub text: String,
}

/// Someone's picture (PNG / JPEG, checked when set) and colour.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AvatarRecord {
    pub color: Option<u32>,
    pub image: Vec<u8>,
    /// `avatar_hash` of the image (0 = none).
    pub hash: u64,
    /// A picture a moderator removed (its hash): it cannot be set again.
    pub removed: u64,
}

/// What the web admin page remembers for an identity.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct WebPrefs {
    pub theme: String,
    pub nickname: String,
    /// Channel path joined on sign-in (empty = the default channel).
    pub channel: String,
}

/// Who pinned a message and when.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PinMeta {
    pub by: String,
    pub at: u64,
}

/// The name video messages are stored under (they always expire; pictures do not).
pub const CLIP_NAME: &str = "video.vxc";

/// Room for video messages and for pictures that wait for someone, in bytes: in all, and
/// for what one person sends, so that nobody uses it up for everyone else.
const CLIP_ROOM: u64 = 1024 * 1024 * 1024;
const CLIP_ROOM_EACH: u64 = CLIP_ROOM / 2;

/// Where a chat image was posted and who may see it.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImageMeta {
    /// Stored chat it belongs to (`SERVER_CHAT_CHANNEL` for the server chat), or None
    /// for a private conversation.
    pub ch: Option<ChannelId>,
    /// Message carrying the image (0 for private conversations).
    pub msg: MessageId,
    /// Participants of a private conversation.
    pub uids: Vec<String>,
    pub ts: u64,
    pub name: String,
}

pub struct Store {
    db: Database,
    cipher: XChaCha20Poly1305,
}

fn enc<T: Serialize + ?Sized>(v: &T) -> Vec<u8> {
    bincode::serialize(v).expect("serialize")
}

fn dec<T: DeserializeOwned>(b: &[u8]) -> Option<T> {
    bincode::deserialize(b).ok()
}

type R<T> = anyhow::Result<T>;

impl Store {
    pub fn preference<T: DeserializeOwned + Default>(&self, key: &str) -> R<T> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        match t.get(key)? {
            Some(v) => Ok(bincode::deserialize(v.value())?),
            None => Ok(T::default()),
        }
    }

    pub fn save_preference<T: Serialize>(&self, key: &str, value: &T) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert(key, enc(value).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn open(path: &Path, master_key: &[u8]) -> R<Store> {
        let db = Database::create(path)?;
        {
            let w = db.begin_write()?;
            w.open_table(META)?;
            w.open_table(CHANNELS)?;
            w.open_table(GROUPS)?;
            w.open_table(CLIENTS)?;
            w.open_table(CHANNEL_GROUPS)?;
            w.open_table(BANS)?;
            w.open_table(PRIVKEYS)?;
            w.open_table(CHAT)?;
            w.open_table(CLIENT_PERMS)?;
            w.open_table(IMAGE_META)?;
            w.open_table(IMAGE_DATA)?;
            w.open_table(CLIPS)?;
            w.open_table(PINS)?;
            w.open_table(OFFLINE)?;
            w.open_table(EDITS)?;
            w.open_table(AVATARS)?;
            w.open_table(WEB_PREFS)?;
            w.open_table(HW_BANS)?;
            w.open_table(GROUP_CHATS)?;
            w.open_table(GROUP_QUEUE)?;
            w.open_table(CALENDARS)?;
            w.open_table(INVITATIONS)?;
            w.open_table(POLLS)?;
            w.open_table(POLL_INVITATIONS)?;
            w.open_table(ACCOUNTS)?;
            w.open_table(USERNAMES)?;
            w.commit()?;
        }
        let cipher = XChaCha20Poly1305::new_from_slice(master_key).map_err(|_| anyhow::anyhow!("bad master key"))?;
        let store = Store { db, cipher };
        store.migrate()?;
        Ok(store)
    }

    /// Writes a consistent copy of the whole database to `path` (a new file) while the
    /// server keeps running: every table is read in one read transaction. A table this
    /// version does not know about makes it fail, so a backup never silently misses data.
    pub fn snapshot_to(&self, path: &Path) -> R<()> {
        use redb::TableHandle;
        let _ = std::fs::remove_file(path);
        let out = Database::create(path)?;
        let r = self.db.begin_read()?;
        let known = [
            META.name(),
            CHANNELS.name(),
            GROUPS.name(),
            CLIENTS.name(),
            CHANNEL_GROUPS.name(),
            BANS.name(),
            PRIVKEYS.name(),
            CHAT.name(),
            CLIENT_PERMS.name(),
            IMAGE_META.name(),
            IMAGE_DATA.name(),
            CLIPS.name(),
            PINS.name(),
            OFFLINE.name(),
            EDITS.name(),
            AVATARS.name(),
            WEB_PREFS.name(),
            HW_BANS.name(),
            GROUP_CHATS.name(),
            GROUP_QUEUE.name(),
            CALENDARS.name(),
            INVITATIONS.name(),
            POLLS.name(),
            POLL_INVITATIONS.name(),
            ACCOUNTS.name(),
            USERNAMES.name(),
        ];
        for t in r.list_tables()? {
            if !known.contains(&t.name()) {
                anyhow::bail!("the database has a table this version cannot back up: {}", t.name());
            }
        }
        if r.list_multimap_tables()?.next().is_some() {
            anyhow::bail!("the database has tables this version cannot back up");
        }
        let w = out.begin_write()?;
        macro_rules! copy {
            ($($def:expr),* $(,)?) => {$({
                let src = r.open_table($def)?;
                let mut dst = w.open_table($def)?;
                for e in src.iter()? {
                    let (k, v) = e?;
                    dst.insert(k.value(), v.value())?;
                }
            })*};
        }
        copy!(META, CHANNELS, GROUPS, CLIENTS, CHANNEL_GROUPS, BANS, PRIVKEYS, CHAT, CLIENT_PERMS, IMAGE_META, IMAGE_DATA, CLIPS, PINS, OFFLINE, EDITS, AVATARS, WEB_PREFS, HW_BANS, GROUP_CHATS, GROUP_QUEUE, CALENDARS, INVITATIONS, POLLS, POLL_INVITATIONS, ACCOUNTS, USERNAMES);
        w.commit()?;
        Ok(())
    }

    /// Upgrades records written by older versions. Schema 1 (Voxa 1.0/1.1) had no
    /// join power on groups/channels and no "join channels" permission; schema 2
    /// (before 1.8.0) had no "pin messages" permission; schema 3 (before 1.15.0) had no
    /// "edit own chat messages" permission; schema 4 (before 1.21.0) had no calendar;
    /// schema 7 (before 1.33.0) had no polls.
    fn migrate(&self) -> R<()> {
        const SCHEMA: u64 = 8;
        let current = {
            let r = self.db.begin_read()?;
            let t = r.open_table(META)?;
            let has_settings = t.get("settings")?.is_some();
            match t.get("schema")? {
                Some(v) => u64::from_le_bytes(v.value().try_into().unwrap_or([0; 8])),
                // A fresh database is created directly in the current schema.
                None if !has_settings => SCHEMA,
                None => 1,
            }
        };
        if current < 2 {
            #[derive(Deserialize)]
            struct GroupV1 {
                id: GroupId,
                kind: GroupKind,
                name: String,
                perms: u64,
                talk_power: i32,
                sort: i32,
                builtin: bool,
                show_name: bool,
            }
            #[derive(Deserialize)]
            struct ChannelInfoV1 {
                id: ChannelId,
                parent: Option<ChannelId>,
                sort: i64,
                name: String,
                topic: String,
                description: String,
                has_password: bool,
                max_clients: Option<u32>,
                kind: ChannelKind,
                is_default: bool,
                codec_quality: u8,
                needed_talk_power: i32,
                voice_encrypted: bool,
            }
            #[derive(Deserialize)]
            struct StoredChannelV1 {
                info: ChannelInfoV1,
                password_hash: Option<String>,
            }
            let w = self.db.begin_write()?;
            {
                let mut t = w.open_table(GROUPS)?;
                let rows: Vec<(u64, Vec<u8>)> = t.iter()?.filter_map(|r| r.ok()).map(|(k, v)| (k.value(), v.value().to_vec())).collect();
                for (k, v) in rows {
                    let Some(g) = dec::<GroupV1>(&v) else { continue };
                    let is_admin = g.perms & ((1u64 << 32) - 1) == (1u64 << 32) - 1;
                    let join_power = if is_admin { 75 } else { g.talk_power.max(if g.kind == GroupKind::Server && g.id == 2 { 10 } else { 0 }) };
                    // Everyone could join channels before; keep it that way.
                    let perms = if is_admin { perm::ALL } else if g.kind == GroupKind::Server { g.perms | perm::CHANNEL_JOIN } else { g.perms };
                    let ng = GroupInfo {
                        id: g.id,
                        kind: g.kind,
                        name: g.name,
                        perms,
                        talk_power: g.talk_power,
                        join_power,
                        sort: g.sort,
                        builtin: g.builtin,
                        show_name: g.show_name,
                    };
                    t.insert(k, enc(&ng).as_slice())?;
                }
                let mut t = w.open_table(CHANNELS)?;
                let rows: Vec<(u64, Vec<u8>)> = t.iter()?.filter_map(|r| r.ok()).map(|(k, v)| (k.value(), v.value().to_vec())).collect();
                for (k, v) in rows {
                    let Some(c) = dec::<StoredChannelV1>(&v) else { continue };
                    let i = c.info;
                    let nc = StoredChannel {
                        info: ChannelInfo {
                            id: i.id,
                            parent: i.parent,
                            sort: i.sort,
                            name: i.name,
                            topic: i.topic,
                            description: i.description,
                            has_password: i.has_password,
                            max_clients: i.max_clients,
                            kind: i.kind,
                            is_default: i.is_default,
                            codec_quality: i.codec_quality,
                            needed_talk_power: i.needed_talk_power,
                            needed_join_power: 0,
                            voice_encrypted: i.voice_encrypted,
                        },
                        password_hash: c.password_hash,
                    };
                    t.insert(k, enc(&nc).as_slice())?;
                }
            }
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        } else if current == SCHEMA {
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
        }
        if current < 3 {
            // 1.8.0: the built-in Channel Admin group may pin messages.
            for mut g in self.load_groups()? {
                if g.id == 4 && g.builtin && g.kind == GroupKind::Channel && g.perms & perm::CHAT_PIN == 0 {
                    g.perms |= perm::CHAT_PIN;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        if current < 5 {
            // 1.21.0: the calendar. Normal members see it and answer invitations, Guests see
            // it, Channel Admins arrange events and manage the calendars.
            for mut g in self.load_groups()? {
                let add = match (g.id, g.kind, g.builtin) {
                    (2, GroupKind::Server, true) => perm::CALENDAR_VIEW | perm::CALENDAR_RSVP,
                    (3, GroupKind::Server, true) => perm::CALENDAR_VIEW,
                    (4, GroupKind::Channel, true) => perm::CALENDAR_EVENTS | perm::CALENDAR_MANAGE,
                    _ => 0,
                };
                if add != 0 && g.perms & add != add {
                    g.perms |= add;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        if current < 7 {
            // 1.28.0: "Manage server GIFs" for the groups that may edit the server (admins).
            for mut g in self.load_groups()? {
                if g.kind == GroupKind::Server && g.perms & perm::SERVER_EDIT != 0 && g.perms & perm::GIF_MANAGE == 0 {
                    g.perms |= perm::GIF_MANAGE;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        if current < 6 {
            // 1.25.0: "See channels". Everyone saw every channel before; keep it that way.
            for mut g in self.load_groups()? {
                if g.kind == GroupKind::Server && g.perms & perm::CHANNEL_VIEW == 0 {
                    g.perms |= perm::CHANNEL_VIEW;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        if current < 4 {
            // 1.15.0: the built-in Normal group may edit its own chat messages.
            for mut g in self.load_groups()? {
                if g.id == 2 && g.builtin && g.kind == GroupKind::Server && g.perms & perm::CHAT_EDIT_OWN == 0 {
                    g.perms |= perm::CHAT_EDIT_OWN;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        // Last: it looks at a permission an earlier step may just have added.
        if current < 8 {
            // 1.33.0: polls, for the groups that answer calendar invitations (Normal, and
            // groups made like it) and for Channel Admins. Tying it to a permission the
            // default group shares keeps ordinary members from counting as staff, who may
            // have to sign in.
            for mut g in self.load_groups()? {
                let member = g.kind == GroupKind::Server && g.perms & perm::CALENDAR_RSVP != 0;
                let channel_admin = g.id == 4 && g.builtin && g.kind == GroupKind::Channel;
                if member || channel_admin {
                    g.perms |= perm::POLL_VOTE | perm::POLL_CREATE;
                    self.save_group(&g)?;
                }
            }
            let w = self.db.begin_write()?;
            w.open_table(META)?.insert("schema", SCHEMA.to_le_bytes().as_slice())?;
            w.commit()?;
            tracing::info!("database migrated to schema {SCHEMA}");
        }
        Ok(())
    }

    // ---------- meta / settings ----------

    pub fn load_settings(&self) -> R<Option<StoredSettings>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        Ok(t.get("settings")?.and_then(|v| dec(v.value())))
    }

    pub fn save_settings(&self, s: &StoredSettings) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert("settings", enc(s).as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// File browser limits set by an administrator (None = never set, use server.toml).
    pub fn load_file_limits(&self) -> R<Option<FileLimits>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        Ok(t.get("file_limits")?.and_then(|v| dec(v.value())))
    }

    pub fn save_file_limits(&self, l: &FileLimits) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert("file_limits", enc(l).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn next_id(&self, name: &str) -> R<u64> {
        let w = self.db.begin_write()?;
        let id = {
            let mut t = w.open_table(META)?;
            let cur = t
                .get(name)?
                .map(|v| u64::from_le_bytes(v.value().try_into().unwrap_or([0; 8])))
                .unwrap_or(1);
            t.insert(name, (cur + 1).to_le_bytes().as_slice())?;
            cur
        };
        w.commit()?;
        Ok(id)
    }

    // ---------- generic helpers ----------

    fn all_u64<T: DeserializeOwned>(&self, def: TableDefinition<u64, &[u8]>) -> R<Vec<T>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(def)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            if let Some(x) = dec(v.value()) {
                out.push(x);
            }
        }
        Ok(out)
    }

    fn put_u64<T: Serialize>(&self, def: TableDefinition<u64, &[u8]>, k: u64, v: &T) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(def)?.insert(k, enc(v).as_slice())?;
        w.commit()?;
        Ok(())
    }

    fn del_u64(&self, def: TableDefinition<u64, &[u8]>, k: u64) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(def)?.remove(k)?;
        w.commit()?;
        Ok(())
    }

    // ---------- channels ----------

    pub fn load_channels(&self) -> R<Vec<StoredChannel>> {
        self.all_u64(CHANNELS)
    }

    pub fn save_channel(&self, c: &StoredChannel) -> R<()> {
        self.put_u64(CHANNELS, c.info.id, c)
    }

    /// Removes only the persisted channel definition (channel became non-permanent).
    pub fn delete_channel_record_only(&self, id: ChannelId) -> R<()> {
        self.del_u64(CHANNELS, id)
    }

    pub fn delete_channel(&self, id: ChannelId) -> R<()> {
        self.del_u64(CHANNELS, id)?;
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(CHANNEL_GROUPS)?;
            let keys: Vec<(String, u64)> = t
                .iter()?
                .filter_map(|r| r.ok())
                .map(|(k, _)| {
                    let (u, c) = k.value();
                    (u.to_string(), c)
                })
                .filter(|(_, c)| *c == id)
                .collect();
            for (u, c) in keys {
                t.remove((u.as_str(), c))?;
            }
            let mut chat = w.open_table(CHAT)?;
            let keys: Vec<(u64, u64)> =
                chat.range((id, 0)..=(id, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value()).collect();
            for k in keys {
                chat.remove(k)?;
            }
            w.open_table(POLLS)?.retain_in((id, 0)..=(id, u64::MAX), |_, _| false)?;
            w.open_table(CALENDARS)?.remove(id)?;
        }
        w.commit()?;
        self.delete_images_where(|m| m.ch == Some(id))?;
        self.clear_pins(id)?;
        Ok(())
    }

    // ---------- groups ----------

    pub fn load_groups(&self) -> R<Vec<GroupInfo>> {
        self.all_u64(GROUPS)
    }

    pub fn save_group(&self, g: &GroupInfo) -> R<()> {
        self.put_u64(GROUPS, g.id, g)
    }

    pub fn delete_group(&self, id: GroupId) -> R<()> {
        self.del_u64(GROUPS, id)
    }

    // ---------- clients ----------

    pub fn get_client(&self, uid: &str) -> R<Option<ClientRecord>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CLIENTS)?;
        Ok(t.get(uid)?.and_then(|v| dec(v.value())))
    }

    pub fn save_client(&self, c: &ClientRecord) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(CLIENTS)?.insert(c.uid.as_str(), enc(c).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn all_clients(&self) -> R<Vec<ClientRecord>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CLIENTS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (_, v) = row?;
            if let Some(x) = dec(v.value()) {
                out.push(x);
            }
        }
        Ok(out)
    }

    /// Forgets an identity (1.23.0): its record (nickname, server groups, first / last
    /// seen), personal permissions, channel groups, picture, web page preferences, waiting
    /// direct and group messages, and its place in group chats. A moderator-removed picture
    /// stays blocked. Its chat messages stay (like a message of someone who left). Returns
    /// whether there was a record.
    pub fn delete_client(&self, uid: &str) -> R<bool> {
        self.delete_account(uid)?;
        let w = self.db.begin_write()?;
        let existed;
        {
            existed = w.open_table(CLIENTS)?.remove(uid)?.is_some();
            w.open_table(CLIENT_PERMS)?.remove(uid)?;
            w.open_table(WEB_PREFS)?.remove(uid)?;
            w.open_table(INVITATIONS)?.remove(uid)?;
            w.open_table(POLL_INVITATIONS)?.remove(uid)?;
            w.open_table(META)?.remove(format!("dm-blocks:{uid}").as_str())?;
            let mut cg = w.open_table(CHANNEL_GROUPS)?;
            let keys: Vec<u64> = cg.range((uid, 0)..=(uid, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value().1).collect();
            for ch in keys {
                cg.remove((uid, ch))?;
            }
            let mut off = w.open_table(OFFLINE)?;
            let keys: Vec<u64> = off.range((uid, 0)..=(uid, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value().1).collect();
            for id in keys {
                off.remove((uid, id))?;
            }
            let mut gq = w.open_table(GROUP_QUEUE)?;
            let keys: Vec<u64> = gq.range((uid, 0)..=(uid, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value().1).collect();
            for id in keys {
                gq.remove((uid, id))?;
            }
            let mut av = w.open_table(AVATARS)?;
            let removed = av.get(uid)?.and_then(|v| dec::<AvatarRecord>(v.value())).map(|a| a.removed).unwrap_or(0);
            if removed == 0 {
                av.remove(uid)?;
            } else {
                av.insert(uid, enc(&AvatarRecord { removed, ..Default::default() }).as_slice())?;
            }
        }
        w.commit()?;
        // Group chats: out of every one (one left empty is deleted).
        for (id, mut rec) in self.group_chats_of(uid)? {
            rec.members.retain(|m| m != uid);
            if rec.members.is_empty() {
                self.delete_group_chat(id)?;
            } else {
                if rec.owner == uid {
                    rec.owner = rec.members[0].clone();
                }
                self.save_group_chat(id, &rec)?;
            }
        }
        Ok(existed)
    }

    // ---------- accounts (1.25.0+, encrypted at rest) ----------

    fn account_aad(uid: &str) -> Vec<u8> {
        [b"voxa-account".as_slice(), uid.as_bytes()].concat()
    }

    pub fn account(&self, uid: &str) -> R<Option<AccountRec>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(ACCOUNTS)?;
        // An unreadable account is not an unregistered identity (particularly in Optional mode).
        let Some(blob) = t.get(uid)? else { return Ok(None) };
        let record = self.unseal_raw(&Self::account_aad(uid), blob.value())
            .and_then(|p| dec::<AccountRec>(&p).or_else(|| dec::<AccountRecV0>(&p).map(AccountRec::from)))
            .ok_or_else(|| anyhow::anyhow!("Could not read the protected account"))?;
        Ok(Some(record))
    }

    /// The identity a username belongs to.
    pub fn account_uid(&self, username: &str) -> R<Option<String>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(USERNAMES)?;
        Ok(t.get(username.to_lowercase().as_str())?.map(|v| v.value().to_string()))
    }

    /// Saves an account; false if its username belongs to another identity.
    pub fn save_account(&self, uid: &str, a: &AccountRec) -> R<bool> {
        let key = a.username.to_lowercase();
        let blob = self.seal_raw(&Self::account_aad(uid), &enc(a));
        let w = self.db.begin_write()?;
        {
            let mut names = w.open_table(USERNAMES)?;
            if let Some(owner) = names.get(key.as_str())?.map(|v| v.value().to_string()) {
                if owner != uid {
                    return Ok(false);
                }
            }
            names.insert(key.as_str(), uid)?;
            w.open_table(ACCOUNTS)?.insert(uid, blob.as_slice())?;
        }
        w.commit()?;
        Ok(true)
    }

    pub fn delete_account(&self, uid: &str) -> R<()> {
        let Some(a) = self.account(uid)? else { return Ok(()) };
        let w = self.db.begin_write()?;
        {
            w.open_table(USERNAMES)?.remove(a.username.to_lowercase().as_str())?;
            w.open_table(ACCOUNTS)?.remove(uid)?;
        }
        w.commit()?;
        Ok(())
    }

    pub fn account_policy(&self) -> R<AccountPolicy> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        Ok(t.get("account_policy")?.and_then(|v| dec(v.value())).unwrap_or_default())
    }

    pub fn save_account_policy(&self, p: &AccountPolicy) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert("account_policy", enc(p).as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Channels hidden from server groups (1.25.0+).
    pub fn hidden_channels(&self) -> R<Vec<(ChannelId, Vec<GroupId>)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        Ok(t.get("hidden_channels")?.and_then(|v| dec(v.value())).unwrap_or_default())
    }

    pub fn save_hidden_channels(&self, h: &[(ChannelId, Vec<GroupId>)]) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert("hidden_channels", enc(&h.to_vec()).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn channel_group(&self, uid: &str, ch: ChannelId) -> R<Option<GroupId>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CHANNEL_GROUPS)?;
        Ok(t.get((uid, ch))?.map(|v| v.value()))
    }

    pub fn set_channel_group(&self, uid: &str, ch: ChannelId, g: Option<GroupId>) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(CHANNEL_GROUPS)?;
            match g {
                Some(g) => {
                    t.insert((uid, ch), g)?;
                }
                None => {
                    t.remove((uid, ch))?;
                }
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Everyone with a channel group in channel `ch`: (uid, group).
    pub fn channel_group_assignments(&self, ch: ChannelId) -> R<Vec<(String, GroupId)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CHANNEL_GROUPS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (k, v) = row?;
            let (u, c) = k.value();
            if c == ch {
                out.push((u.to_string(), v.value()));
            }
        }
        Ok(out)
    }

    pub fn channel_group_members(&self, g: GroupId) -> R<Vec<(String, ChannelId)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CHANNEL_GROUPS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (k, v) = row?;
            if v.value() == g {
                let (u, c) = k.value();
                out.push((u.to_string(), c));
            }
        }
        Ok(out)
    }

    // ---------- bans ----------

    pub fn bans(&self) -> R<Vec<BanEntry>> {
        self.all_u64(BANS)
    }

    pub fn add_ban(&self, mut b: BanEntry) -> R<BanEntry> {
        b.id = self.next_id("next_ban")?;
        self.put_u64(BANS, b.id, &b)?;
        Ok(b)
    }

    pub fn remove_ban(&self, id: u64) -> R<()> {
        self.del_u64(HW_BANS, id)?;
        self.del_u64(BANS, id)
    }

    /// Bans these hardware tokens as part of ban `id`.
    pub fn add_hardware_ban(&self, id: u64, tokens: &[String]) -> R<()> {
        self.put_u64(HW_BANS, id, &tokens.to_vec())
    }

    /// Hardware tokens of every ban: (ban id, tokens).
    pub fn hardware_bans(&self) -> R<Vec<(u64, Vec<String>)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(HW_BANS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (k, v) = row?;
            if let Some(tokens) = dec::<Vec<String>>(v.value()) {
                out.push((k.value(), tokens));
            }
        }
        Ok(out)
    }

    pub fn server_options(&self) -> R<Option<ServerOptions>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(META)?;
        Ok(t.get("server_options")?.and_then(|v| dec(v.value())))
    }

    pub fn save_server_options(&self, o: &ServerOptions) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(META)?.insert("server_options", enc(o).as_slice())?;
        w.commit()?;
        Ok(())
    }

    // ---------- privilege keys ----------

    pub fn add_privkey(&self, key: &str, p: &PrivKey) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(PRIVKEYS)?.insert(key, enc(p).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn take_privkey(&self, key: &str) -> R<Option<PrivKey>> {
        let w = self.db.begin_write()?;
        let p = {
            let mut t = w.open_table(PRIVKEYS)?;
            let v = t.remove(key)?.and_then(|v| dec::<PrivKey>(v.value()));
            v
        };
        w.commit()?;
        Ok(p)
    }

    pub fn privkey_for_group(&self, g: GroupId) -> R<Option<String>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(PRIVKEYS)?;
        for row in t.iter()? {
            let (k, v) = row?;
            if let Some(p) = dec::<PrivKey>(v.value()) {
                if p.group == g && p.channel.is_none() {
                    return Ok(Some(k.value().to_string()));
                }
            }
        }
        Ok(None)
    }

    // ---------- chat (encrypted at rest) ----------

    fn seal_raw(&self, aad: &[u8], pt: &[u8]) -> Vec<u8> {
        let nonce: [u8; 24] = crate::secrets::random_bytes();
        let ct = self.cipher.encrypt(XNonce::from_slice(&nonce), Payload { msg: pt, aad }).expect("encrypt");
        [nonce.as_slice(), &ct].concat()
    }

    fn unseal_raw(&self, aad: &[u8], data: &[u8]) -> Option<Vec<u8>> {
        if data.len() < 24 {
            return None;
        }
        self.cipher.decrypt(XNonce::from_slice(&data[..24]), Payload { msg: &data[24..], aad }).ok()
    }

    fn image_aad(kind: &[u8], id: u64) -> Vec<u8> {
        [b"voxa-image-".as_slice(), kind, &id.to_be_bytes()].concat()
    }

    fn pin_aad(ch: u64, id: u64) -> Vec<u8> {
        [b"voxa-pin".as_slice(), &ch.to_be_bytes(), &id.to_be_bytes()].concat()
    }

    pub fn set_pin(&self, ch: ChannelId, id: MessageId, meta: Option<&PinMeta>) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(PINS)?;
            match meta {
                Some(m) => {
                    let blob = self.seal_raw(&Self::pin_aad(ch, id), &enc(m));
                    t.insert((ch, id), blob.as_slice())?;
                }
                None => {
                    t.remove((ch, id))?;
                }
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Pins of a chat: (message id, meta).
    pub fn pins(&self, ch: ChannelId) -> R<Vec<(MessageId, PinMeta)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(PINS)?;
        let mut out = Vec::new();
        for row in t.range((ch, 0)..=(ch, u64::MAX))? {
            let (k, v) = row?;
            let (_, id) = k.value();
            if let Some(m) = self.unseal_raw(&Self::pin_aad(ch, id), v.value()).and_then(|p| dec::<PinMeta>(&p)) {
                out.push((id, m));
            }
        }
        Ok(out)
    }

    pub fn clear_pins(&self, ch: ChannelId) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(PINS)?;
            let keys: Vec<(u64, u64)> = t.range((ch, 0)..=(ch, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value()).collect();
            for k in keys {
                t.remove(k)?;
            }
        }
        w.commit()?;
        Ok(())
    }

    // ---------- offline direct messages (encrypted at rest) ----------

    fn offline_aad(uid: &str, id: u64) -> Vec<u8> {
        [b"voxa-offline".as_slice(), uid.as_bytes(), &id.to_be_bytes()].concat()
    }

    /// Number of messages waiting for `uid`.
    pub fn offline_count(&self, uid: &str) -> R<usize> {
        let r = self.db.begin_read()?;
        let t = r.open_table(OFFLINE)?;
        Ok(t.range((uid, 0)..=(uid, u64::MAX))?.count())
    }

    pub fn add_offline(&self, to_uid: &str, m: &OfflineMessage) -> R<()> {
        let id = self.next_id("next_offline")?;
        let blob = self.seal_raw(&Self::offline_aad(to_uid, id), &enc(m));
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(OFFLINE)?;
            t.insert((to_uid, id), blob.as_slice())?;
        }
        w.commit()?;
        Ok(())
    }

    /// Removes and returns the messages waiting for `uid` (oldest first).
    pub fn take_offline(&self, uid: &str) -> R<Vec<OfflineMessage>> {
        let w = self.db.begin_write()?;
        let mut out = Vec::new();
        {
            let mut t = w.open_table(OFFLINE)?;
            let rows: Vec<(u64, Vec<u8>)> = t
                .range((uid, 0)..=(uid, u64::MAX))?
                .filter_map(|r| r.ok())
                .map(|(k, v)| (k.value().1, v.value().to_vec()))
                .collect();
            for (id, blob) in rows {
                if let Some(m) = self.unseal_raw(&Self::offline_aad(uid, id), &blob).and_then(|p| dec::<OfflineMessage>(&p)) {
                    out.push(m);
                }
                t.remove((uid, id))?;
            }
        }
        w.commit()?;
        Ok(out)
    }

    /// Deletes undelivered messages older than `cutoff` (unix time).
    pub fn purge_offline_before(&self, cutoff: u64) -> R<usize> {
        let w = self.db.begin_write()?;
        let mut n = 0;
        {
            let mut t = w.open_table(OFFLINE)?;
            let rows: Vec<(String, u64, Vec<u8>)> =
                t.iter()?.filter_map(|r| r.ok()).map(|(k, v)| (k.value().0.to_string(), k.value().1, v.value().to_vec())).collect();
            for (uid, id, blob) in rows {
                let old = self.unseal_raw(&Self::offline_aad(&uid, id), &blob).and_then(|p| dec::<OfflineMessage>(&p)).map(|m| m.ts < cutoff).unwrap_or(true);
                if old {
                    t.remove((uid.as_str(), id))?;
                    n += 1;
                }
            }
        }
        w.commit()?;
        Ok(n)
    }

    // ---------- calendars (encrypted at rest) ----------

    fn calendar_aad(ch: u64) -> Vec<u8> {
        [b"voxa-calendar".as_slice(), &ch.to_be_bytes()].concat()
    }

    /// A channel's calendar (empty if it has none).
    pub fn calendar(&self, ch: u64) -> R<ChannelCalendar> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CALENDARS)?;
        Ok(t.get(ch)?.and_then(|v| self.unseal_raw(&Self::calendar_aad(ch), v.value())).and_then(|p| dec(&p)).unwrap_or_default())
    }

    /// The server calendar's meeting places: event -> channel (1.23.0; the server calendar
    /// itself is `calendar(SERVER_CALENDAR)`). Kept apart so calendars stay readable by
    /// older versions after a downgrade.
    pub fn calendar_meet(&self) -> R<Vec<(u64, u64)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CALENDARS)?;
        Ok(t.get(MEET_KEY)?.and_then(|v| self.unseal_raw(MEET_AAD, v.value())).and_then(|p| dec(&p)).unwrap_or_default())
    }

    fn invitation_aad(uid: &str) -> Vec<u8> {
        [b"voxa-event-invitations".as_slice(), uid.as_bytes()].concat()
    }

    fn read_inbox(&self, uid: &str, data: &[u8]) -> R<Vec<EventInvitation>> {
        self.unseal_raw(&Self::invitation_aad(uid), data).and_then(|p| dec(&p))
            .ok_or_else(|| anyhow::anyhow!("Could not read event invitations"))
    }

    pub fn invitations(&self, uid: &str) -> R<Vec<EventInvitation>> {
        let r = self.db.begin_read()?;
        let table = r.open_table(INVITATIONS)?;
        match table.get(uid)? {
            Some(v) => self.read_inbox(uid, v.value()),
            None => Ok(Vec::new()),
        }
    }

    /// Save the event, its meeting place and private invitations together. A
    /// failed write must never leave invitations for a different future event.
    pub fn save_calendar_changes(
        &self,
        calendar: Option<(ChannelId, &ChannelCalendar)>,
        meet: Option<&[(EventId, ChannelId)]>,
        inboxes: &[(String, Vec<EventInvitation>)],
    ) -> R<()> {
        let w = self.db.begin_write()?;
        if let Some((ch, cal)) = calendar {
            let blob = self.seal_raw(&Self::calendar_aad(ch), &enc(cal));
            w.open_table(CALENDARS)?.insert(ch, blob.as_slice())?;
        }
        if let Some(meet) = meet {
            let blob = self.seal_raw(MEET_AAD, &enc(meet));
            w.open_table(CALENDARS)?.insert(MEET_KEY, blob.as_slice())?;
        }
        for (uid, list) in inboxes {
            if list.is_empty() {
                w.open_table(INVITATIONS)?.remove(uid.as_str())?;
            } else {
                let blob = self.seal_raw(&Self::invitation_aad(uid), &enc(list));
                w.open_table(INVITATIONS)?.insert(uid.as_str(), blob.as_slice())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    /// Drops event and poll invitations sent before `cutoff` (unix time).
    pub fn purge_invitations_before(&self, cutoff: u64) -> R<()> {
        self.purge_inboxes(INVITATIONS, Self::invitation_aad, |i: &EventInvitation| i.sent_at >= cutoff)?;
        self.purge_inboxes(POLL_INVITATIONS, Self::poll_invitation_aad, |i: &PollInvitation| i.sent_at >= cutoff)
    }

    fn purge_inboxes<T: Serialize + DeserializeOwned>(&self, table: TableDefinition<&str, &[u8]>, aad: fn(&str) -> Vec<u8>, keep: impl Fn(&T) -> bool) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(table)?;
            let uids: Vec<String> = t.iter()?.map(|row| row.map(|(key, _)| key.value().to_owned())).collect::<Result<_, _>>()?;
            for uid in &uids {
                let aad = aad(uid);
                // An inbox nobody can read is no use to anyone, and must not stop the clean-up.
                let mut list: Vec<T> = t.get(uid.as_str())?.and_then(|v| self.unseal_raw(&aad, v.value())).and_then(|p| dec(&p)).unwrap_or_default();
                let len = list.len();
                list.retain(&keep);
                if list.is_empty() {
                    t.remove(uid.as_str())?;
                } else if list.len() != len {
                    t.insert(uid.as_str(), self.seal_raw(&aad, &enc(&list)).as_slice())?;
                }
            }
        }
        w.commit()?;
        Ok(())
    }

    // ---------- polls (encrypted at rest) ----------

    fn poll_aad(ch: u64, id: u64) -> Vec<u8> {
        [b"voxa-poll".as_slice(), &ch.to_be_bytes(), &id.to_be_bytes()].concat()
    }

    fn poll_invitation_aad(uid: &str) -> Vec<u8> {
        [b"voxa-poll-invitations".as_slice(), uid.as_bytes()].concat()
    }

    pub fn new_message_id(&self) -> R<MessageId> {
        self.next_id("next_message")
    }

    pub fn poll(&self, ch: ChannelId, id: MessageId) -> R<Option<PollRec>> {
        Ok(self.polls(ch, &[id])?.pop().map(|(_, p)| p))
    }

    /// The polls among these messages of a chat.
    pub fn polls(&self, ch: ChannelId, ids: &[MessageId]) -> R<Vec<(MessageId, PollRec)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(POLLS)?;
        let mut out = Vec::new();
        for &id in ids {
            if let Some(p) = t.get((ch, id))?.and_then(|v| self.unseal_raw(&Self::poll_aad(ch, id), v.value())).and_then(|p| dec(&p)) {
                out.push((id, p));
            }
        }
        Ok(out)
    }

    /// Saves a poll: with the message that announces it when it is new, and with the
    /// inboxes of the people invited to it. An invitation can never outlive a failed save.
    pub fn save_poll(&self, ch: ChannelId, id: MessageId, poll: &PollRec, new: Option<&StoredMessage>, inboxes: &[(String, Vec<PollInvitation>)]) -> R<()> {
        let blob = self.seal_raw(&Self::poll_aad(ch, id), &enc(poll));
        let w = self.db.begin_write()?;
        {
            let mut polls = w.open_table(POLLS)?;
            match new {
                Some(m) => {
                    w.open_table(CHAT)?.insert((ch, id), self.seal(ch, id, m).as_slice())?;
                }
                // Deleted meanwhile (chat retention): a late vote must not bring it back.
                None => anyhow::ensure!(polls.get((ch, id))?.is_some(), "the poll was deleted"),
            }
            polls.insert((ch, id), blob.as_slice())?;
        }
        self.write_poll_inboxes(&w, inboxes)?;
        w.commit()?;
        Ok(())
    }

    pub fn poll_invitations(&self, uid: &str) -> R<Vec<PollInvitation>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(POLL_INVITATIONS)?;
        let Some(v) = t.get(uid)? else { return Ok(Vec::new()) };
        self.unseal_raw(&Self::poll_invitation_aad(uid), v.value()).and_then(|p| dec(&p)).ok_or_else(|| anyhow::anyhow!("Could not read poll invitations"))
    }

    pub fn save_poll_invitations(&self, uid: &str, list: Vec<PollInvitation>) -> R<()> {
        let w = self.db.begin_write()?;
        self.write_poll_inboxes(&w, &[(uid.to_string(), list)])?;
        w.commit()?;
        Ok(())
    }

    fn write_poll_inboxes(&self, w: &redb::WriteTransaction, inboxes: &[(String, Vec<PollInvitation>)]) -> R<()> {
        let mut t = w.open_table(POLL_INVITATIONS)?;
        for (uid, list) in inboxes {
            if list.is_empty() {
                t.remove(uid.as_str())?;
            } else {
                t.insert(uid.as_str(), self.seal_raw(&Self::poll_invitation_aad(uid), &enc(list)).as_slice())?;
            }
        }
        Ok(())
    }

    // ---------- group chats (members encrypted at rest; messages only queued) ----------

    fn group_aad(id: u64) -> Vec<u8> {
        [b"voxa-group-chat".as_slice(), &id.to_be_bytes()].concat()
    }

    fn group_queue_aad(uid: &str, id: u64) -> Vec<u8> {
        [b"voxa-group-queue".as_slice(), uid.as_bytes(), &id.to_be_bytes()].concat()
    }

    pub fn new_group_chat_id(&self) -> R<u64> {
        self.next_id("next_group_chat")
    }

    pub fn group_chat(&self, id: u64) -> R<Option<GroupChatRec>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(GROUP_CHATS)?;
        Ok(t.get(id)?.and_then(|v| self.unseal_raw(&Self::group_aad(id), v.value())).and_then(|p| dec(&p)))
    }

    pub fn save_group_chat(&self, id: u64, rec: &GroupChatRec) -> R<()> {
        let blob = self.seal_raw(&Self::group_aad(id), &enc(rec));
        let w = self.db.begin_write()?;
        w.open_table(GROUP_CHATS)?.insert(id, blob.as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn delete_group_chat(&self, id: u64) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(GROUP_CHATS)?.remove(id)?;
        w.commit()?;
        Ok(())
    }

    /// The group chats `uid` is in.
    pub fn group_chats_of(&self, uid: &str) -> R<Vec<(u64, GroupChatRec)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(GROUP_CHATS)?;
        let mut out = Vec::new();
        for row in t.iter()? {
            let (k, v) = row?;
            let id = k.value();
            if let Some(rec) = self.unseal_raw(&Self::group_aad(id), v.value()).and_then(|p| dec::<GroupChatRec>(&p)) {
                if rec.members.iter().any(|m| m == uid) {
                    out.push((id, rec));
                }
            }
        }
        Ok(out)
    }

    pub fn group_queue_count(&self, uid: &str) -> R<usize> {
        let r = self.db.begin_read()?;
        let t = r.open_table(GROUP_QUEUE)?;
        Ok(t.range((uid, 0)..=(uid, u64::MAX))?.count())
    }

    pub fn queue_group_message(&self, to_uid: &str, m: &QueuedGroupMessage) -> R<()> {
        let id = self.next_id("next_group_queue")?;
        let blob = self.seal_raw(&Self::group_queue_aad(to_uid, id), &enc(m));
        let w = self.db.begin_write()?;
        w.open_table(GROUP_QUEUE)?.insert((to_uid, id), blob.as_slice())?;
        w.commit()?;
        Ok(())
    }

    /// Removes and returns the group messages waiting for `uid` (oldest first).
    pub fn take_group_queue(&self, uid: &str) -> R<Vec<QueuedGroupMessage>> {
        let w = self.db.begin_write()?;
        let mut out = Vec::new();
        {
            let mut t = w.open_table(GROUP_QUEUE)?;
            let rows: Vec<(u64, Vec<u8>)> = t.range((uid, 0)..=(uid, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, v)| (k.value().1, v.value().to_vec())).collect();
            for (id, blob) in rows {
                if let Some(m) = self.unseal_raw(&Self::group_queue_aad(uid, id), &blob).and_then(|p| dec::<QueuedGroupMessage>(&p)) {
                    out.push(m);
                }
                t.remove((uid, id))?;
            }
        }
        w.commit()?;
        Ok(out)
    }

    /// Deletes waiting group messages older than `cutoff`, or of chats that no longer exist.
    pub fn purge_group_queue_before(&self, cutoff: u64) -> R<usize> {
        let w = self.db.begin_write()?;
        let mut n = 0;
        {
            let chats = w.open_table(GROUP_CHATS)?;
            let mut t = w.open_table(GROUP_QUEUE)?;
            let rows: Vec<(String, u64, Vec<u8>)> = t.iter()?.filter_map(|r| r.ok()).map(|(k, v)| (k.value().0.to_string(), k.value().1, v.value().to_vec())).collect();
            for (uid, id, blob) in rows {
                let keep = self
                    .unseal_raw(&Self::group_queue_aad(&uid, id), &blob)
                    .and_then(|p| dec::<QueuedGroupMessage>(&p))
                    .map(|m| m.ts >= cutoff && chats.get(m.group).ok().flatten().is_some())
                    .unwrap_or(false);
                if !keep {
                    t.remove((uid.as_str(), id))?;
                    n += 1;
                }
            }
        }
        w.commit()?;
        Ok(n)
    }

    pub fn new_image_id(&self) -> R<u64> {
        self.next_id("next_image")
    }

    pub fn put_image(&self, id: u64, meta: &ImageMeta, data: &[u8]) -> R<()> {
        let m = self.seal_raw(&Self::image_aad(b"meta", id), &enc(meta));
        let d = self.seal_raw(&Self::image_aad(b"data", id), data);
        let w = self.db.begin_write()?;
        w.open_table(IMAGE_META)?.insert(id, m.as_slice())?;
        w.open_table(IMAGE_DATA)?.insert(id, d.as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn image_meta(&self, id: u64) -> R<Option<ImageMeta>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(IMAGE_META)?;
        Ok(t.get(id)?.and_then(|v| self.unseal_raw(&Self::image_aad(b"meta", id), v.value())).and_then(|p| dec(&p)))
    }

    /// Commit the encrypted attachment, quota and any offline delivery together. The inner
    /// error tells the sender that there is no room for it.
    pub fn put_clip(&self, id: u64, meta: &ImageMeta, data: &[u8], offline: Option<(&str, &OfflineMessage)>) -> R<Result<(), &'static str>> {
        let queue = if let Some((uid, msg)) = offline {
            let next = self.next_id("next_offline")?;
            Some((uid, next, self.seal_raw(&Self::offline_aad(uid, next), &enc(msg))))
        } else {
            None
        };
        let info = self.seal_raw(&Self::image_aad(b"meta", id), &enc(meta));
        let sealed = self.seal_raw(&Self::image_aad(b"data", id), data);
        let w = self.db.begin_write()?;
        {
            let mut totals = w.open_table(META)?;
            let mut clips = w.open_table(CLIPS)?;
            let mut metas = w.open_table(IMAGE_META)?;
            let charged = (sealed.len() as u64).max(65536);
            let used = totals.get("video_bytes")?.and_then(|v| dec::<u64>(v.value())).unwrap_or(0);
            if used.saturating_add(charged) > CLIP_ROOM {
                return Ok(Err("The server's storage for video messages and waiting pictures is full. Please try again later."));
            }
            let mut mine = charged;
            for row in clips.iter()? {
                let (k, v) = row?;
                let m = metas.get(k.value())?.and_then(|m| self.unseal_raw(&Self::image_aad(b"meta", k.value()), m.value())).and_then(|p| dec::<ImageMeta>(&p));
                if m.is_some_and(|m| m.uids.first() == meta.uids.first()) {
                    mine = mine.saturating_add(v.value().1);
                }
            }
            if mine > CLIP_ROOM_EACH {
                return Ok(Err("Your share of the server's storage for video messages and waiting pictures is full. Please try again later."));
            }
            totals.insert("video_bytes", enc(&(used + charged)).as_slice())?;
            clips.insert(id, (meta.ts, charged))?;
            metas.insert(id, info.as_slice())?;
            w.open_table(IMAGE_DATA)?.insert(id, sealed.as_slice())?;
            if let Some((uid, n, blob)) = queue {
                w.open_table(OFFLINE)?.insert((uid, n), blob.as_slice())?;
            }
        }
        w.commit()?;
        Ok(Ok(()))
    }

    pub fn expire_clips(&self, cutoff: u64) -> R<()> {
        let ids = {
            let r = self.db.begin_read()?;
            let t = r.open_table(CLIPS)?;
            t.iter()?.filter_map(|row| row.ok()).filter(|(_, v)| v.value().0 < cutoff).map(|(k, _)| k.value()).collect::<Vec<_>>()
        };
        self.remove_attachments(&ids)
    }

    /// Pictures that waited for `uid` and just reached them stay like any other private
    /// picture: they no longer expire with, or count towards, what is still waiting.
    /// `notes` are the messages they were given.
    pub fn keep_delivered_pictures(&self, uid: &str, notes: &[OfflineMessage]) -> R<()> {
        let mut ids = Vec::new();
        for n in notes {
            let Some(r) = ImageRef::parse(&n.text) else { continue };
            // A typed text can name any id: only a picture really sent with this message.
            let sent = |m: ImageMeta| m.ch.is_none() && m.ts == n.ts && m.name != CLIP_NAME && m.uids == [n.from_uid.as_str(), uid];
            if self.image_meta(r.id)?.is_some_and(sent) {
                ids.push(r.id);
            }
        }
        if ids.is_empty() {
            return Ok(());
        }
        let w = self.db.begin_write()?;
        Self::uncharge(&w, &ids)?;
        w.commit()?;
        Ok(())
    }

    /// Takes attachments off the books of what may wait or expires (they may be gone).
    fn uncharge(w: &redb::WriteTransaction, ids: &[u64]) -> R<()> {
        let mut clips = w.open_table(CLIPS)?;
        let mut freed = 0;
        for &id in ids {
            if let Some(v) = clips.remove(id)? {
                freed += v.value().1;
            }
        }
        if freed > 0 {
            let mut t = w.open_table(META)?;
            let used = t.get("video_bytes")?.and_then(|v| dec::<u64>(v.value())).unwrap_or(0);
            t.insert("video_bytes", enc(&used.saturating_sub(freed)).as_slice())?;
        }
        Ok(())
    }

    fn remove_attachments(&self, ids: &[u64]) -> R<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let w = self.db.begin_write()?;
        {
            let mut m = w.open_table(IMAGE_META)?;
            let mut d = w.open_table(IMAGE_DATA)?;
            for &id in ids {
                m.remove(id)?;
                d.remove(id)?;
            }
        }
        Self::uncharge(&w, ids)?;
        w.commit()?;
        Ok(())
    }

    pub fn image_data(&self, id: u64) -> R<Option<Vec<u8>>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(IMAGE_DATA)?;
        Ok(t.get(id)?.and_then(|v| self.unseal_raw(&Self::image_aad(b"data", id), v.value())))
    }

    /// Deletes every image whose metadata matches `doomed`. Returns the count.
    pub fn delete_images_where(&self, doomed: impl Fn(&ImageMeta) -> bool) -> R<usize> {
        let ids: Vec<u64> = {
            let r = self.db.begin_read()?;
            let t = r.open_table(IMAGE_META)?;
            let mut v = Vec::new();
            for row in t.iter()? {
                let (k, val) = row?;
                let id = k.value();
                match self.unseal_raw(&Self::image_aad(b"meta", id), val.value()).and_then(|p| dec::<ImageMeta>(&p)) {
                    Some(m) if doomed(&m) => v.push(id),
                    // Unreadable metadata: nobody could ever be allowed to see it.
                    None => v.push(id),
                    _ => {}
                }
            }
            v
        };
        self.remove_attachments(&ids)?;
        Ok(ids.len())
    }

    fn seal(&self, ch: u64, id: u64, m: &StoredMessage) -> Vec<u8> {
        let nonce: [u8; 24] = crate::secrets::random_bytes();
        let mut aad = [0u8; 16];
        aad[..8].copy_from_slice(&ch.to_be_bytes());
        aad[8..].copy_from_slice(&id.to_be_bytes());
        let ct = self
            .cipher
            .encrypt(XNonce::from_slice(&nonce), Payload { msg: &enc(m), aad: &aad })
            .expect("encrypt");
        [nonce.as_slice(), &ct].concat()
    }

    fn unseal(&self, ch: u64, id: u64, data: &[u8]) -> Option<StoredMessage> {
        if data.len() < 24 {
            return None;
        }
        let mut aad = [0u8; 16];
        aad[..8].copy_from_slice(&ch.to_be_bytes());
        aad[8..].copy_from_slice(&id.to_be_bytes());
        let pt = self
            .cipher
            .decrypt(XNonce::from_slice(&data[..24]), Payload { msg: &data[24..], aad: &aad })
            .ok()?;
        dec(&pt)
    }

    pub fn append_chat(&self, ch: ChannelId, m: &StoredMessage) -> R<MessageId> {
        let id = self.new_message_id()?;
        let blob = self.seal(ch, id, m);
        let w = self.db.begin_write()?;
        w.open_table(CHAT)?.insert((ch, id), blob.as_slice())?;
        w.commit()?;
        Ok(id)
    }

    /// Returns up to `limit` messages older than `before`, oldest first.
    pub fn history(&self, ch: ChannelId, before: Option<MessageId>, limit: usize) -> R<Vec<(MessageId, StoredMessage)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CHAT)?;
        let end = before.unwrap_or(u64::MAX);
        let mut out = Vec::new();
        for row in t.range((ch, 0)..(ch, end))?.rev() {
            let (k, v) = row?;
            let (_, id) = k.value();
            if let Some(m) = self.unseal(ch, id, v.value()) {
                out.push((id, m));
            }
            if out.len() >= limit {
                break;
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Replaces the text of a stored message and remembers when it was edited.
    pub fn edit_chat(&self, ch: ChannelId, id: MessageId, m: &StoredMessage, at: u64) -> R<()> {
        let blob = self.seal(ch, id, m);
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(CHAT)?;
            if t.get((ch, id))?.is_none() {
                anyhow::bail!("message not found");
            }
            t.insert((ch, id), blob.as_slice())?;
            w.open_table(EDITS)?.insert((ch, id), at)?;
        }
        w.commit()?;
        Ok(())
    }

    /// When each of `ids` (of one chat) was edited, for those that were.
    pub fn edits(&self, ch: ChannelId, ids: &[MessageId]) -> R<Vec<(MessageId, u64)>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(EDITS)?;
        let mut out = Vec::new();
        for id in ids {
            if let Some(at) = t.get((ch, *id))? {
                out.push((*id, at.value()));
            }
        }
        Ok(out)
    }

    pub fn avatar(&self, uid: &str) -> R<Option<AvatarRecord>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(AVATARS)?;
        Ok(t.get(uid)?.and_then(|v| dec(v.value())))
    }

    /// Saves (or, when it has neither a colour nor a picture nor a removed picture to keep
    /// out, removes) an avatar.
    pub fn save_avatar(&self, uid: &str, a: &AvatarRecord) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(AVATARS)?;
            if a.color.is_none() && a.image.is_empty() && a.removed == 0 {
                t.remove(uid)?;
            } else {
                t.insert(uid, enc(a).as_slice())?;
            }
        }
        w.commit()?;
        Ok(())
    }

    pub fn web_prefs(&self, uid: &str) -> R<Option<WebPrefs>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(WEB_PREFS)?;
        Ok(t.get(uid)?.and_then(|v| dec(v.value())))
    }

    pub fn save_web_prefs(&self, uid: &str, p: &WebPrefs) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(WEB_PREFS)?.insert(uid, enc(p).as_slice())?;
        w.commit()?;
        Ok(())
    }

    pub fn get_chat(&self, ch: ChannelId, id: MessageId) -> R<Option<StoredMessage>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CHAT)?;
        Ok(t.get((ch, id))?.and_then(|v| self.unseal(ch, id, v.value())))
    }

    /// Deletes every stored message of a channel (or the server chat). Returns the count.
    pub fn clear_chat(&self, ch: ChannelId) -> R<usize> {
        let w = self.db.begin_write()?;
        let n = {
            let mut t = w.open_table(CHAT)?;
            let keys: Vec<(u64, u64)> = t.range((ch, 0)..=(ch, u64::MAX))?.filter_map(|r| r.ok()).map(|(k, _)| k.value()).collect();
            for k in &keys {
                t.remove(*k)?;
            }
            let mut e = w.open_table(EDITS)?;
            for k in &keys {
                e.remove(*k)?;
            }
            w.open_table(POLLS)?.retain_in((ch, 0)..=(ch, u64::MAX), |_, _| false)?;
            keys.len()
        };
        w.commit()?;
        Ok(n)
    }

    pub fn client_perms(&self, uid: &str) -> R<u64> {
        let r = self.db.begin_read()?;
        let t = r.open_table(CLIENT_PERMS)?;
        Ok(t.get(uid)?.map(|v| v.value()).unwrap_or(0))
    }

    pub fn set_client_perms(&self, uid: &str, perms: u64) -> R<()> {
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(CLIENT_PERMS)?;
            if perms == 0 {
                t.remove(uid)?;
            } else {
                t.insert(uid, perms)?;
            }
        }
        w.commit()?;
        Ok(())
    }

    pub fn delete_chat(&self, ch: ChannelId, id: MessageId) -> R<()> {
        let w = self.db.begin_write()?;
        w.open_table(CHAT)?.remove((ch, id))?;
        w.open_table(EDITS)?.remove((ch, id))?;
        w.open_table(POLLS)?.remove((ch, id))?;
        w.commit()?;
        Ok(())
    }

    /// Deletes all messages older than `cutoff` (unix seconds). Returns the count.
    pub fn purge_chat_before(&self, cutoff: u64) -> R<usize> {
        let doomed: Vec<(u64, u64)> = {
            let r = self.db.begin_read()?;
            let t = r.open_table(CHAT)?;
            let mut v = Vec::new();
            for row in t.iter()? {
                let (k, val) = row?;
                let (ch, id) = k.value();
                if let Some(m) = self.unseal(ch, id, val.value()) {
                    if m.ts < cutoff {
                        v.push((ch, id));
                    }
                }
            }
            v
        };
        if doomed.is_empty() {
            return Ok(0);
        }
        let w = self.db.begin_write()?;
        {
            let mut t = w.open_table(CHAT)?;
            let mut e = w.open_table(EDITS)?;
            let mut p = w.open_table(POLLS)?;
            for k in &doomed {
                t.remove(*k)?;
                e.remove(*k)?;
                p.remove(*k)?;
            }
        }
        w.commit()?;
        Ok(doomed.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Accounts saved by the 1.25.0 test build (no `must_change`) still load.
    #[test]
    fn old_account_records_load() {
        let old = (
            "alice".to_string(),
            "hash".to_string(),
            Some(vec![1u8; 20]),
            None::<Vec<u8>>,
            7u64,
            vec!["code".to_string()],
            Some("a@b.c".to_string()),
            None::<(String, u64, u32)>,
            (0u32, 0u64),
            vec![("t".to_string(), 9u64)],
            2u32,
            0u64,
            5u64,
        );
        let b = enc(&old);
        assert!(dec::<AccountRec>(&b).is_none());
        let a: AccountRec = dec::<AccountRecV0>(&b).map(AccountRec::from).unwrap();
        assert_eq!((a.username.as_str(), a.totp_last_step, a.failures, a.created), ("alice", 7, 2, 5));
        assert!(a.legacy_email.is_none() && !a.must_change);
        let new = AccountRec { must_change: true, ..a };
        assert!(dec::<AccountRec>(&enc(&new)).unwrap().must_change);
    }

    fn with_store(test: impl FnOnce(&Path)) {
        let dir = std::env::temp_dir().join(format!("voxa-store-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        test(&dir.join("test.redb"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrading_gives_polls_to_members_and_channel_admins_but_not_guests() {
        with_store(|path| {
            let group = |id, kind, perms| GroupInfo { id, kind, name: id.to_string(), perms, talk_power: 0, join_power: 0, sort: 0, builtin: id < 10, show_name: false };
            let polls = perm::POLL_VOTE | perm::POLL_CREATE;
            {
                let s = Store::open(path, &[1; 32]).unwrap();
                s.save_settings(&StoredSettings {
                    name: "s".into(),
                    welcome_message: String::new(),
                    host_message: String::new(),
                    max_clients: 10,
                    password_hash: None,
                    default_server_group: 2,
                    default_channel_group: 6,
                    channel_admin_group: 4,
                    chat_retention_days: 0,
                    created: 0,
                })
                .unwrap();
                for g in [
                    group(1, GroupKind::Server, (1 << 44) - 1),
                    group(2, GroupKind::Server, perm::CALENDAR_VIEW | perm::CALENDAR_RSVP),
                    group(3, GroupKind::Server, perm::CALENDAR_VIEW),
                    group(4, GroupKind::Channel, perm::CHAT_PIN),
                    group(5, GroupKind::Channel, perm::CHAT_DELETE),
                    group(20, GroupKind::Server, perm::CALENDAR_RSVP),
                ] {
                    s.save_group(&g).unwrap();
                }
                let w = s.db.begin_write().unwrap();
                w.open_table(META).unwrap().insert("schema", 7u64.to_le_bytes().as_slice()).unwrap();
                w.commit().unwrap();
            }
            let s = Store::open(path, &[1; 32]).unwrap();
            let groups = s.load_groups().unwrap();
            let given: Vec<GroupId> = groups.iter().filter(|g| g.perms & polls == polls).map(|g| g.id).collect();
            assert_eq!(given, [1, 2, 4, 20]);
            assert_eq!(groups[0].perms, perm::ALL);
            // An administrator who takes it away again keeps it that way.
            s.save_group(&group(2, GroupKind::Server, perm::CALENDAR_RSVP)).unwrap();
            drop(s);
            let s = Store::open(path, &[1; 32]).unwrap();
            assert!(s.load_groups().unwrap().iter().any(|g| g.id == 2 && g.perms & polls == 0));
        });
    }

    #[test]
    fn polls_go_with_their_message_and_never_come_back() {
        with_store(|path| {
            let s = Store::open(path, &[1; 32]).unwrap();
            let poll = PollRec {
                question: "Where?".into(),
                options: vec!["Here".into(), "There".into()],
                multiple: false,
                anonymous: false,
                created_uid: "a".into(),
                created_by: "A".into(),
                created: 1,
                ends: None,
                closed: false,
                votes: Vec::new(),
            };
            let start = |ch, ts| {
                let id = s.new_message_id().unwrap();
                let m = StoredMessage { from_uid: "a".into(), from_name: "A".into(), ts, text: "Where?".into() };
                s.save_poll(ch, id, &poll, Some(&m), &[]).unwrap();
                assert!(s.poll(ch, id).unwrap().is_some() && s.get_chat(ch, id).unwrap().is_some());
                id
            };
            let gone = |ch, id| {
                assert!(s.poll(ch, id).unwrap().is_none());
                // A vote that was already on its way.
                assert!(s.save_poll(ch, id, &poll, None, &[]).is_err());
                assert!(s.poll(ch, id).unwrap().is_none());
            };
            let (old, new) = (start(1, 10), start(1, 100));
            let elsewhere = start(2, 10);
            s.purge_chat_before(50).unwrap();
            gone(1, old);
            gone(2, elsewhere);
            assert!(s.poll(1, new).unwrap().is_some());
            // The same number in another channel is another message.
            assert!(s.poll(2, new).unwrap().is_none());
            s.delete_chat(1, new).unwrap();
            gone(1, new);
            let (a, b, c) = (start(1, 1), start(1, 1), start(2, 1));
            s.clear_chat(1).unwrap();
            gone(1, a);
            gone(1, b);
            assert!(s.poll(2, c).unwrap().is_some());
            s.delete_channel(2).unwrap();
            gone(2, c);
        });
    }

    #[test]
    fn nobody_uses_up_the_room_for_what_waits() {
        with_store(|path| {
            let s = Store::open(path, &[1; 32]).unwrap();
            let left = |id, from: &str| {
                let meta = ImageMeta { ch: None, msg: 0, uids: vec![from.into(), "b".into()], ts: 10, name: "cat.gif".into() };
                s.put_clip(id, &meta, b"gif", None).unwrap()
            };
            let resize = |id, bytes| {
                let w = s.db.begin_write().unwrap();
                w.open_table(CLIPS).unwrap().insert(id, (10, bytes)).unwrap();
                w.commit().unwrap();
            };
            left(1, "a").unwrap();
            resize(1, CLIP_ROOM_EACH - 65536);
            left(2, "a").unwrap();
            assert!(left(3, "a").is_err());
            assert!(s.image_meta(3).unwrap().is_none());
            left(4, "c").unwrap();
            s.expire_clips(11).unwrap();
            left(5, "a").unwrap();
        });
    }

    #[test]
    fn one_unreadable_inbox_does_not_stop_the_clean_up() {
        with_store(|path| {
            let s = Store::open(path, &[1; 32]).unwrap();
            let event = |sent_at| EventInvitation { channel: 1, id: sent_at, from_uid: "a".into(), from_name: "A".into(), sent_at };
            let poll = |sent_at| PollInvitation { channel: 1, id: sent_at, from_uid: "a".into(), from_name: "A".into(), sent_at };
            s.save_calendar_changes(None, None, &[("b".into(), vec![event(10), event(90)]), ("c".into(), vec![event(10)])]).unwrap();
            for (uid, list) in [("b", vec![poll(10), poll(90)]), ("c", vec![poll(10)])] {
                s.save_poll_invitations(uid, list).unwrap();
            }
            let w = s.db.begin_write().unwrap();
            w.open_table(INVITATIONS).unwrap().insert("aa", b"garbage".as_slice()).unwrap();
            w.open_table(POLL_INVITATIONS).unwrap().insert("aa", b"garbage".as_slice()).unwrap();
            w.commit().unwrap();
            assert!(s.invitations("aa").is_err() && s.poll_invitations("aa").is_err());
            s.purge_invitations_before(50).unwrap();
            assert!(s.invitations("aa").unwrap().is_empty() && s.poll_invitations("aa").unwrap().is_empty());
            assert_eq!(s.invitations("b").unwrap(), [event(90)]);
            assert_eq!(s.poll_invitations("b").unwrap(), [poll(90)]);
            assert!(s.invitations("c").unwrap().is_empty() && s.poll_invitations("c").unwrap().is_empty());
        });
    }
}
