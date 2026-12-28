//! Event invitations are private, durable references. They never add an RSVP,
//! grant channel access or put a guest list in a shared CalendarEvent.
use super::*;

pub(super) enum Event {
    Save(CalendarEvent, Option<ChannelId>),
    Existing(EventId),
}

#[derive(Default)]
pub(super) struct Inbox {
    // End times are local to the server, refreshed on edits. A recipient outside
    // a channel sees only that they have an invitation, not its private details.
    waiting: Vec<(EventInvitation, u64)>,
    shown: Vec<EventInvitation>,
}

fn current(i: &EventInvitation, until: u64, now: u64) -> bool {
    until > now && now.saturating_sub(i.sent_at) < OFFLINE_DAYS * 86_400
}

impl Server {
    pub(super) fn arrange(&self, st: &mut State, me: ClientId, ch: ChannelId, action: Event, invitees: Vec<String>) -> Res {
        if invitees.len() > MAX_EVENT_INVITEES || (invitees.is_empty() && matches!(action, Event::Existing(_))) {
            return Err(format!("Choose 1 to {MAX_EVENT_INVITEES} people"));
        }
        let mut cal = self.editable_calendar(st, me, ch, perm::CALENDAR_EVENTS)?;
        let s = st.session(me)?;
        if !invitees.is_empty() {
            if s.web || !s.client_at_least("1.42.0") || st.limited(s) {
                return Err("Event invitations require the Voxa app and your normal permissions".into());
            }
            self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)?;
        }
        let (sender, name) = (s.info.uid.clone(), s.info.nickname.clone());
        let mut places = None;
        let saving = matches!(action, Event::Save(..));
        let id = match action {
            Event::Save(event, meet) => {
                if let Some(m) = meet {
                    if ch != SERVER_CALENDAR
                        || m == NO_CHANNEL
                        || !st.sees_channel(s, m)
                        || !st.channels.get(&m).is_some_and(|c| !is_spacer(&c.info.name))
                    {
                        return Err("That channel does not exist".into());
                    }
                }
                let id = save_event(&mut cal, event, &sender, &name)?;
                Self::order_calendar(&mut cal);
                if ch == SERVER_CALENDAR {
                    let mut list = db(self.store.calendar_meet())?;
                    list.retain(|(e, _)| *e != id && cal.events.iter().any(|x| x.id == *e));
                    if let Some(m) = meet {
                        list.push((id, m));
                    }
                    places = Some(list);
                }
                id
            }
            Event::Existing(id) => id,
        };
        let now = now_unix();
        let mut changes = Vec::new();
        let mut until = 0;
        let count = invitees.len();
        let invite = EventInvitation { channel: ch, id, from_uid: sender, from_name: name, sent_at: now };
        if count > 0 {
            let e = cal.events.iter().find(|e| e.id == id).ok_or("Event not found")?;
            until = e.ends_at();
            if until <= now {
                return Err("This event is over".into());
            }
            Self::spend_invites(st, me, count)?;
            let mut unique = HashSet::new();
            for uid in invitees {
                if !unique.insert(uid.clone()) || e.rsvps.iter().any(|r| r.uid == uid) || !self.can_invite(st.session(me)?, &uid)? {
                    continue;
                }
                let mut list = db(self.store.invitations(&uid))?;
                list.retain(|i| current(i, u64::MAX, now) && (i.channel != ch || cal.events.iter().any(|x| x.id == i.id && x.ends_at() > now)));
                if list.len() >= MAX_EVENT_INBOX || list.iter().any(|i| (i.channel, i.id) == (ch, id)) {
                    continue;
                }
                list.push(invite.clone());
                changes.push((uid, list));
            }
        }
        db(self.store.save_calendar_changes(saving.then_some((ch, &cal)), places.as_deref(), &changes))?;
        if saving {
            self.calendar_changed(st, ch, &cal)?;
        }
        if count > 0 {
            for s in st.sessions.values_mut().filter(|s| s.client_at_least("1.42.0") && changes.iter().any(|(uid, _)| *uid == s.info.uid)) {
                s.invitations.waiting.push((invite.clone(), until));
            }
            self.refresh_invitations(st);
            st.send(me, S2C::EventInvitesSent { sent: changes.len() as u32, skipped: (count - changes.len()) as u32 });
        }
        Ok(())
    }

    /// A batch costs one token per recipient, in addition to the event or poll it is for.
    pub(super) fn spend_invites(st: &mut State, me: ClientId, count: usize) -> Res {
        let budget = &mut st.sessions.get_mut(&me).ok_or("Client not found")?.invite_budget;
        let available = (budget.0 + budget.1.elapsed().as_secs_f32()).min(MAX_EVENT_INVITEES as f32);
        if available < count as f32 {
            return Err("You are sending messages too fast. Please wait a moment.".into());
        }
        *budget = (available - count as f32, Instant::now());
        Ok(())
    }

    /// Whether private invitations can pass between someone and this (other) identity.
    pub(super) fn can_invite(&self, s: &Session, uid: &str) -> Res<bool> {
        Ok(uid != s.info.uid && self.check_dm_uid(s, uid).is_ok() && db(self.store.get_client(uid))?.is_some())
    }

    /// Revalidate against the current calendar after an offline interval. This also
    /// handles cancelled events, removed channels and blocks made on another device.
    pub(super) fn restore_invitations(&self, st: &mut State, me: ClientId) {
        let s = &st.sessions[&me];
        if !s.client_at_least("1.42.0") {
            return;
        }
        if let Err(e) = self.load_invitations(st, me) {
            warn!("could not load event invitations: {e}");
        }
    }

    fn load_invitations(&self, st: &mut State, me: ClientId) -> Res {
        let s = st.session(me)?;
        let uid = &s.info.uid;
        let list = db(self.store.invitations(uid))?;
        if list.is_empty() {
            return Ok(());
        }
        let n = list.len();
        let now = now_unix();
        let mut waiting = Vec::new();
        let mut ends = HashMap::new();
        for i in list {
            let ch = i.channel;
            if ch != SERVER_CALENDAR && !st.channels.contains_key(&ch) {
                continue;
            }
            if self.check_dm_uid(s, &i.from_uid).is_err() || db(self.store.get_client(&i.from_uid))?.is_none() {
                continue;
            }
            // Read each calendar at most once, retaining only IDs and end times.
            let times = match ends.entry(ch) {
                std::collections::hash_map::Entry::Occupied(v) => v.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let cal = db(self.store.calendar(ch))?;
                    v.insert(
                        cal.events.iter().filter(|e| !e.rsvps.iter().any(|r| r.uid == *uid)).map(|e| (e.id, e.ends_at())).collect::<HashMap<_, _>>(),
                    )
                }
            };
            if let Some(&until) = times.get(&i.id).filter(|&&end| current(&i, end, now)) {
                waiting.push((i, until));
            }
        }
        if n != waiting.len() {
            let kept = waiting.iter().map(|(i, _)| i.clone()).collect();
            db(self.store.save_calendar_changes(None, None, &[(uid.clone(), kept)]))?;
        }
        st.sessions.get_mut(&me).unwrap().invitations.waiting = waiting;
        self.refresh_invitations(st);
        Ok(())
    }

    /// Re-evaluate access when membership, groups, account status or visibility
    /// changes. Never infer recipients from the online list or publish that list.
    pub(super) fn refresh_invitations(&self, st: &mut State) {
        let now = now_unix();
        let mut updated = Vec::new();
        for (&id, s) in &st.sessions {
            let inbox = &s.invitations;
            if inbox.waiting.is_empty() && inbox.shown.is_empty() {
                continue;
            }
            let mut visible = Vec::new();
            if !st.limited(s) {
                for (i, end) in &inbox.waiting {
                    if !current(i, *end, now) || s.blocks.contains(&i.from_uid) {
                        continue;
                    }
                    let perms = if i.channel == SERVER_CALENDAR {
                        st.server_perms(s)
                    } else if st.channels.contains_key(&i.channel) && st.sees_channel(s, i.channel) {
                        self.perms_in(st, s, i.channel)
                    } else {
                        continue;
                    };
                    if perms & perm::CALENDAR_VIEW != 0 {
                        visible.push(i.clone());
                    }
                }
            }
            if inbox.shown != visible {
                updated.push((id, visible));
            }
        }
        for (id, visible) in updated {
            st.send(id, S2C::EventInvitations(visible.clone()));
            st.sessions.get_mut(&id).unwrap().invitations.shown = visible;
        }
        self.refresh_poll_invitations(st);
    }

    pub fn expire_invitations(&self) {
        let mut st = self.state.lock();
        let now = now_unix();
        let mut changed = false;
        for s in st.sessions.values_mut() {
            let waiting = &mut s.invitations.waiting;
            let before = waiting.len();
            waiting.retain(|(i, end)| current(i, *end, now));
            changed |= before != waiting.len();
            changed |= s.polls.expire(now);
        }
        if changed {
            self.refresh_invitations(&mut st);
        }
    }

    pub(super) fn calendar_invites_changed(&self, st: &mut State, ch: ChannelId, cal: &ChannelCalendar) {
        for s in st.sessions.values_mut() {
            s.invitations.waiting.retain_mut(|(i, until)| {
                if i.channel != ch {
                    return true;
                }
                let Some(event) = cal.events.iter().find(|e| e.id == i.id) else { return false };
                *until = event.ends_at();
                *until > now_unix() && !event.rsvps.iter().any(|r| r.uid == s.info.uid)
            });
        }
        self.refresh_invitations(st);
    }

    pub(super) fn dismiss_invitation(&self, st: &mut State, me: ClientId, channel: ChannelId, id: EventId) -> Res {
        let s = st.session(me)?;
        if !s.invitations.shown.iter().any(|i| (i.channel, i.id) == (channel, id)) {
            return Ok(());
        }
        let uid = s.info.uid.clone();
        self.remove_invitations(st, &uid, |i| (i.channel, i.id) == (channel, id))
    }

    pub(super) fn block_invitations(&self, st: &mut State, a: &str, b: &str) -> Res {
        for (uid, from) in [(a, b), (b, a)] {
            self.remove_invitations(st, uid, |i| i.from_uid == from)?;
            self.remove_poll_invitations(st, uid, |i| i.from_uid == from)?;
        }
        Ok(())
    }

    fn remove_invitations(&self, st: &mut State, uid: &str, remove: impl Fn(&EventInvitation) -> bool) -> Res {
        let mut list = db(self.store.invitations(uid))?;
        let n = list.len();
        list.retain(|i| !remove(i));
        if list.len() != n {
            db(self.store.save_calendar_changes(None, None, &[(uid.to_string(), list)]))?;
        }
        for s in st.sessions.values_mut().filter(|s| s.info.uid == uid) {
            s.invitations.waiting.retain(|(i, _)| !remove(i));
        }
        self.refresh_invitations(st);
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn login(srv: &Server, uid: &str, web: bool) -> (ClientId, mpsc::Receiver<Out>) {
        let (tx, rx) = mpsc::channel(128);
        let close = Arc::new(Notify::new());
        let hello = C2S::Hello {
            protocol: PROTOCOL_VERSION,
            version: MIN_CLIENT_VERSION.into(),
            platform: "test".into(),
            nickname: uid.into(),
            server_password: None,
            default_channel: None,
            default_channel_password: None,
        };
        let id = srv.login(uid.into(), "127.0.0.1".parse().unwrap(), hello, Outbox { tx, close: close.clone() }, close, web).unwrap();
        (id, rx)
    }

    fn event() -> CalendarEvent {
        CalendarEvent {
            id: 0,
            calendar: 0,
            title: "Weekend gathering".into(),
            description: String::new(),
            start: now_unix() + 3600,
            duration_min: 60,
            max_people: Some(5),
            created_by: "fake".into(),
            created_uid: "fake".into(),
            rsvps: Vec::new(),
        }
    }

    pub fn fixture(test: impl FnOnce(&Server)) {
        let dir = std::env::temp_dir().join(format!("voxa-invites-{}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("test.redb"), &[48; 32]).unwrap();
        let srv = Server::new(Config::default(), dir.clone(), store, KeyPair::generate()).unwrap();
        test(&srv);
        drop(srv);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn protected_login_does_not_claim_an_identity_or_drain_its_inbox() {
        fixture(|srv| {
            let (host, _h) = login(srv, "Host", false);
            srv.state.lock().sessions.get_mut(&host).unwrap().info.server_groups = vec![GROUP_ADMIN];
            srv.handle(host, C2S::SetAccountPolicy(AccountPolicy { mode: AccountMode::Optional, mfa_for_staff: false }));
            let (guest, _g) = login(srv, "Guest", false);
            srv.remove_session(guest, LeaveReason::TimedOut);
            let token = crate::accounts::new_token();
            let rec =
                AccountRec { username: "guest".into(), tokens: vec![(crate::accounts::sha256_hex(&token), now_unix() + 60)], ..Default::default() };
            assert!(srv.store.save_account("Guest", &rec).unwrap());
            let (a, mut first) = login(srv, "Guest", false);
            let (b, mut second) = login(srv, "Guest", false);
            let (web, mut page) = login(srv, "Guest", true);
            let (stale, mut idle) = login(srv, "Guest", false);
            assert!(matches!(idle.try_recv(), Ok(Out::Msg(S2C::SignInRequired { .. }))));
            srv.state.lock().pending.get_mut(&stale).unwrap().started -= std::time::Duration::from_secs(301);
            srv.expire_sign_ins();
            assert!(matches!(idle.try_recv(), Ok(Out::Msg(S2C::Refused(_)))));
            assert!(!srv.state.lock().pending.contains_key(&stale));
            for rx in [&mut first, &mut second, &mut page] {
                assert!(matches!(rx.try_recv(), Ok(Out::Msg(S2C::SignInRequired { .. }))));
            }
            assert_eq!(srv.state.lock().sessions.len(), 1);
            srv.handle(host, C2S::SendOffline { to_uid: "Guest".into(), text: "hello".into() });
            srv.handle(host, C2S::SaveEventWithInvites { channel: SERVER_CALENDAR, event: event(), meet: None, invitees: vec!["Guest".into()] });
            srv.handle(a, C2S::ResumeAccount("expired".into()));
            assert!(matches!(first.try_recv(), Ok(Out::Msg(S2C::Error(_)))));
            assert!(first.try_recv().is_err() && second.try_recv().is_err() && page.try_recv().is_err());
            assert_eq!(srv.store.offline_count("Guest").unwrap(), 1);
            let snapshot = srv.data_dir.join("snapshot.redb");
            srv.store.snapshot_to(&snapshot).unwrap();
            let restored = Store::open(&snapshot, &[48; 32]).unwrap();
            let invites = restored.invitations("Guest").unwrap();
            assert_eq!(invites.len(), 1);
            assert_eq!(invites[0].from_name, "Host");
            assert_eq!(invites[0].id, restored.calendar(SERVER_CALENDAR).unwrap().events[0].id);
            srv.handle(b, C2S::ResumeAccount(token.clone()));
            assert!(matches!(second.try_recv(), Ok(Out::Msg(S2C::Welcome { .. }))));
            assert_eq!(srv.store.offline_count("Guest").unwrap(), 0);
            assert_eq!(srv.state.lock().sessions[&b].invitations.shown, invites);
            srv.handle(a, C2S::ResumeAccount(token.clone()));
            assert!(matches!(first.try_recv(), Ok(Out::Msg(S2C::Refused(_)))));
            srv.handle(web, C2S::ResumeAccount(token));
            assert!(matches!(page.try_recv(), Ok(Out::Msg(S2C::Welcome { .. }))));
            assert!(srv.state.lock().sessions[&b].signed_in);
            srv.handle(b, C2S::DismissEventInvite { channel: SERVER_CALENDAR, id: invites[0].id });
            assert!(srv.store.invitations("Guest").unwrap().is_empty());
            assert!(srv.state.lock().sessions[&web].invitations.shown.is_empty());
            // An RSVP directly from the calendar also acknowledges the invite.
            let id = invites[0].id;
            srv.handle(host, C2S::InviteToEvent { channel: SERVER_CALENDAR, id, invitees: vec!["Guest".into()] });
            assert_eq!(srv.store.invitations("Guest").unwrap().len(), 1);
            srv.handle(b, C2S::AnswerEvent { channel: SERVER_CALENDAR, id, answer: Some(RsvpAnswer::Maybe) });
            srv.handle(b, C2S::AnswerEvent { channel: SERVER_CALENDAR, id, answer: None });
            assert!(srv.store.invitations("Guest").unwrap().is_empty());
            assert!(srv.state.lock().sessions[&web].invitations.shown.is_empty());
        });
    }

    #[test]
    fn invitations_respect_visibility_blocks_cancellation_and_batch_limits() {
        fixture(|srv| {
            let (host, mut h) = login(srv, "Host", false);
            let (guest, _g) = login(srv, "Guest", false);
            srv.state.lock().sessions.get_mut(&host).unwrap().info.server_groups = vec![GROUP_ADMIN];
            let mut edit = ChannelEdit::new_default(None);
            edit.name = "Team".into();
            srv.handle(host, C2S::CreateChannel(edit));
            let ch = srv.state.lock().sessions[&host].info.channel;
            assert_ne!(ch, srv.state.lock().default_channel());
            srv.handle(host, C2S::SetChannelHidden { channel: ch, groups: vec![GROUP_NORMAL] });
            let arrange = |n| C2S::SaveEventWithInvites { channel: ch, event: event(), meet: None, invitees: vec!["Guest".into(); n] };
            srv.handle(host, arrange(MAX_EVENT_INVITEES + 1));
            assert!(srv.store.calendar(ch).unwrap().events.is_empty());
            srv.handle(host, arrange(2));
            let queued = srv.store.invitations("Guest").unwrap();
            assert_eq!(queued.len(), 1);
            assert!(srv.state.lock().sessions[&guest].invitations.shown.is_empty());
            srv.handle(host, C2S::SetChannelHidden { channel: ch, groups: vec![] });
            assert_eq!(srv.state.lock().sessions[&guest].invitations.shown, queued);
            srv.handle(host, C2S::DeleteEvent { channel: ch, id: queued[0].id });
            assert!(srv.state.lock().sessions[&guest].invitations.shown.is_empty());
            srv.handle(host, arrange(1));
            assert_eq!(srv.state.lock().sessions[&guest].invitations.shown.len(), 1);
            srv.handle(guest, C2S::BlockDm { uid: "Host".into(), block: true });
            assert!(srv.store.invitations("Guest").unwrap().is_empty());
            srv.handle(host, arrange(1));
            assert!(srv.store.invitations("Guest").unwrap().is_empty());
            assert!(std::iter::from_fn(|| h.try_recv().ok()).any(|m| matches!(m, Out::Msg(S2C::EventInvitesSent { sent: 0, skipped: 1 }))));
        });
    }
}
