use serde::{Deserialize, Serialize};

pub type ClientId = u16;
pub type ChannelId = u64;
pub type GroupId = u64;
pub type MessageId = u64;

/// Channel id used for the server-wide chat in history storage.
pub const SERVER_CHAT_CHANNEL: ChannelId = 0;

/// The "channel" of people who are on the server but not in any channel (servers 1.17.0+).
/// No real channel has this id. `SwitchChannel` to it leaves your channel.
pub const NO_CHANNEL: ChannelId = 0;

/// How someone shows up to others (servers 1.17.0+). Away is also the `away` field.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Presence {
    #[default]
    Online,
    Away,
    /// Do not disturb: no sounds or pop-ups for them.
    Busy,
    /// Shown as offline while not in a channel (administrators still see them).
    Invisible,
}

/// Options for joining, put in `Hello::default_channel` before the channel path:
/// `"\u{1}nochannel,invisible\u{1}Lobby"`. Older servers treat it as an unknown path
/// and use the default channel.
pub mod join {
    pub const MARK: char = '\u{1}';

    /// (stay out of channels, invisible, the channel path after the options).
    pub fn parse(s: &str) -> (bool, bool, &str) {
        let Some(rest) = s.strip_prefix(MARK) else { return (false, false, s) };
        let Some((flags, path)) = rest.split_once(MARK) else { return (false, false, s) };
        let has = |f: &str| flags.split(',').any(|x| x.trim() == f);
        (has("nochannel"), has("invisible"), path)
    }

    pub fn build(no_channel: bool, invisible: bool, path: &str) -> String {
        let mut flags = Vec::new();
        if no_channel {
            flags.push("nochannel");
        }
        if invisible {
            flags.push("invisible");
        }
        if flags.is_empty() {
            path.to_string()
        } else {
            format!("{MARK}{}{MARK}{path}", flags.join(","))
        }
    }
}

#[cfg(test)]
mod perm_tests {
    use super::*;

    #[test]
    fn every_permission_is_named_exactly_once() {
        let mut seen = 0;
        for (bit, name) in perm::NAMES {
            assert!(bit.is_power_of_two() && seen & bit == 0, "{name}");
            seen |= bit;
        }
        assert_eq!(seen, perm::ALL);
    }

    #[test]
    fn a_poll_is_open_until_it_ends_or_is_closed() {
        let mut p = PollInfo {
            channel: 1,
            id: 2,
            question: "?".into(),
            options: vec![("a".into(), 0), ("b".into(), 0)],
            multiple: false,
            anonymous: false,
            created_uid: "u".into(),
            created_by: "n".into(),
            created: 10,
            ends: None,
            closed: false,
            voters: 0,
            mine: Vec::new(),
        };
        assert!(p.open_at(u64::MAX));
        p.ends = Some(20);
        assert!(p.open_at(19) && !p.open_at(20));
        p.closed = true;
        assert!(!p.open_at(19));
    }
}

#[cfg(test)]
mod join_tests {
    #[test]
    fn join_options_round_trip() {
        use super::join::*;
        assert_eq!(parse(&build(true, true, "Lobby/Games")), (true, true, "Lobby/Games"));
        assert_eq!(parse(&build(true, false, "")), (true, false, ""));
        assert_eq!(parse("Lobby"), (false, false, "Lobby"));
        assert_eq!(build(false, false, "Lobby"), "Lobby");
        assert_eq!(parse("\u{1}broken"), (false, false, "\u{1}broken"));
    }
}

