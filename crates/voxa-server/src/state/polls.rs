//! Polls in channel chats (1.33.0+). A poll belongs to the chat message that announces
//! it. Who may use one is worked out again for every request: people who may read that
//! chat, and people its creator invited, who reach this one poll and nothing else.
use super::*;

/// The first Voxa that knows polls.
const CLIENT: &str = "1.43.0";

/// Someone's poll invitations: everything stored for them, and what they can use at the
/// moment. The second is what their app was told, and the only one that opens a poll.
#[derive(Default)]
pub(super) struct PollInbox {
    waiting: Vec<PollInvitation>,
    shown: Vec<PollInvitation>,
}

impl PollInbox {
    fn invited(&self, ch: ChannelId, id: MessageId) -> bool {
        self.shown.iter().any(|i| (i.channel, i.id) == (ch, id))
    }

    /// Drops invitations that are too old; true if there were any.
    pub(super) fn expire(&mut self, now: u64) -> bool {
        let before = self.waiting.len();
        self.waiting.retain(|i| current(i, now));
        before != self.waiting.len()
    }
}

fn current(i: &PollInvitation, now: u64) -> bool {
    now.saturating_sub(i.sent_at) < OFFLINE_DAYS * 86_400
}

impl PollRec {
    /// Checks what someone typed into a new poll.
    fn new(d: PollDraft, uid: &str, name: &str) -> Res<PollRec> {
        let question = clean_line(&d.question, MAX_POLL_QUESTION);
        if question.is_empty() {
            return Err("A poll needs a question".into());
        }
        let options: Vec<String> = d.options.iter().take(MAX_POLL_OPTIONS + 1).map(|o| clean_line(o, MAX_POLL_OPTION)).filter(|o| !o.is_empty()).collect();
        if d.options.len() > MAX_POLL_OPTIONS || options.len() < 2 {
            return Err(format!("A poll needs 2 to {MAX_POLL_OPTIONS} answers"));
        }
        if options.iter().map(|o| o.to_lowercase()).collect::<HashSet<_>>().len() != options.len() {
            return Err("Two answers of the poll are the same".into());
        }
        if d.secs.is_some_and(|s| !(MIN_POLL_SECS..=MAX_POLL_SECS).contains(&s)) {
            return Err(format!("A poll can run for at most {} days", MAX_POLL_SECS / 86_400));
        }
        let created = now_unix();
        Ok(PollRec {
            question,
            options,
            multiple: d.multiple,
            anonymous: d.anonymous,
            created_uid: uid.into(),
            created_by: name.into(),
            created,
            ends: d.secs.map(|s| created + s),
            closed: false,
            votes: Vec::new(),
        })
    }

    fn open(&self) -> bool {
        !self.closed && self.ends.is_none_or(|t| t > now_unix())
    }

    /// The message that announces it, for apps and searches that only know text.
    fn text(&self) -> String {
        let answers: String = self.options.iter().enumerate().map(|(i, o)| format!("\n{}. {o}", i + 1)).collect();
        format!("📊 {}{answers}", self.question)
    }

    /// The poll and its results, without anyone's own vote.
    fn info(&self, channel: ChannelId, id: MessageId) -> PollInfo {
        let mut options: Vec<(String, u32)> = self.options.iter().map(|o| (o.clone(), 0)).collect();
        for o in self.votes.iter().flat_map(|v| &v.options) {
            if let Some((_, n)) = options.get_mut(usize::from(*o)) {
                *n += 1;
            }
        }
        PollInfo {
            channel,
            id,
            question: self.question.clone(),
            options,
            multiple: self.multiple,
            anonymous: self.anonymous,
            created_uid: self.created_uid.clone(),
            created_by: self.created_by.clone(),
            created: self.created,
            ends: self.ends,
            closed: self.closed,
            voters: self.votes.len() as u32,
            mine: Vec::new(),
        }
    }

    fn seen_by(&self, uid: &str, channel: ChannelId, id: MessageId) -> PollInfo {
        let mine = self.votes.iter().find(|v| v.uid == uid).map(|v| v.options.clone()).unwrap_or_default();
        PollInfo { mine, ..self.info(channel, id) }
    }
}

impl Server {
    /// People who may read the channel's chat, or who were invited to this poll.
    fn may_see_poll(&self, st: &State, s: &Session, ch: ChannelId, id: MessageId) -> bool {
        s.polls.invited(ch, id) || self.history_channel(st, s, TextTarget::Channel(ch)).is_ok()
    }

