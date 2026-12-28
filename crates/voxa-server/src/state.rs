use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use argon2::password_hash::{rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use base64::Engine;
use parking_lot::Mutex;
use tokio::sync::{mpsc, Notify};
use tracing::{info, warn};
use voxa_proto::identity::KeyPair;
use voxa_proto::voice::{ReplayWindow, VoiceCipher};
use voxa_proto::*;

use crate::config::Config;
use crate::store::*;
mod features;
mod invitations;
mod polls;
mod sign_in;
use sign_in::{Grant, PendingLogin};
pub use features::TransferSlot;
use voxa_proto::transfers::{Rate, TransferLimits};

pub enum Out {
    Msg(S2C),
    Close,
}

/// Messages waiting for one client at most. A client that stops reading its connection
/// is disconnected instead of filling the server's memory.
pub const OUTBOX_SIZE: usize = 4096;

/// The sending side of a client's control connection.
#[derive(Clone)]
pub struct Outbox {
    pub tx: mpsc::Sender<Out>,
    pub close: Arc<Notify>,
}

impl Outbox {
    pub fn send(&self, o: Out) {
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(o) {
            self.close.notify_one();
        }
    }
}

pub struct Session {
    pub info: ClientInfo,
    pub tx: Outbox,
    pub close: Arc<Notify>,
    pub ip: IpAddr,
    pub voice: Arc<VoiceCipher>,
    pub voice_addr: Option<SocketAddr>,
    pub replay: ReplayWindow,
    pub s2c_seq: u64,
    pub bulk_token: [u8; 32],
    pub bulk_tx: Option<mpsc::Sender<BulkS2C>>,
    /// Screen share frames queued on the bulk connection (counted down when sent).
    pub bulk_frames: Arc<AtomicUsize>,
    /// Clients currently watching this client's screen share.
    pub viewers: HashSet<ClientId>,
    pub last_keyframe_req: Option<Instant>,
    /// Per-user permissions granted on top of the user's groups.
    pub extra_perms: u64,
    /// Chat rate limit: (tokens left, last refill).
    pub chat_budget: (f32, Instant),
    /// GIF searches / sends and GIF previews (1.27.0+): bursts, then a steady rate.
    pub gif_budget: (f32, Instant),
    pub gif_preview_budget: (f32, Instant),
    /// GIF result ids this person was given (they may only preview / post those: ids are
    /// numbered, and other people's searches are none of their business).
    pub gif_ids: HashSet<String>,
    /// Signed in through the web admin page (no voice; may run next to the same
    /// identity's desktop client).
    pub web: bool,
    /// Hardware tokens the client reported (for hardware bans).
    pub hardware: Vec<String>,
    /// Voxa 1.21.0+ must report its hardware by then.
    pub hardware_due: Option<Instant>,
    /// Online / away / busy / invisible (1.17.0+).
    pub presence: Presence,
    /// The camera, while it is on (1.21.0+): pictures go to everyone in the channel.
    pub camera: Option<CameraInfo>,
    pub last_camera_key_req: Option<Instant>,
    pub game: Option<String>,
    blocks: Vec<String>,
    pub download_rate: Arc<Rate>,
    pub upload_rate: Arc<Rate>,
    transfer_prefs: TransferLimits,
    transfers_running: [Arc<AtomicUsize>; 2],
    private_share: Option<features::PrivateShare>,
    /// Channels whose calendar this client has open (it gets every change).
    pub calendar_subs: HashSet<ChannelId>,
    invitations: invitations::Inbox,
    polls: polls::PollInbox,
    invite_budget: (f32, Instant),
    /// "View as" (1.30.0+): the server groups this person previews the server as.
    pub view_as: Option<Vec<GroupId>>,
    /// Account enrolment is per identity; authentication is per connection.
    enrolled: bool,
    pub signed_in: bool,
    pub mfa_ok: bool,
    /// Signed in with a temporary password from an administrator's reset (1.25.1+).
    pub must_change: bool,
    /// Whether the client was last told it is limited to Guest permissions.
    pub told_limited: bool,
}

/// Chat messages, images and pokes: bursts of this many, then `CHAT_RATE` per second.
const CHAT_BURST: f32 = 10.0;
const CHAT_RATE: f32 = 2.0;
/// GIF searches and sends: bursts of this many, then one a second. Previews: a page
/// or two at once, then a few a second.
const GIF_BURST: f32 = 8.0;
const GIF_RATE: f32 = 1.0;
const GIF_PREVIEW_BURST: f32 = 60.0;
const GIF_PREVIEW_RATE: f32 = 6.0;

fn spend(budget: &mut (f32, Instant), burst: f32, rate: f32) -> bool {
    let (tokens, last) = budget;
    *tokens = (*tokens + last.elapsed().as_secs_f32() * rate).min(burst);
    *last = Instant::now();
    if *tokens >= 1.0 {
        *tokens -= 1.0;
        true
    } else {
        false
    }
}

impl Session {
    /// Takes one token from the chat budget; false when the client sends too fast.
    pub fn spend_chat(&mut self) -> bool {
        let (tokens, last) = &mut self.chat_budget;
        *tokens = (*tokens + last.elapsed().as_secs_f32() * CHAT_RATE).min(CHAT_BURST);
        *last = Instant::now();
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Feature detection for messages added after 1.2 (old clients cannot decode them).
    pub fn client_at_least(&self, min: &str) -> bool {
        !voxa_proto::update::is_newer(min, &self.info.version)
    }

    /// Invisible and not in a channel: shown to others as offline.
    pub fn hidden(&self) -> bool {
        self.presence == Presence::Invisible && self.info.channel == NO_CHANNEL
    }
}

pub struct ChannelRec {
    pub info: ChannelInfo,
    pub password_hash: Option<String>,
}

pub struct State {
    pub settings: StoredSettings,
    pub channels: BTreeMap<ChannelId, ChannelRec>,
    pub groups: BTreeMap<GroupId, GroupInfo>,
    pub sessions: HashMap<ClientId, Session>,
    /// Identity proof alone does not make an account holder online. Keep these out
    /// of all session lookups, broadcasts, private queues, voice and bulk access.
    pending: HashMap<ClientId, PendingLogin>,
    // Keep numeric IDs reserved until outstanding authenticated work for that
    // session has also finished (bulk transfers, web requests, GIF workers).
    issued: HashMap<ClientId, std::sync::Weak<Notify>>,
    /// File browser limits (0 = unlimited); editable by admins from the client.
    pub file_limits: FileLimits,
    pub transfer_limits: TransferLimits,
    pub server_icon: Option<Vec<u8>>,
    /// Server-wide options (auto-away), editable by admins.
    pub options: ServerOptions,
    /// Who must sign in to an account (1.25.0+).
    pub account_policy: AccountPolicy,
    /// Channels hidden from server groups (1.25.0+).
    pub hidden: HashMap<ChannelId, Vec<GroupId>>,
    /// Which identity owns each nickname, also while offline (1.26.0+).
    pub names: crate::names::NameIndex,
}

pub struct Server {
    pub state: Mutex<State>,
    pub store: Store,
    pub cfg: Config,
    pub data_dir: PathBuf,
    pub identity: KeyPair,
    pub fingerprint: String,
    pub started: u64,
    pub pw: Mutex<PasswordWork>,
    /// Bytes promised to running uploads, per channel (see net.rs `Reservation`).
    pub reserved: Mutex<HashMap<ChannelId, u64>>,
    pub upload_rate: Rate,
    pub download_rate: Rate,
    upload_slots: Arc<AtomicUsize>,
    download_slots: Arc<AtomicUsize>,
    /// Oldest client version allowed to connect (`require_latest_client`).
    pub min_client: Mutex<String>,
    /// Argon2 runs at most this many at once, so password floods cannot use every core.
    argon_slots: tokio::sync::Semaphore,
    /// GIF search (1.27.0+), and how many GIF jobs (searches, downloads) run at once.
    pub gifs: crate::gifs::Gifs,
    gif_jobs: tokio::sync::Semaphore,
    /// The server's own GIF library (1.28.0+).
    pub gif_library: crate::gif_library::Library,
}

pub type Res<T = ()> = Result<T, String>;

/// Creates (id 0) or changes an event of a calendar. Returns its id.
fn save_event(cal: &mut ChannelCalendar, event: CalendarEvent, uid: &str, name: &str) -> Res<EventId> {
    let title = clean_line(&event.title, 100);
    if title.is_empty() {
        return Err("An event needs a title".into());
    }
    let description = clean_text(&event.description, 2000);
    let duration_min = if event.duration_min == 0 { 60 } else { event.duration_min.min(7 * 24 * 60) };
    let max_people = match event.max_people {
        Some(n) if !(1..=1000).contains(&n) => return Err("The number of people must be between 1 and 1000".into()),
        m => m,
    };
    let now = now_unix();
    if event.start > now + 2 * 366 * 86_400 {
        return Err("Events can be arranged up to two years ahead".into());
    }
    // Calendar 0 (or one that is gone): the first one, made if there is none.
    let calendar = match cal.calendars.iter().find(|c| c.id == event.calendar) {
        Some(c) => c.id,
        None => match cal.calendars.first() {
            Some(c) => c.id,
            None => {
                cal.next_id += 1;
                cal.calendars.push(CalendarInfo { id: cal.next_id, name: "General".into() });
                cal.next_id
            }
        },
    };
    if event.id == 0 {
        if event.start + 86_400 < now {
            return Err("Events can be arranged from today up to two years ahead".into());
        }
        if cal.events.len() >= MAX_EVENTS {
            return Err(format!("A calendar can have at most {MAX_EVENTS} events"));
        }
        cal.next_id += 1;
        cal.events.push(CalendarEvent {
            id: cal.next_id,
            calendar,
            title,
            description,
            start: event.start,
            duration_min,
            max_people,
            created_by: name.to_string(),
            created_uid: uid.to_string(),
            rsvps: Vec::new(),
        });
        Ok(cal.next_id)
    } else {
        let e = cal.events.iter_mut().find(|e| e.id == event.id).ok_or("Event not found")?;
        e.calendar = calendar;
        e.title = title;
        e.description = description;
        e.start = event.start;
        e.duration_min = duration_min;
        e.max_people = max_people;
        Ok(e.id)
    }
}

fn db<T>(r: anyhow::Result<T>) -> Res<T> {
    r.map_err(|e| {
        warn!("database error: {e:#}");
        format!("database error: {e}")
    })
}

pub fn hash_password(pw: &str) -> String {
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default().hash_password(pw.as_bytes(), &salt).map(|h| h.to_string()).unwrap_or_default()
}

pub fn verify_password(pw: &str, hash: &str) -> bool {
    PasswordHash::new(hash).map(|h| Argon2::default().verify_password(pw.as_bytes(), &h).is_ok()).unwrap_or(false)
}

/// Wrong passwords per address within `FAILURE_WINDOW` before further tries are refused.
const MAX_FAILURES: u32 = 10;
const FAILURE_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
/// How long a verified password stays known (only its hash is kept).
const VERIFIED_TTL: std::time::Duration = std::time::Duration::from_secs(600);

fn sha256(parts: &[&[u8]]) -> [u8; 32] {
    use sha2::Digest;
    let mut h = sha2::Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p);
    }
    h.finalize().into()
}

/// Argon2 is slow on purpose, so it never runs while the server state is locked:
/// passwords are verified / hashed before a message is handled, and the handler only
/// looks the result up here.
#[derive(Default)]
pub struct PasswordWork {
    /// SHA-256 of (stored hash, password) pairs that were verified as correct.
    verified: HashMap<[u8; 32], Instant>,
    /// Hashes made ahead for passwords about to be set, by SHA-256 of the password.
    hashed: HashMap<[u8; 32], (String, Instant)>,
    /// Wrong passwords per address: (count, start of the window).
    failures: HashMap<IpAddr, (u32, Instant)>,
}

impl PasswordWork {
    fn is_verified(&self, hash: &str, pw: &str) -> bool {
        self.verified.get(&sha256(&[hash.as_bytes(), pw.as_bytes()])).map(|t| t.elapsed() < VERIFIED_TTL).unwrap_or(false)
    }

    fn check_failures(&self, ip: IpAddr) -> Res {
        match self.failures.get(&ip) {
            Some((n, since)) if *n >= MAX_FAILURES && since.elapsed() < FAILURE_WINDOW => {
                Err("Too many wrong passwords. Please wait a minute and try again.".into())
            }
            _ => Ok(()),
        }
    }

    fn record(&mut self, ip: IpAddr, hash: &str, pw: &str, ok: bool) {
        let now = Instant::now();
        if ok {
            if self.verified.len() > 4096 {
                self.verified.retain(|_, t| t.elapsed() < VERIFIED_TTL);
            }
            self.verified.insert(sha256(&[hash.as_bytes(), pw.as_bytes()]), now);
        } else {
            if self.failures.len() > 10_000 {
                self.failures.retain(|_, (_, t)| t.elapsed() < FAILURE_WINDOW);
            }
            let e = self.failures.entry(ip).or_insert((0, now));
            if e.1.elapsed() >= FAILURE_WINDOW {
                *e = (0, now);
            }
            e.0 += 1;
        }
    }
}

/// Largest screen share frame relayed, and how many may wait for one viewer.
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
const MAX_QUEUED_FRAMES: usize = 8;
/// A camera picture (at most 720p) is far smaller than a shared screen.
const MAX_CAMERA_FRAME_BYTES: usize = 2 * 1024 * 1024;

/// The Voxa client released together with this server: the oldest one it accepts when
/// `require_latest_client` is on (newer releases found on GitHub raise it).
pub const MIN_CLIENT_VERSION: &str = "1.43.0";

/// Offline direct messages: how many may wait per person, and for how many days.
pub const MAX_OFFLINE_WAITING: usize = 100;
pub const OFFLINE_DAYS: u64 = 30;
/// Answer to messages and images for the Server tab, which shows server events only.
pub const SERVER_TAB_READ_ONLY: &str = "The Server tab only shows what happens on the server: chat in a channel, or with direct or group messages";
/// Group chats one person can be in.
pub const MAX_GROUP_CHATS_PER_USER: usize = 100;

/// Most channels a server holds, and how deeply they can be nested.
pub const MAX_CHANNELS: usize = 2000;
pub const MAX_CHANNEL_DEPTH: usize = 16;

pub const GROUP_ADMIN: GroupId = 1;
pub const GROUP_NORMAL: GroupId = 2;
pub const GROUP_GUEST: GroupId = 3;
pub const GROUP_CHANNEL_ADMIN: GroupId = 4;
pub const GROUP_CHANNEL_OPERATOR: GroupId = 5;
pub const GROUP_CHANNEL_GUEST: GroupId = 6;

fn default_groups() -> Vec<GroupInfo> {
    use perm::*;
    let normal = CHANNEL_CREATE_TEMPORARY
        | CLIENT_POKE
        | PRIVATE_MESSAGE
        | SERVER_CHAT
        | CHANNEL_CHAT
        | CHAT_HISTORY
        | FILE_BROWSE
        | FILE_DOWNLOAD
        | SCREEN_SHARE
        | CHANNEL_COMMANDER
        | CHANNEL_JOIN
        | CHAT_EDIT_OWN
        | CALENDAR_VIEW
        | CALENDAR_RSVP
        | CHANNEL_VIEW
        | POLL_VOTE
        | POLL_CREATE;
    // Join power mirrors TeamSpeak: Admin 75, Normal 10, Guest 0. A channel with
    // "needed join power" 10 is therefore members-only, 75 is admins-only.
    let g = |id, kind, name: &str, perms, talk_power, sort, show_name| GroupInfo {
        id,
        kind,
        name: name.into(),
        perms,
        talk_power,
        join_power: match id {
            GROUP_ADMIN => 75,
            GROUP_NORMAL => 10,
            GROUP_CHANNEL_ADMIN => 50,
            GROUP_CHANNEL_OPERATOR => 35,
            _ => 0,
        },
        sort,
        builtin: true,
        show_name,
    };
    vec![
        g(GROUP_ADMIN, GroupKind::Server, "Server Admin", ALL, 75, 10, true),
        g(GROUP_NORMAL, GroupKind::Server, "Normal", normal, 0, 20, false),
        g(GROUP_GUEST, GroupKind::Server, "Guest", CHANNEL_JOIN | CHANNEL_VIEW | SERVER_CHAT | CHANNEL_CHAT | CHAT_HISTORY | FILE_BROWSE | CALENDAR_VIEW, 0, 30, false),
        g(
            GROUP_CHANNEL_ADMIN,
            GroupKind::Channel,
            "Channel Admin",
            CHANNEL_EDIT
                | CHANNEL_DELETE
                | CHANNEL_JOIN_IGNORE_PASSWORD
                | CLIENT_KICK_CHANNEL
                | TALK_POWER_GRANT
                | GROUP_ASSIGN_CHANNEL
                | FILE_BROWSE
                | FILE_UPLOAD
                | FILE_DOWNLOAD
                | FILE_DELETE
                | CHAT_DELETE
                | CHAT_PIN
                | CALENDAR_EVENTS
                | CALENDAR_MANAGE
                | POLL_VOTE
                | POLL_CREATE,
            50,
            10,
            true,
        ),
        g(
            GROUP_CHANNEL_OPERATOR,
            GroupKind::Channel,
            "Operator",
            CLIENT_KICK_CHANNEL | TALK_POWER_GRANT | FILE_UPLOAD | CHAT_DELETE,
            35,
            20,
            true,
        ),
        g(GROUP_CHANNEL_GUEST, GroupKind::Channel, "Guest", 0, 0, 30, false),
    ]
}

impl State {
    pub fn send(&self, id: ClientId, msg: S2C) {
        if let Some(s) = self.sessions.get(&id) {
            s.tx.send(Out::Msg(msg));
        } else if matches!(msg, S2C::Error(_)) {
            // A rate limit or password preparation error before Welcome.
            if let Some(p) = self.pending.get(&id) {
                p.tx.send(Out::Msg(msg));
            }
        }
    }

    pub fn broadcast(&self, msg: S2C) {
        for s in self.sessions.values() {
            s.tx.send(Out::Msg(msg.clone()));
        }
    }

    pub fn broadcast_channel(&self, ch: ChannelId, msg: S2C) {
        for s in self.sessions.values().filter(|s| s.info.channel == ch) {
            s.tx.send(Out::Msg(msg.clone()));
        }
    }

    fn broadcast_client(&self, id: ClientId) {
        if let Some(s) = self.sessions.get(&id) {
            self.broadcast_about(id, S2C::ClientUpdated(s.info.clone()));
        }
    }

    /// Administrators see invisible people (to moderate); everyone sees themselves.
    fn sees(&self, viewer: &Session, subject: &Session) -> bool {
        if viewer.info.id == subject.info.id {
            return true;
        }
        let admin = self.server_perms(viewer) & perm::SERVER_EDIT != 0;
        // Nobody in a channel one cannot see (1.25.0+).
        (!subject.hidden() || admin) && (admin || self.sees_channel(viewer, subject.info.channel))
    }

    /// Sends a message about someone to everyone who can see them.
    fn broadcast_about(&self, subject: ClientId, msg: S2C) {
        let Some(sub) = self.sessions.get(&subject) else { return };
        for s in self.sessions.values().filter(|s| self.sees(s, sub)) {
            s.tx.send(Out::Msg(msg.clone()));
        }
    }

    /// After someone's visibility may have changed (`was_hidden` before): people who can
    /// now see them get them as joined, people who no longer can get them as gone.
    /// `avatar` is their picture, for people who never got it while they were hidden.
    fn announce_visibility(&self, id: ClientId, was_hidden: bool, avatar: Option<AvatarMeta>) {
        let Some(sub) = self.sessions.get(&id) else { return };
        let now_hidden = sub.hidden();
        if was_hidden == now_hidden {
            return;
        }
        for v in self.sessions.values().filter(|v| v.info.id != id && self.server_perms(v) & perm::SERVER_EDIT == 0) {
            if now_hidden {
                v.tx.send(Out::Msg(S2C::ClientLeft { id, reason: LeaveReason::Disconnected(String::new()) }));
            } else {
                v.tx.send(Out::Msg(S2C::ClientJoined(sub.info.clone())));
                if sub.game.is_some() && v.client_at_least("1.40.0") && self.sees(v, sub) {
                    v.tx.send(Out::Msg(S2C::Playing { client: id, game: sub.game.clone() }));
                }
                if let Some(meta) = avatar.as_ref().filter(|_| v.client_at_least("1.20.0")) {
                    v.tx.send(Out::Msg(S2C::AvatarInfo(vec![meta.clone()])));
                }
            }
        }
    }

    /// Someone's presence for the clients that know presences and can see them.
    fn broadcast_presence(&self, id: ClientId) {
        let Some(sub) = self.sessions.get(&id) else { return };
        for v in self.sessions.values().filter(|v| self.sees(v, sub) && v.client_at_least("1.22.0")) {
            v.tx.send(Out::Msg(S2C::ClientPresence { id, presence: sub.presence }));
        }
    }

    pub fn default_channel(&self) -> ChannelId {
        self.channels
            .values()
            .find(|c| c.info.is_default)
            .or_else(|| self.channels.values().next())
            .map(|c| c.info.id)
            .unwrap_or(0)
    }

    fn spend_chat(&mut self, id: ClientId) -> Res {
        let s = self.sessions.get_mut(&id).ok_or("Client not found")?;
        if s.spend_chat() {
            Ok(())
        } else {
            Err("You are sending messages too fast. Please wait a moment.".into())
        }
    }

    fn session(&self, id: ClientId) -> Res<&Session> {
        self.sessions.get(&id).ok_or_else(|| "Client not found".to_string())
    }

    fn group_perms(&self, g: GroupId) -> u64 {
        self.groups.get(&g).map(|g| g.perms).unwrap_or(0)
    }

    /// Real server-wide permissions (only Guest's while account rules want a sign-in),
    /// ignoring "View as".
    pub fn real_server_perms(&self, s: &Session) -> u64 {
        let raw = self.raw_server_perms(s);
        if self.limit_reason(s, raw).is_some() { self.group_perms(GROUP_GUEST) } else { raw }
    }

    /// Server-wide permissions: all server groups plus the user's own permissions, or only
    /// Guest's while the account rules want them to sign in (see `limited`).
    pub fn server_perms(&self, s: &Session) -> u64 {
        let real = self.real_server_perms(s);
        // "View as" (1.30.0+): what those groups give, nothing of one's own, and never more
        // than one really has (even if someone gives those groups more meanwhile).
        match &s.view_as {
            Some(v) => v.iter().fold(0, |a, g| a | self.group_perms(*g)) & real,
            None => real,
        }
    }

    /// Server-wide permissions from the groups, whatever the account rules say.
    pub fn raw_server_perms(&self, s: &Session) -> u64 {
        s.info.server_groups.iter().fold(s.extra_perms, |acc, g| acc | self.group_perms(*g))
    }