/// Permission bits. Effective permissions are the union of all server groups and the
/// channel group of the client in its current channel.
pub mod perm {
    pub const SERVER_EDIT: u64 = 1 << 0;
    pub const CHANNEL_CREATE_PERMANENT: u64 = 1 << 1;
    pub const CHANNEL_CREATE_SEMI_PERMANENT: u64 = 1 << 2;
    pub const CHANNEL_CREATE_TEMPORARY: u64 = 1 << 3;
    pub const CHANNEL_EDIT: u64 = 1 << 4;
    pub const CHANNEL_DELETE: u64 = 1 << 5;
    pub const CHANNEL_JOIN_IGNORE_PASSWORD: u64 = 1 << 6;
    pub const CHANNEL_JOIN_IGNORE_MAXCLIENTS: u64 = 1 << 7;
    pub const CLIENT_MOVE: u64 = 1 << 8;
    pub const CLIENT_KICK_CHANNEL: u64 = 1 << 9;
    pub const CLIENT_KICK_SERVER: u64 = 1 << 10;
    pub const CLIENT_BAN: u64 = 1 << 11;
    pub const BAN_LIST: u64 = 1 << 12;
    pub const CLIENT_POKE: u64 = 1 << 13;
    pub const PRIVATE_MESSAGE: u64 = 1 << 14;
    pub const SERVER_CHAT: u64 = 1 << 15;
    pub const CHANNEL_CHAT: u64 = 1 << 16;
    pub const CHAT_DELETE: u64 = 1 << 17;
    pub const GROUP_MANAGE: u64 = 1 << 18;
    pub const GROUP_ASSIGN_SERVER: u64 = 1 << 19;
    pub const GROUP_ASSIGN_CHANNEL: u64 = 1 << 20;
    pub const TALK_POWER_GRANT: u64 = 1 << 21;
    pub const PRIVILEGE_KEY_CREATE: u64 = 1 << 22;
    pub const FILE_BROWSE: u64 = 1 << 23;
    pub const FILE_UPLOAD: u64 = 1 << 24;
    pub const FILE_DOWNLOAD: u64 = 1 << 25;
    pub const FILE_DELETE: u64 = 1 << 26;
    pub const SCREEN_SHARE: u64 = 1 << 27;
    pub const CHANNEL_COMMANDER: u64 = 1 << 28;
    pub const CHAT_HISTORY: u64 = 1 << 29;
    pub const CLIENT_DESCRIPTION_EDIT: u64 = 1 << 30;
    pub const IGNORE_SERVER_MAXCLIENTS: u64 = 1 << 31;
    /// Allowed to join / switch to channels at all.
    pub const CHANNEL_JOIN: u64 = 1 << 32;
    /// Join channels even when the group's join power is below the channel's needed join power.
    pub const CHANNEL_JOIN_IGNORE_POWER: u64 = 1 << 33;
    /// Wipe an entire channel / server chat, live and from the stored history.
    pub const CHAT_CLEAR: u64 = 1 << 34;
    /// Pin / unpin messages at the top of a channel or the server chat.
    pub const CHAT_PIN: u64 = 1 << 35;
    /// Edit your own channel / server chat messages (servers 1.15.0+).
    pub const CHAT_EDIT_OWN: u64 = 1 << 36;
    /// See the Server tab's events: who connects and leaves (servers 1.20.0+). Without it
    /// the Server tab shows the welcome message instead.
    pub const SERVER_EVENTS: u64 = 1 << 37;
    /// The channel's calendar (servers 1.21.0+): see it...
    pub const CALENDAR_VIEW: u64 = 1 << 38;
    /// ...answer invitations (going / maybe / can't)...
    pub const CALENDAR_RSVP: u64 = 1 << 39;
    /// ...create, edit and delete events...
    pub const CALENDAR_EVENTS: u64 = 1 << 40;
    /// ...and create, rename and delete the channel's calendars (tabs).
    pub const CALENDAR_MANAGE: u64 = 1 << 41;
    /// See channels (servers 1.25.0+). Without it a group sees no channel but the one it is
    /// in; a channel's "Hidden from" groups do not see that channel (and its sub-channels,
    /// people and chat).
    pub const CHANNEL_VIEW: u64 = 1 << 42;
    /// Add and remove GIFs in the server's GIF library (servers 1.28.0+).
    pub const GIF_MANAGE: u64 = 1 << 43;
    /// Polls in a channel's chat (servers 1.33.0+): vote...
    pub const POLL_VOTE: u64 = 1 << 44;
    /// ...and start one.
    pub const POLL_CREATE: u64 = 1 << 45;