    /// A poll for someone who may see it. For anyone else it does not exist.
    fn poll_for(&self, st: &State, s: &Session, ch: ChannelId, id: MessageId) -> Res<PollRec> {
        let poll = if self.may_see_poll(st, s, ch, id) { db(self.store.poll(ch, id))? } else { None };
        poll.ok_or_else(|| "Poll not found (it may have been deleted)".into())
    }

    pub(super) fn create_poll(&self, st: &mut State, me: ClientId, ch: ChannelId, draft: PollDraft, invitees: Vec<String>) -> Res {
        let s = st.session(me)?;
        if s.info.channel != ch {
            return Err("You can only start a poll in the channel you are in".into());
        }
        let perms = self.perms_in(st, s, ch);
        self.need(perms, perm::CHANNEL_CHAT)?;
        self.need(perms, perm::POLL_CREATE)?;
        let (uid, name) = (s.info.uid.clone(), s.info.nickname.clone());
        let poll = PollRec::new(draft, &uid, &name)?;
        self.check_poll_invites(st, me, invitees.len())?;
        st.spend_chat(me)?;
        let id = db(self.store.new_message_id())?;
        let invite = PollInvitation { channel: ch, id, from_uid: uid.clone(), from_name: name.clone(), sent_at: poll.created };
        let (count, inboxes) = (invitees.len(), self.poll_inboxes(st, me, &invite, &poll, invitees)?);
        let message = StoredMessage { from_uid: uid, from_name: name, ts: poll.created, text: poll.text() };
        db(self.store.save_poll(ch, id, &poll, Some(&message), &inboxes))?;
        info!("{} started a poll in channel {ch}", message.from_name);
        self.poll_changed(st, ch, id, &poll, me);
        let StoredMessage { from_uid, from_name, ts, text } = message;
        st.broadcast_channel(ch, S2C::Text(ChatMessage { id, target: TextTarget::Channel(ch), from: Some(me), from_uid, from_name, ts, text }));
        self.poll_invited(st, me, invite, &inboxes, count);
        Ok(())
    }

    /// Votes, changes a vote or (with no options) takes it back. Not logged.
    pub(super) fn vote_poll(&self, st: &mut State, me: ClientId, ch: ChannelId, id: MessageId, mut options: Vec<u8>) -> Res {
        st.spend_chat(me)?;
        let s = st.session(me)?;
        let mut poll = self.poll_for(st, s, ch, id)?;
        self.need(self.perms_in(st, s, ch), perm::POLL_VOTE)?;
        if !poll.open() {
            return Err("This poll is over".into());
        }
        options.sort_unstable();
        options.dedup();
        if options.last().is_some_and(|o| usize::from(*o) >= poll.options.len()) || (options.len() > 1 && !poll.multiple) {
            return Err("That is not an answer of this poll".into());
        }
        let vote = PollVoter { uid: s.info.uid.clone(), name: if poll.anonymous { String::new() } else { s.info.nickname.clone() }, options };
        let voted = poll.votes.iter().position(|v| v.uid == vote.uid);
        match voted {
            Some(i) if vote.options.is_empty() => {
                poll.votes.remove(i);
            }
            Some(i) if poll.votes[i].options == vote.options => return Ok(()),
            Some(i) => poll.votes[i] = vote,
            None if vote.options.is_empty() => return Ok(()),
            None if poll.votes.len() >= MAX_POLL_VOTERS => return Err("This poll has as many votes as it can hold".into()),
            None => poll.votes.push(vote),
        }
        db(self.store.save_poll(ch, id, &poll, None, &[]))?;
        self.poll_changed(st, ch, id, &poll, me);
        Ok(())
    }

    pub(super) fn close_poll(&self, st: &mut State, me: ClientId, ch: ChannelId, id: MessageId) -> Res {
        st.spend_chat(me)?;
        let s = st.session(me)?;
        let mut poll = self.poll_for(st, s, ch, id)?;
        if poll.created_uid != s.info.uid {
            self.need(self.perms_in(st, s, ch), perm::CHAT_DELETE)?;
        }
        if !poll.open() {
            return Ok(());
        }
        poll.closed = true;
        db(self.store.save_poll(ch, id, &poll, None, &[]))?;
        info!("{} ended a poll of {} in channel {ch}", s.info.nickname, poll.created_by);
        self.poll_changed(st, ch, id, &poll, me);
        Ok(())
    }