    /// Why the account rules limit someone to Guest permissions (None: they are not).
    pub fn limit_reason(&self, s: &Session, raw: u64) -> Option<&'static str> {
        // After an administrator's reset, signing in with the temporary password is not
        // enough: the password must be changed first.
        let r = self.limit_reason_for(s.enrolled, s.signed_in && !s.must_change, s.mfa_ok, raw);
        if r.is_some() && s.signed_in && s.must_change {
            return Some("An administrator reset your password: choose a new one to get your permissions.");
        }
        r
    }

    fn limit_reason_for(&self, enrolled: bool, signed_in: bool, mfa_ok: bool, raw: u64) -> Option<&'static str> {
        let staff = self.is_staff(raw);
        let required = match self.account_policy.mode {
            AccountMode::Off => return None,
            AccountMode::Optional => enrolled,
            AccountMode::Required => true,
            AccountMode::RequiredForStaff => staff || enrolled,
        };
        if required && !signed_in {
            return Some("This server asks you to sign in to your account (or make one) before you get your permissions.");
        }
        if staff && self.account_policy.mode != AccountMode::Optional && self.account_policy.mfa_for_staff && !mfa_ok {
            return Some("Your permissions need an authenticator app (MFA) on your account: set it up, or sign in with your code.");
        }
        None
    }

    /// "Staff": permissions beyond what the default server group (members) and Guest give.
    pub fn is_staff(&self, raw: u64) -> bool {
        let base = self.group_perms(self.settings.default_server_group) | self.group_perms(GROUP_GUEST);
        raw & !base != 0
    }

    pub fn limited(&self, s: &Session) -> bool {
        self.limit_reason(s, self.raw_server_perms(s)).is_some()
    }

    /// The user's real server groups (only Guest while limited), ignoring "View as".
    fn real_groups<'a>(&self, s: &'a Session) -> std::borrow::Cow<'a, [GroupId]> {
        if self.limited(s) {
            std::borrow::Cow::Owned(vec![GROUP_GUEST])
        } else {
            std::borrow::Cow::Borrowed(&s.info.server_groups)
        }
    }

    /// Drops deleted groups from every session's "View as" and stops "View as" for anyone
    /// who lost `Manage groups` (e.g. demoted or signed out), notifying those clients.
    pub fn prune_view_as(&mut self) {
        let mut updates: Vec<(ClientId, Option<Vec<GroupId>>)> = Vec::new();
        let ids: Vec<ClientId> = self.sessions.keys().copied().collect();
        for id in ids {
            let Some(s) = self.sessions.get(&id) else { continue };
            let Some(v) = &s.view_as else { continue };
            let can = self.real_server_perms(s) & perm::GROUP_MANAGE != 0;
            let next = if can {
                let kept: Vec<GroupId> = v.iter().copied().filter(|g| self.groups.get(g).is_some_and(|x| x.kind == GroupKind::Server)).collect();
                (!kept.is_empty()).then_some(kept)
            } else {
                None
            };
            if next != s.view_as {
                if let Some(sm) = self.sessions.get_mut(&id) {
                    sm.view_as = next.clone();
                }
                updates.push((id, next));
            }
        }
        for (id, next) in updates {
            self.send_if_supported(id, "1.38.0", S2C::ViewingAs(next));
        }
    }

    /// Whether someone sees a channel (1.25.0+): always the one they are in; administrators
    /// (`Edit virtual server`) all; others need "See channels" and none of their server
    /// groups in the channel's (or a parent's) "Hidden from" list. While "View as" is on,
    /// a channel is visible only if BOTH the user's real self AND the previewed groups see it.
    pub fn sees_channel(&self, s: &Session, ch: ChannelId) -> bool {
        if ch == NO_CHANNEL || s.info.channel == ch {
            return true;
        }
        let real = self.real_server_perms(s);
        if !self.channel_visible_to(&self.real_groups(s), real, ch) {
            return false;
        }
        match &s.view_as {
            Some(v) => self.channel_visible_to(v, self.server_perms(s), ch),
            None => true,
        }
    }

    /// `sees_channel` for given server groups and permissions (also before a session exists).
    pub fn channel_visible_to(&self, groups: &[GroupId], perms: u64, ch: ChannelId) -> bool {
        // Administrators see everything; everyone the default channel (newcomers land there).
        if perms & perm::SERVER_EDIT != 0 || self.channels.get(&ch).is_some_and(|c| c.info.is_default) {
            return true;
        }
        if perms & perm::CHANNEL_VIEW == 0 {
            return false;
        }
        let mut cur = Some(ch);
        let mut depth = 0;
        while let Some(c) = cur {
            if self.hidden.get(&c).is_some_and(|h| h.iter().any(|g| groups.contains(g))) {
                return false;
            }
            cur = self.channels.get(&c).and_then(|r| r.info.parent);
            depth += 1;
            if depth > MAX_CHANNEL_DEPTH + 1 {
                break;
            }
        }
        true
    }

    /// What each session sees right now: (channels, people). Taken before a change, then
    /// `apply_visibility` tells everyone what appeared or disappeared.
    pub fn visibility(&self) -> Visibility {
        let per = self
            .sessions
            .values()
            .map(|v| {
                // The same as `sees_channel` / `sees`, with the viewer's rights worked out once.
                let limited = self.limited(v);
                let real_perms = self.real_server_perms(v);
                let real_groups = self.real_groups(v);
                let perms = self.server_perms(v);
                let admin = perms & perm::SERVER_EDIT != 0;
                let chans: HashSet<ChannelId> = self
                    .channels
                    .keys()
                    .copied()
                    .filter(|c| {
                        v.info.channel == *c
                            || (self.channel_visible_to(&real_groups, real_perms, *c)
                                && v.view_as.as_ref().is_none_or(|vg| self.channel_visible_to(vg, perms, *c)))
                    })
                    .collect();
                let people = self
                    .sessions
                    .values()
                    .filter(|x| x.info.id == v.info.id || admin || (!x.hidden() && (x.info.channel == NO_CHANNEL || chans.contains(&x.info.channel))))
                    .map(|x| x.info.id)
                    .collect();
                (v.info.id, (chans, people, limited))
            })
            .collect();
        Visibility { channels: self.channels.keys().copied().collect(), per }
    }

    /// After a change: channels and people that appeared for someone are sent as created /
    /// joined (parents first), those that disappeared as left / deleted (children first).
    pub fn apply_visibility(&mut self, before: Visibility, account_state: impl Fn(&State, &Session) -> S2C) {
        let after = self.visibility();
        // Channels made or deleted by the change were already announced to those who see them.
        let kept = |c: &ChannelId| before.channels.contains(c) && after.channels.contains(c);
        let (before, after) = (before.per, after.per);
        let depth = |st: &State, c: ChannelId| {
            let mut d = 0;
            let mut cur = st.channels.get(&c).and_then(|r| r.info.parent);
            while let Some(p) = cur {
                d += 1;
                if d > MAX_CHANNEL_DEPTH + 1 {
                    break;
                }
                cur = st.channels.get(&p).and_then(|r| r.info.parent);
            }
            d
        };
        let mut told = Vec::new();
        for (id, (chans, people, limited)) in &after {
            let Some((old_chans, old_people, old_limited)) = before.get(id) else { continue };
            let Some(s) = self.sessions.get(id) else { continue };
            let mut gone_people: Vec<ClientId> = old_people.difference(people).copied().collect();
            gone_people.sort();
            for p in gone_people {
                s.tx.send(Out::Msg(S2C::ClientLeft { id: p, reason: LeaveReason::Disconnected(String::new()) }));
            }
            let mut gone: Vec<ChannelId> = old_chans.difference(chans).copied().filter(|c| kept(c)).collect();
            gone.sort_by_key(|c| std::cmp::Reverse(depth(self, *c)));
            let mut new: Vec<ChannelId> = chans.difference(old_chans).copied().filter(|c| kept(c)).collect();
            new.sort_by_key(|c| (depth(self, *c), self.channels.get(c).map(|r| r.info.sort).unwrap_or(0)));
            let shown: Vec<ChannelInfo> = new.iter().filter_map(|c| self.channels.get(c)).map(|r| r.info.clone()).collect();
            if !gone.is_empty() || !shown.is_empty() {
                s.tx.send(Out::Msg(S2C::ChannelsVisible { shown, hidden: gone }));
            }
            let mut came: Vec<ClientId> = people.difference(old_people).copied().collect();
            came.sort();
            for p in came {
                if let Some(x) = self.sessions.get(&p) {
                    s.tx.send(Out::Msg(S2C::ClientJoined(x.info.clone())));
                    if x.game.is_some() && s.client_at_least("1.40.0") {
                        s.tx.send(Out::Msg(S2C::Playing { client: p, game: x.game.clone() }));
                    }
                }
            }
            if limited != old_limited || s.told_limited != *limited {
                told.push((*id, *limited));
                if s.client_at_least("1.33.1") {
                    s.tx.send(Out::Msg(account_state(self, s)));
                }
            }
        }
        for (id, l) in told {
            if let Some(s) = self.sessions.get_mut(&id) {
                s.told_limited = l;
            }
        }
    }

    /// Sends a channel change to the people who see that channel.
    pub fn broadcast_seen(&self, ch: ChannelId, msg: S2C) {
        for s in self.sessions.values().filter(|s| self.sees_channel(s, ch)) {
            s.tx.send(Out::Msg(msg.clone()));
        }
    }

    /// Sends a message only to clients new enough to understand it.
    fn send_if_supported(&self, id: ClientId, min: &str, msg: S2C) {
        if let Some(s) = self.sessions.get(&id) {
            if s.client_at_least(min) {
                s.tx.send(Out::Msg(msg));
            }
        }
    }

    /// The highest talk / join power of some server groups plus a channel group.
    fn join_or_talk(&self, groups: &[GroupId], cg: GroupId, f: impl Fn(&GroupInfo) -> i32) -> i32 {
        groups.iter().chain(std::iter::once(&cg)).filter_map(|g| self.groups.get(g)).map(f).max().unwrap_or(0)
    }

    /// Real talk power (Guest's while limited), ignoring "View as".
    pub fn real_talk_power(&self, s: &Session) -> i32 {
        if self.limited(s) {
            return self.groups.get(&GROUP_GUEST).map(|g| g.talk_power).unwrap_or(0);
        }
        self.join_or_talk(&s.info.server_groups, s.info.channel_group, |g| g.talk_power)
    }

    pub fn talk_power(&self, s: &Session) -> i32 {
        let real = self.real_talk_power(s);
        if let Some(v) = &s.view_as {
            return self.join_or_talk(v, self.settings.default_channel_group, |g| g.talk_power).min(real);
        }
        real
    }

    /// Highest join power of the given server groups plus a channel group.
    pub fn join_power(&self, server_groups: &[GroupId], channel_group: GroupId) -> i32 {
        server_groups
            .iter()
            .chain(std::iter::once(&channel_group))
            .filter_map(|g| self.groups.get(g))
            .map(|g| g.join_power)
            .max()
            .unwrap_or(0)
    }

    pub fn can_talk(&self, s: &Session) -> bool {
        // Nobody to talk to outside a channel.
        if s.info.input_muted || s.info.channel == NO_CHANNEL {
            return false;
        }
        let needed = self.channels.get(&s.info.channel).map(|c| c.info.needed_talk_power).unwrap_or(0);
        s.info.is_talker || self.talk_power(s) >= needed
    }

    fn children(&self, ch: ChannelId) -> Vec<ChannelId> {
        self.channels.values().filter(|c| c.info.parent == Some(ch)).map(|c| c.info.id).collect()
    }

    /// The channel and all of its descendants, deepest first (every channel comes
    /// before its parent). A loop, not recursion: trees can be deep.
    fn subtree(&self, ch: ChannelId) -> Vec<ChannelId> {
        let mut kids: HashMap<ChannelId, Vec<ChannelId>> = HashMap::new();
        for c in self.channels.values() {
            if let Some(p) = c.info.parent {
                kids.entry(p).or_default().push(c.info.id);
            }
        }
        let mut order = vec![ch];
        let mut seen = HashSet::from([ch]);
        let mut i = 0;
        while i < order.len() {
            for &k in kids.get(&order[i]).map(Vec::as_slice).unwrap_or_default() {
                if seen.insert(k) {
                    order.push(k);
                }
            }
            i += 1;
        }
        order.reverse();
        order
    }

    /// Nesting level of a channel: 1 for a top level channel.
    fn depth(&self, ch: ChannelId) -> usize {
        let mut d = 0;
        let mut cur = Some(ch);
        while let Some(c) = cur {
            d += 1;
            if d > MAX_CHANNEL_DEPTH * 4 {
                break;
            }
            cur = self.channels.get(&c).and_then(|c| c.info.parent);
        }
        d
    }

    /// Levels in the tree below and including `ch` (1 = no sub-channels).
    fn height(&self, ch: ChannelId) -> usize {
        let base = self.depth(ch);
        self.subtree(ch).iter().map(|c| self.depth(*c) + 1 - base).max().unwrap_or(1)
    }

    fn clients_in(&self, ch: ChannelId) -> usize {
        self.sessions.values().filter(|s| s.info.channel == ch).count()
    }

    pub fn server_info(&self, srv: &Server) -> ServerInfo {
        let s = &self.settings;
        ServerInfo {
            name: s.name.clone(),
            welcome_message: s.welcome_message.clone(),
            host_message: s.host_message.clone(),
            max_clients: s.max_clients,
            has_password: s.password_hash.is_some(),
            default_server_group: s.default_server_group,
            default_channel_group: s.default_channel_group,
            channel_admin_group: s.channel_admin_group,
            chat_retention_days: s.chat_retention_days,
            version: APP_VERSION.into(),
            platform: std::env::consts::OS.into(),
            created: s.created,
            started: srv.started,
            fingerprint: srv.fingerprint.clone(),
        }
    }
}

impl Server {
    pub fn new(cfg: Config, data_dir: PathBuf, store: Store, identity: KeyPair) -> anyhow::Result<Server> {
        let fingerprint = identity::fingerprint(&identity.public);
        let settings = match store.load_settings()? {
            Some(s) => s,
            None => Self::bootstrap(&store, &data_dir)?,
        };
        let mut groups = BTreeMap::new();
        for g in store.load_groups()? {
            groups.insert(g.id, g);
        }
        // The Server Admin group always holds every permission, including ones added
        // in newer versions.
        if let Some(g) = groups.get_mut(&GROUP_ADMIN) {
            if g.perms != perm::ALL {
                g.perms = perm::ALL;
                store.save_group(g)?;
            }
        }
        let mut channels = BTreeMap::new();
        for c in store.load_channels()? {
            channels.insert(c.info.id, ChannelRec { info: c.info, password_hash: c.password_hash });
        }
        if channels.is_empty() {
            let id = store.next_id("next_channel")?;
            let info = ChannelInfo {
                id,
                parent: None,
                sort: 0,
                name: "Default Channel".into(),
                topic: String::new(),
                description: "This is the default channel.".into(),
                has_password: false,
                max_clients: None,
                kind: ChannelKind::Permanent,
                is_default: true,
                codec_quality: 6,
                needed_talk_power: 0,
                needed_join_power: 0,
                voice_encrypted: true,
            };
            store.save_channel(&StoredChannel { info: info.clone(), password_hash: None })?;
            channels.insert(id, ChannelRec { info, password_hash: None });
        }
        let gifs = crate::gifs::Gifs::new(&cfg);
        let gif_library = crate::gif_library::Library::new(&data_dir);
        let limits = store.preference::<Option<TransferLimits>>("transfer_limits")?.unwrap_or(cfg.transfers);
        anyhow::ensure!(limits.valid(), "Invalid transfer limits");
        let srv = Server {
            state: Mutex::new(State {
                settings,
                channels,
                groups,
                sessions: HashMap::new(),
                pending: HashMap::new(),
                issued: HashMap::new(),
                transfer_limits: limits,
                server_icon: store.preference("server_icon")?,
                // Values saved from the client win; server.toml only provides the default.
                options: store.server_options()?.unwrap_or_default(),
                account_policy: store.account_policy()?,
                hidden: store.hidden_channels()?.into_iter().collect(),
                names: {
                    let people = store.all_clients()?;
                    crate::names::NameIndex::build(people.iter().map(|c| (c.uid.as_str(), c.nickname.as_str(), c.last_seen)))
                },
            file_limits: store.load_file_limits()?.unwrap_or(FileLimits {
                    max_upload_mb: cfg.max_upload_mb,
                    channel_quota_mb: cfg.channel_quota_mb,
                }),
            }),
            store,
            cfg,
            data_dir,
            identity,
            fingerprint,
            started: now_unix(),
            pw: Mutex::new(PasswordWork::default()),
            reserved: Mutex::new(HashMap::new()),
            upload_rate: Rate::new(limits.upload_kib),
            download_rate: Rate::new(limits.download_kib),
            upload_slots: Default::default(),
            download_slots: Default::default(),
            min_client: Mutex::new(MIN_CLIENT_VERSION.to_string()),
            argon_slots: tokio::sync::Semaphore::new(2),
            gifs,
            gif_jobs: tokio::sync::Semaphore::new(6),
            gif_library,
        };
        srv.ensure_admin_key()?;
        Ok(srv)
    }

    fn bootstrap(store: &Store, _dir: &std::path::Path) -> anyhow::Result<StoredSettings> {
        info!("first start: creating default server configuration");
        for g in default_groups() {
            store.save_group(&g)?;
        }
        // Reserve the built-in group ids.
        while store.next_id("next_group")? < 100 {}
        let s = StoredSettings {
            name: "Voxa Server".into(),
            welcome_message: "Welcome to Voxa - non-commercial voice chat.".into(),
            host_message: String::new(),
            max_clients: 64,
            password_hash: None,
            default_server_group: GROUP_NORMAL,
            default_channel_group: GROUP_CHANNEL_GUEST,
            channel_admin_group: GROUP_CHANNEL_ADMIN,
            chat_retention_days: 0,
            created: now_unix(),
        };
        store.save_settings(&s)?;
        Ok(s)
    }

    /// As long as nobody holds the Server Admin group, keep an unused admin privilege
    /// key around and write it to `privilege_key.txt` in the data directory.
    fn ensure_admin_key(&self) -> anyhow::Result<()> {
        let path = self.data_dir.join("privilege_key.txt");
        let has_admin = self.store.all_clients()?.iter().any(|c| c.server_groups.contains(&GROUP_ADMIN));
        if has_admin {
            let _ = std::fs::remove_file(&path);
            return Ok(());
        }
        let key = match self.store.privkey_for_group(GROUP_ADMIN)? {
            Some(k) => k,
            None => {
                let k = new_privilege_key();
                self.store.add_privkey(
                    &k,
                    &PrivKey { group: GROUP_ADMIN, channel: None, description: "Initial admin key".into(), created: now_unix() },
                )?;
                k
            }
        };
        let text = format!(
            "Voxa Server - Server Admin privilege key\r\n\r\n{key}\r\n\r\nConnect with the Voxa client and use Permissions > Use Privilege Key.\r\nThis file is removed once an administrator exists.\r\n"
        );
        std::fs::write(&path, text)?;
        // The key itself is not logged: logs are kept (and shared) long after it is used.
        info!("no Server Admin yet: the admin privilege key is in {}", path.display());
        Ok(())
    }

    fn need(&self, have: u64, bit: u64) -> Res {
        if have & bit == bit {
            Ok(())
        } else {
            let name = perm::NAMES.iter().find(|(b, _)| *b == bit).map(|(_, n)| *n).unwrap_or("permission");
            Err(format!("Insufficient permissions ({name})"))
        }
    }

    fn channel_group_for(&self, st: &State, uid: &str, ch: ChannelId) -> GroupId {
        match self.store.channel_group(uid, ch) {
            Ok(Some(g)) if st.groups.contains_key(&g) => g,
            _ => st.settings.default_channel_group,
        }
    }

    /// Effective permissions of a session for an action scoped to channel `ch`.
    fn perms_in(&self, st: &State, s: &Session, ch: ChannelId) -> u64 {
        // A channel one cannot see gives nothing there; limited people only have Guest's.
        if !st.sees_channel(s, ch) {
            return 0;
        }
        let real = if st.limited(s) {
            st.group_perms(GROUP_GUEST)
        } else {
            let cg = if s.info.channel == ch { s.info.channel_group } else { self.channel_group_for(st, &s.info.uid, ch) };
            st.raw_server_perms(s) | st.group_perms(cg)
        };
        // Viewing as groups: the server's default channel group, not one's own (and never
        // more than one really has there).
        if s.view_as.is_some() {
            return (st.server_perms(s) | st.group_perms(st.settings.default_channel_group)) & real;
        }
        real
    }