    pub const ALL: u64 = (1 << 46) - 1;

    pub const NAMES: &[(u64, &str)] = &[
        (SERVER_EDIT, "Edit virtual server settings"),
        (CHANNEL_CREATE_PERMANENT, "Create permanent channels"),
        (CHANNEL_CREATE_SEMI_PERMANENT, "Create semi-permanent channels"),
        (CHANNEL_CREATE_TEMPORARY, "Create temporary channels"),
        (CHANNEL_EDIT, "Edit channels"),
        (CHANNEL_DELETE, "Delete channels"),
        (CHANNEL_VIEW, "See channels"),
        (GIF_MANAGE, "Manage server GIFs"),
        (CHANNEL_JOIN, "Join / switch channels"),
        (CHANNEL_JOIN_IGNORE_POWER, "Join channels regardless of join power"),
        (CHANNEL_JOIN_IGNORE_PASSWORD, "Join channels without password"),
        (CHANNEL_JOIN_IGNORE_MAXCLIENTS, "Join full channels"),
        (CLIENT_MOVE, "Move clients"),
        (CLIENT_KICK_CHANNEL, "Kick clients from channel"),
        (CLIENT_KICK_SERVER, "Kick clients from server"),
        (CLIENT_BAN, "Ban clients"),
        (BAN_LIST, "View and edit ban list"),
        (CLIENT_POKE, "Poke clients"),
        (PRIVATE_MESSAGE, "Send private messages"),
        (SERVER_EVENTS, "See server events (the Server tab)"),
        (CALENDAR_VIEW, "See the channel calendar"),
        (CALENDAR_RSVP, "Answer calendar invitations"),
        (CALENDAR_EVENTS, "Create and edit calendar events"),
        (CALENDAR_MANAGE, "Create, rename and delete calendars"),
        (SERVER_CHAT, "Send server chat messages (no longer used)"),
        (CHANNEL_CHAT, "Send channel chat messages"),
        (CHAT_HISTORY, "Read chat history"),
        (CHAT_DELETE, "Delete anyone's chat messages (incl. history)"),
        (CHAT_CLEAR, "Clear entire chat history"),
        (CHAT_PIN, "Pin messages"),
        (CHAT_EDIT_OWN, "Edit own chat messages"),
        (POLL_VOTE, "Vote in polls"),
        (POLL_CREATE, "Create polls"),
        (GROUP_MANAGE, "Create, edit and delete groups"),
        (GROUP_ASSIGN_SERVER, "Assign server groups"),
        (GROUP_ASSIGN_CHANNEL, "Assign channel groups"),
        (TALK_POWER_GRANT, "Grant / revoke talk power"),
        (PRIVILEGE_KEY_CREATE, "Create privilege keys"),
        (FILE_BROWSE, "Browse channel files"),
        (FILE_UPLOAD, "Upload files"),
        (FILE_DOWNLOAD, "Download files"),
        (FILE_DELETE, "Delete files"),
        (SCREEN_SHARE, "Share screen / applications and camera"),
        (CHANNEL_COMMANDER, "Use channel commander"),
        (CLIENT_DESCRIPTION_EDIT, "Edit client descriptions"),
        (IGNORE_SERVER_MAXCLIENTS, "Join when server is full"),
    ];
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ChannelKind {
    Permanent,
    SemiPermanent,
    Temporary,
}

impl ChannelKind {
    pub fn label(self) -> &'static str {
        match self {
            ChannelKind::Permanent => "Permanent",
            ChannelKind::SemiPermanent => "Semi-Permanent",
            ChannelKind::Temporary => "Temporary",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChannelInfo {
    pub id: ChannelId,
    pub parent: Option<ChannelId>,
    pub sort: i64,
    pub name: String,
    pub topic: String,
    pub description: String,
    pub has_password: bool,
    pub max_clients: Option<u32>,
    pub kind: ChannelKind,
    pub is_default: bool,
    pub codec_quality: u8,
    pub needed_talk_power: i32,
    /// Minimum group join power required to enter (0 = anyone with Join permission).
    pub needed_join_power: i32,
    pub voice_encrypted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum PasswordChange {
    Keep,
    Clear,
    Set(String),
}

/// Fields used to create or edit a channel.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChannelEdit {
    pub parent: Option<ChannelId>,
    pub sort: i64,
    pub name: String,
    pub topic: String,
    pub description: String,
    pub max_clients: Option<u32>,
    pub kind: ChannelKind,
    pub is_default: bool,
    pub codec_quality: u8,
    pub needed_talk_power: i32,
    pub needed_join_power: i32,
    pub voice_encrypted: bool,
    pub password: PasswordChange,
}

impl ChannelEdit {
    pub fn from_info(c: &ChannelInfo) -> ChannelEdit {
        ChannelEdit {
            parent: c.parent,
            sort: c.sort,
            name: c.name.clone(),
            topic: c.topic.clone(),
            description: c.description.clone(),
            max_clients: c.max_clients,
            kind: c.kind,
            is_default: c.is_default,
            codec_quality: c.codec_quality,
            needed_talk_power: c.needed_talk_power,
            needed_join_power: c.needed_join_power,
            voice_encrypted: c.voice_encrypted,
            password: PasswordChange::Keep,
        }
    }

    pub fn new_default(parent: Option<ChannelId>) -> ChannelEdit {
        ChannelEdit {
            parent,
            sort: 0,
            name: String::new(),
            topic: String::new(),
            description: String::new(),
            max_clients: None,
            kind: ChannelKind::Permanent,
            is_default: false,
            codec_quality: 6,
            needed_talk_power: 0,
            needed_join_power: 0,
            voice_encrypted: true,
            password: PasswordChange::Keep,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Screen,
    Window,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StreamInfo {
    pub kind: StreamKind,
    pub title: String,
    pub width: u32,
    pub height: u32,
    pub fps: u8,
}

/// One calendar (a tab) of a channel's calendar (servers 1.21.0+).
pub type CalendarId = u64;
pub type EventId = u64;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CalendarInfo {
    pub id: CalendarId,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RsvpAnswer {
    Going,
    Maybe,
    NotGoing,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Rsvp {
    pub uid: String,
    pub name: String,
    pub answer: RsvpAnswer,
}

/// Something arranged in a channel's calendar, e.g. a game on Monday at 8 pm.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CalendarEvent {
    /// 0 for a new event.
    pub id: EventId,
    pub calendar: CalendarId,
    pub title: String,
    pub description: String,
    /// Unix time (UTC seconds).
    pub start: u64,
    pub duration_min: u32,
    /// At most this many people can say they are going (None: no limit).
    pub max_people: Option<u32>,
    pub created_by: String,
    pub created_uid: String,
    pub rsvps: Vec<Rsvp>,
}

impl CalendarEvent {
    pub fn going(&self) -> usize {
        self.rsvps.iter().filter(|r| r.answer == RsvpAnswer::Going).count()
    }

    pub fn ends_at(&self) -> u64 {
        self.start.saturating_add(u64::from(self.duration_min) * 60)
    }
}

/// A private invitation, not an access pass. The event's title, time, location and
/// participants come from the recipient's own authorised calendar, never from the sender.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct EventInvitation {
    pub channel: ChannelId,
    pub id: EventId,
    pub from_uid: String,
    pub from_name: String,
    pub sent_at: u64,
}

pub const MAX_EVENT_INVITEES: usize = 32;
pub const MAX_EVENT_INBOX: usize = 100;

/// Limits of a poll (servers 1.33.0+): answers to choose from, how long the texts may be,
/// how long it can run and how many people can vote.
pub const MAX_POLL_OPTIONS: usize = 10;
pub const MAX_POLL_QUESTION: usize = 300;
pub const MAX_POLL_OPTION: usize = 100;
pub const MIN_POLL_SECS: u64 = 60;
pub const MAX_POLL_SECS: u64 = 31 * 86_400;
pub const MAX_POLL_VOTERS: usize = 5_000;

/// A poll about to be started.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct PollDraft {
    pub question: String,
    pub options: Vec<String>,
    /// People can choose more than one answer.
    pub multiple: bool,
    /// Nobody can see who voted for what. Fixed when the poll starts.
    pub anonymous: bool,
    /// Voting ends by itself after this many seconds (None: when someone ends it).
    pub secs: Option<u64>,
}

/// A poll in a channel's chat, as one person sees it. It belongs to the chat message that
/// announces it: same channel, same id, and it goes when that message goes.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PollInfo {
    pub channel: ChannelId,
    pub id: MessageId,
    pub question: String,
    /// The answers, each with how many people chose it.
    pub options: Vec<(String, u32)>,
    pub multiple: bool,
    pub anonymous: bool,
    pub created_uid: String,
    pub created_by: String,
    pub created: u64,
    /// Unix time (UTC seconds) when voting ends by itself.
    pub ends: Option<u64>,
    /// Someone ended the voting.
    pub closed: bool,
    /// How many people voted.
    pub voters: u32,
    /// Your own vote: positions in `options`.
    pub mine: Vec<u8>,
}

impl PollInfo {
    pub fn open_at(&self, now: u64) -> bool {
        !self.closed && self.ends.is_none_or(|t| t > now)
    }
}

/// Who voted for what in a poll that is not anonymous (only sent when asked for).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PollVoter {
    pub uid: String,
    pub name: String,
    pub options: Vec<u8>,
}

/// Lets someone see and vote in one poll without joining its channel. It gives access to
/// nothing else there, and nothing at all while the channel is hidden from them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct PollInvitation {
    pub channel: ChannelId,
    pub id: MessageId,
    pub from_uid: String,
    pub from_name: String,
    pub sent_at: u64,
}

/// The server calendar (servers 1.23.0+): a calendar everyone on the server can see
/// whatever channel they are in (with "See the channel calendar" in their server groups).
/// Its events can name a channel to meet in. The calendar messages take it as channel 0;
/// new events go with `C2S::SaveServerEvent`.
pub const SERVER_CALENDAR: ChannelId = 0;

/// Limits of a channel's calendar.
pub const MAX_CALENDARS: usize = 20;
pub const MAX_EVENTS: usize = 300;

/// A camera that is on (video in a channel, servers 1.21.0+).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u8,
}

impl CameraInfo {
    /// The largest camera picture servers relay: 720p (landscape or portrait), 30 fps.
    pub const MAX_LONG: u32 = 1280;
    pub const MAX_SHORT: u32 = 720;
    pub const MAX_FPS: u8 = 30;