    /// Only the person who started a poll brings in people from outside its channel, and
    /// only while they can see it themselves.
    pub(super) fn invite_to_poll(&self, st: &mut State, me: ClientId, ch: ChannelId, id: MessageId, invitees: Vec<String>) -> Res {
        if invitees.is_empty() {
            return Err(format!("Choose 1 to {MAX_EVENT_INVITEES} people"));
        }
        self.check_poll_invites(st, me, invitees.len())?;
        st.spend_chat(me)?;
        let s = st.session(me)?;
        let poll = self.poll_for(st, s, ch, id)?;
        if poll.created_uid != s.info.uid {
            return Err("Only the person who started a poll can invite people to it".into());
        }
        if !poll.open() {
            return Err("This poll is over".into());
        }
        let invite = PollInvitation { channel: ch, id, from_uid: s.info.uid.clone(), from_name: s.info.nickname.clone(), sent_at: now_unix() };
        let (count, inboxes) = (invitees.len(), self.poll_inboxes(st, me, &invite, &poll, invitees)?);
        db(self.store.save_poll(ch, id, &poll, None, &inboxes))?;
        self.poll_invited(st, me, invite, &inboxes, count);
        Ok(())
    }

    /// Who voted for what, unless the poll promised that nobody can see it.
    pub(super) fn poll_voters(&self, st: &mut State, me: ClientId, ch: ChannelId, id: MessageId) -> Res {
        st.spend_chat(me)?;
        let poll = self.poll_for(st, st.session(me)?, ch, id)?;
        if poll.anonymous {
            return Err("This poll is anonymous: nobody can see who voted for what".into());
        }
        st.send_if_supported(me, CLIENT, S2C::PollVoters { channel: ch, id, voters: poll.votes });
        Ok(())
    }

    /// Sends someone the polls among the messages of a chat they are about to get.
    pub(super) fn send_polls(&self, st: &State, me: ClientId, ch: ChannelId, ids: &[MessageId]) -> Res {
        let s = st.session(me)?;
        if ch == SERVER_CHAT_CHANNEL || !s.client_at_least(CLIENT) {
            return Ok(());
        }
        let polls: Vec<PollInfo> = db(self.store.polls(ch, ids))?.iter().map(|(id, p)| p.seen_by(&s.info.uid, ch, *id)).collect();
        if !polls.is_empty() {
            st.send(me, S2C::Polls(polls));
        }
        Ok(())
    }

    /// Sends a new or changed poll to the people in its channel and those invited to it.
    /// `me` caused it, maybe as an administrator looking in from another channel.
    fn poll_changed(&self, st: &State, ch: ChannelId, id: MessageId, poll: &PollRec, me: ClientId) {
        let info = poll.info(ch, id);
        let votes: HashMap<&str, &Vec<u8>> = poll.votes.iter().map(|v| (v.uid.as_str(), &v.options)).collect();
        for s in st.sessions.values().filter(|s| s.info.id == me || s.info.channel == ch || s.polls.invited(ch, id)) {
            if s.client_at_least(CLIENT) && self.may_see_poll(st, s, ch, id) {
                let mine = votes.get(s.info.uid.as_str()).map(|v| v.to_vec()).unwrap_or_default();
                s.tx.send(Out::Msg(S2C::Polls(vec![PollInfo { mine, ..info.clone() }])));
            }
        }
    }

    // ------------------------------------------------------------------ invitations

    fn check_poll_invites(&self, st: &State, me: ClientId, count: usize) -> Res {
        if count == 0 {
            return Ok(());
        }
        if count > MAX_EVENT_INVITEES {
            return Err(format!("Choose 1 to {MAX_EVENT_INVITEES} people"));
        }
        let s = st.session(me)?;
        if s.web || !s.client_at_least(CLIENT) || st.limited(s) {
            return Err("Poll invitations require the Voxa app and your normal permissions".into());
        }
        self.need(st.server_perms(s), perm::PRIVATE_MESSAGE)
    }