    /// The client version a Hello must have, or an `UPDATE_REQUIRED` refusal.
    pub fn check_client_version(&self, version: &str) -> Res {
        if !self.cfg.require_latest_client {
            return Ok(());
        }
        let min = self.min_client.lock().clone();
        if voxa_proto::update::is_newer(&min, version) {
            return Err(format!(
                "{}This server needs Voxa {min} or newer (you have {}). Update Voxa, then connect again.",
                voxa_proto::UPDATE_REQUIRED,
                if version.trim().is_empty() { "an unknown version" } else { version }
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------------ passwords

    /// Runs Argon2 on a blocking thread, a few at a time.
    async fn argon<T: Send + 'static>(&self, f: impl FnOnce() -> T + Send + 'static) -> Res<T> {
        let _slot = self.argon_slots.acquire().await.map_err(|_| "Server is shutting down".to_string())?;
        tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())
    }

    /// Verifies a password before the state is locked; the handler then finds the
    /// result with `pw_verified`. Wrong passwords count against the address.
    async fn verify_ahead(&self, ip: IpAddr, pw: &str, hash: &str) -> Res {
        {
            let w = self.pw.lock();
            if w.is_verified(hash, pw) {
                return Ok(());
            }
            w.check_failures(ip)?;
        }
        let (p, h) = (pw.to_string(), hash.to_string());
        let ok = self.argon(move || verify_password(&p, &h)).await?;
        self.pw.lock().record(ip, hash, pw, ok);
        if !ok {
            warn!("wrong password from {ip}");
        }
        Ok(())
    }

    /// Hashes a password that is about to be set, before the state is locked.
    async fn hash_ahead(&self, change: &PasswordChange) -> Res {
        if let PasswordChange::Set(pw) = change {
            if !pw.is_empty() {
                let p = pw.clone();
                let hash = self.argon(move || hash_password(&p)).await?;
                let mut w = self.pw.lock();
                if w.hashed.len() > 256 {
                    w.hashed.retain(|_, (_, t)| t.elapsed() < VERIFIED_TTL);
                }
                w.hashed.insert(sha256(&[pw.as_bytes()]), (hash, Instant::now()));
            }
        }
        Ok(())
    }

    /// True if `pw` matches `hash`. Only looks up `verify_ahead`'s result (cheap).
    fn pw_verified(&self, pw: &str, hash: &str) -> bool {
        self.pw.lock().is_verified(hash, pw)
    }

    /// The hash of a new password, made ahead by `hash_ahead` (computed here only if
    /// that did not happen).
    fn pw_hash(&self, pw: &str) -> String {
        let ready = self.pw.lock().hashed.remove(&sha256(&[pw.as_bytes()]));
        ready.map(|(h, _)| h).unwrap_or_else(|| hash_password(pw))
    }

    /// Checks the passwords of a Hello before the login takes the state lock.
    pub async fn check_login_passwords(
        &self,
        ip: IpAddr,
        server_password: Option<&str>,
        default_channel: Option<&str>,
        channel_password: Option<&str>,
    ) -> Res {
        let (server_hash, channel_hash) = {
            let st = self.state.lock();
            let ch = default_channel.map(join::parse).filter(|(no, _, _)| !no).and_then(|(_, _, p)| find_channel_by_path(&st, p));
            (st.settings.password_hash.clone(), ch.and_then(|c| st.channels.get(&c)).and_then(|c| c.password_hash.clone()))
        };
        if let Some(h) = &server_hash {
            self.pw.lock().check_failures(ip)?;
            if let Some(p) = server_password {
                self.verify_ahead(ip, p, h).await?;
            }
            if !server_password.is_some_and(|p| self.pw_verified(p, h)) {
                return Err("Invalid server password".into());
            }
        }
        if let (Some(h), Some(p)) = (&channel_hash, channel_password) {
            self.verify_ahead(ip, p, h).await?;
        }
        Ok(())
    }

    /// Does the slow password work of a message before it is handled under the lock.
    pub async fn prepare(&self, me: ClientId, msg: &C2S) -> Res {
        if let Some(p) = self.state.lock().pending.get(&me) {
            p.accepts(msg)?;
        }
        match msg {
            C2S::SwitchChannel { channel, password: Some(pw) } => {
                let (ip, hash) = {
                    let st = self.state.lock();
                    let Some(s) = st.sessions.get(&me) else { return Ok(()) };
                    (s.ip, st.channels.get(channel).and_then(|c| c.password_hash.clone()))
                };
                if let Some(h) = hash {
                    self.verify_ahead(ip, pw, &h).await?;
                }
                Ok(())
            }
            C2S::CreateChannel(e) | C2S::EditChannel { edit: e, .. } => self.hash_ahead(&e.password).await,
            C2S::EditServer(e) => self.hash_ahead(&e.password).await,
            // Accounts (1.25.0+): the password checks and new hashes, before the lock.
            C2S::SignIn { password, .. } | C2S::DisableMfa { password, .. } | C2S::NewRecoveryCodes { password } => {
                self.verify_account_ahead(me, password).await
            }
            C2S::ChangePassword { old, new } => {
                self.verify_account_ahead(me, old).await?;
                self.hash_ahead(&PasswordChange::Set(new.clone())).await
            }
            C2S::CreateAccount { password, .. } | C2S::ResetPassword { password, .. } => self.hash_ahead(&PasswordChange::Set(password.clone())).await,
            _ => Ok(()),
        }
    }

    /// Checks a password against the account of the session's identity ahead of the
    /// handler. Without an account, a dummy hash is checked, so the answer takes as long
    /// (and counts as a wrong try) either way.
    async fn verify_account_ahead(&self, me: ClientId, pw: &str) -> Res {
        static DUMMY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let (ip, uid) = {
            let st = self.state.lock();
            if let Some(s) = st.sessions.get(&me) {
                (s.ip, s.info.uid.clone())
            } else if let Some(p) = st.pending.get(&me) {
                (p.ip, p.uid.clone())
            } else {
                return Err("Disconnected".into());
            }
        };
        let hash = match db(self.store.account(&uid))? {
            Some(a) => a.password_hash,
            None => DUMMY.get_or_init(|| hash_password("voxa-no-account")).clone(),
        };
        self.verify_ahead(ip, pw, &hash).await
    }

    // ------------------------------------------------------------------ login

    #[allow(clippy::too_many_arguments)]
    pub fn login(
        &self,
        uid: String,
        ip: IpAddr,
        hello: C2S,
        tx: Outbox,
        close: Arc<Notify>,
        web: bool,
    ) -> Res<ClientId> {
        let C2S::Hello {
            protocol,
            version,
            platform,
            nickname,
            server_password,
            default_channel,
            default_channel_password,
        } = hello
        else {
            return Err("Expected hello".into());
        };
        if protocol != PROTOCOL_VERSION {
            return Err(format!(
                "Protocol mismatch (server {}, client {protocol}). Please update your client.",
                PROTOCOL_VERSION
            ));
        }
        let mut st = self.state.lock();
        if let Some(h) = &st.settings.password_hash {
            if !server_password.as_deref().map(|p| self.pw_verified(p, h)).unwrap_or(false) {
                return Err("Invalid server password".into());
            }
        }
        // Remember which password hashes were verified, never the supplied passwords.
        let channel_hash = default_channel.as_deref().map(join::parse)
            .and_then(|(_, _, path)| find_channel_by_path(&st, path))
            .and_then(|id| st.channels.get(&id)?.password_hash.clone())
            .filter(|h| default_channel_password.as_deref().is_some_and(|pw| self.pw_verified(pw, h)));
        st.issued.retain(|_, v| v.strong_count() > 0);
        let id = (1..=u16::MAX).find(|i| !st.issued.contains_key(i)).ok_or("No free client slots")?;
        st.issued.insert(id, Arc::downgrade(&close));
        let attempt = PendingLogin {
            uid, ip, tx, web, nickname, version, platform, default_channel, channel_hash,
            server_hash: st.settings.password_hash.clone(),
            started: Instant::now(), budget: (CHAT_BURST, Instant::now()),
        };
        self.admit(&mut st, id, attempt, None)
    }

    /// Recheck access under the same lock that publishes the session. A password
    /// prompt can be open for several minutes; none of these checks is a reservation.
    fn admit(&self, st: &mut State, id: ClientId, attempt: PendingLogin, grant: Option<Grant>) -> Res<ClientId> {
        attempt.check(st)?;
        let uid = attempt.uid.clone();
        let ip = attempt.ip;
        let ban = self.find_ban(Some(&uid), Some(ip));
        let mut record = db(self.store.get_client(&uid))?.unwrap_or_else(|| ClientRecord {
            uid: uid.clone(),
            nickname: String::new(),
            description: String::new(),
            server_groups: vec![st.settings.default_server_group],
            first_seen: now_unix(),
            last_seen: 0,
            connections: 0,
            last_ip: String::new(),
        });
        record.server_groups.retain(|g| st.groups.get(g).map(|g| g.kind == GroupKind::Server).unwrap_or(false));
        if record.server_groups.is_empty() {
            record.server_groups.push(st.settings.default_server_group);
        }
        let group_perms = record.server_groups.iter().fold(0, |a, g| a | st.group_perms(*g));
        // Server administrators cannot be locked out by a ban (e.g. on a shared address).
        if let Some(ban) = ban.filter(|_| group_perms & perm::SERVER_EDIT == 0) {
            let until = ban.expires.map(|e| format!(" (expires in {} min)", (e.saturating_sub(now_unix())) / 60 + 1)).unwrap_or_default();
            return Err(format!("You are banned from this server: {}{until}", ban.reason));
        }
        if st.sessions.len() as u32 >= st.settings.max_clients && group_perms & perm::IGNORE_SERVER_MAXCLIENTS == 0 {
            return Err("The server is full".into());
        }
        let enrolled = db(self.store.account(&uid))?.is_some();
        if enrolled && st.account_policy.mode != AccountMode::Off && grant.is_none() {
            if voxa_proto::update::is_newer(MIN_CLIENT_VERSION, &attempt.version) {
                return Err(format!("{UPDATE_REQUIRED}Update Voxa to {MIN_CLIENT_VERSION} or newer to sign in to your account."));
            }
            attempt.tx.send(Out::Msg(S2C::SignInRequired { uid, server: st.settings.name.clone() }));
            st.pending.insert(id, attempt);
            return Ok(id);
        }
        let PendingLogin { tx, web, nickname, version, platform, default_channel, channel_hash, .. } = attempt;
        let close = tx.close.clone();
        let signed_in = grant.is_some();
        let Grant { mfa, must_change, token } = grant.unwrap_or_default();
        let extra_perms = db(self.store.client_perms(&uid))?;
        let raw_perms = group_perms | extra_perms;
        let limited_now = st.limit_reason_for(enrolled, signed_in && !must_change, mfa, raw_perms).is_some();
        let (view_groups, view_perms) = if limited_now { (vec![GROUP_GUEST], st.group_perms(GROUP_GUEST)) } else { (record.server_groups.clone(), raw_perms) };
        let wanted = sanitize_nick(&nickname);
        let nickname = self.unique_nickname(st, &wanted, &uid);
        let renamed = (nickname != wanted).then(|| wanted.clone());

        // Join options (stay out of channels, invisible), then the channel path.
        let (no_channel, invisible, path) = default_channel.as_deref().map(join::parse).map(|(a, b, p)| (a, b, p.to_string())).unwrap_or((false, false, String::new()));
        let presence = if invisible { Presence::Invisible } else { Presence::Online };
        // Default channel, optionally by path.
        let mut channel = if no_channel { NO_CHANNEL } else { st.default_channel() };
        if let Some(path) = Some(path).filter(|p| !no_channel && !p.trim().is_empty()) {
            if let Some(ch) = find_channel_by_path(&st, &path) {
                let c = &st.channels[&ch];
                let pw_ok = match &c.password_hash {
                    None => true,
                    Some(h) => channel_hash.as_ref() == Some(h) || view_perms & perm::CHANNEL_JOIN_IGNORE_PASSWORD != 0,
                };
                let full = c.info.max_clients.map(|m| st.clients_in(ch) as u32 >= m).unwrap_or(false)
                    && view_perms & perm::CHANNEL_JOIN_IGNORE_MAXCLIENTS == 0;
                let cg = self.channel_group_for(&st, &uid, ch);
                let perms_there = view_perms | if limited_now { 0 } else { st.group_perms(cg) };
                let may_join = perms_there & perm::CHANNEL_JOIN != 0
                    && (perms_there & perm::CHANNEL_JOIN_IGNORE_POWER != 0
                        || if limited_now { st.join_power(&[GROUP_GUEST], GROUP_GUEST) } else { st.join_power(&record.server_groups, cg) } >= c.info.needed_join_power);
                if pw_ok && !full && may_join && !voxa_proto::is_spacer(&c.info.name) && st.channel_visible_to(&view_groups, view_perms, ch) {
                    channel = ch;
                }
            }
        }
        let channel_group = self.channel_group_for(&st, &uid, channel);

        record.nickname = nickname.clone();
        // "Last seen" is shown to everyone (People): invisible people keep the old time.
        if !(invisible && no_channel) {
            record.last_seen = now_unix();
        }
        record.connections += 1;
        record.last_ip = ip.to_string();
        db(self.store.save_client(&record))?;
        st.names.set(&uid, &record.nickname);

        let info = ClientInfo {
            id,
            uid: uid.clone(),
            nickname,
            description: record.description.clone(),
            channel,
            server_groups: record.server_groups.clone(),
            channel_group,
            away: None,
            input_muted: false,
            output_muted: false,
            is_talker: false,
            talk_request: None,
            commander: false,
            streaming: None,
            platform: client_platform(&platform, web),
            version: clean_line(&version, 32),
            connected_at: now_unix(),
        };
        let voice_key: [u8; 32] = crate::secrets::random_bytes();
        let bulk_token: [u8; 32] = crate::secrets::random_bytes();
        let viewer_admin = view_perms & perm::SERVER_EDIT != 0;
        // Channels this person may see (1.25.0+), and the people in them.
        let visible = |c: ChannelId| c == NO_CHANNEL || c == channel || st.channel_visible_to(&view_groups, view_perms, c);
        let welcome = S2C::Welcome {
            your_id: id,
            your_uid: uid.clone(),
            server: st.server_info(self),
            channels: st.channels.values().filter(|c| visible(c.info.id)).map(|c| c.info.clone()).collect(),
            // Invisible people are left out, except for administrators.
            clients: st
                .sessions
                .values()
                .filter(|s| (!s.hidden() || viewer_admin) && visible(s.info.channel))
                .map(|s| s.info.clone())
                .chain(std::iter::once(info.clone()))
                .collect(),
            groups: st.groups.values().cloned().collect(),
            voice: VoiceSetup { key: voice_key, udp_port: self.cfg.port },
            bulk_token,
        };
        let blocks: Vec<String> = db(self.store.preference(&format!("dm-blocks:{uid}")))?;
        tx.send(Out::Msg(welcome));
        if let Some(token) = token {
            tx.send(Out::Msg(S2C::AccountToken(token)));
        }
        if !voxa_proto::update::is_newer("1.40.0", &info.version) {
            tx.send(Out::Msg(S2C::TransferLimits(st.transfer_limits)));
            tx.send(Out::Msg(S2C::ServerIcon(st.server_icon.clone())));
            tx.send(Out::Msg(S2C::DmBlocks(blocks.clone())));
            for other in st.sessions.values().filter(|x| x.game.is_some() && (!x.hidden() || viewer_admin) && visible(x.info.channel)) {
                tx.send(Out::Msg(S2C::Playing { client: other.info.id, game: other.game.clone() }));
            }
        }
        if let Some(w) = &renamed {
            tx.send(Out::Msg(S2C::Notice(format!(
                "The name \"{w}\" belongs to someone else on this server, so you joined as \"{}\". Choose another name with Change nickname.",
                info.nickname
            ))));
        }
        if !voxa_proto::update::is_newer("1.4.0", &info.version) {
            tx.send(Out::Msg(S2C::YourPerms(extra_perms)));
        }
        // Direct messages that arrived while this person was offline.
        if !voxa_proto::update::is_newer("1.18.0", &info.version) {
            match self.store.take_offline(&uid) {
                Ok(mut msgs) if !msgs.is_empty() => {
                    msgs.retain(|m| !blocks.contains(&m.from_uid));
                    if let Err(e) = self.store.keep_delivered_pictures(&uid, &msgs) {
                        warn!("could not keep delivered pictures: {e:#}");
                    }
                    info!("delivering {} offline message(s) to {uid}", msgs.len());
                    tx.send(Out::Msg(S2C::OfflineMessages(msgs)));
                }
                Err(e) => warn!("could not read offline messages: {e:#}"),
                _ => {}
            }
        }
        // Whose cameras are on (Voxa 1.29.0+).
        if !voxa_proto::update::is_newer("1.29.0", &info.version) {
            // Only people the newcomer can see (not invisible people or hidden channels).
            let cams: Vec<(ClientId, CameraInfo)> = st
                .sessions
                .values()
                .filter(|x| (!x.hidden() || viewer_admin) && visible(x.info.channel))
                .filter_map(|x| x.camera.map(|c| (x.info.id, c)))
                .collect();
            tx.send(Out::Msg(S2C::Cameras(cams)));
        }
        // Group chats, then the group messages that arrived while this person was offline.
        if !voxa_proto::update::is_newer("1.27.0", &info.version) {
            let chats = self.store.group_chats_of(&uid).unwrap_or_default();
            let infos: Vec<GroupChatInfo> = chats.iter().map(|(id, rec)| self.group_info(&st, *id, rec)).collect();
            tx.send(Out::Msg(S2C::GroupChats(infos)));
            match self.store.take_group_queue(&uid) {
                Ok(msgs) => {
                    for m in msgs.into_iter().filter(|m| chats.iter().any(|(id, _)| *id == m.group)) {
                        let target = TextTarget::Group(m.group);
                        tx.send(Out::Msg(S2C::Text(ChatMessage { id: 0, target, from: None, from_uid: m.from_uid, from_name: m.from_name, ts: m.ts, text: m.text })));
                    }
                }
                Err(e) => warn!("could not read waiting group messages: {e:#}"),
            }
        }
        // Presences of the people the newcomer can see (busy, and invisible for administrators).
        if !voxa_proto::update::is_newer("1.22.0", &info.version) {
            for s in st.sessions.values().filter(|s| s.presence != Presence::Online && (!s.hidden() || viewer_admin) && visible(s.info.channel)) {
                tx.send(Out::Msg(S2C::ClientPresence { id: s.info.id, presence: s.presence }));
            }
        }
        // Server options and (for Voxa 1.21.0+) a deadline to report the hardware.
        let new_client = !voxa_proto::update::is_newer("1.21.0", &info.version);
        if new_client {
            tx.send(Out::Msg(S2C::ServerOptions(st.options)));
        }
        let hardware_due = (new_client && !web).then(|| Instant::now() + std::time::Duration::from_secs(20));
        // Pictures: everyone online for the newcomer, the newcomer's for everyone else.
        if !voxa_proto::update::is_newer("1.20.0", &info.version) {
            let metas = st
                .sessions
                .values()
                .filter(|s| (!s.hidden() || viewer_admin) && visible(s.info.channel))
                .map(|s| s.info.uid.as_str())
                .chain(std::iter::once(uid.as_str()))
                .filter_map(|u| self.avatar_meta(u))
                .collect::<Vec<_>>();
            tx.send(Out::Msg(S2C::AvatarInfo(metas)));
        }
        let avatar = self.avatar_meta(&uid);
        info!("client {} ({}) connected from {ip} as id {id}{}", info.nickname, uid, if invisible { " (invisible)" } else { "" });
        st.sessions.insert(
            id,
            Session {
                info,
                tx,
                close,
                ip,
                voice: Arc::new(VoiceCipher::new(&voice_key)),
                voice_addr: None,
                replay: ReplayWindow::default(),
                s2c_seq: 0,
                bulk_token,
                bulk_tx: None,
                bulk_frames: Arc::new(AtomicUsize::new(0)),
                camera: None,
                last_camera_key_req: None,
                blocks,
                game: None,
                download_rate: Arc::new(Rate::new(0)),
                upload_rate: Arc::new(Rate::new(0)),
                transfer_prefs: Default::default(),
                transfers_running: Default::default(),
                private_share: None,
                calendar_subs: HashSet::new(),
                invitations: Default::default(),
                polls: Default::default(),
                invite_budget: (MAX_EVENT_INVITEES as f32, Instant::now()),
                view_as: None,
                enrolled,
                signed_in,
                mfa_ok: mfa,
                must_change,
                told_limited: limited_now,
                viewers: HashSet::new(),
                last_keyframe_req: None,
                extra_perms,
                chat_budget: (CHAT_BURST, Instant::now()),
                gif_budget: (GIF_BURST, Instant::now()),
                gif_preview_budget: (GIF_PREVIEW_BURST, Instant::now()),
                gif_ids: HashSet::new(),
                web,
                hardware: Vec::new(),
                hardware_due,
                presence,
            },
        );
        // Which GIF service this server searches (1.35.0+ clients).
        if st.sessions[&id].client_at_least("1.35.0") {
            st.sessions[&id].tx.send(Out::Msg(S2C::GifSearch(self.gifs.provider().map(|p| p.name().to_string()))));
        }
        // Account rules and state, and hidden channels for those who edit channels (1.33.1+).
        if st.sessions[&id].client_at_least("1.33.1") {
            let s = &st.sessions[&id];
            s.tx.send(Out::Msg(S2C::AccountPolicy(self.policy_for_clients(&st))));
            s.tx.send(Out::Msg(self.account_state(&st, s)));
            if st.server_perms(s) & perm::CHANNEL_EDIT != 0 {
                s.tx.send(Out::Msg(S2C::HiddenChannels(st.hidden.iter().map(|(c, g)| (*c, g.clone())).collect())));
            }
        }
        self.restore_invitations(st, id);
        self.restore_poll_invitations(st, id);
        // Everyone who can see the newcomer is told (invisible people stay unseen).
        let joined = st.sessions[&id].info.clone();
        let sub = &st.sessions[&id];
        for s in st.sessions.values().filter(|s| s.info.id != id && st.sees(s, sub)) {
            s.tx.send(Out::Msg(S2C::ClientJoined(joined.clone())));
            if presence != Presence::Online && s.client_at_least("1.22.0") {
                s.tx.send(Out::Msg(S2C::ClientPresence { id, presence }));
            }
            if let Some(meta) = &avatar {
                if s.client_at_least("1.20.0") {
                    s.tx.send(Out::Msg(S2C::AvatarInfo(vec![meta.clone()])));
                }
            }
        }
        Ok(id)
    }

    /// Whether `nick` (or a look-alike) belongs to another identity: someone online, or
    /// someone the server knows who is offline. Your own other sessions do not count.
    fn name_taken(st: &State, nick: &str, uid: &str) -> bool {
        let sk = crate::names::skeleton(nick);
        st.sessions.values().any(|s| s.info.uid != uid && crate::names::skeleton(&s.info.nickname) == sk)
            || st.names.owner_other_than(nick, uid).is_some()
    }

    /// `nick`, or the first free numbered variant ("Name2", "Name3", ...).
    fn unique_nickname(&self, st: &State, nick: &str, uid: &str) -> String {
        if !Self::name_taken(st, nick, uid) {
            return nick.to_string();
        }
        let base: String = nick.chars().take(27).collect();
        (2..).map(|i| format!("{base}{i}")).find(|n| !Self::name_taken(st, n, uid)).unwrap()
    }

    fn find_ban(&self, uid: Option<&str>, ip: Option<IpAddr>) -> Option<BanEntry> {
        let now = now_unix();
        let bans = self.store.bans().ok()?;
        for b in bans {
            if b.expires.map(|e| e <= now).unwrap_or(false) {
                let _ = self.store.remove_ban(b.id);
                continue;
            }
            let uid_hit = matches!((&b.uid, uid), (Some(a), Some(b2)) if a == b2);
            let ip_hit = matches!((&b.ip, ip), (Some(a), Some(i)) if *a == i.to_string());
            if uid_hit || ip_hit {
                return Some(b);
            }
        }
        None
    }

    /// Attaches a bulk connection to the session that received `token`. The connection
    /// must come from the same identity (`uid` from its handshake) as the session, so a
    /// token that leaked is useless to anyone else.
    pub fn attach_bulk(&self, token: &[u8; 32], uid: &str, tx: mpsc::Sender<BulkS2C>, frames: Arc<AtomicUsize>) -> Option<(ClientId, Arc<Notify>)> {
        let mut st = self.state.lock();
        let mut found = None;
        // Compare every token in constant time (no early exit that leaks timing).
        for s in st.sessions.values() {
            if ct_eq(&s.bulk_token, token) {
                found = Some(s.info.id);
            }
        }
        let s = st.sessions.get_mut(&found?)?;
        if s.info.uid != uid {
            warn!("bulk connection for client {} came from another identity ({uid}); refused", s.info.id);
            return None;
        }
        s.bulk_tx = Some(tx);
        s.bulk_frames = frames;
        Some((s.info.id, s.close.clone()))
    }

    /// Detaches a bulk connection, unless the session already has a newer one.
    pub fn detach_bulk(&self, id: ClientId, tx: &mpsc::Sender<BulkS2C>) {
        let mut st = self.state.lock();
        if let Some(s) = st.sessions.get_mut(&id) {
            if s.bulk_tx.as_ref().map(|b| b.same_channel(tx)).unwrap_or(false) {
                s.bulk_tx = None;
                st.end_peer_media(id);
            }
        }
    }

    // ------------------------------------------------------------------ disconnect

    /// Removes a session and tells everyone. Safe to call more than once.
    pub fn remove_session(&self, id: ClientId, reason: LeaveReason) {
        let mut st = self.state.lock();
        if st.pending.remove(&id).is_some() {
            return;
        }
        // Only people who could see them are told they left.
        let told: Vec<ClientId> = match st.sessions.get(&id) {
            Some(sub) => st.sessions.values().filter(|v| v.info.id != id && st.sees(v, sub)).map(|v| v.info.id).collect(),
            None => return,
        };
        st.end_peer_media(id);
        let Some(s) = st.sessions.remove(&id) else { return };
        info!("client {} (id {id}) left: {reason:?}", s.info.nickname);
        for other in st.sessions.values_mut() {
            other.viewers.remove(&id);
        }
        // Someone leaving while invisible keeps the "last seen" time they were last visible.
        if !s.hidden() {
            self.touch_last_seen(&s.info.uid);
        }
        for v in told {
            st.send(v, S2C::ClientLeft { id, reason: reason.clone() });
        }
        let channel_count = st.channels.len();
        self.cleanup_temporary(&mut st, s.info.channel);
        if st.channels.len() != channel_count {
            self.refresh_invitations(&mut st);
        }
    }

    /// Sends a final message, closes the connection and removes the session.
    pub fn kick_session(&self, id: ClientId, reason: LeaveReason) {
        {
            let st = self.state.lock();
            if let Some(s) = st.sessions.get(&id) {
                s.tx.send(Out::Msg(S2C::Kicked(reason.clone())));
                s.tx.send(Out::Close);
                s.close.notify_one();
            }
        }
        self.remove_session(id, reason);
    }

    /// Removes an empty temporary channel, then its parent if that became empty too.
    fn cleanup_temporary(&self, st: &mut State, ch: ChannelId) {
        let mut next = Some(ch);
        while let Some(ch) = next.take() {
            let Some(c) = st.channels.get(&ch) else { return };
            if c.info.kind != ChannelKind::Temporary || st.clients_in(ch) > 0 || !st.children(ch).is_empty() {
                return;
            }
            next = c.info.parent;
            // Told to those who could see it (before it is gone and can't be checked).
            st.broadcast_seen(ch, S2C::ChannelDeleted(ch));
            st.channels.remove(&ch);
            let _ = self.store.delete_channel(ch);
            crate::files::delete_channel_files(&self.data_dir, ch);
        if st.hidden.remove(&ch).is_some() {
            let list: Vec<(ChannelId, Vec<GroupId>)> = st.hidden.iter().map(|(c, g)| (*c, g.clone())).collect();
            let _ = self.store.save_hidden_channels(&list);
        }
        }
    }

    // ------------------------------------------------------------------ dispatch

    pub fn handle(&self, me: ClientId, msg: C2S) {
        let mut st = self.state.lock();
        if st.pending.contains_key(&me) {
            self.handle_pending(&mut st, me, msg);
            return;
        }
        if !st.sessions.contains_key(&me) {
            return;
        }
        let mut kicks = Vec::new();
        // Changes that can show or hide channels and people (1.25.0+): everyone is told what
        // appeared or disappeared for them.
        let before = affects_visibility(&msg).then(|| st.visibility());
        if let Err(e) = self.dispatch(&mut st, me, msg, &mut kicks) {
            st.send(me, S2C::Error(e));
        }
        if let Some(b) = before {
            st.prune_view_as();
            self.prune_media(&mut st);
            st.apply_visibility(b, |st, s| self.account_state(st, s));
            self.refresh_invitations(&mut st);
        }
        drop(st);
        for (id, reason) in kicks {
            self.kick_session(id, reason);
        }
    }

    fn dispatch(&self, st: &mut State, me: ClientId, msg: C2S, kicks: &mut Vec<(ClientId, LeaveReason)>) -> Res {
        // "Channel 0" means "not in a channel": it is not a real channel (and 0 is the
        // server chat's storage slot), so nothing may be read from or written to it.
        if names_no_channel(&msg) {
            return Err("You are not in a channel: join one first".into());
        }
        // A channel one cannot see (1.25.0+) looks like one that does not exist.
        if let Some(ch) = named_channel(&msg).filter(|c| *c != NO_CHANNEL) {
            if let Some(s) = st.sessions.get(&me) {
                if !st.sees_channel(s, ch) {
                    return Err("Channel not found".into());
                }
            }
        }
        // Invisible people look offline: acting on them must look the same as on nobody.
        if let Some(t) = names_client(&msg) {
            if let (Some(a), Some(b)) = (st.sessions.get(&me), st.sessions.get(&t)) {
                if !st.sees(a, b) {
                    return Err("Client not found".into());
                }
            }
        }
        match msg {
            C2S::Hello { .. } | C2S::AttachBulk(_) => Err("Unexpected message".into()),
            C2S::Ping(t) => {
                st.send(me, S2C::Pong(t));
                Ok(())
            }
            C2S::Disconnect(_) => Ok(()),
            C2S::UpdateSelf(u) => self.update_self(st, me, u),
            // Channel "0": leave your channel and stay on the server.
            C2S::SwitchChannel { channel: NO_CHANNEL, .. } => {
                self.move_client(st, me, NO_CHANNEL, None);
                Ok(())
            }
            C2S::SwitchChannel { channel, password } => {
                self.check_join(st, me, channel, password.as_deref())?;
                self.move_client(st, me, channel, None);
                Ok(())
            }
            C2S::CreateChannel(edit) => self.create_channel(st, me, edit),
            C2S::EditChannel { id, edit } => self.edit_channel(st, me, id, edit),
            C2S::DeleteChannel { id, force } => self.delete_channel(st, me, id, force),
            C2S::SendText { target, text } => self.send_text(st, me, target, text),
            C2S::FetchHistory { target, before, limit } => self.fetch_history(st, me, target, before, limit),
            C2S::DeleteMessage { target, id } => self.delete_message(st, me, target, id),
            C2S::Poke { target, message } => {
                st.spend_chat(me)?;
                let s = st.session(me)?;
                self.need(st.server_perms(s), perm::CLIENT_POKE)?;
                let name = s.info.nickname.clone();
                st.session(target)?;
                st.send(target, S2C::Poked { from: me, from_name: name, message: clean_text(&message, 500) });
                Ok(())
            }
            C2S::Kick { target, from_server, reason } => {
                let s = st.session(me)?;
                let t = st.session(target)?;
                let by = s.info.nickname.clone();
                self.check_outranks(st, s, t)?;
                let reason = clean_line(&reason, 200);
                if from_server {
                    self.need(st.server_perms(s), perm::CLIENT_KICK_SERVER)?;
                    kicks.push((target, LeaveReason::Kicked { by, reason }));
                } else {
                    if t.info.channel == NO_CHANNEL {
                        return Err("This person is not in a channel".into());
                    }
                    self.need(self.perms_in(st, s, t.info.channel), perm::CLIENT_KICK_CHANNEL)?;
                    let def = st.default_channel();
                    if t.info.channel == def {
                        return Err("Client is already in the default channel".into());
                    }
                    st.send(target, S2C::Notice(format!("You were kicked from the channel by {by}: {reason}")));
                    self.move_client(st, target, def, Some(by));
                }
                Ok(())
            }
            C2S::MoveClient { target, channel } => {
                let s = st.session(me)?;
                self.need(st.server_perms(s), perm::CLIENT_MOVE)?;
                let t = st.session(target)?;
                self.check_outranks(st, s, t)?;
                let c = st.channels.get(&channel).ok_or("Channel not found")?;
                if voxa_proto::is_spacer(&c.info.name) {
                    return Err("Nobody can be moved into a separator".into());
                }
                let by = s.info.nickname.clone();
                self.move_client(st, target, channel, Some(by));
                Ok(())
            }
            C2S::Ban { target, duration_secs, reason } => self.ban(st, me, target, duration_secs, reason, kicks),
            C2S::BanList => {
                self.need(st.server_perms(st.session(me)?), perm::BAN_LIST)?;
                self.send_ban_list(st, me)
            }
            C2S::Unban(id) => {
                self.need(st.server_perms(st.session(me)?), perm::BAN_LIST)?;
                db(self.store.remove_ban(id))?;
                self.send_ban_list(st, me)
            }
            C2S::SetTalker { target, talker } => {
                let s = st.session(me)?;
                let t = st.session(target)?;
                self.need(self.perms_in(st, s, t.info.channel), perm::TALK_POWER_GRANT)?;
                if target != me {
                    self.check_outranks(st, s, t)?;
                }
                let t = st.sessions.get_mut(&target).unwrap();
                t.info.is_talker = talker;
                t.info.talk_request = None;
                st.broadcast_client(target);
                Ok(())
            }
            C2S::EditClientDescription { target, description } => {
                let s = st.session(me)?;
                if target != me {
                    self.need(st.server_perms(s), perm::CLIENT_DESCRIPTION_EDIT)?;
                    self.check_outranks(st, s, st.session(target)?)?;
                }
                let t = st.sessions.get_mut(&target).ok_or("Client not found")?;
                t.info.description = clean_text(&description, 200);
                let uid = t.info.uid.clone();
                let d = t.info.description.clone();
                if let Ok(Some(mut r)) = self.store.get_client(&uid) {
                    r.description = d;
                    let _ = self.store.save_client(&r);
                }
                st.broadcast_client(target);
                Ok(())
            }
            C2S::EditServer(e) => self.edit_server(st, me, e),
            C2S::CreateGroup { kind, name, copy_from } => {
                let mine = st.server_perms(st.session(me)?);
                self.need(mine, perm::GROUP_MANAGE)?;
                if copy_from.and_then(|g| st.groups.get(&g)).map(|g| g.perms & !mine != 0).unwrap_or(false) {
                    return Err("You cannot copy a group with permissions you do not have".into());
                }
                let name = clean_line(&name, 40);
                if name.is_empty() {
                    return Err("Group name required".into());
                }
                // Without a template, new server groups start like the default group so their
                // members can still join channels and chat.
                let template = copy_from.or((kind == GroupKind::Server).then_some(st.settings.default_server_group));
                let (perms, tp, jp) =
                    template.and_then(|g| st.groups.get(&g)).map(|g| (g.perms, g.talk_power, g.join_power)).unwrap_or((0, 0, 0));
                let g = GroupInfo {
                    id: db(self.store.next_id("next_group"))?,
                    kind,
                    name,
                    perms,
                    talk_power: tp,
                    join_power: jp,
                    sort: 50,
                    builtin: false,
                    show_name: false,
                };
                db(self.store.save_group(&g))?;
                st.groups.insert(g.id, g);
                st.broadcast(S2C::GroupsUpdated(st.groups.values().cloned().collect()));
                Ok(())
            }
            C2S::EditGroup(mut g) => {
                let s = st.session(me)?;
                let mine = st.server_perms(s);
                self.need(mine, perm::GROUP_MANAGE)?;
                let old = st.groups.get(&g.id).ok_or("Group not found")?.clone();
                g.kind = old.kind;
                g.builtin = old.builtin;
                g.name = clean_line(&g.name, 40);
                if g.name.is_empty() {
                    return Err("Group name required".into());
                }
                if old.id == GROUP_ADMIN {
                    g.perms = perm::ALL;
                }
                // Groups ranked above me (holding permissions I lack) are not mine to change,
                // and nobody can hand out permissions they do not have themselves.
                if old.perms & !mine != 0 {
                    return Err("You cannot edit a group that has permissions you do not have".into());
                }
                if g.perms & !mine != 0 {
                    return Err("You cannot grant permissions you do not have".into());
                }
                // Talk / join power can be raised only up to my own.
                if mine != perm::ALL {
                    let my_talk = st.talk_power(s);
                    let real_join = if st.limited(s) {
                        st.join_power(&[GROUP_GUEST], GROUP_GUEST)
                    } else {
                        st.join_power(&s.info.server_groups, s.info.channel_group)
                    };
                    let my_join = match &s.view_as {
                        Some(v) => st.join_power(v, st.settings.default_channel_group).min(real_join),
                        None => real_join,
                    };
                    if (g.talk_power > old.talk_power && g.talk_power > my_talk) || (g.join_power > old.join_power && g.join_power > my_join) {
                        return Err("You cannot give a group more talk or join power than you have".into());
                    }
                }
                db(self.store.save_group(&g))?;
                st.groups.insert(g.id, g);
                st.broadcast(S2C::GroupsUpdated(st.groups.values().cloned().collect()));
                Ok(())
            }
            C2S::DeleteGroup(id) => self.delete_group(st, me, id),
            C2S::GroupMembers(g) => {
                let s = st.session(me)?;
                let p = st.server_perms(s);
                if p & (perm::GROUP_MANAGE | perm::GROUP_ASSIGN_SERVER) == 0 {
                    return Err("Insufficient permissions".into());
                }
                let group = st.groups.get(&g).ok_or("Group not found")?;
                // Invisible people count as offline, unless the asker may see them.
                let online: HashSet<&str> = st.sessions.values().filter(|x| st.sees(s, x)).map(|x| x.info.uid.as_str()).collect();
                let members = match group.kind {
                    GroupKind::Server => db(self.store.all_clients())?
                        .into_iter()
                        .filter(|c| c.server_groups.contains(&g))
                        .map(|c| GroupMember { online: online.contains(c.uid.as_str()), uid: c.uid, name: c.nickname })
                        .collect(),
                    GroupKind::Channel => {
                        let mut v = Vec::new();
                        for (uid, ch) in db(self.store.channel_group_members(g))? {
                            // Not in channels hidden from the asker (they would show its name).
                            if !st.sees_channel(s, ch) {
                                continue;
                            }
                            let nick = self.store.get_client(&uid).ok().flatten().map(|c| c.nickname).unwrap_or_default();
                            let cname = st.channels.get(&ch).map(|c| c.info.name.clone()).unwrap_or_default();
                            v.push(GroupMember { online: online.contains(uid.as_str()), uid, name: format!("{nick} ({cname})") });
                        }
                        v
                    }
                };
                st.send(me, S2C::GroupMembers { group: g, members });
                Ok(())
            }
            C2S::SetServerGroup { uid, group, add } => self.set_server_group(st, me, &uid, group, add),
            C2S::SetChannelGroup { uid, channel, group } => self.set_channel_group(st, me, &uid, channel, group),
            C2S::CreatePrivilegeKey { group, channel, description } => {
                let s = st.session(me)?;
                let mine = st.server_perms(s);
                self.need(mine, perm::PRIVILEGE_KEY_CREATE)?;
                let g = st.groups.get(&group).ok_or("Group not found")?;
                if g.perms & !mine != 0 {
                    return Err("You cannot create keys for groups with more permissions than you".into());
                }
                if g.kind == GroupKind::Channel && channel.map(|c| !st.channels.contains_key(&c)).unwrap_or(true) {
                    return Err("A channel is required for channel group keys".into());
                }
                let key = new_privilege_key();
                db(self.store.add_privkey(
                    &key,
                    &PrivKey {
                        group,
                        channel: if g.kind == GroupKind::Channel { channel } else { None },
                        description: clean_line(&description, 100),
                        created: now_unix(),
                    },
                ))?;
                st.send(me, S2C::PrivilegeKeyCreated(key));
                Ok(())
            }
            C2S::UsePrivilegeKey(key) => {
                let pk = db(self.store.take_privkey(key.trim()))?.ok_or("Invalid privilege key")?;
                let g = st.groups.get(&pk.group).cloned().ok_or("The group of this key no longer exists")?;
                let uid = st.session(me)?.info.uid.clone();
                match (g.kind, pk.channel) {
                    (GroupKind::Server, _) => self.apply_server_group(st, &uid, g.id, true)?,
                    (GroupKind::Channel, Some(ch)) => self.apply_channel_group(st, &uid, ch, g.id)?,
                    _ => return Err("Invalid privilege key".into()),
                }
                st.send(me, S2C::Notice(format!("Privilege key used. You are now a member of \"{}\".", g.name)));
                if g.id == GROUP_ADMIN {
                    let _ = std::fs::remove_file(self.data_dir.join("privilege_key.txt"));
                }
                Ok(())
            }
            C2S::FileList { channel, path } => {
                let s = st.session(me)?;
                self.need(self.perms_in(st, s, channel), perm::FILE_BROWSE)?;
                if !st.channels.contains_key(&channel) {
                    return Err("Channel not found".into());
                }
                let entries = crate::files::list(&self.data_dir, channel, &path)?;
                st.send(me, S2C::FileList { channel, path, entries });
                Ok(())
            }
            C2S::FileDelete { channel, path } => {
                let s = st.session(me)?;
                self.need(self.perms_in(st, s, channel), perm::FILE_DELETE)?;
                crate::files::delete(&self.data_dir, channel, &path)?;
                Ok(())
            }
            C2S::FileMkdir { channel, path } => {
                let s = st.session(me)?;
                self.need(self.perms_in(st, s, channel), perm::FILE_UPLOAD)?;
                crate::files::mkdir(&self.data_dir, channel, &path)?;
                Ok(())
            }
            C2S::StartStream(mut info) => {
                let s = st.session(me)?;
                if s.info.channel == NO_CHANNEL {
                    return Err("Join a channel to share your screen".into());
                }
                self.need(self.perms_in(st, s, s.info.channel), perm::SCREEN_SHARE)?;
                info.title = clean_line(&info.title, 80);
                info.fps = info.fps.clamp(1, 60);
                let s = st.sessions.get_mut(&me).unwrap();
                s.info.streaming = Some(info);
                s.viewers.clear();
                st.broadcast_client(me);
                Ok(())
            }
            C2S::StopStream => {
                let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
                s.info.streaming = None;
                s.viewers.clear();
                st.broadcast_client(me);
                Ok(())
            }
            C2S::StartCamera(info) => {
                let s = st.session(me)?;
                if s.web {
                    return Err("The web page cannot turn on a camera".into());
                }
                if s.info.channel == NO_CHANNEL {
                    return Err("Join a channel to turn on your camera".into());
                }
                self.need(self.perms_in(st, s, s.info.channel), perm::SCREEN_SHARE)?;
                if !info.valid() {
                    return Err("Camera pictures can be at most 1280 x 720 (or 720 x 1280) at 30 fps".into());
                }
                st.sessions.get_mut(&me).unwrap().camera = Some(info);
                info!("{} turned their camera on ({}x{} at {} fps)", st.sessions[&me].info.nickname, info.width, info.height, info.fps);
                self.camera_changed(st, me);
                Ok(())
            }
            C2S::StopCamera => {
                if st.sessions.get_mut(&me).and_then(|s| s.camera.take()).is_some() {
                    self.camera_changed(st, me);
                }
                Ok(())
            }
            C2S::GetCalendar(ch) if ch == SERVER_CALENDAR => {
                let s = st.session(me)?;
                if !s.client_at_least("1.31.0") {
                    return Err("Update Voxa to see the server calendar".into());
                }
                self.need(st.server_perms(s), perm::CALENDAR_VIEW)?;
                st.sessions.get_mut(&me).unwrap().calendar_subs.insert(ch);
                let msg = self.server_calendar_msg(st, me)?;
                st.send(me, msg);
                Ok(())
            }
            C2S::GetCalendar(ch) => {
                let s = st.session(me)?;
                if !st.channels.contains_key(&ch) {
                    return Err("Channel not found".into());
                }
                self.need(self.perms_in(st, s, ch), perm::CALENDAR_VIEW)?;
                // Not (or no longer) in the channel: nothing to send, and no error either (a
                // request made just before switching channels arrives after the switch).
                if self.calendar_reach(st, s, ch).is_err() {
                    return Ok(());
                }
                let cal = db(self.store.calendar(ch))?;
                st.sessions.get_mut(&me).unwrap().calendar_subs.insert(ch);
                st.send(me, S2C::Calendar { channel: ch, calendars: cal.calendars, events: cal.events });
                Ok(())
            }
            C2S::CreateCalendar { channel, name } => self.calendar_edit(st, me, channel, perm::CALENDAR_MANAGE, |cal, _, _| {
                let name = clean_line(&name, 40);
                if name.is_empty() {
                    return Err("A calendar needs a name".into());
                }
                if cal.calendars.len() >= MAX_CALENDARS {
                    return Err(format!("A channel can have at most {MAX_CALENDARS} calendars"));
                }
                cal.next_id += 1;
                cal.calendars.push(CalendarInfo { id: cal.next_id, name });
                Ok(())
            }),
            C2S::RenameCalendar { channel, id, name } => self.calendar_edit(st, me, channel, perm::CALENDAR_MANAGE, |cal, _, _| {
                let name = clean_line(&name, 40);
                if name.is_empty() {
                    return Err("A calendar needs a name".into());
                }
                cal.calendars.iter_mut().find(|c| c.id == id).ok_or("Calendar not found")?.name = name;
                Ok(())
            }),
            C2S::DeleteCalendar { channel, id } => self.calendar_edit(st, me, channel, perm::CALENDAR_MANAGE, |cal, _, _| {
                let before = cal.calendars.len();
                cal.calendars.retain(|c| c.id != id);
                if cal.calendars.len() == before {
                    return Err("Calendar not found".into());
                }
                cal.events.retain(|e| e.calendar != id);
                Ok(())
            }),
            C2S::SaveEvent { channel, event } => self.arrange(st, me, channel, invitations::Event::Save(event, None), Vec::new()),
            C2S::SaveServerEvent { event, meet } => self.arrange(st, me, SERVER_CALENDAR, invitations::Event::Save(event, meet), Vec::new()),
            C2S::SaveEventWithInvites { channel, event, meet, invitees } => {
                self.arrange(st, me, channel, invitations::Event::Save(event, meet), invitees)
            }
            C2S::InviteToEvent { channel, id, invitees } => self.arrange(st, me, channel, invitations::Event::Existing(id), invitees),
            C2S::DismissEventInvite { channel, id } => self.dismiss_invitation(st, me, channel, id),
            C2S::CreatePoll { channel, poll, invitees } => self.create_poll(st, me, channel, poll, invitees),
            C2S::VotePoll { channel, id, options } => self.vote_poll(st, me, channel, id, options),
            C2S::ClosePoll { channel, id } => self.close_poll(st, me, channel, id),
            C2S::InviteToPoll { channel, id, invitees } => self.invite_to_poll(st, me, channel, id, invitees),
            C2S::DismissPollInvite { channel, id } => self.dismiss_poll_invitation(st, me, channel, id),
            C2S::GetPollVoters { channel, id } => self.poll_voters(st, me, channel, id),
            C2S::DeleteEvent { channel, id } => self.calendar_edit(st, me, channel, perm::CALENDAR_EVENTS, |cal, _, _| {
                let before = cal.events.len();
                cal.events.retain(|e| e.id != id);
                if cal.events.len() == before {
                    return Err("Event not found".into());
                }
                Ok(())
            }),
            C2S::AnswerEvent { channel, id, answer } => self.calendar_edit(st, me, channel, perm::CALENDAR_RSVP, |cal, uid, name| {
                let e = cal.events.iter_mut().find(|e| e.id == id).ok_or("Event not found")?;
                if e.ends_at() <= now_unix() {
                    return Err("This event is over".into());
                }
                e.rsvps.retain(|r| r.uid != uid);
                if let Some(answer) = answer {
                    if answer == RsvpAnswer::Going && e.max_people.is_some_and(|m| e.going() >= m as usize) {
                        return Err("This event is full".into());
                    }
                    e.rsvps.push(Rsvp { uid: uid.to_string(), name: name.to_string(), answer });
                }
                Ok(())
            }),
            C2S::ForgetClient(uid) => self.forget_client(st, me, uid),
            C2S::ViewAs(groups) => self.view_as(st, me, groups),
            msg @ (C2S::SetChannelHidden { .. }
            | C2S::SetAccountPolicy(_)
            | C2S::CreateAccount { .. }
            | C2S::SignIn { .. }
            | C2S::ResumeAccount(_)
            | C2S::SignOut(_)
            | C2S::ChangePassword { .. }
            | C2S::StartMfa
            | C2S::ConfirmMfa(_)
            | C2S::DisableMfa { .. }
            | C2S::NewRecoveryCodes { .. }
            | C2S::ResetPassword { .. }
            | C2S::ResetAccount { .. }) => self.dispatch_accounts(st, me, msg),
            // Handled in their own task (net.rs); the web page sends them like this.
            C2S::SearchGifs { .. } | C2S::SendGif { .. } | C2S::SendGifTo { .. } | C2S::ServerGifs { .. } | C2S::RemoveServerGif(_) => Err("GIFs are not available here".into()),
            C2S::ClearChat(target) => {
                let s = st.session(me)?;
                let ch = match target {
                    TextTarget::Server => {
                        self.need(st.server_perms(s), perm::CHAT_CLEAR)?;
                        SERVER_CHAT_CHANNEL
                    }
                    TextTarget::Channel(ch) => {
                        if !st.channels.contains_key(&ch) {
                            return Err("Channel not found".into());
                        }
                        self.need(self.perms_in(st, s, ch), perm::CHAT_CLEAR)?;
                        ch
                    }
                    TextTarget::Private(_) | TextTarget::Group(_) => return Err("Private conversations are not stored".into()),
                };
                let by = s.info.nickname.clone();
                let n = db(self.store.clear_chat(ch))?;
                self.polls_gone(st, |i| i.channel == ch);
                let _ = self.store.clear_pins(ch);
                let imgs = self.store.delete_images_where(|m| m.ch == Some(ch)).unwrap_or(0);
                info!("{by} cleared the chat history of {target:?} ({n} messages, {imgs} images)");
                let ids: Vec<ClientId> = st
                    .sessions
                    .values()
                    .filter(|x| matches!(target, TextTarget::Server) || x.info.channel == ch)
                    .map(|x| x.info.id)
                    .collect();
                for id in ids {
                    st.send_if_supported(id, "1.4.0", S2C::ChatCleared { target, by: by.clone() });
                }
                Ok(())
            }
            C2S::GetClientPerms(uid) => {
                self.need(st.server_perms(st.session(me)?), perm::GROUP_MANAGE)?;
                let perms = db(self.store.client_perms(&uid))?;
                st.send(me, S2C::ClientPerms { uid, perms });
                Ok(())
            }
            C2S::SetClientPerms { uid, perms } => {
                let s = st.session(me)?;
                let mine = st.server_perms(s);
                self.need(mine, perm::GROUP_MANAGE)?;
                let perms = perms & perm::ALL;
                let old = db(self.store.client_perms(&uid))?;
                // Nobody can hand out (or take away) permissions they do not have themselves.
                if (perms ^ old) & !mine != 0 {
                    return Err("You cannot change permissions you do not have".into());
                }
                if db(self.store.get_client(&uid))?.is_none() {
                    return Err("Unknown client".into());
                }
                if uid != s.info.uid {
                    Self::outranks(mine, self.perms_of_uid(st, &uid))?;
                }
                db(self.store.set_client_perms(&uid, perms))?;
                let by = s.info.nickname.clone();
                let affected: Vec<ClientId> = st.sessions.values().filter(|x| x.info.uid == uid).map(|x| x.info.id).collect();
                for id in affected {
                    st.sessions.get_mut(&id).unwrap().extra_perms = perms;
                    st.send_if_supported(id, "1.4.0", S2C::YourPerms(perms));
                    st.send(id, S2C::Notice(format!("{by} changed your permissions")));
                }
                info!("{by} set personal permissions of {uid} to {perms:#x}");
                st.send(me, S2C::ClientPerms { uid, perms });
                Ok(())
            }
            C2S::CloneChannel { source, name, with_children } => self.clone_channel(st, me, source, name, with_children),
            C2S::PinMessage { target, id, pin } => self.pin_message(st, me, target, id, pin),
            C2S::GetPins(target) => self.get_pins(st, me, target),
            C2S::GetPeople => {
                let s = st.session(me)?;
                if s.client_at_least("1.18.0") {
                    let clients = db(self.store.all_clients())?;
                    let avatars: Vec<AvatarMeta> =
                        if s.client_at_least("1.20.0") { clients.iter().filter_map(|c| self.avatar_meta(&c.uid)).collect() } else { Vec::new() };
                    let people = clients.into_iter().map(|c| Person { uid: c.uid, nickname: c.nickname, last_seen: c.last_seen }).collect();
                    st.send(me, S2C::People(people));
                    if !avatars.is_empty() {
                        st.send(me, S2C::AvatarInfo(avatars));
                    }
                }
                Ok(())
            }
            C2S::SendOffline { to_uid, text } => self.send_offline(st, me, to_uid, text),
            C2S::EditMessage { target, id, text } => self.edit_message(st, me, target, id, text),
            C2S::SetAvatar { color, image } => self.set_avatar(st, me, color, image),
            C2S::GetAvatar(uid) => {
                if uid.len() > 64 {
                    return Err("Unknown user".into());
                }
                if let Some(a) = db(self.store.avatar(&uid))? {
                    st.send_if_supported(me, "1.20.0", S2C::AvatarInfo(vec![AvatarMeta { uid: uid.clone(), color: a.color, image: a.hash }]));
                    if !a.image.is_empty() {
                        st.send_if_supported(me, "1.20.0", S2C::AvatarImage { uid, image: a.hash, data: a.image });
                    }
                }
                Ok(())
            }
            C2S::ClearAvatar(uid) => self.clear_avatar(st, me, uid),
            C2S::SetServerOptions(o) => {
                let s = st.session(me)?;
                self.need(st.server_perms(s), perm::SERVER_EDIT)?;
                let o = ServerOptions { auto_away_minutes: o.auto_away_minutes.min(MAX_AUTO_AWAY_MINUTES) };
                db(self.store.save_server_options(&o))?;
                info!("{} set auto-away to {} min", s.info.nickname, o.auto_away_minutes);
                st.options = o;
                let ids: Vec<ClientId> = st.sessions.keys().copied().collect();
                for c in ids {
                    st.send_if_supported(c, "1.21.0", S2C::ServerOptions(o));
                }
                Ok(())
            }
            C2S::Hardware(tokens) => self.set_hardware(st, me, tokens, kicks),
            C2S::SetPresence(p) => self.set_presence(st, me, p),
            C2S::CreateGroupChat { name, members } => self.create_group_chat(st, me, name, members),
            C2S::InviteToGroupChat { id, uids } => self.invite_to_group_chat(st, me, id, uids),
            C2S::RenameGroupChat { id, name } => self.rename_group_chat(st, me, id, name),
            C2S::LeaveGroupChat(id) => self.leave_group_chat(st, me, id),
            C2S::BanWith { target, uid, ip, hardware, duration_secs, reason } => self.ban_with(st, me, target, [uid, ip, hardware], duration_secs, reason, kicks),
            C2S::GetFileLimits => {
                st.send(me, S2C::FileLimits(st.file_limits));
                Ok(())
            }
            C2S::SetTransferLimits(limits) => self.set_transfer_limits(st, me, limits),
            C2S::ClientTransferLimits(prefs) => {
                if !prefs.valid() {
                    return Err("Invalid transfer limits".into());
                }
                let s = st.sessions.get_mut(&me).ok_or("Disconnected")?;
                s.upload_rate.set(prefs.upload_kib);
                s.download_rate.set(prefs.download_kib);
                s.transfer_prefs = prefs;
                Ok(())
            }
            C2S::SetGame(game) => self.set_game(st, me, game),
            C2S::SetServerIcon(image) => self.set_icon(st, me, image),
            C2S::BlockDm { uid, block } => self.block_dm(st, me, uid, block),
            C2S::OfferMedia { to, stream, camera } => self.offer_media(st, me, to, stream, camera),
            C2S::AnswerMedia { from, stream, accept } => self.answer_media(st, me, from, stream, accept),
            C2S::EndMedia { peer, stream } => {
                st.end_media(me, peer, stream);
                st.end_media(peer, me, stream);
                Ok(())
            }
            C2S::SetFileLimits(l) => {
                self.need(st.server_perms(st.session(me)?), perm::SERVER_EDIT)?;
                db(self.store.save_file_limits(&l))?;
                st.file_limits = l;
                info!("file limits changed: max upload {} MB, channel quota {} MB (0 = unlimited)", l.max_upload_mb, l.channel_quota_mb);
                st.send(me, S2C::FileLimits(l));
                Ok(())
            }
            C2S::WatchStream { streamer, watch } => {
                let my_channel = st.session(me)?.info.channel;
                let t = st.sessions.get_mut(&streamer).ok_or("Client not found")?;
                if watch {
                    if t.info.streaming.is_none() {
                        return Err("This client is not sharing their screen".into());
                    }
                    if t.info.channel != my_channel || my_channel == NO_CHANNEL {
                        return Err("You can only watch streams in your own channel".into());
                    }
                    t.viewers.insert(me);
                    if let Some(b) = &t.bulk_tx {
                        let _ = b.try_send(BulkS2C::KeyframeRequested);
                    }
                } else {
                    t.viewers.remove(&me);
                }
                Ok(())
            }
        }
    }

    /// Prevents lower ranked clients from acting on server administrators.
    /// Kicks, bans and moves only work on people who rank at most as high as the actor:
    /// nobody with server-wide permissions the actor lacks (e.g. a moderator cannot ban
    /// an administrator, even with "edit server" rights).
    fn check_outranks(&self, st: &State, actor: &Session, target: &Session) -> Res {
        Self::outranks(st.server_perms(actor), st.raw_server_perms(target))
    }

    fn outranks(actor: u64, target: u64) -> Res {
        if target & !actor != 0 {
            return Err("You cannot do that to someone with permissions you do not have".into());
        }
        Ok(())
    }

    // ------------------------------------------------------------------ self

    fn update_self(&self, st: &mut State, me: ClientId, u: SelfUpdate) -> Res {
        if let Some(n) = &u.nickname {
            let n = sanitize_nick(n);
            if n.is_empty() {
                return Err("Invalid nickname".into());
            }
            let uid = st.session(me)?.info.uid.clone();
            if Self::name_taken(st, &n, &uid) {
                return Err(format!("\"{n}\" (or a name that looks like it) belongs to someone else on this server. Choose another nickname."));
            }
        }
        if u.commander == Some(true) {
            let s = st.session(me)?;
            self.need(self.perms_in(st, s, s.info.channel), perm::CHANNEL_COMMANDER)?;
        }
        if let Some(n) = &u.nickname {
            let uid = st.session(me)?.info.uid.clone();
            st.names.set(&uid, &sanitize_nick(n));
        }
        let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
        if let Some(n) = u.nickname {
            s.info.nickname = sanitize_nick(&n);
            if let Ok(Some(mut r)) = self.store.get_client(&s.info.uid) {
                r.nickname = s.info.nickname.clone();
                let _ = self.store.save_client(&r);
            }
        }
        if let Some(d) = u.description {
            s.info.description = clean_text(&d, 200);
        }
        if let Some(a) = u.away {
            s.info.away = a.map(|m| clean_line(&m, 80));
        }
        if let Some(m) = u.input_muted {
            s.info.input_muted = m;
        }
        if let Some(m) = u.output_muted {
            s.info.output_muted = m;
        }
        if let Some(r) = u.talk_request {
            s.info.talk_request = r.map(|m| clean_line(&m, 80));
        }
        if let Some(c) = u.commander {
            s.info.commander = c;
        }
        st.broadcast_client(me);
        Ok(())
    }

    // ------------------------------------------------------------------ channels

    fn check_join(&self, st: &State, me: ClientId, ch: ChannelId, password: Option<&str>) -> Res {
        let s = st.session(me)?;
        let c = st.channels.get(&ch).ok_or("Channel not found")?;
        if s.info.channel == ch {
            return Ok(());
        }
        if voxa_proto::is_spacer(&c.info.name) {
            return Err("This is a separator, not a channel: nobody can join it".into());
        }
        let p = self.perms_in(st, s, ch);
        if p & perm::CHANNEL_JOIN == 0 {
            return Err("Your group is not allowed to join channels".into());
        }
        if c.info.needed_join_power > 0 && p & perm::CHANNEL_JOIN_IGNORE_POWER == 0 {
            let cg = self.channel_group_for(st, &s.info.uid, ch);
            let real_join = if st.limited(s) {
                st.join_power(&[GROUP_GUEST], GROUP_GUEST)
            } else {
                st.join_power(&s.info.server_groups, cg)
            };
            let have = match &s.view_as {
                Some(v) => st.join_power(v, st.settings.default_channel_group).min(real_join),
                None => real_join,
            };
            if have < c.info.needed_join_power {
                return Err(format!(
                    "Your group cannot join \"{}\" (needs join power {}, you have {have})",
                    c.info.name, c.info.needed_join_power
                ));
            }
        }
        if let Some(h) = &c.password_hash {
            if p & perm::CHANNEL_JOIN_IGNORE_PASSWORD == 0 && !password.map(|pw| self.pw_verified(pw, h)).unwrap_or(false) {
                return Err("Invalid channel password".into());
            }
        }
        if let Some(max) = c.info.max_clients {
            if st.clients_in(ch) as u32 >= max && p & perm::CHANNEL_JOIN_IGNORE_MAXCLIENTS == 0 {
                return Err("Channel is full".into());
            }
        }
        Ok(())
    }

    pub fn move_client(&self, st: &mut State, id: ClientId, ch: ChannelId, by: Option<String>) {
        let Some(s) = st.sessions.get(&id) else { return };
        let old = s.info.channel;
        if old == ch {
            return;
        }
        let uid = s.info.uid.clone();
        let was_hidden = s.hidden();
        let cg = self.channel_group_for(st, &uid, ch);
        let s = st.sessions.get_mut(&id).unwrap();
        if ch == NO_CHANNEL {
            // Nothing to share outside a channel.
            s.info.streaming = None;
        }
        // A camera is for the channel you are in: it goes off when you leave it.
        let camera_off = s.camera.take().is_some();
        s.info.channel = ch;
        s.info.channel_group = cg;
        s.info.is_talker = false;
        s.info.talk_request = None;
        s.viewers.clear();
        for other in st.sessions.values_mut() {
            if other.info.channel != ch {
                other.viewers.remove(&id);
            }
        }
        // Invisible people become visible in a channel and vanish again when they leave it.
        let now_hidden = st.sessions[&id].hidden();
        if was_hidden == now_hidden {
            st.broadcast_about(id, S2C::ClientMoved { id, channel: ch, by });
        } else {
            if now_hidden {
                self.touch_last_seen(&uid);
            }
            st.announce_visibility(id, was_hidden, self.avatar_meta(&uid));
            // Administrators (and the person) saw them all along.
            for v in st.sessions.values().filter(|v| v.info.id == id || st.server_perms(v) & perm::SERVER_EDIT != 0) {
                v.tx.send(Out::Msg(S2C::ClientMoved { id, channel: ch, by: by.clone() }));
            }
        }
        st.broadcast_client(id);
        if camera_off {
            self.camera_changed(st, id);
        }
        self.cleanup_temporary(st, old);
    }

    /// A hidden channel can't be used as a parent, and answers like one that doesn't
    /// exist, so its number and its children's names can't be probed.
    fn check_parent_visible(st: &State, s: &Session, parent: Option<ChannelId>) -> Res {
        match parent {
            Some(p) if !st.sees_channel(s, p) => Err("Parent channel not found".into()),
            _ => Ok(()),
        }
    }

    fn validate_channel_edit(&self, st: &State, id: Option<ChannelId>, e: &mut ChannelEdit) -> Res {
        e.name = clean_line(&e.name, 40);
        if e.name.is_empty() {
            return Err("Channel name required".into());
        }
        if e.name.contains('/') {
            return Err("Channel names cannot contain '/'".into());
        }
        e.topic = clean_line(&e.topic, 255);
        e.description = clean_text(&e.description, 8192);
        // Quality 0..=10, plus the codec bits (Opus Music, Lossless).
        e.codec_quality = voxa_proto::pack_codec(voxa_proto::codec_of(e.codec_quality), voxa_proto::quality_of(e.codec_quality));
        if let Some(p) = e.parent {
            if !st.channels.contains_key(&p) {
                return Err("Parent channel not found".into());
            }
            if let Some(id) = id {
                if st.subtree(id).contains(&p) {
                    return Err("A channel cannot be moved below itself".into());
                }
            }
            let height = id.map(|id| st.height(id)).unwrap_or(1);
            if st.depth(p) + height > MAX_CHANNEL_DEPTH {
                return Err(format!("Channels can be nested at most {MAX_CHANNEL_DEPTH} levels deep"));
            }
        }
        let dup = st
            .channels
            .values()
            .any(|c| Some(c.info.id) != id && c.info.parent == e.parent && c.info.name.eq_ignore_ascii_case(&e.name));
        if dup {
            return Err("A channel with this name already exists".into());
        }
        if voxa_proto::is_spacer(&e.name) {
            // Separators are only decoration: never default, never temporary (a temporary
            // channel only lives while someone is inside), no password.
            if e.is_default {
                return Err("A separator cannot be the default channel".into());
            }
            if e.kind == ChannelKind::Temporary {
                return Err("Separators must be permanent or semi-permanent".into());
            }
            e.password = PasswordChange::Clear;
            if let Some(id) = id {
                if st.clients_in(id) > 0 {
                    return Err("Move everyone out of the channel before turning it into a separator".into());
                }
            }
        }
        if e.is_default && e.kind != ChannelKind::Permanent {
            return Err("The default channel must be permanent".into());
        }
        if e.is_default && e.password != PasswordChange::Clear && matches!(e.password, PasswordChange::Set(_)) {
            return Err("The default channel cannot have a password".into());
        }
        Ok(())
    }

    fn create_perm_for(kind: ChannelKind) -> u64 {
        match kind {
            ChannelKind::Permanent => perm::CHANNEL_CREATE_PERMANENT,
            ChannelKind::SemiPermanent => perm::CHANNEL_CREATE_SEMI_PERMANENT,
            ChannelKind::Temporary => perm::CHANNEL_CREATE_TEMPORARY,
        }
    }

    fn persist_channel(&self, c: &ChannelRec) -> Res {
        if c.info.kind == ChannelKind::Permanent {
            db(self.store.save_channel(&StoredChannel { info: c.info.clone(), password_hash: c.password_hash.clone() }))
        } else {
            db(self.store.delete_channel_record_only(c.info.id))
        }
    }

    fn create_channel(&self, st: &mut State, me: ClientId, mut e: ChannelEdit) -> Res {
        let s = st.session(me)?;
        let p = st.server_perms(s);
        self.need(p, Self::create_perm_for(e.kind))?;
        if e.is_default {
            self.need(p, perm::SERVER_EDIT)?;
        }
        if st.channels.len() >= MAX_CHANNELS {
            return Err(format!("This server has the maximum of {MAX_CHANNELS} channels"));
        }
        Self::check_parent_visible(st, s, e.parent)?;
        self.validate_channel_edit(st, None, &mut e)?;
        let uid = s.info.uid.clone();
        let id = db(self.store.next_id("next_channel"))?;
        if e.sort == 0 {
            e.sort = st.channels.values().filter(|c| c.info.parent == e.parent).map(|c| c.info.sort).max().unwrap_or(0) + 1;
        }
        let password_hash = match &e.password {
            PasswordChange::Set(pw) if !pw.is_empty() => Some(self.pw_hash(pw)),
            _ => None,
        };
        if e.is_default {
            self.clear_default(st)?;
        }
        let info = ChannelInfo {
            id,
            parent: e.parent,
            sort: e.sort,
            name: e.name,
            topic: e.topic,
            description: e.description,
            has_password: password_hash.is_some(),
            max_clients: e.max_clients,
            kind: e.kind,
            is_default: e.is_default,
            codec_quality: e.codec_quality,
            needed_talk_power: e.needed_talk_power,
            needed_join_power: e.needed_join_power.max(0),
            voice_encrypted: e.voice_encrypted,
        };
        let rec = ChannelRec { info: info.clone(), password_hash };
        if rec.info.kind == ChannelKind::Permanent {
            self.persist_channel(&rec)?;
        }
        st.channels.insert(id, rec);
        st.broadcast_seen(info.id, S2C::ChannelCreated(info));
        // The creator becomes channel admin and is moved into the new channel (not into a
        // separator, which nobody can join).
        let admin = st.settings.channel_admin_group;
        db(self.store.set_channel_group(&uid, id, Some(admin)))?;
        if !st.channels.get(&id).map(|c| voxa_proto::is_spacer(&c.info.name)).unwrap_or(false) {
            self.move_client(st, me, id, None);
        }
        Ok(())
    }

    /// Copies a channel under a new name, right below the original: all settings, the
    /// password and everyone's channel group (channel admins etc.). Optionally with all
    /// sub-channels (which keep their names). Chat history and files are not copied.
    fn clone_channel(&self, st: &mut State, me: ClientId, source: ChannelId, name: String, with_children: bool) -> Res {
        let src = st.channels.get(&source).ok_or("Channel not found")?;
        let s = st.session(me)?;
        let p = st.server_perms(s);
        let ids = if with_children { st.subtree(source) } else { vec![source] };
        for id in &ids {
            if let Some(c) = st.channels.get(id) {
                self.need(p, Self::create_perm_for(c.info.kind))?;
            }
        }
        let by = s.info.nickname.clone();
        let (parent, src_sort, kind, src_name) = (src.info.parent, src.info.sort, src.info.kind, src.info.name.clone());
        let mut e = ChannelEdit::from_info(&src.info);
        e.name = name;
        e.is_default = false;
        e.password = PasswordChange::Keep;
        if st.channels.len() + ids.len() > MAX_CHANNELS {
            return Err(format!("This server has the maximum of {MAX_CHANNELS} channels"));
        }
        let height = if with_children { st.height(source) } else { 1 };
        if parent.map(|p| st.depth(p)).unwrap_or(0) + height > MAX_CHANNEL_DEPTH {
            return Err(format!("Channels can be nested at most {MAX_CHANNEL_DEPTH} levels deep"));
        }
        self.validate_channel_edit(st, None, &mut e)?;
        // Make room directly below the original.
        let later: Vec<ChannelId> = st.channels.values().filter(|c| c.info.parent == parent && c.info.sort > src_sort).map(|c| c.info.id).collect();
        for id in later {
            let c = st.channels.get_mut(&id).unwrap();
            c.info.sort += 1;
            let rec = ChannelRec { info: c.info.clone(), password_hash: c.password_hash.clone() };
            self.persist_channel(&rec)?;
            st.broadcast_seen(rec.info.id, S2C::ChannelEdited(rec.info));
        }
        let new_id = self.copy_channel(st, source, parent, e.name.clone(), src_sort + 1)?;
        let mut count = 1;
        if with_children {
            count += self.copy_children(st, source, new_id)?;
        }
        info!("{by} cloned channel \"{src_name}\" as \"{}\" ({count} channel(s))", e.name);
        // A temporary channel only lives while someone is in it.
        if kind == ChannelKind::Temporary {
            self.move_client(st, me, new_id, None);
        }
        // Copied temporary sub-channels are empty, so they go away again at once.
        for ch in st.subtree(new_id) {
            self.cleanup_temporary(st, ch);
        }
        Ok(())
    }

    fn copy_channel(&self, st: &mut State, source: ChannelId, parent: Option<ChannelId>, name: String, sort: i64) -> Res<ChannelId> {
        let src = st.channels.get(&source).ok_or("Channel not found")?;
        let id = db(self.store.next_id("next_channel"))?;
        let info = ChannelInfo { id, parent, sort, name, is_default: false, ..src.info.clone() };
        let rec = ChannelRec { info: info.clone(), password_hash: src.password_hash.clone() };
        if info.kind == ChannelKind::Permanent {
            self.persist_channel(&rec)?;
        }
        st.channels.insert(id, rec);
        st.broadcast_seen(info.id, S2C::ChannelCreated(info));
        for (uid, g) in db(self.store.channel_group_assignments(source))? {
            db(self.store.set_channel_group(&uid, id, Some(g)))?;
        }
        Ok(id)
    }

    /// Copies the sub-channels of `from` below `to`, recursively. Returns how many.
    fn copy_children(&self, st: &mut State, from: ChannelId, to: ChannelId) -> Res<usize> {
        let mut kids: Vec<(i64, ChannelId, String)> =
            st.channels.values().filter(|c| c.info.parent == Some(from)).map(|c| (c.info.sort, c.info.id, c.info.name.clone())).collect();
        kids.sort();
        let mut n = 0;
        for (sort, kid, name) in kids {
            let copy = self.copy_channel(st, kid, Some(to), name, sort)?;
            n += 1 + self.copy_children(st, kid, copy)?;
        }
        Ok(n)
    }

    fn clear_default(&self, st: &mut State) -> Res {
        let ids: Vec<ChannelId> = st.channels.values().filter(|c| c.info.is_default).map(|c| c.info.id).collect();
        for id in ids {
            let c = st.channels.get_mut(&id).unwrap();
            c.info.is_default = false;
            let info = c.info.clone();
            let rec = ChannelRec { info: info.clone(), password_hash: c.password_hash.clone() };
            self.persist_channel(&rec)?;
            st.broadcast_seen(info.id, S2C::ChannelEdited(info));
        }
        Ok(())
    }

    fn edit_channel(&self, st: &mut State, me: ClientId, id: ChannelId, mut e: ChannelEdit) -> Res {
        let s = st.session(me)?;
        let p = self.perms_in(st, s, id);
        let sp = st.server_perms(s);
        self.need(p, perm::CHANNEL_EDIT)?;
        let old = st.channels.get(&id).ok_or("Channel not found")?.info.clone();
        if e.parent != old.parent {
            Self::check_parent_visible(st, s, e.parent)?;
        }
        if e.kind != old.kind {
            self.need(sp, Self::create_perm_for(e.kind))?;
        }
        if e.is_default != old.is_default {
            self.need(sp, perm::SERVER_EDIT)?;
            if !e.is_default {
                return Err("Choose another default channel instead".into());
            }
        }
        if old.is_default && matches!(e.password, PasswordChange::Set(ref p) if !p.is_empty()) {
            return Err("The default channel cannot have a password".into());
        }
        self.validate_channel_edit(st, Some(id), &mut e)?;
        if e.is_default && !old.is_default {
            self.clear_default(st)?;
        }
        let c = st.channels.get_mut(&id).unwrap();
        match &e.password {
            PasswordChange::Keep => {}
            PasswordChange::Clear => c.password_hash = None,
            PasswordChange::Set(pw) if pw.is_empty() => c.password_hash = None,
            PasswordChange::Set(pw) => c.password_hash = Some(self.pw_hash(pw)),
        }
        c.info = ChannelInfo {
            id,
            parent: e.parent,
            sort: e.sort,
            name: e.name,
            topic: e.topic,
            description: e.description,
            has_password: c.password_hash.is_some(),
            max_clients: e.max_clients,
            kind: e.kind,
            is_default: e.is_default,
            codec_quality: e.codec_quality,
            needed_talk_power: e.needed_talk_power,
            needed_join_power: e.needed_join_power.max(0),
            voice_encrypted: e.voice_encrypted,
        };
        let info = c.info.clone();
        let rec = ChannelRec { info: info.clone(), password_hash: c.password_hash.clone() };
        self.persist_channel(&rec)?;
        st.broadcast_seen(info.id, S2C::ChannelEdited(info));
        Ok(())
    }

    fn delete_channel(&self, st: &mut State, me: ClientId, id: ChannelId, force: bool) -> Res {
        let s = st.session(me)?;
        self.need(self.perms_in(st, s, id), perm::CHANNEL_DELETE)?;
        let c = st.channels.get(&id).ok_or("Channel not found")?;
        if c.info.is_default {
            return Err("The default channel cannot be deleted".into());
        }
        let tree = st.subtree(id);
        if tree.iter().any(|c| st.channels.get(c).map(|c| c.info.is_default).unwrap_or(false)) {
            return Err("This channel contains the default channel, which cannot be deleted".into());
        }
        let occupants: Vec<ClientId> =
            st.sessions.values().filter(|s| tree.contains(&s.info.channel)).map(|s| s.info.id).collect();
        if !occupants.is_empty() && !force {
            return Err("The channel is not empty".into());
        }
        let def = st.default_channel();
        let by = st.session(me)?.info.nickname.clone();
        for c in occupants {
            // Temporary-channel cleanup is suppressed by removing those channels below.
            let uid = st.sessions[&c].info.uid.clone();
            let cg = self.channel_group_for(st, &uid, def);
            let s = st.sessions.get_mut(&c).unwrap();
            s.info.channel = def;
            s.info.channel_group = cg;
            s.info.is_talker = false;
            st.broadcast_about(c, S2C::ClientMoved { id: c, channel: def, by: Some(by.clone()) });
            st.broadcast_client(c);
        }
        // Who could see each channel, worked out before any of them is removed.
        let told: Vec<(ChannelId, Vec<ClientId>)> =
            tree.iter().map(|&ch| (ch, st.sessions.values().filter(|x| st.sees_channel(x, ch)).map(|x| x.info.id).collect())).collect();
        for (ch, to) in told {
            st.channels.remove(&ch);
            db(self.store.delete_channel(ch))?;
            crate::files::delete_channel_files(&self.data_dir, ch);
            for c in to {
                st.send(c, S2C::ChannelDeleted(ch));
            }
        if st.hidden.remove(&ch).is_some() {
            let list: Vec<(ChannelId, Vec<GroupId>)> = st.hidden.iter().map(|(c, g)| (*c, g.clone())).collect();
            let _ = self.store.save_hidden_channels(&list);
        }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ chat

    fn send_text(&self, st: &mut State, me: ClientId, target: TextTarget, text: String) -> Res {
        let text = truncate(text.trim_end(), 8000);
        if text.trim().is_empty() {
            return Ok(());
        }
        st.spend_chat(me)?;
        let s = st.session(me)?;
        let from_uid = s.info.uid.clone();
        let from_name = s.info.nickname.clone();
        let ts = now_unix();
        match target {
            // The Server tab only shows what happens on the server (1.19.0+).
            TextTarget::Server => return Err(SERVER_TAB_READ_ONLY.into()),
            TextTarget::Channel(ch) => {
                if s.info.channel != ch {
                    return Err("You can only write to the channel you are in".into());
                }
                self.need(self.perms_in(st, s, ch), perm::CHANNEL_CHAT)?;
                let stored = StoredMessage { from_uid: from_uid.clone(), from_name: from_name.clone(), ts, text: text.clone() };
                let id = db(self.store.append_chat(ch, &stored))?;
                st.broadcast_channel(ch, S2C::Text(ChatMessage { id, target, from: Some(me), from_uid, from_name, ts, text }));
            }
            TextTarget::Private(other) => {
                self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
                self.dm_pair(st, me, other)?;
                let m = ChatMessage { id: 0, target: TextTarget::Private(me), from: Some(me), from_uid, from_name, ts, text };
                st.send(other, S2C::Text(m.clone()));
                st.send(me, S2C::Text(ChatMessage { target: TextTarget::Private(other), ..m }));
            }
            TextTarget::Group(id) => {
                self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
                let rec = self.member_group(id, &from_uid)?;
                let m = ChatMessage { id: 0, target, from: Some(me), from_uid, from_name, ts, text };
                self.deliver_group(st, id, &rec, m);
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ group chats

    /// A group chat `uid` is in (anything else looks like it does not exist).
    fn member_group(&self, id: GroupChatId, uid: &str) -> Res<crate::store::GroupChatRec> {
        db(self.store.group_chat(id))?.filter(|r| r.members.iter().any(|m| m == uid)).ok_or_else(|| "Group chat not found".into())
    }

    /// The nickname of a uid: online, else as last seen.
    fn nickname_of(&self, st: &State, uid: &str) -> String {
        st.sessions
            .values()
            .find(|s| s.info.uid == uid)
            .map(|s| s.info.nickname.clone())
            .or_else(|| self.store.get_client(uid).ok().flatten().map(|c| c.nickname))
            .unwrap_or_default()
    }

    fn group_info(&self, st: &State, id: GroupChatId, rec: &crate::store::GroupChatRec) -> GroupChatInfo {
        GroupChatInfo {
            id,
            name: rec.name.clone(),
            owner: rec.owner.clone(),
            members: rec.members.iter().map(|u| (u.clone(), self.nickname_of(st, u))).collect(),
            created: rec.created,
        }
    }

    /// Sends a message to every session of `uids` that understands group chats.
    fn send_to_uids(st: &State, uids: &[String], msg: &S2C) {
        for s in st.sessions.values().filter(|s| uids.contains(&s.info.uid) && s.client_at_least("1.27.0")) {
            s.tx.send(Out::Msg(msg.clone()));
        }
    }

    /// A group message to every member: live to those online (the sender's sessions too, so
    /// it shows there), kept for the others until they connect.
    fn deliver_group(&self, st: &State, id: GroupChatId, rec: &crate::store::GroupChatRec, m: ChatMessage) {
        let msg = S2C::Text(m.clone());
        Self::send_to_uids(st, &rec.members, &msg);
        for uid in rec.members.iter().filter(|u| **u != m.from_uid) {
            let online = st.sessions.values().any(|s| &s.info.uid == uid && s.client_at_least("1.27.0"));
            if online || self.store.group_queue_count(uid).unwrap_or(usize::MAX) >= MAX_OFFLINE_WAITING {
                continue;
            }
            let q = crate::store::QueuedGroupMessage { group: id, from_uid: m.from_uid.clone(), from_name: m.from_name.clone(), ts: m.ts, text: m.text.clone() };
            if let Err(e) = self.store.queue_group_message(uid, &q) {
                warn!("could not keep a group message for {uid}: {e:#}");
            }
        }
    }

    /// Checks people to add to a group chat: known to the server, not yet in it.
    fn new_group_members(&self, rec_members: &[String], uids: Vec<String>) -> Res<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for u in uids {
            if u.len() > 64 || rec_members.contains(&u) || out.contains(&u) {
                continue;
            }
            if db(self.store.get_client(&u))?.is_none() {
                return Err("Unknown user".into());
            }
            out.push(u);
        }
        if rec_members.len() + out.len() > MAX_GROUP_CHAT_MEMBERS {
            return Err(format!("A group chat can have at most {MAX_GROUP_CHAT_MEMBERS} people").into());
        }
        Ok(out)
    }

    fn create_group_chat(&self, st: &mut State, me: ClientId, name: String, members: Vec<String>) -> Res {
        let s = st.session(me)?;
        self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
        let my_uid = s.info.uid.clone();
        if db(self.store.group_chats_of(&my_uid))?.len() >= MAX_GROUP_CHATS_PER_USER {
            return Err(format!("You can be in at most {MAX_GROUP_CHATS_PER_USER} group chats").into());
        }
        let others = self.new_group_members(std::slice::from_ref(&my_uid), members.into_iter().take(MAX_GROUP_CHAT_MEMBERS * 2).collect())?;
        if others.is_empty() {
            return Err("Add at least one other person".into());
        }
        st.spend_chat(me)?;
        let mut name = clean_line(&name, 50);
        if name.trim().is_empty() {
            name = "Group chat".into();
        }
        let id = db(self.store.new_group_chat_id())?;
        let rec = crate::store::GroupChatRec { name, owner: my_uid.clone(), members: std::iter::once(my_uid).chain(others).collect(), created: now_unix() };
        db(self.store.save_group_chat(id, &rec))?;
        info!("group chat {id} \"{}\" created with {} people", rec.name, rec.members.len());
        let info = self.group_info(st, id, &rec);
        Self::send_to_uids(st, &rec.members, &S2C::GroupChatUpdated(info));
        Ok(())
    }

    fn invite_to_group_chat(&self, st: &mut State, me: ClientId, id: GroupChatId, uids: Vec<String>) -> Res {
        let s = st.session(me)?;
        self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
        let mut rec = self.member_group(id, &s.info.uid)?;
        let add = self.new_group_members(&rec.members, uids.into_iter().take(MAX_GROUP_CHAT_MEMBERS * 2).collect())?;
        if add.is_empty() {
            return Ok(());
        }
        st.spend_chat(me)?;
        rec.members.extend(add);
        db(self.store.save_group_chat(id, &rec))?;
        let info = self.group_info(st, id, &rec);
        Self::send_to_uids(st, &rec.members, &S2C::GroupChatUpdated(info));
        Ok(())
    }

    fn rename_group_chat(&self, st: &mut State, me: ClientId, id: GroupChatId, name: String) -> Res {
        let s = st.session(me)?;
        let mut rec = self.member_group(id, &s.info.uid)?;
        let name = clean_line(&name, 50);
        if name.trim().is_empty() || name == rec.name {
            return Ok(());
        }
        st.spend_chat(me)?;
        rec.name = name;
        db(self.store.save_group_chat(id, &rec))?;
        let info = self.group_info(st, id, &rec);
        Self::send_to_uids(st, &rec.members, &S2C::GroupChatUpdated(info));
        Ok(())
    }

    fn leave_group_chat(&self, st: &mut State, me: ClientId, id: GroupChatId) -> Res {
        let s = st.session(me)?;
        let my_uid = s.info.uid.clone();
        let mut rec = self.member_group(id, &my_uid)?;
        rec.members.retain(|m| *m != my_uid);
        if rec.members.is_empty() {
            db(self.store.delete_group_chat(id))?;
        } else {
            db(self.store.save_group_chat(id, &rec))?;
            let info = self.group_info(st, id, &rec);
            Self::send_to_uids(st, &rec.members, &S2C::GroupChatUpdated(info));
        }
        Self::send_to_uids(st, std::slice::from_ref(&my_uid), &S2C::GroupChatLeft(id));
        Ok(())
    }

    fn history_channel(&self, st: &State, s: &Session, target: TextTarget) -> Res<ChannelId> {
        match target {
            TextTarget::Server => {
                // The Server tab is only for people who may see the server's events.
                self.need(st.server_perms(s), perm::SERVER_EVENTS)?;
                self.need(st.server_perms(s), perm::CHAT_HISTORY)?;
                Ok(SERVER_CHAT_CHANNEL)
            }
            TextTarget::Channel(ch) => {
                if s.info.channel != ch && st.server_perms(s) & perm::CHANNEL_EDIT == 0 {
                    return Err("Join the channel to read its history".into());
                }
                self.need(self.perms_in(st, s, ch), perm::CHAT_HISTORY)?;
                Ok(ch)
            }
            TextTarget::Private(_) | TextTarget::Group(_) => Err("Private conversations are not stored".into()),
        }
    }

    fn fetch_history(&self, st: &mut State, me: ClientId, target: TextTarget, before: Option<MessageId>, limit: u32) -> Res {
        let s = st.session(me)?;
        let ch = self.history_channel(st, s, target)?;
        let limit = limit.clamp(1, 200) as usize;
        let rows = db(self.store.history(ch, before, limit))?;
        let online: HashMap<&str, ClientId> = st.sessions.values().filter(|x| st.sees(s, x)).map(|x| (x.info.uid.as_str(), x.info.id)).collect();
        let complete = rows.len() < limit;
        let messages: Vec<ChatMessage> = rows
            .into_iter()
            .map(|(id, m)| ChatMessage {
                id,
                target,
                from: online.get(m.from_uid.as_str()).copied(),
                from_uid: m.from_uid,
                from_name: m.from_name,
                ts: m.ts,
                text: m.text,
            })
            .collect();
        let ids: Vec<MessageId> = messages.iter().map(|m: &ChatMessage| m.id).collect();
        self.send_polls(st, me, ch, &ids)?;
        st.send(me, S2C::History { target, messages, complete });
        if st.session(me)?.client_at_least("1.20.0") {
            let edits = db(self.store.edits(ch, &ids))?;
            if !edits.is_empty() {
                st.send(me, S2C::EditedMessages { target, edits });
            }
        }
        Ok(())
    }

    fn delete_message(&self, st: &mut State, me: ClientId, target: TextTarget, id: MessageId) -> Res {
        let s = st.session(me)?;
        let ch = self.history_channel(st, s, target)?;
        let m = db(self.store.get_chat(ch, id))?.ok_or("Message not found")?;
        if m.from_uid != s.info.uid {
            let p = if ch == SERVER_CHAT_CHANNEL { st.server_perms(s) } else { self.perms_in(st, s, ch) };
            self.need(p, perm::CHAT_DELETE)?;
        }
        db(self.store.delete_chat(ch, id))?;
        let _ = self.store.set_pin(ch, id, None);
        let by = s.info.nickname.clone();
        self.polls_gone(st, |i| (i.channel, i.id) == (ch, id));
        // An image message takes its image with it (only the image really posted with
        // this message, not one a typed tag merely points to).
        if let Some(img) = ImageRef::parse(&m.text) {
            if let Ok(Some(meta)) = self.store.image_meta(img.id) {
                if meta.ch == Some(ch) && meta.msg == id {
                    let _ = self.store.delete_images_where(|x| x.ch == Some(ch) && x.msg == id);
                }
            }
        }
        info!("{by} deleted a chat message by {} in {target:?}", m.from_name);
        match target {
            TextTarget::Channel(c) => st.broadcast_channel(c, S2C::MessageDeleted { target, id }),
            _ => st.broadcast(S2C::MessageDeleted { target, id }),
        }
        Ok(())
    }

    /// Changes the text of one of your own stored messages ("Edit own chat messages").
    fn edit_message(&self, st: &mut State, me: ClientId, target: TextTarget, id: MessageId, text: String) -> Res {
        let text = truncate(text.trim_end(), 8000);
        if text.trim().is_empty() {
            return Err("A message cannot be empty: delete it instead".into());
        }
        let s = st.session(me)?;
        let ch = match target {
            // The Server tab is read-only (1.19.0+), old messages included.
            TextTarget::Server => return Err(SERVER_TAB_READ_ONLY.into()),
            TextTarget::Channel(c) => {
                if s.info.channel != c {
                    return Err("You can only edit messages in the channel you are in".into());
                }
                c
            }
            TextTarget::Private(_) | TextTarget::Group(_) => return Err("Direct messages are not stored on the server".into()),
        };
        let p = if ch == SERVER_CHAT_CHANNEL { st.server_perms(s) } else { self.perms_in(st, s, ch) };
        self.need(p, perm::CHAT_EDIT_OWN)?;
        let old = db(self.store.get_chat(ch, id))?.ok_or("Message not found")?;
        if old.from_uid != s.info.uid {
            return Err("You can only edit your own messages".into());
        }
        if ImageRef::parse(&old.text).is_some() || ImageRef::parse(&text).is_some() {
            return Err("Images cannot be edited".into());
        }
        // People voted on what it says.
        if db(self.store.poll(ch, id))?.is_some() {
            return Err("Polls cannot be edited".into());
        }
        if old.text == text {
            return Ok(());
        }
        let nick = s.info.nickname.clone();
        st.spend_chat(me)?;
        let at = now_unix();
        db(self.store.edit_chat(ch, id, &StoredMessage { text: text.clone(), ..old }, at))?;
        info!("{nick} edited their message {id} in {target:?}");
        let msg = S2C::MessageEdited { target, id, text, edited_at: at };
        let ids: Vec<ClientId> =
            st.sessions.values().filter(|x| matches!(target, TextTarget::Server) || x.info.channel == ch).map(|x| x.info.id).collect();
        for c in ids {
            st.send_if_supported(c, "1.20.0", msg.clone());
        }
        Ok(())
    }

    // ------------------------------------------------------------------ avatars

    /// Someone was just seen (or just went invisible, which looks like leaving).
    fn touch_last_seen(&self, uid: &str) {
        if let Ok(Some(mut rec)) = self.store.get_client(uid) {
            rec.last_seen = now_unix();
            let _ = self.store.save_client(&rec);
        }
    }

    fn avatar_meta(&self, uid: &str) -> Option<AvatarMeta> {
        let a = self.store.avatar(uid).ok()??;
        Some(AvatarMeta { uid: uid.to_string(), color: a.color, image: a.hash })
    }

    fn broadcast_avatar(&self, st: &State, meta: AvatarMeta) {
        // A change by someone invisible would give away that they are online.
        let owners: Vec<&Session> = st.sessions.values().filter(|s| s.info.uid == meta.uid).collect();
        for v in st.sessions.values() {
            if (owners.is_empty() || owners.iter().any(|o| st.sees(v, o))) && v.client_at_least("1.20.0") {
                v.tx.send(Out::Msg(S2C::AvatarInfo(vec![meta.clone()])));
            }
        }
    }

    /// Sets your picture and colour. Pictures must be small PNG / JPEG files.
    fn set_avatar(&self, st: &mut State, me: ClientId, color: Option<u32>, image: Option<Vec<u8>>) -> Res {
        if color.is_some_and(|c| c > 0xFF_FFFF) {
            return Err("Invalid colour".into());
        }
        let image = image.unwrap_or_default();
        if !image.is_empty() {
            check_avatar_image(&image)?;
        }
        let uid = st.session(me)?.info.uid.clone();
        let old = db(self.store.avatar(&uid))?.unwrap_or_default();
        let hash = avatar_hash(&image);
        if hash != 0 && hash == old.removed {
            return Err("A moderator removed this picture, so it cannot be used here".into());
        }
        st.spend_chat(me)?;
        let rec = AvatarRecord { color, image, hash, removed: old.removed };
        db(self.store.save_avatar(&uid, &rec))?;
        self.broadcast_avatar(st, AvatarMeta { uid, color, image: hash });
        Ok(())
    }

    /// Removes someone's picture (their colour stays). It cannot be set again.
    fn clear_avatar(&self, st: &mut State, me: ClientId, uid: String) -> Res {
        let s = st.session(me)?;
        if s.info.uid != uid {
            self.need(st.server_perms(s), perm::CLIENT_DESCRIPTION_EDIT)?;
            Self::outranks(st.server_perms(s), self.perms_of_uid(st, &uid))?;
        }
        let Some(mut rec) = db(self.store.avatar(&uid))? else { return Ok(()) };
        if rec.image.is_empty() {
            return Ok(());
        }
        if s.info.uid != uid {
            rec.removed = rec.hash;
            info!("{} removed the picture of {uid}", s.info.nickname);
        }
        rec.image.clear();
        rec.hash = 0;
        db(self.store.save_avatar(&uid, &rec))?;
        self.broadcast_avatar(st, AvatarMeta { uid, color: rec.color, image: 0 });
        Ok(())
    }

    /// Only an administrator who needs no further verification may pin the web
    /// origin at the identity step. Other admins pin it after account sign-in.
    pub fn identity_is_enough_for_admin(&self, uid: &str) -> bool {
        let st = self.state.lock();
        let raw = self.perms_of_uid(&st, uid);
        raw & perm::SERVER_EDIT != 0 && st.limit_reason_for(!matches!(self.store.account(uid), Ok(None)), false, false, raw).is_none()
    }

    /// An administrative action must respect the target's actual rank, online or not.
    fn perms_of_uid(&self, st: &State, uid: &str) -> u64 {
        if let Some(s) = st.sessions.values().find(|s| s.info.uid == uid) {
            // Limiting an admin to Guest or previewing a lower rank must never let
            // someone else reset their account or change their permissions.
            return st.raw_server_perms(s);
        }
        let groups = self.store.get_client(uid).ok().flatten().map(|c| c.server_groups).unwrap_or_default();
        groups.iter().fold(self.store.client_perms(uid).unwrap_or(0), |acc, g| acc | st.group_perms(*g))
    }

    /// Pins / unpins a stored message ("Pin messages" permission, at most 50 per chat).
    fn pin_message(&self, st: &mut State, me: ClientId, target: TextTarget, id: MessageId, pin: bool) -> Res {
        let s = st.session(me)?;
        let ch = self.history_channel(st, s, target)?;
        let p = if ch == SERVER_CHAT_CHANNEL { st.server_perms(s) } else { self.perms_in(st, s, ch) };
        self.need(p, perm::CHAT_PIN)?;
        let by = s.info.nickname.clone();
        let pins = db(self.store.pins(ch))?;
        let is_pinned = pins.iter().any(|(x, _)| *x == id);
        if pin == is_pinned {
            return Ok(());
        }
        if pin {
            db(self.store.get_chat(ch, id))?.ok_or("Message not found")?;
            if pins.len() >= 50 {
                return Err("This chat already has 50 pinned messages - unpin one first".into());
            }
            db(self.store.set_pin(ch, id, Some(&PinMeta { by: by.clone(), at: now_unix() })))?;
        } else {
            db(self.store.set_pin(ch, id, None))?;
        }
        info!("{by} {} message {id} in {target:?}", if pin { "pinned" } else { "unpinned" });
        let ids: Vec<ClientId> = st
            .sessions
            .values()
            .filter(|x| match target {
                // Server tab pins only for people who see the Server tab (1.20.0+).
                TextTarget::Server => st.server_perms(x) & perm::SERVER_EVENTS != 0,
                _ => x.info.channel == ch,
            })
            .map(|x| x.info.id)
            .collect();
        for c in ids {
            st.send_if_supported(c, "1.10.0", S2C::PinChanged { target, id, pinned: pin, by: by.clone() });
        }
        Ok(())
    }

    /// Sends the pinned messages of a chat, most recently pinned first. Pins of messages
    /// that no longer exist (e.g. removed by chat retention) are dropped.
    fn get_pins(&self, st: &mut State, me: ClientId, target: TextTarget) -> Res {
        let s = st.session(me)?;
        let ch = self.history_channel(st, s, target)?;
        let mut pins = Vec::new();
        {
            let online: HashMap<&str, ClientId> = st.sessions.values().filter(|x| st.sees(s, x)).map(|x| (x.info.uid.as_str(), x.info.id)).collect();
            for (id, meta) in db(self.store.pins(ch))? {
                match db(self.store.get_chat(ch, id))? {
                    Some(m) => pins.push(PinnedMessage {
                        message: ChatMessage {
                            id,
                            target,
                            from: online.get(m.from_uid.as_str()).copied(),
                            from_uid: m.from_uid,
                            from_name: m.from_name,
                            ts: m.ts,
                            text: m.text,
                        },
                        pinned_by: meta.by,
                        pinned_at: meta.at,
                    }),
                    None => {
                        let _ = self.store.set_pin(ch, id, None);
                    }
                }
            }
        }
        pins.sort_by(|a, b| b.pinned_at.cmp(&a.pinned_at).then(b.message.id.cmp(&a.message.id)));
        self.send_polls(st, me, ch, &pins.iter().map(|p| p.message.id).collect::<Vec<_>>())?;
        st.send(me, S2C::Pins { target, pins });
        Ok(())
    }

    // ------------------------------------------------------------------ moderation

    fn ban(
        &self,
        st: &mut State,
        me: ClientId,
        target: BanTarget,
        duration: Option<u64>,
        reason: String,
        kicks: &mut Vec<(ClientId, LeaveReason)>,
    ) -> Res {
        let s = st.session(me)?;
        self.need(st.server_perms(s), perm::CLIENT_BAN)?;
        let by = s.info.nickname.clone();
        let reason = clean_line(&reason, 200);
        let (uid, ip, name) = match &target {
            BanTarget::Client(id) => {
                let t = st.session(*id)?;
                self.check_outranks(st, s, t)?;
                (Some(t.info.uid.clone()), Some(t.ip.to_string()), Some(t.info.nickname.clone()))
            }
            BanTarget::Uid(u) => {
                // Same rule as banning someone who is online: administrators can only be
                // banned by administrators.
                if let Some(t) = st.sessions.values().find(|x| x.info.uid == *u) {
                    self.check_outranks(st, s, t)?;
                } else if let Some(rec) = db(self.store.get_client(u))? {
                    let theirs = rec.server_groups.iter().fold(self.store.client_perms(u).unwrap_or(0), |a, g| a | st.group_perms(*g));
                    Self::outranks(st.server_perms(s), theirs)?;
                }
                (Some(u.clone()), None, None)
            }
            BanTarget::Ip(i) => {
                let ip: IpAddr = i.trim().parse().map_err(|_| "Invalid IP address".to_string())?;
                for t in st.sessions.values().filter(|x| x.ip.to_canonical() == ip.to_canonical()) {
                    self.check_outranks(st, s, t)?;
                }
                (None, Some(ip.to_string()), None)
            }
        };
        if uid.as_deref() == Some(s.info.uid.as_str()) {
            return Err("You cannot ban yourself".into());
        }
        db(self.store.add_ban(BanEntry {
            id: 0,
            uid: uid.clone(),
            ip: ip.clone(),
            name,
            reason: reason.clone(),
            created: now_unix(),
            expires: duration.filter(|d| *d > 0).map(|d| now_unix() + d),
            by: by.clone(),
        }))?;
        for t in st.sessions.values() {
            let hit = uid.as_deref() == Some(t.info.uid.as_str()) || ip.as_deref() == Some(t.ip.to_string().as_str());
            if hit && t.info.id != me {
                kicks.push((t.info.id, LeaveReason::Banned { by: by.clone(), reason: reason.clone() }));
            }
        }
        Ok(())
    }

    /// Online, away, busy or invisible.
    fn set_presence(&self, st: &mut State, me: ClientId, p: Presence) -> Res {
        let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
        // Away may also have been set with UpdateSelf (idle), so the away field is
        // checked too: "Online" must clear it even when the presence did not change.
        let away_ok = (p == Presence::Away) == s.info.away.is_some();
        if s.presence == p && away_ok {
            return Ok(());
        }
        let changed = s.presence != p;
        // Each change is announced to everyone (and invisible ones as joins / leaves), so
        // changes share the chat rate limit.
        st.spend_chat(me)?;
        let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
        let was_hidden = s.hidden();
        s.presence = p;
        match p {
            Presence::Away => {
                if s.info.away.is_none() {
                    s.info.away = Some(String::new());
                }
            }
            _ => s.info.away = None,
        }
        let uid = s.info.uid.clone();
        if !was_hidden && s.hidden() {
            self.touch_last_seen(&uid);
            self.prune_media(st);
        }
        st.announce_visibility(me, was_hidden, self.avatar_meta(&uid));
        st.broadcast_client(me);
        if changed {
            st.broadcast_presence(me);
        }
        Ok(())
    }

    fn send_ban_list(&self, st: &State, me: ClientId) -> Res {
        st.send(me, S2C::BanList(db(self.store.bans())?));
        let hw: Vec<u64> = db(self.store.hardware_bans())?.into_iter().map(|(id, _)| id).collect();
        st.send_if_supported(me, "1.21.0", S2C::BannedHardware(hw));
        Ok(())
    }

    /// An active ban that includes one of these hardware tokens.
    fn find_hardware_ban(&self, tokens: &[String]) -> Option<BanEntry> {
        if tokens.is_empty() {
            return None;
        }
        let now = now_unix();
        let bans = self.store.bans().ok()?;
        for (id, banned) in self.store.hardware_bans().ok()? {
            match bans.iter().find(|b| b.id == id) {
                Some(b) if b.expires.map(|e| e > now).unwrap_or(true) => {
                    if banned.iter().any(|t| tokens.contains(t)) {
                        return Some(b.clone());
                    }
                }
                // The ban is gone or expired: so is its hardware part.
                _ => {
                    let _ = self.store.remove_ban(id);
                }
            }
        }
        None
    }

    /// The hardware tokens a client reports after connecting; banned hardware is turned away.
    fn set_hardware(&self, st: &mut State, me: ClientId, tokens: Vec<String>, kicks: &mut Vec<(ClientId, LeaveReason)>) -> Res {
        let mut tokens: Vec<String> = tokens.into_iter().filter(|t| valid_hardware_token(t)).take(8).collect();
        tokens.sort();
        tokens.dedup();
        // Nothing usable does not count as reporting (the deadline stays).
        if tokens.is_empty() {
            return Err("Invalid hardware report".into());
        }
        let ban = self.find_hardware_ban(&tokens);
        let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
        if !s.hardware.is_empty() {
            return Ok(()); // reported once per connection
        }
        s.hardware = tokens;
        s.hardware_due = None;
        let s = st.session(me)?;
        // Like address bans, administrators cannot be locked out this way.
        if let Some(b) = ban.filter(|_| st.server_perms(s) & perm::SERVER_EDIT == 0) {
            info!("turned away {} ({}): banned hardware", s.info.nickname, s.info.uid);
            kicks.push((me, LeaveReason::Banned { by: b.by, reason: b.reason }));
        }
        Ok(())
    }

    /// Disconnects Voxa 1.21.0+ clients that never reported their hardware (a modified
    /// client trying to dodge hardware bans).
    pub fn enforce_hardware(&self) {
        let late: Vec<ClientId> = {
            let st = self.state.lock();
            st.sessions.values().filter(|s| s.hardware_due.map(|d| Instant::now() > d).unwrap_or(false)).map(|s| s.info.id).collect()
        };
        for id in late {
            info!("client {id} did not report its hardware; disconnecting");
            self.kick_session(id, LeaveReason::Disconnected("Your Voxa did not identify itself. Please update or reinstall Voxa.".into()));
        }
    }

    /// Bans someone who is online by their unique ID, IP address and / or hardware.
    #[allow(clippy::too_many_arguments)]
    fn ban_with(&self, st: &mut State, me: ClientId, target: ClientId, what: [bool; 3], duration: Option<u64>, reason: String, kicks: &mut Vec<(ClientId, LeaveReason)>) -> Res {
        let [by_uid, by_ip, by_hw] = what;
        if !(by_uid || by_ip || by_hw) {
            return Err("Choose what to ban: the unique ID, the IP address and / or the hardware".into());
        }
        let s = st.session(me)?;
        self.need(st.server_perms(s), perm::CLIENT_BAN)?;
        let t = st.session(target)?;
        self.check_outranks(st, s, t)?;
        if t.info.uid == s.info.uid {
            return Err("You cannot ban yourself".into());
        }
        if by_hw && t.hardware.is_empty() {
            return Err("This person's hardware is not known (web page or an older Voxa): ban the unique ID or IP address instead".into());
        }
        let by = s.info.nickname.clone();
        let reason = clean_line(&reason, 200);
        let (uid, ip, hw) = (t.info.uid.clone(), t.ip.to_string(), t.hardware.clone());
        let entry = db(self.store.add_ban(BanEntry {
            id: 0,
            uid: by_uid.then(|| uid.clone()),
            ip: by_ip.then(|| ip.clone()),
            name: Some(t.info.nickname.clone()),
            reason: reason.clone(),
            created: now_unix(),
            expires: duration.filter(|d| *d > 0).map(|d| now_unix() + d),
            by: by.clone(),
        }))?;
        if by_hw {
            db(self.store.add_hardware_ban(entry.id, &hw))?;
        }
        info!("{by} banned {} (unique ID: {by_uid}, IP: {by_ip}, hardware: {by_hw})", t.info.nickname);
        for x in st.sessions.values() {
            let hit = (by_uid && x.info.uid == uid) || (by_ip && x.ip.to_string() == ip) || (by_hw && x.hardware.iter().any(|h| hw.contains(h)));
            if hit && x.info.id != me {
                kicks.push((x.info.id, LeaveReason::Banned { by: by.clone(), reason: reason.clone() }));
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------ server & groups

    fn edit_server(&self, st: &mut State, me: ClientId, e: ServerEdit) -> Res {
        self.need(st.server_perms(st.session(me)?), perm::SERVER_EDIT)?;
        let kind_ok = |g: GroupId, k: GroupKind| st.groups.get(&g).map(|g| g.kind == k).unwrap_or(false);
        if !kind_ok(e.default_server_group, GroupKind::Server)
            || !kind_ok(e.default_channel_group, GroupKind::Channel)
            || !kind_ok(e.channel_admin_group, GroupKind::Channel)
        {
            return Err("Invalid default group selection".into());
        }
        // A default group is handed to everyone, so it must not hold more than the person
        // choosing it (otherwise every new user, e.g. a second identity, gets it).
        let mine = st.server_perms(st.session(me)?);
        let cur = &st.settings;
        for (new, old) in [
            (e.default_server_group, cur.default_server_group),
            (e.default_channel_group, cur.default_channel_group),
            (e.channel_admin_group, cur.channel_admin_group),
        ] {
            if new != old && st.groups.get(&new).map(|g| g.perms & !mine != 0).unwrap_or(true) {
                return Err("You cannot make a group with permissions you do not have the default".into());
            }
        }
        let s = &mut st.settings;
        s.name = clean_line(&e.name, 64);
        if s.name.is_empty() {
            s.name = "Voxa Server".into();
        }
        s.welcome_message = clean_text(&e.welcome_message, 4000);
        s.host_message = clean_text(&e.host_message, 1000);
        s.max_clients = e.max_clients.clamp(1, 1024);
        s.default_server_group = e.default_server_group;
        s.default_channel_group = e.default_channel_group;
        s.channel_admin_group = e.channel_admin_group;
        s.chat_retention_days = e.chat_retention_days;
        match e.password {
            PasswordChange::Keep => {}
            PasswordChange::Clear => s.password_hash = None,
            PasswordChange::Set(p) if p.is_empty() => s.password_hash = None,
            PasswordChange::Set(p) => s.password_hash = Some(self.pw_hash(&p)),
        }
        db(self.store.save_settings(&st.settings))?;
        st.broadcast(S2C::ServerUpdated(st.server_info(self)));
        Ok(())
    }

    fn delete_group(&self, st: &mut State, me: ClientId, id: GroupId) -> Res {
        self.need(st.server_perms(st.session(me)?), perm::GROUP_MANAGE)?;
        let g = st.groups.get(&id).ok_or("Group not found")?;
        if g.builtin {
            return Err("Built-in groups cannot be deleted".into());
        }
        let s = &st.settings;
        if [s.default_server_group, s.default_channel_group, s.channel_admin_group].contains(&id) {
            return Err("This group is used as a default group".into());
        }
        db(self.store.delete_group(id))?;
        st.groups.remove(&id);
        // No longer hidden from a group that is gone.
        for h in st.hidden.values_mut() {
            h.retain(|g| *g != id);
        }
        st.hidden.retain(|_, h| !h.is_empty());
        let list: Vec<(ChannelId, Vec<GroupId>)> = st.hidden.iter().map(|(c, g)| (*c, g.clone())).collect();
        let _ = self.store.save_hidden_channels(&list);
        let def_s = st.settings.default_server_group;
        let def_c = st.settings.default_channel_group;
        let mut changed = Vec::new();
        for s in st.sessions.values_mut() {
            let before = s.info.clone();
            s.info.server_groups.retain(|g| *g != id);
            if s.info.server_groups.is_empty() {
                s.info.server_groups.push(def_s);
            }
            if s.info.channel_group == id {
                s.info.channel_group = def_c;
            }
            if before != s.info {
                changed.push(s.info.id);
            }
        }
        if let Ok(all) = self.store.all_clients() {
            for mut r in all.into_iter().filter(|r| r.server_groups.contains(&id)) {
                r.server_groups.retain(|g| *g != id);
                if r.server_groups.is_empty() {
                    r.server_groups.push(def_s);
                }
                let _ = self.store.save_client(&r);
            }
        }
        st.broadcast(S2C::GroupsUpdated(st.groups.values().cloned().collect()));
        for c in changed {
            st.broadcast_client(c);
        }
        Ok(())
    }

    fn set_server_group(&self, st: &mut State, me: ClientId, uid: &str, group: GroupId, add: bool) -> Res {
        let s = st.session(me)?;
        let mine = st.server_perms(s);
        self.need(mine, perm::GROUP_ASSIGN_SERVER)?;
        let g = st.groups.get(&group).ok_or("Group not found")?;
        if g.kind != GroupKind::Server {
            return Err("Not a server group".into());
        }
        if g.perms & !mine != 0 {
            return Err("You cannot assign groups with more permissions than you have".into());
        }
        // Taking someone out of a group needs at least their rank (like kicks and bans).
        if !add && uid != s.info.uid {
            Self::outranks(mine, self.perms_of_uid(st, uid))?;
        }
        self.apply_server_group(st, uid, group, add)
    }

    fn apply_server_group(&self, st: &mut State, uid: &str, group: GroupId, add: bool) -> Res {
        let mut rec = db(self.store.get_client(uid))?.ok_or("Unknown client")?;
        if add {
            if !rec.server_groups.contains(&group) {
                rec.server_groups.push(group);
            }
            // Joining a real group replaces the implicit default group.
            if group != st.settings.default_server_group {
                let def = st.settings.default_server_group;
                rec.server_groups.retain(|g| *g != def);
            }
        } else {
            rec.server_groups.retain(|g| *g != group);
        }
        if rec.server_groups.is_empty() {
            rec.server_groups.push(st.settings.default_server_group);
        }
        db(self.store.save_client(&rec))?;
        let ids: Vec<ClientId> = st.sessions.values().filter(|s| s.info.uid == uid).map(|s| s.info.id).collect();
        for id in ids {
            st.sessions.get_mut(&id).unwrap().info.server_groups = rec.server_groups.clone();
            st.broadcast_client(id);
        }
        Ok(())
    }

    fn set_channel_group(&self, st: &mut State, me: ClientId, uid: &str, ch: ChannelId, group: GroupId) -> Res {
        let s = st.session(me)?;
        let mine = self.perms_in(st, s, ch);
        self.need(mine, perm::GROUP_ASSIGN_CHANNEL)?;
        let g = st.groups.get(&group).ok_or("Group not found")?;
        if g.kind != GroupKind::Channel {
            return Err("Not a channel group".into());
        }
        if g.perms & !mine != 0 {
            return Err("You cannot assign groups with more permissions than you have".into());
        }
        self.apply_channel_group(st, uid, ch, group)
    }

    fn apply_channel_group(&self, st: &mut State, uid: &str, ch: ChannelId, group: GroupId) -> Res {
        if !st.channels.contains_key(&ch) {
            return Err("Channel not found".into());
        }
        let stored = if group == st.settings.default_channel_group { None } else { Some(group) };
        db(self.store.set_channel_group(uid, ch, stored))?;
        let ids: Vec<ClientId> =
            st.sessions.values().filter(|s| s.info.uid == uid && s.info.channel == ch).map(|s| s.info.id).collect();
        for id in ids {
            st.sessions.get_mut(&id).unwrap().info.channel_group = group;
            st.broadcast_client(id);
        }
        Ok(())
    }

    // ------------------------------------------------------------------ offline messages

    /// Keeps a direct message for someone who is offline until they come back.
    fn send_offline(&self, st: &mut State, me: ClientId, to_uid: String, text: String) -> Res {
        let text = clean_text(text.trim_end(), 8000);
        if text.trim().is_empty() {
            return Ok(());
        }
        let s = st.session(me)?;
        self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
        if s.info.uid == to_uid {
            return Err("You cannot message yourself".into());
        }
        self.check_dm_uid(s, &to_uid)?;
        let online: Vec<ClientId> = st.sessions.values().filter(|x| x.info.uid == to_uid).map(|x| x.info.id).collect();
        if !online.is_empty() {
            // Someone invisible looks offline: hand the message over directly, and answer
            // as if it was kept for later (so the sender does not learn they are online).
            if online.iter().all(|t| !st.sees(s, &st.sessions[t])) {
                let (from_uid, from_name) = (s.info.uid.clone(), s.info.nickname.clone());
                st.spend_chat(me)?;
                let ts = now_unix();
                let m = ChatMessage { id: 0, target: TextTarget::Private(me), from: Some(me), from_uid, from_name, ts, text };
                for t in online {
                    st.send(t, S2C::Text(m.clone()));
                }
                st.send(me, S2C::OfflineQueued { to_uid, ts });
                return Ok(());
            }
            return Err("This person is online now: send the message again".into());
        }
        let (from_uid, from_name) = (s.info.uid.clone(), s.info.nickname.clone());
        let to = db(self.store.get_client(&to_uid))?.ok_or("Unknown user")?;
        if db(self.store.offline_count(&to_uid))? >= MAX_OFFLINE_WAITING {
            return Err(format!("{} already has {MAX_OFFLINE_WAITING} messages waiting", to.nickname));
        }
        st.spend_chat(me)?;
        let ts = now_unix();
        db(self.store.add_offline(&to_uid, &OfflineMessage { from_uid, from_name: from_name.clone(), ts, text }))?;
        info!("{from_name} left an offline message for {} ({to_uid})", to.nickname);
        st.send_if_supported(me, "1.18.0", S2C::OfflineQueued { to_uid, ts });
        Ok(())
    }

    /// Undelivered offline messages are kept for `OFFLINE_DAYS`.
    pub fn purge_offline(&self) {
        if let Err(e) = self.store.expire_clips(now_unix().saturating_sub(30 * 86_400)) {
            warn!("video message cleanup failed: {e:#}");
        }
        let cutoff = now_unix().saturating_sub(OFFLINE_DAYS * 86_400);
        if let Err(e) = self.store.purge_invitations_before(cutoff) {
            warn!("invitation cleanup failed: {e:#}");
        }
        match self.store.purge_offline_before(cutoff) {
            Ok(n) if n > 0 => info!("removed {n} undelivered offline message(s) older than {OFFLINE_DAYS} days"),
            Err(e) => warn!("offline message cleanup failed: {e:#}"),
            _ => {}
        }
        match self.store.purge_group_queue_before(cutoff) {
            Ok(n) if n > 0 => info!("removed {n} undelivered group chat message(s)"),
            Err(e) => warn!("group message cleanup failed: {e:#}"),
            _ => {}
        }
    }

    // ------------------------------------------------------------------ periodic

    pub fn purge_chat(&self) {
        let days = self.state.lock().settings.chat_retention_days;
        if days == 0 {
            return;
        }
        let cutoff = now_unix().saturating_sub(days as u64 * 86_400);
        match self.store.purge_chat_before(cutoff) {
            Ok(n) if n > 0 => {
                info!("chat retention: removed {n} old messages");
                self.polls_gone(&mut self.state.lock(), |i| matches!(self.store.poll(i.channel, i.id), Ok(None)));
            }
            Err(e) => warn!("chat retention failed: {e:#}"),
            _ => {}
        }
        match self.store.delete_images_where(|m| m.ts < cutoff) {
            Ok(n) if n > 0 => info!("chat retention: removed {n} old images"),
            Err(e) => warn!("chat image retention failed: {e:#}"),
            _ => {}
        }
    }

    // ------------------------------------------------------------------ chat images

    /// Posts an image to a chat (bulk connection, clients 1.5.0+). Same permissions as
    /// sending text there; the image is stored encrypted next to the message.
    pub fn post_image(&self, me: ClientId, target: TextTarget, name: &str, width: u32, height: u32, data: Vec<u8>) -> Res {
        let name = check_picture(name, &data)?;
        if target == TextTarget::Server {
            return Err(SERVER_TAB_READ_ONLY.into());
        }
        let mut guard = self.state.lock();
        let st = &mut *guard;
        st.spend_chat(me)?;
        let s = st.session(me)?;
        let from_uid = s.info.uid.clone();
        let from_name = s.info.nickname.clone();
        let ts = now_unix();
        let (width, height) = (width.min(100_000), height.min(100_000));
        let size = data.len();
        match target {
            TextTarget::Server | TextTarget::Channel(_) => {
                let ch = match target {
                    TextTarget::Channel(ch) => {
                        if s.info.channel != ch || ch == NO_CHANNEL {
                            return Err("You can only post to the channel you are in".into());
                        }
                        self.need(self.perms_in(st, s, ch), perm::CHANNEL_CHAT)?;
                        ch
                    }
                    _ => {
                        self.need(st.server_perms(s), perm::SERVER_CHAT)?;
                        SERVER_CHAT_CHANNEL
                    }
                };
                let image = db(self.store.new_image_id())?;
                let text = ImageRef { id: image, width, height, name: name.clone() }.to_text();
                let stored = StoredMessage { from_uid: from_uid.clone(), from_name: from_name.clone(), ts, text: text.clone() };
                let id = db(self.store.append_chat(ch, &stored))?;
                let meta = ImageMeta { ch: Some(ch), msg: id, uids: Vec::new(), ts, name: name.clone() };
                if let Err(e) = db(self.store.put_image(image, &meta, &data)) {
                    let _ = self.store.delete_chat(ch, id);
                    return Err(e);
                }
                let m = ChatMessage { id, target, from: Some(me), from_uid, from_name: from_name.clone(), ts, text };
                if ch == SERVER_CHAT_CHANNEL {
                    st.broadcast(S2C::Text(m));
                } else {
                    st.broadcast_channel(ch, S2C::Text(m));
                }
            }
            TextTarget::Private(other) => {
                self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
                self.dm_pair(st, me, other)?;
                let other_uid = st.session(other)?.info.uid.clone();
                let image = db(self.store.new_image_id())?;
                let text = ImageRef { id: image, width, height, name: name.clone() }.to_text();
                let meta = ImageMeta { ch: None, msg: 0, uids: vec![from_uid.clone(), other_uid], ts, name: name.clone() };
                db(self.store.put_image(image, &meta, &data))?;
                let m = ChatMessage { id: 0, target: TextTarget::Private(me), from: Some(me), from_uid, from_name: from_name.clone(), ts, text };
                st.send(other, S2C::Text(m.clone()));
                st.send(me, S2C::Text(ChatMessage { target: TextTarget::Private(other), ..m }));
            }
            TextTarget::Group(id) => {
                // Like a private image: only the chat's members (at the time) may open it.
                self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
                let rec = self.member_group(id, &from_uid)?;
                let image = db(self.store.new_image_id())?;
                let text = ImageRef { id: image, width, height, name: name.clone() }.to_text();
                let meta = ImageMeta { ch: None, msg: 0, uids: rec.members.clone(), ts, name: name.clone() };
                db(self.store.put_image(image, &meta, &data))?;
                let m = ChatMessage { id: 0, target, from: Some(me), from_uid, from_name: from_name.clone(), ts, text };
                self.deliver_group(st, id, &rec, m);
            }
        }
        info!("{from_name} posted image \"{name}\" ({} KB) to {target:?}", size / 1024);
        Ok(())
    }

    /// Returns a chat image if `me` may see it: server chat images to everyone,
    /// channel images to members of that channel, private ones to the two participants.
    pub fn chat_image(&self, me: ClientId, image: u64) -> Res<Vec<u8>> {
        let meta = db(self.store.image_meta(image))?.ok_or("Image not found (it may have been deleted)")?;
        {
            let st = self.state.lock();
            let s = st.session(me)?;
            match meta.ch {
                // Older Server tab pictures: like its history, only with "See server events".
                Some(SERVER_CHAT_CHANNEL) => self.need(st.server_perms(s), perm::SERVER_EVENTS)?,
                Some(ch) => {
                    // A channel hidden from them (1.25.0+): its pictures do not exist for them.
                    if !st.sees_channel(s, ch) {
                        return Err("Image not found (it may have been deleted)".into());
                    }
                    if s.info.channel != ch && st.server_perms(s) & perm::CHANNEL_EDIT == 0 {
                        return Err("Join the channel to see its images".into());
                    }
                }
                None => {
                    if !meta.uids.contains(&s.info.uid) {
                        return Err("This image belongs to someone else's conversation".into());
                    }
                }
            }
        }
        db(self.store.image_data(image))?.ok_or_else(|| "Image not found (it may have been deleted)".to_string())
    }

    // ------------------------------------------------------------------ screen share

    pub fn relay_frame(&self, from: ClientId, frame: StreamFrame) {
        let mut st = self.state.lock();
        let Some(s) = st.sessions.get(&from) else { return };
        if s.info.streaming.is_none() {
            return;
        }
        // Frames are copied for every viewer: refuse oversized ones, and keep only a few
        // queued per viewer (a slow viewer skips frames and gets a fresh keyframe).
        if frame.tiles.iter().map(|t| t.jpeg.len()).sum::<usize>() > MAX_FRAME_BYTES {
            return;
        }
        let viewers: Vec<ClientId> = s.viewers.iter().copied().collect();
        let mut dropped = false;
        for v in viewers {
            let Some(viewer) = st.sessions.get(&v) else { continue };
            if let Some(b) = &viewer.bulk_tx {
                let queued = &viewer.bulk_frames;
                // Counted before sending, so the writer can never count below zero.
                if queued.fetch_add(1, Ordering::Relaxed) >= MAX_QUEUED_FRAMES || b.try_send(BulkS2C::Frame { from, frame: frame.clone() }).is_err() {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    dropped = true;
                }
            }
        }
        if dropped {
            self.request_keyframe_locked(&mut st, from);
        }
    }

    /// Forwards a stream's sound to its viewers (clients 1.8.0+ only: older ones cannot
    /// decode the message). Dropped for a viewer whose connection is backed up.
    pub fn relay_audio(&self, from: ClientId, data: Vec<u8>) {
        if data.len() > 4000 {
            return;
        }
        let st = self.state.lock();
        let Some(s) = st.sessions.get(&from) else { return };
        if s.info.streaming.is_none() {
            return;
        }
        for v in &s.viewers {
            if let Some(viewer) = st.sessions.get(v).filter(|x| x.client_at_least("1.8.0")) {
                if let Some(b) = &viewer.bulk_tx {
                    let _ = b.try_send(BulkS2C::StreamAudio { from, data: data.clone() });
                }
            }
        }
    }

    /// A channel's calendar is for the people in it (and those who may edit the channel),
    /// so the calendar of a password or members-only channel stays inside it.
    fn calendar_reach(&self, st: &State, s: &Session, ch: ChannelId) -> Res {
        if s.info.channel == ch || self.perms_in(st, s, ch) & perm::CHANNEL_EDIT != 0 {
            Ok(())
        } else {
            Err("Join the channel to see its calendar".into())
        }
    }

    /// Same permissions and limits for creating, editing, inviting and answering.
    fn editable_calendar(&self, st: &mut State, me: ClientId, ch: ChannelId, bit: u64) -> Res<ChannelCalendar> {
        let s = st.session(me)?;
        let server = ch == SERVER_CALENDAR;
        if server && !s.client_at_least("1.31.0") {
            return Err("Update Voxa to use the server calendar".into());
        }
        if !server && !st.channels.contains_key(&ch) {
            return Err("Channel not found".into());
        }
        let p = if server { st.server_perms(s) } else { self.perms_in(st, s, ch) };
        self.need(p, perm::CALENDAR_VIEW)?;
        self.need(p, bit)?;
        if !server {
            self.calendar_reach(st, s, ch)?;
        }
        st.spend_chat(me)?;
        db(self.store.calendar(ch))
    }

    fn calendar_edit(&self, st: &mut State, me: ClientId, ch: ChannelId, bit: u64, f: impl FnOnce(&mut ChannelCalendar, &str, &str) -> Res) -> Res {
        let mut cal = self.editable_calendar(st, me, ch, bit)?;
        let user = &st.session(me)?.info;
        f(&mut cal, &user.uid, &user.nickname)?;
        Self::order_calendar(&mut cal);
        // Someone may answer from the calendar without first opening the
        // invitation. Clear that reference durably, even if they later undo the RSVP.
        let mut updated = Vec::new();
        if bit == perm::CALENDAR_RSVP {
            let mut inbox = db(self.store.invitations(&user.uid))?;
            let before = inbox.len();
            inbox.retain(|i| i.channel != ch || !cal.events.iter().any(|e| e.id == i.id && e.rsvps.iter().any(|r| r.uid == user.uid)));
            if inbox.len() != before {
                updated.push((user.uid.clone(), inbox));
            }
        }
        db(self.store.save_calendar_changes(Some((ch, &cal)), None, &updated))?;
        self.calendar_changed(st, ch, &cal)
    }

    fn order_calendar(cal: &mut ChannelCalendar) {
        let now = now_unix();
        cal.events.retain(|e| e.ends_at() > now.saturating_sub(30 * 86_400));
        cal.events.sort_by_key(|e| e.start);
    }

    fn calendar_changed(&self, st: &mut State, ch: ChannelId, cal: &ChannelCalendar) -> Res {
        self.calendar_invites_changed(st, ch, cal);
        if ch == SERVER_CALENDAR {
            let to: Vec<ClientId> = st.sessions.values().filter(|x| x.calendar_subs.contains(&ch) && st.server_perms(x) & perm::CALENDAR_VIEW != 0).map(|x| x.info.id).collect();
            for c in to {
                let msg = self.server_calendar_msg(st, c)?;
                st.send(c, msg);
            }
            return Ok(());
        }
        let to: Vec<ClientId> = st.sessions.values().filter(|x| x.calendar_subs.contains(&ch) && self.perms_in(st, x, ch) & perm::CALENDAR_VIEW != 0 && self.calendar_reach(st, x, ch).is_ok()).map(|x| x.info.id).collect();
        for c in to {
            st.send(c, S2C::Calendar { channel: ch, calendars: cal.calendars.clone(), events: cal.events.clone() });
        }
        Ok(())
    }

    /// The server calendar for a client: meeting places of events that still exist, in
    /// channels that still exist.
    /// Meeting places in channels hidden from the viewer are left out (1.25.0+).
    fn server_calendar_msg(&self, st: &State, viewer: ClientId) -> Res<S2C> {
        let cal = db(self.store.calendar(SERVER_CALENDAR))?;
        let v = st.session(viewer)?;
        let meet = db(self.store.calendar_meet())?
            .into_iter()
            .filter(|(e, ch)| cal.events.iter().any(|x| x.id == *e) && st.channels.contains_key(ch) && st.sees_channel(v, *ch))
            .collect();
        Ok(S2C::ServerCalendar { calendars: cal.calendars, events: cal.events, meet })
    }

    /// Forgets someone who is offline (see C2S::ForgetClient).
    fn forget_client(&self, st: &mut State, me: ClientId, uid: String) -> Res {
        let s = st.session(me)?;
        let mine = st.server_perms(s);
        self.need(mine, perm::GROUP_MANAGE)?;
        if uid == s.info.uid {
            return Err("You cannot remove yourself".into());
        }
        if st.sessions.values().any(|x| x.info.uid == uid) {
            return Err("They are online: they can only be removed while offline (kick them first)".into());
        }
        // Nobody can take away permissions (groups) they do not have themselves.
        Self::outranks(mine, self.perms_of_uid(st, &uid))?;
        let by = s.info.nickname.clone();
        let name = db(self.store.get_client(&uid))?.map(|c| c.nickname);
        if !db(self.store.delete_client(&uid))? {
            return Err("Unknown user".into());
        }
        st.names.remove(&uid);
        info!("{by} removed {} ({uid}) from the server", name.as_deref().unwrap_or("?"));
        st.send(me, S2C::Notice(format!("Removed {} from the server", name.as_deref().unwrap_or("them"))));
        let people = db(self.store.all_clients())?.into_iter().map(|c| Person { uid: c.uid, nickname: c.nickname, last_seen: c.last_seen }).collect();
        st.send(me, S2C::People(people));
        Ok(())
    }

    /// "View as" (1.30.0+): previewing the server as some server groups, or back to
    /// oneself. Needs "Manage groups" (one's real permissions), and the groups together
    /// may not give more than one has.
    fn view_as(&self, st: &mut State, me: ClientId, groups: Option<Vec<GroupId>>) -> Res {
        let s = st.session(me)?;
        let real = st.real_server_perms(s);
        let real_talk = st.real_talk_power(s);
        let real_join = if st.limited(s) {
            st.join_power(&[GROUP_GUEST], GROUP_GUEST)
        } else {
            st.join_power(&s.info.server_groups, s.info.channel_group)
        };
        let name = s.info.nickname.clone();
        let groups = match groups {
            None => None,
            Some(mut g) => {
                self.need(real, perm::GROUP_MANAGE)?;
                g.sort();
                g.dedup();
                if g.is_empty() || g.len() > 16 {
                    return Err("Pick one or more server groups to view the server as".into());
                }
                if g.iter().any(|id| !st.groups.get(id).is_some_and(|x| x.kind == GroupKind::Server)) {
                    return Err("Group not found".into());
                }
                let theirs = g.iter().fold(0, |a, id| a | st.group_perms(*id));
                let their_talk = g.iter().filter_map(|id| st.groups.get(id)).map(|x| x.talk_power).max().unwrap_or(0);
                let their_join = g.iter().filter_map(|id| st.groups.get(id)).map(|x| x.join_power).max().unwrap_or(0);
                if theirs & !real != 0 || (real != perm::ALL && (their_talk > real_talk || their_join > real_join)) {
                    return Err("You cannot view the server as groups with permissions you do not have".into());
                }
                Some(g)
            }
        };
        let names: Vec<String> = groups.iter().flatten().filter_map(|g| st.groups.get(g).map(|x| x.name.clone())).collect();
        if let Some(s) = st.sessions.get_mut(&me) {
            s.view_as = groups.clone();
        }
        if names.is_empty() {
            info!("{name} stopped viewing the server as other groups");
        } else {
            info!("{name} views the server as {}", names.join(", "));
        }
        st.send_if_supported(me, "1.38.0", S2C::ViewingAs(groups));
        Ok(())
    }

    /// Tells everyone (Voxa 1.29.0+) that `id` turned their camera on or off.
    fn camera_changed(&self, st: &mut State, id: ClientId) {
        let Some(sub) = st.sessions.get(&id) else { return };
        let camera = sub.camera;
        let to: Vec<ClientId> = st.sessions.values().filter(|x| x.client_at_least("1.29.0") && st.sees(x, sub)).map(|x| x.info.id).collect();
        for c in to {
            st.send(c, S2C::CameraChanged { client: id, camera });
        }
    }

    /// Forwards a camera picture to everyone else in the sender's channel (Voxa 1.29.0+),
    /// like screen share frames: oversized ones are refused, and a slow receiver skips
    /// pictures and the camera is asked for a full one.
    pub fn relay_camera(&self, from: ClientId, frame: StreamFrame) {
        let mut st = self.state.lock();
        let Some(s) = st.sessions.get(&from) else { return };
        let Some(cam) = s.camera else { return };
        let ch = s.info.channel;
        if ch == NO_CHANNEL || frame.width > cam.width.max(cam.height) || frame.height > cam.width.max(cam.height) {
            return;
        }
        if frame.tiles.iter().map(|t| t.jpeg.len()).sum::<usize>() > MAX_CAMERA_FRAME_BYTES {
            return;
        }
        let to: Vec<ClientId> = st.sessions.values().filter(|x| x.info.id != from && x.info.channel == ch && !x.web && x.client_at_least("1.29.0")).map(|x| x.info.id).collect();
        let mut dropped = false;
        for v in to {
            let Some(viewer) = st.sessions.get(&v) else { continue };
            if let Some(b) = &viewer.bulk_tx {
                let queued = &viewer.bulk_frames;
                if queued.fetch_add(1, Ordering::Relaxed) >= MAX_QUEUED_FRAMES || b.try_send(BulkS2C::CameraFrame { from, frame: frame.clone() }).is_err() {
                    queued.fetch_sub(1, Ordering::Relaxed);
                    dropped = true;
                }
            }
        }
        if dropped {
            self.camera_keyframe_locked(&mut st, from);
        }
    }

    /// Someone in the same channel needs a full picture of this camera.
    pub fn request_camera_keyframe(&self, me: ClientId, camera_of: ClientId) {
        let mut st = self.state.lock();
        let same = match (st.sessions.get(&me), st.sessions.get(&camera_of)) {
            (Some(a), Some(b)) => a.info.channel == b.info.channel && b.camera.is_some(),
            _ => false,
        };
        if same {
            self.camera_keyframe_locked(&mut st, camera_of);
        }
    }

    fn camera_keyframe_locked(&self, st: &mut State, id: ClientId) {
        if let Some(s) = st.sessions.get_mut(&id) {
            if s.last_camera_key_req.map(|t| t.elapsed().as_millis() > 1000).unwrap_or(true) {
                s.last_camera_key_req = Some(Instant::now());
                if let Some(b) = &s.bulk_tx {
                    let _ = b.try_send(BulkS2C::CameraKeyframeRequested);
                }
            }
        }
    }

    pub fn request_keyframe(&self, streamer: ClientId) {
        let mut st = self.state.lock();
        self.request_keyframe_locked(&mut st, streamer);
    }

    fn request_keyframe_locked(&self, st: &mut State, streamer: ClientId) {
        if let Some(s) = st.sessions.get_mut(&streamer) {
            let due = s.last_keyframe_req.map(|t| t.elapsed().as_millis() > 1000).unwrap_or(true);
            if due {
                s.last_keyframe_req = Some(Instant::now());
                if let Some(b) = &s.bulk_tx {
                    let _ = b.try_send(BulkS2C::KeyframeRequested);
                }
            }
        }
    }

    /// Checks whether `id` may upload to / download from a channel.
    pub fn file_perm(&self, id: ClientId, ch: ChannelId, bit: u64) -> Res {
        let st = self.state.lock();
        let s = st.session(id)?;
        if !st.channels.contains_key(&ch) {
            return Err("Channel not found".into());
        }
        self.need(self.perms_in(&st, s, ch), bit)
    }
}

fn find_channel_by_path(st: &State, path: &str) -> Option<ChannelId> {
    let mut parent: Option<ChannelId> = None;
    let mut found = None;
    for part in path.split('/').map(str::trim).filter(|p| !p.is_empty()) {
        let c = st.channels.values().find(|c| c.info.parent == parent && c.info.name.eq_ignore_ascii_case(part))?;
        parent = Some(c.info.id);
        found = Some(c.info.id);
    }
    found
}

/// The channel a message acts on, if any.
fn named_channel(msg: &C2S) -> Option<ChannelId> {
    let t = |x: &TextTarget| if let TextTarget::Channel(c) = x { Some(*c) } else { None };
    match msg {
        C2S::SendText { target, .. }
        | C2S::FetchHistory { target, .. }
        | C2S::DeleteMessage { target, .. }
        | C2S::PinMessage { target, .. }
        | C2S::EditMessage { target, .. } => t(target),
        C2S::GetPins(target) | C2S::ClearChat(target) => t(target),
        C2S::FileList { channel, .. } | C2S::FileDelete { channel, .. } | C2S::FileMkdir { channel, .. } => Some(*channel),
        C2S::MoveClient { channel, .. } | C2S::SetChannelGroup { channel, .. } | C2S::SwitchChannel { channel, .. } => Some(*channel),
        C2S::CreatePrivilegeKey { channel: Some(c), .. } => Some(*c),
        C2S::EditChannel { id, .. } | C2S::DeleteChannel { id, .. } => Some(*id),
        C2S::CloneChannel { source, .. } => Some(*source),
        C2S::SetChannelHidden { channel, .. } => Some(*channel),
        C2S::GetCalendar(channel)
        | C2S::CreateCalendar { channel, .. }
        | C2S::RenameCalendar { channel, .. }
        | C2S::DeleteCalendar { channel, .. }
        | C2S::SaveEvent { channel, .. }
        | C2S::SaveEventWithInvites { channel, .. }
        | C2S::InviteToEvent { channel, .. }
        | C2S::DeleteEvent { channel, .. }
        | C2S::AnswerEvent { channel, .. } => Some(*channel),
        C2S::CreatePoll { channel, .. }
        | C2S::VotePoll { channel, .. }
        | C2S::ClosePoll { channel, .. }
        | C2S::InviteToPoll { channel, .. }
        | C2S::GetPollVoters { channel, .. } => Some(*channel),
        C2S::SaveServerEvent { meet: Some(channel), .. } => Some(*channel),
        _ => None,
    }
}

/// Whether a message refers to "channel 0" (not in a channel) where a real channel is needed.
fn names_no_channel(msg: &C2S) -> bool {
    // Channel 0 is also the server calendar (and "no meeting place" is None, not 0).
    let calendar = matches!(
        msg,
        C2S::GetCalendar(_)
            | C2S::CreateCalendar { .. }
            | C2S::RenameCalendar { .. }
            | C2S::DeleteCalendar { .. }
            | C2S::SaveEvent { .. }
            | C2S::SaveEventWithInvites { .. }
            | C2S::InviteToEvent { .. }
            | C2S::DeleteEvent { .. }
            | C2S::AnswerEvent { .. }
    );
    !calendar && !matches!(msg, C2S::SwitchChannel { .. } | C2S::SetChannelHidden { .. }) && named_channel(msg) == Some(NO_CHANNEL)
}

/// What everyone sees before a change: all channels, and per session (channels, people,
/// limited to Guest).
pub struct Visibility {
    channels: HashSet<ChannelId>,
    per: HashMap<ClientId, (HashSet<ChannelId>, HashSet<ClientId>, bool)>,
}

/// Messages that can show or hide channels or people for someone (1.25.0+): groups,
/// permissions, moves, channel changes, hidden lists and signing in.
fn affects_visibility(msg: &C2S) -> bool {
    matches!(
        msg,
        C2S::SwitchChannel { .. }
            | C2S::MoveClient { .. }
            | C2S::CreateChannel(_)
            | C2S::EditChannel { .. }
            | C2S::DeleteChannel { .. }
            | C2S::CloneChannel { .. }
            | C2S::EditGroup(_)
            | C2S::DeleteGroup(_)
            | C2S::SetServerGroup { .. }
            | C2S::SetChannelGroup { .. }
            | C2S::SetClientPerms { .. }
            | C2S::UsePrivilegeKey(_)
            | C2S::SetChannelHidden { .. }
            | C2S::SetAccountPolicy(_)
            | C2S::CreateAccount { .. }
            | C2S::SignIn { .. }
            | C2S::ResumeAccount(_)
            | C2S::SignOut(_)
            | C2S::ConfirmMfa(_)
            | C2S::DisableMfa { .. }
            | C2S::ResetPassword { .. }
            | C2S::ChangePassword { .. }
            | C2S::ResetAccount { .. }
            | C2S::ViewAs(_)
    )
}

// ---------------------------------------------------------------------- GIFs (1.27.0+)

impl Server {
    /// GIF searches and sends: they wait on the GIF service, so they run in their own task
    /// (never under the state lock, and never holding up the person's other messages).
    pub async fn gif_message(self: Arc<Self>, me: ClientId, msg: C2S) {
        if let Err(e) = self.gif_message_inner(me, msg).await {
            self.state.lock().send(me, S2C::Error(e));
        }
    }

    async fn gif_message_inner(self: &Arc<Self>, me: ClientId, msg: C2S) -> Res {
        {
            let mut st = self.state.lock();
            let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
            if !spend(&mut s.gif_budget, GIF_BURST, GIF_RATE) {
                return Err("You are searching GIFs too fast. Please wait a moment.".into());
            }
            if let C2S::SendGif { id, .. } | C2S::SendGifTo { id, .. } = &msg {
                // Library GIFs (`s…`) are everyone's; search results only their searcher's.
                if !id.starts_with('s') && !s.gif_ids.contains(id) {
                    return Err("That GIF is no longer available: search again".into());
                }
            }
            // Where it goes is checked again when it is posted; this spares a download.
            match &msg {
                C2S::SendGif { target: TextTarget::Server, .. } => return Err(SERVER_TAB_READ_ONLY.into()),
                C2S::SendGif { target: TextTarget::Channel(ch), .. } if *ch != s.info.channel || *ch == NO_CHANNEL => {
                    return Err("You can only post to the channel you are in".into());
                }
                C2S::SendGifTo { uid, .. } => self.check_dm_uid(s, uid)?,
                _ => {}
            }
        }
        let _slot = self.gif_jobs.acquire().await.map_err(|_| "Server is shutting down".to_string())?;
        let srv = self.clone();
        match msg {
            C2S::SearchGifs { query, next } => {
                let q = query.clone();
                let (items, next) = tokio::task::spawn_blocking(move || srv.gifs.search(&q, next.as_deref())).await.map_err(|e| e.to_string())??;
                let query: String = query.chars().take(MAX_GIF_QUERY).collect();
                let mut st = self.state.lock();
                if let Some(s) = st.sessions.get_mut(&me) {
                    if s.gif_ids.len() > 3_000 {
                        s.gif_ids.clear();
                    }
                    s.gif_ids.extend(items.iter().map(|i| i.id.clone()));
                }
                st.send(me, S2C::Gifs { query, items, next });
                Ok(())
            }
            C2S::ServerGifs { query, next } => {
                let q = query.clone();
                let (items, categories, next, total) = tokio::task::spawn_blocking(move || srv.gif_library.search(&q, next.as_deref())).await.map_err(|e| e.to_string())?;
                let query: String = query.chars().take(MAX_GIF_QUERY).collect();
                self.state.lock().send(me, S2C::ServerGifs { query, items, categories, next, total });
                Ok(())
            }
            C2S::RemoveServerGif(id) => {
                let by = {
                    let st = self.state.lock();
                    let s = st.session(me)?;
                    self.need(st.server_perms(s), perm::GIF_MANAGE)?;
                    s.info.nickname.clone()
                };
                let name = tokio::task::spawn_blocking(move || srv.gif_library.remove(&id)).await.map_err(|e| e.to_string())??;
                info!("{by} removed the GIF \"{name}\" from the server's library");
                self.state.lock().send(me, S2C::Notice(format!("Removed \"{name}\" from the server's GIFs")));
                Ok(())
            }
            C2S::SendGif { target, id } => tokio::task::spawn_blocking(move || {
                let (data, name, w, h) = if id.starts_with('s') { srv.gif_library.full(&id)? } else { srv.gifs.full(&id)? };
                srv.post_image(me, target, &name, w, h, data)
            })
            .await
            .map_err(|e| e.to_string())?,
            C2S::SendGifTo { uid, id } => tokio::task::spawn_blocking(move || {
                let (data, name, w, h) = if id.starts_with('s') { srv.gif_library.full(&id)? } else { srv.gifs.full(&id)? };
                srv.post_image_to(me, &uid, &name, w, h, &data)
            })
            .await
            .map_err(|e| e.to_string())?,
            _ => Ok(()),
        }
    }

    /// Adds a GIF to the server's library from Voxa (bulk connection; needs "Manage server
    /// GIFs"). Blocking (writes a file).
    pub fn add_server_gif(&self, me: ClientId, category: &str, name: &str, tags: &[String], data: &[u8]) -> Res {
        let by = {
            let mut st = self.state.lock();
            let s = st.sessions.get_mut(&me).ok_or("Client not found")?;
            if !spend(&mut s.gif_budget, GIF_BURST, GIF_RATE) {
                return Err("You are adding GIFs too fast. Please wait a moment.".into());
            }
            let s = st.session(me)?;
            self.need(st.server_perms(s), perm::GIF_MANAGE)?;
            s.info.nickname.clone()
        };
        let name = self.gif_library.add(category, name, tags, data)?;
        info!("{by} added the GIF \"{name}\" to the server's library");
        Ok(())
    }

    /// A GIF search result's preview, for the bulk connection (empty if not allowed /
    /// not available).
    pub fn gif_preview(&self, me: ClientId, id: &str) -> Vec<u8> {
        {
            let mut st = self.state.lock();
            let Some(s) = st.sessions.get_mut(&me) else { return Vec::new() };
            let library = id.starts_with('s');
            if (!library && !s.gif_ids.contains(id)) || !spend(&mut s.gif_preview_budget, GIF_PREVIEW_BURST, GIF_PREVIEW_RATE) {
                return Vec::new();
            }
        }
        if id.starts_with('s') {
            return self.gif_library.preview(id).unwrap_or_default();
        }
        self.gifs.preview(id).map(|d| d.to_vec()).unwrap_or_default()
    }
}

/// Remembered devices sign in by themselves for this long.
const TOKEN_DAYS: u64 = 30;
/// Wrong passwords / codes in a row before an account is locked, and for how long.
const ACCOUNT_MAX_FAILURES: u32 = 10;
const ACCOUNT_LOCK_SECS: u64 = 15 * 60;

// ---------------------------------------------------------------------- accounts, hidden channels

impl Server {
    /// The account rules as clients see them.
    pub fn policy_for_clients(&self, st: &State) -> AccountPolicy {
        st.account_policy
    }

    /// Someone's account here, for their client.
    pub fn account_state(&self, st: &State, s: &Session) -> S2C {
        let rec = self.store.account(&s.info.uid).ok().flatten();
        let raw = st.raw_server_perms(s);
        S2C::AccountState(AccountState {
            username: rec.as_ref().map(|a| a.username.clone()),
            signed_in: s.signed_in,
            mfa: rec.as_ref().is_some_and(|a| a.totp.is_some()),
            must_change: s.signed_in && s.must_change,
            recovery_left: rec.as_ref().map(|a| a.recovery.len() as u32).unwrap_or(0),
            limited: st.limit_reason(s, raw).is_some(),
            reason: st.limit_reason(s, raw).unwrap_or_default().to_string(),
        })
    }

    /// The account of the identity behind a session (an error if it has none).
    fn my_account(&self, st: &State, me: ClientId) -> Res<(String, AccountRec)> {
        let uid = st.session(me)?.info.uid.clone();
        let rec = db(self.store.account(&uid))?.ok_or("You have no account on this server")?;
        Ok((uid, rec))
    }

    fn save_account(&self, uid: &str, rec: &AccountRec) -> Res {
        if !db(self.store.save_account(uid, rec))? {
            return Err("That username is taken".into());
        }
        Ok(())
    }

    /// A wrong password or code: counts towards locking the account for a while.
    fn account_failed<T>(&self, uid: &str, mut rec: AccountRec, what: &str) -> Res<T> {
        rec.failures += 1;
        if rec.failures >= ACCOUNT_MAX_FAILURES {
            rec.failures = 0;
            rec.locked_until = now_unix() + ACCOUNT_LOCK_SECS;
            warn!("account {} locked for {} min after too many wrong tries", rec.username, ACCOUNT_LOCK_SECS / 60);
        }
        let _ = self.save_account(uid, &rec);
        Err(what.to_string())
    }

    /// Changing an account needs a full sign-in on this connection: with the authenticator
    /// app when the account has one (else a stolen password could, say, make new recovery
    /// codes and use them instead of the app).
    fn check_full_sign_in(st: &State, me: ClientId, rec: &AccountRec) -> Res {
        let s = st.session(me)?;
        if !s.signed_in {
            return Err("Sign in first".into());
        }
        if rec.totp.is_some() && !s.mfa_ok {
            return Err("Sign in with your authenticator app first".into());
        }
        Ok(())
    }

    fn check_lock(rec: &AccountRec) -> Res {
        let now = now_unix();
        if rec.locked_until > now {
            return Err(format!("Too many wrong tries: this account is locked for {} more minutes", (rec.locked_until - now) / 60 + 1));
        }
        Ok(())
    }

    /// A code from the authenticator app, or an unused recovery code (used up here).
    /// True if it was right; the record is updated (not saved).
    fn second_factor(rec: &mut AccountRec, code: &str) -> bool {
        if let Some(secret) = rec.totp.clone() {
            if let Some(step) = crate::accounts::check_totp(&secret, code, now_unix(), rec.totp_last_step) {
                rec.totp_last_step = step;
                return true;
            }
        }
        let h = crate::accounts::sha256_hex(&crate::accounts::normalize_code(code));
        if let Some(i) = rec.recovery.iter().position(|r| crate::accounts::same(r, &h)) {
            rec.recovery.remove(i);
            return true;
        }
        false
    }

    /// Signs a session in (after the checks) and tells its client.
    fn signed_in(&self, st: &mut State, me: ClientId, mfa: bool, must_change: bool) {
        if let Some(s) = st.sessions.get_mut(&me) {
            s.signed_in = true;
            s.mfa_ok = mfa;
            s.must_change = must_change;
            info!("{} signed in to their account{}", s.info.nickname, if mfa { " (with MFA)" } else { "" });
        }
        self.send_account_state(st, me);
    }

    fn send_account_state(&self, st: &State, me: ClientId) {
        if let Some(s) = st.sessions.get(&me) {
            if s.client_at_least("1.33.1") {
                s.tx.send(Out::Msg(self.account_state(st, s)));
            }
        }
    }

    /// Account and hidden-channel messages (1.25.0+).
    pub(crate) fn dispatch_accounts(&self, st: &mut State, me: ClientId, msg: C2S) -> Res {
        use crate::accounts as acc;
        let now = now_unix();
        match msg {
            C2S::SetChannelHidden { channel, groups } => {
                let s = st.session(me)?;
                let perms = st.server_perms(s);
                self.need(perms, perm::CHANNEL_EDIT)?;
                let Some(rec) = st.channels.get(&channel) else { return Err("Channel not found".into()) };
                // Newcomers are put there: it must stay visible.
                if rec.info.is_default && !groups.is_empty() {
                    return Err("The default channel cannot be hidden".into());
                }
                let mut groups: Vec<GroupId> = groups.into_iter().filter(|g| st.groups.get(g).is_some_and(|g| g.kind == GroupKind::Server)).collect();
                groups.sort();
                groups.dedup();
                // Not a group of your own (you would lose the channel), and not a group
                // with permissions you lack.
                if groups.iter().any(|g| s.info.server_groups.contains(g)) {
                    return Err("You cannot hide a channel from a group you are in".into());
                }
                if groups.iter().any(|g| st.group_perms(*g) & !perms != 0) {
                    return Err("You cannot hide a channel from a group with permissions you do not have".into());
                }
                let by = s.info.nickname.clone();
                if groups.is_empty() {
                    st.hidden.remove(&channel);
                } else {
                    st.hidden.insert(channel, groups);
                }
                let list: Vec<(ChannelId, Vec<GroupId>)> = st.hidden.iter().map(|(c, g)| (*c, g.clone())).collect();
                db(self.store.save_hidden_channels(&list))?;
                info!("{by} changed who does not see channel {channel}");
                let to: Vec<ClientId> = st.sessions.values().filter(|x| x.client_at_least("1.33.1") && st.server_perms(x) & perm::CHANNEL_EDIT != 0).map(|x| x.info.id).collect();
                for c in to {
                    st.send(c, S2C::HiddenChannels(list.clone()));
                }
                Ok(())
            }
            C2S::SetAccountPolicy(p) => {
                let s = st.session(me)?;
                self.need(st.server_perms(s), perm::SERVER_EDIT)?;
                // Turning accounts on for staff must not lock out the one doing it.
                let raw = st.raw_server_perms(s);
                let staff = st.is_staff(raw);
                let requires = (s.enrolled && p.mode != AccountMode::Off)
                    || p.mode == AccountMode::Required || (p.mode == AccountMode::RequiredForStaff && staff);
                if requires && (!s.signed_in || s.must_change) {
                    return Err("Make an account and sign in first (you would lose your own permissions)".into());
                }
                if requires && p.mode != AccountMode::Optional && staff && p.mfa_for_staff && !s.mfa_ok {
                    return Err("Set up an authenticator app (MFA) and sign in with it first (you would lose your own permissions)".into());
                }
                db(self.store.save_account_policy(&p))?;
                info!("{} set the account rules to {:?} (MFA for staff: {})", s.info.nickname, p.mode, p.mfa_for_staff);
                st.account_policy = p;
                let policy = self.policy_for_clients(st);
                let to: Vec<ClientId> = st.sessions.values().filter(|x| x.client_at_least("1.33.1")).map(|x| x.info.id).collect();
                for c in to {
                    st.send(c, S2C::AccountPolicy(policy));
                    self.send_account_state(st, c);
                }
                Ok(())
            }
            C2S::CreateAccount { username, password } => {
                if st.account_policy.mode == AccountMode::Off {
                    return Err("This server does not use accounts".into());
                }
                let uid = st.session(me)?.info.uid.clone();
                if db(self.store.account(&uid))?.is_some() {
                    return Err("You already have an account here: sign in instead".into());
                }
                let username = username.trim().to_string();
                if !valid_username(&username) {
                    return Err("A username has 3 to 32 letters, digits, dots, dashes or underscores".into());
                }
                if !valid_account_password(&password) {
                    return Err("A password needs at least 10 characters".into());
                }
                let rec = AccountRec { username: username.clone(), password_hash: self.pw_hash(&password), created: now, ..Default::default() };
                self.save_account(&uid, &rec)?;
                info!("{uid} made the account {username}");
                for session in st.sessions.values_mut().filter(|s| s.info.uid == uid) {
                    session.enrolled = true;
                }
                self.signed_in(st, me, false, false);
                Ok(())
            }
            login @ (C2S::SignIn { .. } | C2S::ResumeAccount(_)) => {
                let grant = self.authenticate(&st.session(me)?.info.uid, login)?;
                if let Some(token) = grant.token {
                    st.send(me, S2C::AccountToken(token));
                }
                self.signed_in(st, me, grant.mfa, grant.must_change);
                Ok(())
            }
            C2S::SignOut(token) => {
                if let (Some(t), Ok((uid, mut rec))) = (token, self.my_account(st, me)) {
                    let h = acc::sha256_hex(t.trim());
                    rec.tokens.retain(|(x, _)| !acc::same(x, &h));
                    self.save_account(&uid, &rec)?;
                }
                if let Some(s) = st.sessions.get_mut(&me) {
                    s.signed_in = false;
                    s.mfa_ok = false;
                    s.must_change = false;
                }
                self.send_account_state(st, me);
                Ok(())
            }
            C2S::ChangePassword { old, new } => {
                let (uid, mut rec) = self.my_account(st, me)?;
                Self::check_full_sign_in(st, me, &rec)?;
                Self::check_lock(&rec)?;
                if !self.pw_verified(&old, &rec.password_hash) {
                    return self.account_failed(&uid, rec, "Your current password is not right");
                }
                if !valid_account_password(&new) {
                    return Err("A password needs at least 10 characters".into());
                }
                if new == old {
                    return Err("Choose a different password".into());
                }
                rec.password_hash = self.pw_hash(&new);
                // Other remembered devices must sign in again.
                rec.tokens.clear();
                rec.failures = 0;
                rec.must_change = false;
                self.save_account(&uid, &rec)?;
                if let Some(s) = st.sessions.get_mut(&me) {
                    s.must_change = false;
                }
                st.send(me, S2C::Notice("Your password was changed. Other devices must sign in again.".into()));
                self.send_account_state(st, me);
                Ok(())
            }
            C2S::StartMfa => {
                let (uid, mut rec) = self.my_account(st, me)?;
                Self::check_full_sign_in(st, me, &rec)?;
                if rec.totp.is_some() {
                    return Err("You already use an authenticator app: turn it off first to change it".into());
                }
                let secret = acc::new_totp_secret();
                let issuer = format!("Voxa {}", st.settings.name);
                let uri = acc::otpauth_uri(&issuer, &rec.username, &secret);
                st.send(me, S2C::MfaSetup { secret: acc::base32(&secret), uri });
                rec.totp_pending = Some(secret);
                self.save_account(&uid, &rec)?;
                Ok(())
            }
            C2S::ConfirmMfa(code) => {
                let (uid, mut rec) = self.my_account(st, me)?;
                Self::check_full_sign_in(st, me, &rec)?;
                let Some(secret) = rec.totp_pending.clone() else { return Err("Start adding the authenticator app first".into()) };
                let Some(step) = acc::check_totp(&secret, &code, now, 0) else {
                    return Err("That code is not right: check the time on your phone and try the newest code".into());
                };
                rec.totp = Some(secret);
                rec.totp_pending = None;
                rec.totp_last_step = step;
                // Devices remembered before MFA must sign in with it.
                rec.tokens.clear();
                let (codes, hashes) = acc::new_recovery_codes();
                rec.recovery = hashes;
                self.save_account(&uid, &rec)?;
                info!("{} added an authenticator app to their account", rec.username);
                st.send(me, S2C::RecoveryCodes(codes));
                if let Some(s) = st.sessions.get_mut(&me) {
                    s.mfa_ok = true;
                }
                self.send_account_state(st, me);
                Ok(())
            }
            C2S::DisableMfa { password, code } => {
                let (uid, mut rec) = self.my_account(st, me)?;
                Self::check_full_sign_in(st, me, &rec)?;
                Self::check_lock(&rec)?;
                if !self.pw_verified(&password, &rec.password_hash) {
                    return self.account_failed(&uid, rec, "Your password is not right");
                }
                if !Self::second_factor(&mut rec, &code) {
                    return self.account_failed(&uid, rec, "That code is not right");
                }
                rec.totp = None;
                rec.totp_pending = None;
                rec.recovery.clear();
                rec.failures = 0;
                self.save_account(&uid, &rec)?;
                info!("{} turned off the authenticator app of their account", rec.username);
                if let Some(s) = st.sessions.get_mut(&me) {
                    s.mfa_ok = false;
                }
                self.send_account_state(st, me);
                Ok(())
            }
            C2S::NewRecoveryCodes { password } => {
                let (uid, mut rec) = self.my_account(st, me)?;
                Self::check_full_sign_in(st, me, &rec)?;
                Self::check_lock(&rec)?;
                if !self.pw_verified(&password, &rec.password_hash) {
                    return self.account_failed(&uid, rec, "Your password is not right");
                }
                if rec.totp.is_none() {
                    return Err("Recovery codes come with an authenticator app: add one first".into());
                }
                let (codes, hashes) = acc::new_recovery_codes();
                rec.recovery = hashes;
                rec.failures = 0;
                self.save_account(&uid, &rec)?;
                st.send(me, S2C::RecoveryCodes(codes));
                self.send_account_state(st, me);
                Ok(())
            }
            C2S::ResetAccount { uid, remove_mfa } => {
                let s = st.session(me)?;
                let mine = st.server_perms(s);
                self.need(mine, perm::SERVER_EDIT)?;
                if uid == s.info.uid {
                    return Err("Change your own password under Account & Security".into());
                }
                // Nobody can take over the account of someone with permissions they lack.
                Self::outranks(mine, self.perms_of_uid(st, &uid))?;
                let by = s.info.nickname.clone();
                let mut rec = db(self.store.account(&uid))?.ok_or("They have no account on this server")?;
                let temp = acc::new_temp_password();
                rec.password_hash = self.pw_hash(&temp);
                rec.must_change = true;
                rec.tokens.clear();
                rec.failures = 0;
                rec.locked_until = 0;
                if remove_mfa {
                    rec.totp = None;
                    rec.totp_pending = None;
                    rec.totp_last_step = 0;
                    rec.recovery.clear();
                }
                self.save_account(&uid, &rec)?;
                info!("{by} reset the password of account {}{}", rec.username, if remove_mfa { " and turned off its authenticator app" } else { "" });
                // Their connections are signed out: they sign in again with the new password.
                let theirs: Vec<ClientId> = st.sessions.values().filter(|x| x.info.uid == uid).map(|x| x.info.id).collect();
                for id in theirs {
                    if let Some(x) = st.sessions.get_mut(&id) {
                        x.signed_in = false;
                        x.mfa_ok = false;
                        x.must_change = false;
                    }
                    st.send(id, S2C::Notice(format!("{by} reset your account's password: sign in with the temporary password they give you.")));
                    self.send_account_state(st, id);
                }
                st.send(me, S2C::AccountReset { uid, username: rec.username, password: temp });
                Ok(())
            }
            C2S::ResetPassword { username, code, password } => {
                st.spend_chat(me)?;
                self.recover_password(&st.session(me)?.info.uid, &username, &code, &password)?;
                st.send(me, S2C::Notice("Your password was reset. Sign in with the new one.".into()));
                self.send_account_state(st, me);
                Ok(())
            }
            _ => Err("Unexpected message".into()),
        }
    }
}

/// The person a message acts on, if any.
fn names_client(msg: &C2S) -> Option<ClientId> {
    match msg {
        C2S::Poke { target, .. }
        | C2S::Kick { target, .. }
        | C2S::MoveClient { target, .. }
        | C2S::SetTalker { target, .. }
        | C2S::EditClientDescription { target, .. }
        | C2S::BanWith { target, .. } => Some(*target),
        C2S::Ban { target: BanTarget::Client(t), .. } => Some(*t),
        C2S::WatchStream { streamer, .. } => Some(*streamer),
        C2S::SendText { target: TextTarget::Private(t), .. } => Some(*t),
        _ => None,
    }
}

/// Checks a picture posted to a chat; returns the name it is shown under.
fn check_picture(name: &str, data: &[u8]) -> Res<String> {
    if data.is_empty() || data.len() > MAX_CHAT_IMAGE {
        return Err(format!("Images can be at most {} MB", MAX_CHAT_IMAGE / (1024 * 1024)));
    }
    let ext = image_kind(data).ok_or("Not a supported image (PNG, JPEG, GIF, WebP or BMP)")?;
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = truncate(name.trim(), 100);
    Ok(if name.is_empty() { format!("image.{ext}") } else { name })
}

/// A picture someone wants as their avatar: a small square-ish PNG or JPEG.
fn check_avatar_image(data: &[u8]) -> Res {
    if data.len() > MAX_AVATAR_BYTES {
        return Err(format!("The picture is too big (at most {} KB)", MAX_AVATAR_BYTES / 1024));
    }
    if !matches!(image_kind(data), Some("png") | Some("jpg")) {
        return Err("The picture must be a PNG or JPEG".into());
    }
    match image_dims(data) {
        Some((w, h)) if (16..=MAX_AVATAR_DIM).contains(&w) && (16..=MAX_AVATAR_DIM).contains(&h) => Ok(()),
        _ => Err(format!("The picture must be between 16 and {MAX_AVATAR_DIM} pixels wide and high")),
    }
}

fn new_privilege_key() -> String {
    let b: [u8; 24] = crate::secrets::random_bytes();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// Constant-time comparison of two secrets.
fn ct_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let diff = a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y));
    std::hint::black_box(diff) == 0
}

pub fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Characters that are invisible or change the direction of text: they let names look
/// like other names (or hide parts of them).
fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200B}' | '\u{200C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}' | '\u{00AD}')
}

/// One line of user text (names, topics, reasons): no control or invisible characters,
/// trimmed, at most `max` characters.
pub fn clean_line(s: &str, max: usize) -> String {
    let s: String = s.chars().map(|c| if c == '\t' { ' ' } else { c }).filter(|c| !c.is_control() && !is_invisible(*c)).collect();
    truncate(s.trim(), max)
}

/// Multi-line user text (descriptions, welcome messages): like `clean_line`, but keeps
/// line breaks and tabs.
pub fn clean_text(s: &str, max: usize) -> String {
    let s: String = s.replace("\r\n", "\n").chars().filter(|c| (*c == '\n' || *c == '\t' || !c.is_control()) && !is_invisible(*c)).collect();
    truncate(&s, max)
}

/// The platform shown for a session. "Web" marks the web admin page and is set by the
/// server only, so an app cannot pass itself off as (or hide as) a web session.
fn client_platform(claimed: &str, web: bool) -> String {
    if web {
        return "Web".into();
    }
    let p = clean_line(claimed, 32);
    if p.is_empty() || p.eq_ignore_ascii_case("web") {
        "Unknown".into()
    } else {
        p
    }
}

fn sanitize_nick(n: &str) -> String {
    let n = clean_line(n, 30);
    if n.chars().count() < 1 {
        "Voxa User".into()
    } else {
        n
    }
}

#[cfg(test)]
mod platform_tests {
    use super::client_platform;

    #[test]
    fn apps_cannot_claim_to_be_the_web_page() {
        assert_eq!(client_platform("Android", false), "Android");
        assert_eq!(client_platform("Web", false), "Unknown");
        assert_eq!(client_platform(" wEb ", false), "Unknown");
        assert_eq!(client_platform("", false), "Unknown");
        assert_eq!(client_platform("Windows", true), "Web");
        assert!(client_platform(&"x".repeat(100), false).chars().count() <= 32);
    }
}