    pub fn valid(&self) -> bool {
        let (long, short) = (self.width.max(self.height), self.width.min(self.height));
        short >= 16 && long <= Self::MAX_LONG && short <= Self::MAX_SHORT && (1..=Self::MAX_FPS).contains(&self.fps)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ClientInfo {
    pub id: ClientId,
    pub uid: String,
    pub nickname: String,
    pub description: String,
    pub channel: ChannelId,
    pub server_groups: Vec<GroupId>,
    pub channel_group: GroupId,
    pub away: Option<String>,
    pub input_muted: bool,
    pub output_muted: bool,
    /// Extra talk power granted by a moderator ("talker" flag).
    pub is_talker: bool,
    pub talk_request: Option<String>,
    pub commander: bool,
    pub streaming: Option<StreamInfo>,
    pub platform: String,
    pub version: String,
    pub connected_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GroupKind {
    Server,
    Channel,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GroupInfo {
    pub id: GroupId,
    pub kind: GroupKind,
    pub name: String,
    pub perms: u64,
    pub talk_power: i32,
    /// Compared against a channel's needed join power.
    pub join_power: i32,
    pub sort: i32,
    /// Built-in groups cannot be deleted.
    pub builtin: bool,
    /// Show the group name next to member nicknames.
    pub show_name: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ServerInfo {
    pub name: String,
    pub welcome_message: String,
    pub host_message: String,
    pub max_clients: u32,
    pub has_password: bool,
    pub default_server_group: GroupId,
    pub default_channel_group: GroupId,
    pub channel_admin_group: GroupId,
    pub chat_retention_days: u32,
    pub version: String,
    pub platform: String,
    pub created: u64,
    pub started: u64,
    pub fingerprint: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ServerEdit {
    pub name: String,
    pub welcome_message: String,
    pub host_message: String,
    pub max_clients: u32,
    pub password: PasswordChange,
    pub default_server_group: GroupId,
    pub default_channel_group: GroupId,
    pub channel_admin_group: GroupId,
    pub chat_retention_days: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextTarget {
    Server,
    Channel(ChannelId),
    /// Private conversation; the id is the *other* participant.
    Private(ClientId),
    /// A group chat (servers 1.19.0+). Like direct messages, never stored on the server
    /// (only kept there for members who are offline, until they connect).
    Group(GroupChatId),
}

/// Id of a group chat (servers 1.19.0+).
pub type GroupChatId = u64;

/// Most people in one group chat.
pub const MAX_GROUP_CHAT_MEMBERS: usize = 50;

/// A group chat you are in (servers 1.19.0+).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GroupChatInfo {
    pub id: GroupChatId,
    pub name: String,
    /// Who made it.
    pub owner: String,
    /// Members: (uid, nickname as last seen).
    pub members: Vec<(String, String)>,
    pub created: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub id: MessageId,
    pub target: TextTarget,
    pub from: Option<ClientId>,
    pub from_uid: String,
    pub from_name: String,
    pub ts: u64,
    pub text: String,
}

/// Largest image that can be posted to a chat.
pub const MAX_CHAT_IMAGE: usize = 10 * 1024 * 1024;

const IMAGE_TAG: &str = "[voxa-image:";

/// An image posted to a chat. It travels inside the message text as a tag, so clients
/// that don't know images still show "📷 name" instead of nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageRef {
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub name: String,
}

impl ImageRef {
    pub fn to_text(&self) -> String {
        format!("📷 {}\n{IMAGE_TAG}{}:{}x{}]", self.name, self.id, self.width, self.height)
    }

    pub fn parse(text: &str) -> Option<ImageRef> {
        let (head, tail) = text.rsplit_once('\n')?;
        let inner = tail.strip_prefix(IMAGE_TAG)?.strip_suffix(']')?;
        let (id, dims) = inner.split_once(':')?;
        let (w, h) = dims.split_once('x')?;
        let name = head.strip_prefix("📷 ")?.to_string();
        Some(ImageRef { id: id.parse().ok()?, width: w.parse().ok()?, height: h.parse().ok()?, name })
    }
}

/// Recognised image formats (by their first bytes): returns the file extension.
pub fn image_kind(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("gif")
    } else if data.len() > 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("webp")
    } else if data.starts_with(b"BM") {
        Some("bmp")
    } else {
        None
    }
}

/// A pinned chat message (1.8.0+).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PinnedMessage {
    pub message: ChatMessage,
    pub pinned_by: String,
    pub pinned_at: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BanEntry {
    pub id: u64,
    pub uid: Option<String>,
    pub ip: Option<String>,
    pub name: Option<String>,
    pub reason: String,
    pub created: u64,
    pub expires: Option<u64>,
    pub by: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum BanTarget {
    Client(ClientId),
    Uid(String),
    Ip(String),
}

/// File browser limits. `0` means unlimited.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FileLimits {
    /// Largest single file that can be uploaded, in megabytes.
    pub max_upload_mb: u64,
    /// Total storage per channel, in megabytes.
    pub channel_quota_mb: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct GroupMember {
    pub uid: String,
    pub name: String,
    pub online: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum LeaveReason {
    Disconnected(String),
    Kicked { by: String, reason: String },
    Banned { by: String, reason: String },
    TimedOut,
}

/// One rectangular piece of a screen share frame, JPEG encoded.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Tile {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub jpeg: Vec<u8>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StreamFrame {
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub tiles: Vec<Tile>,
}

#[cfg(test)]
mod image_tests {
    use super::*;

    #[test]
    fn image_ref_round_trip() {
        let r = ImageRef { id: 42, width: 1920, height: 1080, name: "cover art.jpg".into() };
        assert_eq!(ImageRef::parse(&r.to_text()), Some(r));
        assert_eq!(ImageRef::parse("hello"), None);
        assert_eq!(ImageRef::parse("📷 x\n[voxa-image:abc:1x1]"), None);
    }
}

/// Someone who has been on the server (the People list).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Person {
    pub uid: String,
    pub nickname: String,
    /// Unix time of the last disconnect (0 = never).
    pub last_seen: u64,
}

/// Someone's picture and colour (servers 1.15.0+, clients 1.20.0+). Without either the
/// initials are shown on the usual colour.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct AvatarMeta {
    pub uid: String,
    /// Background colour of the initials, `0xRRGGBB`.
    pub color: Option<u32>,
    /// Version of the picture (`avatar_hash` of it); 0 = no picture.
    pub image: u64,
}

/// Largest avatar picture (PNG or JPEG).
pub const MAX_AVATAR_BYTES: usize = 96 * 1024;
/// Side of the square pictures clients make.
pub const AVATAR_SIZE: u32 = 128;
/// Largest side a server accepts.
pub const MAX_AVATAR_DIM: u32 = 256;

/// Version of an avatar picture: the first 8 bytes of its SHA-256 (never 0).
pub fn avatar_hash(data: &[u8]) -> u64 {
    use sha2::{Digest, Sha256};
    if data.is_empty() {
        return 0;
    }
    let h = Sha256::digest(data);
    u64::from_le_bytes(h[..8].try_into().unwrap_or([1; 8])).max(1)
}

/// Width and height of a PNG or JPEG, read from its header without decoding it.
pub fn image_dims(data: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| -> Option<u32> { Some(u16::from_be_bytes([*data.get(i)?, *data.get(i + 1)?]) as u32) };
    match image_kind(data)? {
        "png" => {
            if data.get(12..16)? != b"IHDR" {
                return None;
            }
            let w = u32::from_be_bytes(data.get(16..20)?.try_into().ok()?);
            let h = u32::from_be_bytes(data.get(20..24)?.try_into().ok()?);
            Some((w, h))
        }
        "jpg" => {
            let mut i = 2;
            loop {
                if *data.get(i)? != 0xFF {
                    return None;
                }
                let marker = *data.get(i + 1)?;
                match marker {
                    // Fill bytes before a marker.
                    0xFF => i += 1,
                    // Markers without a length.
                    0x01 | 0xD0..=0xD9 => i += 2,
                    // Start of frame (not DHT C4, JPG C8 or DAC CC): height then width.
                    0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) => return Some((be16(i + 7)?, be16(i + 5)?)),
                    _ => {
                        let len = be16(i + 2)? as usize;
                        if len < 2 {
                            return None;
                        }
                        i += 2 + len;
                    }
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod avatar_tests {
    use super::*;

    #[test]
    fn png_and_jpeg_dimensions() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend_from_slice(&128u32.to_be_bytes());
        png.extend_from_slice(&64u32.to_be_bytes());
        assert_eq!(image_dims(&png), Some((128, 64)));
        // SOI, an APP0 segment, then SOF0 with height 48 and width 96.
        let jpg = [0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 1, 2, 0xFF, 0xC0, 0, 11, 8, 0, 48, 0, 96, 3];
        assert_eq!(image_dims(&jpg), Some((96, 48)));
        assert_eq!(image_dims(b"GIF89a...."), None);
        assert_eq!(image_dims(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), None, "a zero length segment");
        assert_eq!(image_dims(&png[..20]), None, "truncated");
        assert!(avatar_hash(b"x") != 0 && avatar_hash(b"") == 0);
    }
}

/// Server-wide options (servers 1.16.0+).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerOptions {
    /// Minutes without input before people are set away automatically (0 = never).
    pub auto_away_minutes: u32,
}

/// Who must sign in to an account on a server (servers 1.25.0+). Accounts are per server:
/// a username and password (optionally an authenticator app) on top of the identity key.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AccountMode {
    /// No accounts (the identity key alone).
    #[default]
    Off,
    /// Registration is optional. Once enrolled, this identity must authenticate.
    Optional,
    /// Everyone must sign in; until then they only have Guest permissions.
    Required,
    /// Staff (whose groups give more than the default server group, e.g. moderators and
    /// admins) must sign in; until then they only have Guest permissions.
    RequiredForStaff,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct AccountPolicy {
    pub mode: AccountMode,
    /// Staff must also use an authenticator app (when
    /// accounts are required).
    pub mfa_for_staff: bool,
}

/// Your account on this server.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct AccountState {
    /// None: this identity has no account here.
    pub username: Option<String>,
    pub signed_in: bool,
    pub mfa: bool,
    /// An administrator reset the password: choose a new one (until then you only have
    /// Guest permissions where the server asks for accounts).
    pub must_change: bool,
    /// Unused recovery codes.
    pub recovery_left: u32,
    /// You only have Guest permissions until you sign in (or set up MFA).
    pub limited: bool,
    /// Why you are limited, for the sign-in page.
    pub reason: String,
}

/// A GIF search result (servers 1.27.0+).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct GifInfo {
    /// The server's id for it (only valid on that server, for a while).
    pub id: String,
    pub title: String,
    pub width: u32,
    pub height: u32,
}

/// Search words kept per GIF in the server's library, and the longest one.
pub const MAX_GIF_TAGS: usize = 40;
pub const MAX_GIF_TAG_LEN: usize = 40;

/// Longest GIF search text.
pub const MAX_GIF_QUERY: usize = 100;

/// Usernames: 3 to 32 letters, digits, `.`, `_` or `-`.
pub fn valid_username(u: &str) -> bool {
    (3..=32).contains(&u.chars().count()) && u.chars().all(|c| c.is_alphanumeric() || ".-_".contains(c))
}

/// Passwords: at least 10 characters, at most 200.
pub fn valid_account_password(p: &str) -> bool {
    (10..=200).contains(&p.chars().count())
}

/// Longest auto-away time an administrator can choose.
pub const MAX_AUTO_AWAY_MINUTES: u32 = 30;
pub const DEFAULT_AUTO_AWAY_MINUTES: u32 = 10;

impl Default for ServerOptions {
    fn default() -> Self {
        ServerOptions { auto_away_minutes: DEFAULT_AUTO_AWAY_MINUTES }
    }
}

/// A hardware token for hardware bans: a hash of one machine identifier (a network
/// adapter's MAC address or the Windows machine id) and the server's fingerprint. The
/// identifier itself is never sent, and tokens differ per server, so servers cannot
/// follow a PC from one server to another.
pub fn hardware_token(server_fingerprint: &str, id: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::new().chain_update(b"voxa-hw-v1\0").chain_update(server_fingerprint.as_bytes()).chain_update([0]).chain_update(id.as_bytes()).finalize();
    h[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// A token as a server accepts it: 32 lowercase hex characters.
pub fn valid_hardware_token(t: &str) -> bool {
    t.len() == 32 && t.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A direct message delivered after the recipient came online.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct OfflineMessage {
    pub from_uid: String,
    pub from_name: String,
    pub ts: u64,
    pub text: String,
}