    /// The inboxes that change when these people are invited. The sender only ever learns
    /// how many were left out, not who or why.
    fn poll_inboxes(&self, st: &mut State, me: ClientId, invite: &PollInvitation, poll: &PollRec, invitees: Vec<String>) -> Res<Vec<(String, Vec<PollInvitation>)>> {
        if invitees.is_empty() {
            return Ok(Vec::new());
        }
        Self::spend_invites(st, me, invitees.len())?;
        let s = st.session(me)?;
        let now = now_unix();
        let mut out: Vec<(String, Vec<PollInvitation>)> = Vec::new();
        for uid in invitees {
            // Skipping people who voted would show who took part in an anonymous poll.
            let voted = !poll.anonymous && poll.votes.iter().any(|v| v.uid == uid);
            if voted || out.iter().any(|(u, _)| *u == uid) || !self.can_invite(s, &uid)? {
                continue;
            }
            let mut list = db(self.store.poll_invitations(&uid))?;
            list.retain(|i| current(i, now));
            if list.len() >= MAX_EVENT_INBOX || list.iter().any(|i| (i.channel, i.id) == (invite.channel, invite.id)) {
                continue;
            }
            list.push(invite.clone());
            out.push((uid, list));
        }
        Ok(out)
    }

    /// Tells invited people who are online, and the sender how many were invited.
    fn poll_invited(&self, st: &mut State, me: ClientId, invite: PollInvitation, inboxes: &[(String, Vec<PollInvitation>)], count: usize) {
        if count == 0 {
            return;
        }
        for s in st.sessions.values_mut().filter(|s| !s.web && s.client_at_least(CLIENT) && inboxes.iter().any(|(uid, _)| *uid == s.info.uid)) {
            s.polls.waiting.push(invite.clone());
        }
        self.refresh_poll_invitations(st);
        st.send(me, S2C::EventInvitesSent { sent: inboxes.len() as u32, skipped: (count - inboxes.len()) as u32 });
    }

    /// The invitations of someone who just connected, without polls and channels that are
    /// gone and people blocked or removed in the meantime.
    pub(super) fn restore_poll_invitations(&self, st: &mut State, me: ClientId) {
        if let Err(e) = self.load_poll_invitations(st, me) {
            warn!("could not load poll invitations: {e}");
        }
    }

    fn load_poll_invitations(&self, st: &mut State, me: ClientId) -> Res {
        let s = st.session(me)?;
        if s.web || !s.client_at_least(CLIENT) {
            return Ok(());
        }
        let stored = db(self.store.poll_invitations(&s.info.uid))?;
        let now = now_unix();
        let mut waiting = Vec::new();
        for i in &stored {
            if current(i, now) && st.channels.contains_key(&i.channel) && self.can_invite(s, &i.from_uid)? && db(self.store.poll(i.channel, i.id))?.is_some() {
                waiting.push(i.clone());
            }
        }
        if waiting.len() != stored.len() {
            db(self.store.save_poll_invitations(&s.info.uid, waiting.clone()))?;
        }
        st.sessions.get_mut(&me).ok_or("Client not found")?.polls.waiting = waiting;
        self.refresh_poll_invitations(st);
        Ok(())
    }

    /// Works out again who can use which invitation, after anything that changes what
    /// people see or may do, and tells those for whom it changed.
    pub(super) fn refresh_poll_invitations(&self, st: &mut State) {
        let now = now_unix();
        let mut updated = Vec::new();
        for (&id, s) in st.sessions.iter().filter(|(_, s)| !(s.polls.waiting.is_empty() && s.polls.shown.is_empty())) {
            let usable = |i: &&PollInvitation| {
                current(i, now) && !s.blocks.contains(&i.from_uid) && st.channels.contains_key(&i.channel) && self.perms_in(st, s, i.channel) & perm::POLL_VOTE != 0
            };
            let shown: Vec<PollInvitation> = if st.limited(s) { Vec::new() } else { s.polls.waiting.iter().filter(usable).cloned().collect() };
            if shown != s.polls.shown {
                updated.push((id, shown));
            }
        }
        for (id, shown) in updated {
            let Some(s) = st.sessions.get_mut(&id) else { continue };
            let polls: Vec<PollInfo> = shown
                .iter()
                .filter(|i| !s.polls.shown.contains(i))
                .filter_map(|i| self.store.poll(i.channel, i.id).ok().flatten().map(|p| p.seen_by(&s.info.uid, i.channel, i.id)))
                .collect();
            if !polls.is_empty() {
                s.tx.send(Out::Msg(S2C::Polls(polls)));
            }
            s.tx.send(Out::Msg(S2C::PollInvitations(shown.clone())));
            s.polls.shown = shown;
        }
    }

    /// Withdraws invitations to polls that were deleted. Those of people who are offline
    /// go when they connect.
    pub(super) fn polls_gone(&self, st: &mut State, gone: impl Fn(&PollInvitation) -> bool) {
        for s in st.sessions.values_mut() {
            s.polls.waiting.retain(|i| !gone(i));
        }
        self.refresh_poll_invitations(st);
    }

    pub(super) fn dismiss_poll_invitation(&self, st: &mut State, me: ClientId, ch: ChannelId, id: MessageId) -> Res {
        let s = st.session(me)?;
        if !s.polls.invited(ch, id) {
            return Ok(());
        }
        let uid = s.info.uid.clone();
        self.remove_poll_invitations(st, &uid, |i| (i.channel, i.id) == (ch, id))
    }

    pub(super) fn remove_poll_invitations(&self, st: &mut State, uid: &str, remove: impl Fn(&PollInvitation) -> bool) -> Res {
        let mut list = db(self.store.poll_invitations(uid))?;
        let before = list.len();
        list.retain(|i| !remove(i));
        if list.len() != before {
            db(self.store.save_poll_invitations(uid, list))?;
        }
        for s in st.sessions.values_mut().filter(|s| s.info.uid == uid) {
            s.polls.waiting.retain(|i| !remove(i));
        }
        self.refresh_poll_invitations(st);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::invitations::tests::{fixture, login};
    use super::*;

    fn draft(question: &str, options: &[&str]) -> PollDraft {
        PollDraft { question: question.into(), options: options.iter().map(|o| o.to_string()).collect(), ..Default::default() }
    }

    /// Someone on the server, and what they were sent since the last look.
    struct Person<'a> {
        srv: &'a Server,
        id: ClientId,
        rx: mpsc::Receiver<Out>,
    }

    impl<'a> Person<'a> {
        fn new(srv: &'a Server, uid: &str) -> Self {
            let (id, rx) = login(srv, uid, false);
            Person { srv, id, rx }
        }

        fn got(&mut self) -> Vec<S2C> {
            std::iter::from_fn(|| self.rx.try_recv().ok()).filter_map(|o| if let Out::Msg(m) = o { Some(m) } else { None }).collect()
        }

        /// What someone gets back for a message, with the flood limits out of the way.
        fn say(&mut self, msg: C2S) -> Vec<S2C> {
            self.got();
            {
                let mut st = self.srv.state.lock();
                let s = st.sessions.get_mut(&self.id).unwrap();
                s.chat_budget = (CHAT_BURST, Instant::now());
                s.invite_budget = (MAX_EVENT_INVITEES as f32, Instant::now());
            }
            self.srv.handle(self.id, msg);
            self.got()
        }

        fn refused(&mut self, msg: C2S) -> String {
            let got = self.say(msg);
            match got.as_slice() {
                [S2C::Error(e)] => e.clone(),
                _ => panic!("expected only an error: {got:?}"),
            }
        }

        fn admin(self) -> Self {
            self.srv.state.lock().sessions.get_mut(&self.id).unwrap().info.server_groups = vec![GROUP_ADMIN];
            self
        }

        fn channel(&self) -> ChannelId {
            self.srv.state.lock().sessions[&self.id].info.channel
        }

        fn shown(&self) -> Vec<MessageId> {
            self.srv.state.lock().sessions[&self.id].polls.shown.iter().map(|i| i.id).collect()
        }

        /// Starts a poll where they are; returns its id.
        fn poll(&mut self, poll: PollDraft, invitees: &[&str]) -> MessageId {
            let channel = self.channel();
            let got = self.say(C2S::CreatePoll { channel, poll, invitees: invitees.iter().map(|u| u.to_string()).collect() });
            let [S2C::Polls(p), S2C::Text(m), ..] = got.as_slice() else { panic!("the poll must come right before its message: {got:?}") };
            assert_eq!((p.len(), p[0].id, p[0].channel), (1, m.id, channel));
            assert!(m.text.starts_with("📊 ") && m.text.contains(&p[0].question));
            m.id
        }
    }

    fn polls(got: &[S2C]) -> Vec<&PollInfo> {
        got.iter().filter_map(|m| if let S2C::Polls(p) = m { Some(p) } else { None }).flatten().collect()
    }

    /// An administrator in a channel of their own; everyone else is in the default one.
    fn team(srv: &Server) -> (Person<'_>, ChannelId) {
        let mut host = Person::new(srv, "Host").admin();
        let mut edit = ChannelEdit::new_default(None);
        edit.name = "Team".into();
        host.say(C2S::CreateChannel(edit));
        let ch = host.channel();
        assert_ne!(ch, srv.state.lock().default_channel());
        (host, ch)
    }

    #[test]
    fn an_invitation_opens_one_poll_and_nothing_else() {
        fixture(|srv| {
            let (mut host, ch) = team(srv);
            let (mut guest, mut other) = (Person::new(srv, "Guest"), Person::new(srv, "Other"));
            guest.got();
            other.got();
            let secret = host.poll(draft("Secret?", &["Yes", "No"]), &[]);
            assert!(guest.got().is_empty());
            let id = host.poll(draft("Dinner?", &["Pizza", "Sushi"]), &["Guest", "Guest", "Host", "Nobody"]);
            let got = guest.got();
            let [S2C::Polls(p), S2C::PollInvitations(i)] = got.as_slice() else { panic!("{got:?}") };
            assert_eq!((p.len(), p[0].id, i.len(), i[0].id, i[0].from_name.as_str()), (1, id, 1, id, "Host"));
            assert!(other.got().is_empty());

            // The invited person votes from outside the channel; both sides see the result.
            let got = guest.say(C2S::VotePoll { channel: ch, id, options: vec![1] });
            assert!(matches!(polls(&got)[..], [p] if p.mine == [1] && p.options == [("Pizza".into(), 0), ("Sushi".into(), 1)] && p.voters == 1));
            assert!(matches!(polls(&host.got())[..], [p] if p.mine.is_empty() && p.options[1].1 == 1));
            assert!(other.got().is_empty());

            // Everything else about that channel stays closed, and says no more than for a
            // poll that does not exist.
            let missing = guest.refused(C2S::VotePoll { channel: ch, id: 999, options: vec![0] });
            for (who, id) in [(&mut guest, secret), (&mut other, id)] {
                for msg in [
                    C2S::VotePoll { channel: ch, id, options: vec![0] },
                    C2S::ClosePoll { channel: ch, id },
                    C2S::GetPollVoters { channel: ch, id },
                    C2S::InviteToPoll { channel: ch, id, invitees: vec!["Host".into()] },
                ] {
                    assert_eq!(who.refused(msg), missing);
                }
            }
            guest.refused(C2S::FetchHistory { target: TextTarget::Channel(ch), before: None, limit: 50 });
            guest.refused(C2S::GetPins(TextTarget::Channel(ch)));
            guest.refused(C2S::CreatePoll { channel: ch, poll: draft("Mine?", &["Yes", "No"]), invitees: vec![] });
            // Being invited does not make it theirs to end or to pass on.
            guest.refused(C2S::ClosePoll { channel: ch, id });
            guest.refused(C2S::InviteToPoll { channel: ch, id, invitees: vec!["Other".into()] });
            assert!(other.got().is_empty() && srv.store.poll_invitations("Other").unwrap().is_empty());

            // Hiding the channel takes the poll away, showing it gives it back.
            host.say(C2S::SetChannelHidden { channel: ch, groups: vec![GROUP_NORMAL] });
            assert!(guest.got().iter().any(|m| matches!(m, S2C::PollInvitations(i) if i.is_empty())));
            assert_eq!(guest.refused(C2S::VotePoll { channel: ch, id, options: vec![0] }), "Channel not found");
            host.say(C2S::VotePoll { channel: ch, id, options: vec![0] });
            assert!(polls(&guest.got()).is_empty());
            host.say(C2S::SetChannelHidden { channel: ch, groups: vec![] });
            assert!(matches!(polls(&guest.got())[..], [p] if p.mine == [1] && p.voters == 2));

            // The poll goes with its message, for the invited as well.
            host.say(C2S::DeleteMessage { target: TextTarget::Channel(ch), id });
            assert!(guest.shown().is_empty());
            assert_eq!(guest.refused(C2S::VotePoll { channel: ch, id, options: vec![0] }), missing);
        });
    }

    #[test]
    fn invitations_wait_and_end_with_a_dismissal_a_block_or_the_poll() {
        fixture(|srv| {
            let guest = Person::new(srv, "Guest");
            srv.remove_session(guest.id, LeaveReason::TimedOut);
            let (mut host, ch) = team(srv);
            let ids: Vec<MessageId> = ["One?", "Two?", "Three?"].iter().map(|q| host.poll(draft(q, &["Yes", "No"]), &["Guest"])).collect();
            let mut guest = Person::new(srv, "Guest");
            assert_eq!(guest.shown(), ids);
            assert_eq!(polls(&guest.got()).len(), 3);
            // The web page has no invitations, and does not use up the app's.
            let web = login(srv, "Guest", true).0;
            assert!(srv.state.lock().sessions[&web].polls.shown.is_empty());
            // A dismissed one stays away, and so does one whose poll went meanwhile.
            guest.say(C2S::DismissPollInvite { channel: ch, id: ids[0] });
            assert_eq!(guest.shown(), ids[1..]);
            srv.remove_session(guest.id, LeaveReason::TimedOut);
            host.say(C2S::DeleteMessage { target: TextTarget::Channel(ch), id: ids[1] });
            let mut guest = Person::new(srv, "Guest");
            assert_eq!(guest.shown(), ids[2..]);
            assert_eq!(srv.store.poll_invitations("Guest").unwrap().len(), 1);
            // Too old ones go by themselves, blocked people's at once and for good.
            guest.say(C2S::BlockDm { uid: "Host".into(), block: true });
            assert!(guest.shown().is_empty() && srv.store.poll_invitations("Guest").unwrap().is_empty());
            let got = host.say(C2S::InviteToPoll { channel: ch, id: ids[2], invitees: vec!["Guest".into()] });
            assert!(matches!(got[..], [S2C::EventInvitesSent { sent: 0, skipped: 1 }]));
            guest.say(C2S::BlockDm { uid: "Host".into(), block: false });
            host.say(C2S::InviteToPoll { channel: ch, id: ids[2], invitees: vec!["Guest".into()] });
            assert_eq!(guest.shown(), ids[2..]);
            srv.state.lock().sessions.get_mut(&guest.id).unwrap().polls.waiting[0].sent_at = 0;
            srv.expire_invitations();
            assert!(guest.shown().is_empty());
        });
    }

    #[test]
    fn a_vote_counts_once_and_only_while_the_poll_runs() {
        fixture(|srv| {
            let (mut a, mut b) = (Person::new(srv, "A"), Person::new(srv, "B"));
            let ch = a.channel();
            let id = a.poll(draft("Which?", &["X", "Y", "Z"]), &[]);
            let vote = |options: &[u8]| C2S::VotePoll { channel: ch, id, options: options.to_vec() };
            let totals = || {
                let info = srv.store.poll(ch, id).unwrap().unwrap().info(ch, id);
                (info.options.iter().map(|o| o.1).collect::<Vec<_>>(), info.voters)
            };
            b.say(vote(&[0]));
            b.say(vote(&[2]));
            assert_eq!(totals(), (vec![0, 0, 1], 1));
            for bad in [&[0u8, 1][..], &[3], &[255]] {
                b.refused(vote(bad));
            }
            assert_eq!(totals(), (vec![0, 0, 1], 1));
            // The same person on the web page still has one vote.
            srv.handle(login(srv, "B", true).0, vote(&[1]));
            assert_eq!(totals(), (vec![0, 1, 0], 1));
            b.say(vote(&[]));
            assert_eq!(totals(), (vec![0, 0, 0], 0));
            // Guests may read polls, not vote in them.
            srv.state.lock().sessions.get_mut(&b.id).unwrap().info.server_groups = vec![GROUP_GUEST];
            b.refused(vote(&[0]));
            b.refused(C2S::CreatePoll { channel: ch, poll: draft("?", &["X", "Y"]), invitees: vec![] });
            srv.state.lock().sessions.get_mut(&b.id).unwrap().info.server_groups = vec![GROUP_NORMAL];
            a.say(vote(&[0]));
            b.refused(C2S::ClosePoll { channel: ch, id });
            a.refused(C2S::EditMessage { target: TextTarget::Channel(ch), id, text: "Something else?".into() });
            let got = a.say(C2S::ClosePoll { channel: ch, id });
            assert!(matches!(polls(&got)[..], [p] if p.closed));
            b.refused(vote(&[0]));
            a.refused(vote(&[]));
            assert_eq!(totals(), (vec![1, 0, 0], 1));

            // Several answers, and an end time.
            let id = a.poll(PollDraft { multiple: true, secs: Some(MIN_POLL_SECS), ..draft("Any?", &["X", "Y", "Z"]) }, &[]);
            let got = b.say(C2S::VotePoll { channel: ch, id, options: vec![2, 0, 2] });
            assert!(matches!(polls(&got)[..], [p] if p.mine == [0, 2] && p.voters == 1 && p.ends == Some(p.created + MIN_POLL_SECS)));
            let ended = PollRec { ends: Some(now_unix()), ..srv.store.poll(ch, id).unwrap().unwrap() };
            srv.store.save_poll(ch, id, &ended, None, &[]).unwrap();
            assert_eq!(b.refused(C2S::VotePoll { channel: ch, id, options: vec![1] }), "This poll is over");
            assert_eq!(a.refused(C2S::InviteToPoll { channel: ch, id, invitees: vec!["B".into()] }), "This poll is over");

            // Someone who arrives later gets the polls with the history they are part of.
            let mut late = Person::new(srv, "Late");
            let got = late.say(C2S::FetchHistory { target: TextTarget::Channel(ch), before: None, limit: 50 });
            assert!(matches!(got.as_slice(), [S2C::Polls(p), S2C::History { .. }, ..] if p.len() == 2));
        });
    }

    #[test]
    fn anonymous_polls_tell_and_keep_no_names() {
        fixture(|srv| {
            let (mut a, mut b) = (Person::new(srv, "A"), Person::new(srv, "B"));
            let ch = a.channel();
            let open = a.poll(draft("Open?", &["X", "Y"]), &[]);
            let hidden = a.poll(PollDraft { anonymous: true, ..draft("Hidden?", &["X", "Y"]) }, &[]);
            for id in [open, hidden] {
                b.say(C2S::VotePoll { channel: ch, id, options: vec![1] });
                assert!(!format!("{:?}", polls(&a.got())).contains("\"B\""));
            }
            let got = a.say(C2S::GetPollVoters { channel: ch, id: open });
            assert!(matches!(got.as_slice(), [S2C::PollVoters { voters, .. }] if voters.len() == 1 && voters[0].name == "B" && voters[0].options == [1]));
            a.refused(C2S::GetPollVoters { channel: ch, id: hidden });
            assert!(srv.store.poll(ch, hidden).unwrap().unwrap().votes.iter().all(|v| v.name.is_empty()));
            // An invitation that is left out must not tell who voted already.
            let got = a.say(C2S::InviteToPoll { channel: ch, id: open, invitees: vec!["B".into()] });
            assert!(matches!(got[..], [S2C::EventInvitesSent { sent: 0, skipped: 1 }]));
            let got = a.say(C2S::InviteToPoll { channel: ch, id: hidden, invitees: vec!["B".into()] });
            assert!(matches!(got[..], [S2C::EventInvitesSent { sent: 1, skipped: 0 }]));
        });
    }

    #[test]
    fn new_polls_are_checked_before_anything_is_kept() {
        fixture(|srv| {
            let mut a = Person::new(srv, "A");
            let ch = a.channel();
            let long = "x".repeat(MAX_POLL_QUESTION + 50);
            let many: Vec<String> = (0..MAX_POLL_OPTIONS + 1).map(|i| i.to_string()).collect();
            let many: Vec<&str> = many.iter().map(String::as_str).collect();
            for bad in [
                draft(" \n ", &["X", "Y"]),
                draft("?", &["X"]),
                draft("?", &["X", " \t"]),
                draft("?", &["X", " x "]),
                draft("?", &many),
                PollDraft { secs: Some(MIN_POLL_SECS - 1), ..draft("?", &["X", "Y"]) },
                PollDraft { secs: Some(u64::MAX), ..draft("?", &["X", "Y"]) },
            ] {
                a.refused(C2S::CreatePoll { channel: ch, poll: bad, invitees: vec![] });
            }
            a.refused(C2S::CreatePoll { channel: ch, poll: draft("?", &["X", "Y"]), invitees: vec!["B".into(); MAX_EVENT_INVITEES + 1] });
            a.refused(C2S::CreatePoll { channel: NO_CHANNEL, poll: draft("?", &["X", "Y"]), invitees: vec![] });
            assert!(srv.store.history(ch, None, 50).unwrap().is_empty());
            // Too long texts are cut and line breaks taken out, so a poll cannot pose as
            // something else in the chat.
            let id = a.poll(draft(&long, &["one\n2. fake", &long]), &[]);
            let p = srv.store.poll(ch, id).unwrap().unwrap();
            assert!(p.question.chars().count() <= MAX_POLL_QUESTION && p.options[1].chars().count() <= MAX_POLL_OPTION);
            assert!(!p.options[0].contains('\n'));
            // Clearing the chat takes the polls along.
            let mut admin = Person::new(srv, "Admin").admin();
            admin.say(C2S::ClearChat(TextTarget::Channel(ch)));
            assert!(srv.store.poll(ch, id).unwrap().is_none());
        });
    }
}
