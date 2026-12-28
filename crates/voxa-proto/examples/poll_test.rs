//! Polls in a channel's chat (servers 1.33.0+) with the default permissions: who can start,
//! see, vote in and end one, what invited people get, and what an anonymous poll hides.
//! `cargo run -p voxa-proto --example poll_test -- 127.0.0.1:9988`
//! Must be built from the client repository (it reports the client version).

use std::time::Duration;

use tokio::net::TcpStream;
use tokio::time::timeout;
use voxa_proto::identity::KeyPair;
use voxa_proto::transport::{self, SecureReader, SecureWriter};
use voxa_proto::*;

type R = tokio::net::tcp::OwnedReadHalf;
type W = tokio::net::tcp::OwnedWriteHalf;

struct User {
    r: SecureReader<R>,
    w: SecureWriter<W>,
    id: ClientId,
    uid: String,
}

async fn login(addr: &str, nick: &str) -> User {
    let kp = KeyPair::generate();
    let s = TcpStream::connect(addr).await.unwrap();
    let (r, w) = s.into_split();
    let sec = transport::connect(r, w, &kp.private).await.unwrap();
    let (mut r, mut w) = (sec.reader, sec.writer);
    w.send(&C2S::Hello {
        protocol: PROTOCOL_VERSION,
        version: APP_VERSION.into(),
        platform: "test".into(),
        nickname: nick.into(),
        server_password: None,
        default_channel: None,
        default_channel_password: None,
    })
    .await
    .unwrap();
    let S2C::Welcome { your_id, your_uid, .. } = r.recv::<S2C>().await.unwrap() else { panic!("refused") };
    w.send(&C2S::Hardware(vec![hardware_token("x", nick)])).await.unwrap();
    while let Ok(Ok(_)) = timeout(Duration::from_millis(400), r.recv::<S2C>()).await {}
    User { r, w, id: your_id, uid: your_uid }
}

async fn wait<T>(u: &mut User, secs: u64, mut f: impl FnMut(S2C) -> Option<T>) -> Option<T> {
    timeout(Duration::from_secs(secs), async {
        loop {
            if let Some(t) = f(u.r.recv::<S2C>().await.unwrap()) {
                return t;
            }
        }
    })
    .await
    .ok()
}

async fn send(u: &mut User, m: C2S) {
    // Polls share the chat's flood protection: stay below it.
    tokio::time::sleep(Duration::from_millis(550)).await;
    u.w.send(&m).await.unwrap();
}

async fn error(u: &mut User) -> String {
    wait(u, 5, |m| if let S2C::Error(e) = m { Some(e) } else { None }).await.expect("no error")
}

/// The next version of a poll someone is sent.
async fn poll(u: &mut User) -> PollInfo {
    wait(u, 5, |m| match m {
        S2C::Polls(mut p) if p.len() == 1 => p.pop(),
        S2C::Error(e) => panic!("{e}"),
        _ => None,
    })
    .await
    .expect("no poll")
}

fn draft(question: &str, options: &[&str], multiple: bool, anonymous: bool) -> PollDraft {
    PollDraft { question: question.into(), options: options.iter().map(|o| o.to_string()).collect(), multiple, anonymous, secs: Some(3600) }
}

fn votes(p: &PollInfo) -> Vec<u32> {
    p.options.iter().map(|(_, n)| *n).collect()
}

#[tokio::main]
async fn main() {
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:9988".into());
    let mut alice = login(&addr, "Alice").await;
    let mut bob = login(&addr, "Bob").await;
    let mut carol = login(&addr, "Carol").await;
    let mut dave = login(&addr, "Dave").await;

    // Alice makes a channel; Bob joins it, Carol and Dave stay outside.
    alice
        .w
        .send(&C2S::CreateChannel(ChannelEdit {
            parent: None,
            sort: 0,
            name: "Game nights".into(),
            topic: String::new(),
            description: String::new(),
            max_clients: None,
            kind: ChannelKind::Temporary,
            is_default: false,
            codec_quality: 6,
            needed_talk_power: 0,
            needed_join_power: 0,
            voice_encrypted: true,
            password: PasswordChange::Keep,
        }))
        .await
        .unwrap();
    let aid = alice.id;
    let ch = wait(&mut alice, 5, |m| match m {
        S2C::ClientMoved { id, channel, .. } if id == aid => Some(channel),
        _ => None,
    })
    .await
    .expect("Alice was not moved into her channel");
    bob.w.send(&C2S::SwitchChannel { channel: ch, password: None }).await.unwrap();
    let bid = bob.id;
    wait(&mut bob, 5, |m| matches!(m, S2C::ClientMoved { id, .. } if id == bid).then_some(())).await.expect("Bob did not join");

    // Nonsense is refused, and so is a poll in a channel one is not in.
    send(&mut alice, C2S::CreatePoll { channel: ch, poll: draft("  ", &["a", "b"], false, false), invitees: vec![] }).await;
    println!("1. a poll without a question: \"{}\"", error(&mut alice).await);
    send(&mut alice, C2S::CreatePoll { channel: ch, poll: draft("One?", &["a", " "], false, false), invitees: vec![] }).await;
    println!("1. with one answer: \"{}\"", error(&mut alice).await);
    send(&mut alice, C2S::CreatePoll { channel: ch, poll: draft("Same?", &["Yes", "yes "], false, false), invitees: vec![] }).await;
    println!("1. with the same answer twice: \"{}\"", error(&mut alice).await);
    send(&mut dave, C2S::CreatePoll { channel: ch, poll: draft("Me?", &["a", "b"], false, false), invitees: vec![] }).await;
    println!("1. from outside the channel: \"{}\"", error(&mut dave).await);

    // The poll comes right before the chat message it belongs to.
    let invitees = vec![carol.uid.clone(), carol.uid.clone(), alice.uid.clone()];
    send(&mut alice, C2S::CreatePoll { channel: ch, poll: draft("What do we play?", &["Racing", "Chess"], false, false), invitees }).await;
    let first = poll(&mut bob).await;
    let next = bob.r.recv::<S2C>().await.unwrap();
    assert!(matches!(&next, S2C::Text(m) if m.id == first.id && m.target == TextTarget::Channel(ch) && m.text == "📊 What do we play?\n1. Racing\n2. Chess"), "{next:?}");
    assert_eq!((first.created_uid.as_str(), votes(&first), first.voters), (alice.uid.as_str(), vec![0, 0], 0));
    let sent = wait(&mut alice, 5, |m| if let S2C::EventInvitesSent { sent, skipped } = m { Some((sent, skipped)) } else { None }).await;
    assert_eq!(sent, Some((1, 2)));
    println!("2. a poll in the chat, with Carol invited");

    // Carol gets this one poll and nothing else of the channel; Dave gets nothing.
    let mut seen = Vec::new();
    let invited = wait(&mut carol, 5, |m| match m {
        S2C::Text(_) | S2C::History { .. } => panic!("the chat leaked to an invited person"),
        S2C::Polls(p) => {
            seen = p;
            None
        }
        S2C::PollInvitations(list) => Some(list),
        _ => None,
    })
    .await
    .expect("no invitation");
    assert_eq!((invited.len(), invited[0].channel, invited[0].id, invited[0].from_uid.as_str()), (1, ch, first.id, alice.uid.as_str()));
    assert_eq!(seen, [first.clone()]);
    let vote = |id, options: &[u8]| C2S::VotePoll { channel: ch, id, options: options.to_vec() };
    send(&mut dave, vote(first.id, &[0])).await;
    println!("3. Carol got the poll without the chat; Dave, not invited, voting: \"{}\"", error(&mut dave).await);

    // One vote each: it can be changed and taken back.
    send(&mut carol, vote(first.id, &[1])).await;
    let p = poll(&mut carol).await;
    assert_eq!((votes(&p), p.voters, p.mine.clone()), (vec![0, 1], 1, vec![1]));
    let p = poll(&mut bob).await;
    assert_eq!((votes(&p), p.mine.is_empty()), (vec![0, 1], true), "someone else's vote is not mine");
    send(&mut bob, vote(first.id, &[0])).await;
    assert_eq!(votes(&poll(&mut bob).await), [1, 1]);
    send(&mut bob, vote(first.id, &[1])).await;
    let p = poll(&mut bob).await;
    assert_eq!((votes(&p), p.voters), (vec![0, 2], 2), "a second vote replaces the first");
    send(&mut bob, vote(first.id, &[0, 1])).await;
    println!("4. two answers where one is allowed: \"{}\"", error(&mut bob).await);
    send(&mut bob, vote(first.id, &[7])).await;
    println!("4. an answer that does not exist: \"{}\"", error(&mut bob).await);
    send(&mut bob, vote(first.id, &[])).await;
    assert_eq!(votes(&poll(&mut bob).await), [0, 1]);
    println!("4. voting, changing the vote and taking it back work");

    // Who voted: only sent when asked for, and only to people who can see the poll.
    let ask = C2S::GetPollVoters { channel: ch, id: first.id };
    send(&mut alice, ask.clone()).await;
    let voters = wait(&mut alice, 5, |m| if let S2C::PollVoters { voters, .. } = m { Some(voters) } else { None }).await.expect("no voters");
    assert_eq!(voters, [PollVoter { uid: carol.uid.clone(), name: "Carol".into(), options: vec![1] }]);
    send(&mut dave, ask).await;
    println!("5. Alice sees who voted; Dave asking: \"{}\"", error(&mut dave).await);

    // Members do not end or widen someone else's poll.
    send(&mut bob, C2S::ClosePoll { channel: ch, id: first.id }).await;
    println!("6. Bob ending Alice's poll: \"{}\"", error(&mut bob).await);
    send(&mut bob, C2S::InviteToPoll { channel: ch, id: first.id, invitees: vec![dave.uid.clone()] }).await;
    println!("6. Bob inviting to it: \"{}\"", error(&mut bob).await);
    send(&mut alice, C2S::ClosePoll { channel: ch, id: first.id }).await;
    wait(&mut carol, 5, |m| if let S2C::Polls(p) = m { p[0].closed.then_some(()) } else { None }).await.expect("Carol did not learn that it is over");
    send(&mut carol, vote(first.id, &[0])).await;
    println!("6. voting after Alice ended it: \"{}\"", error(&mut carol).await);

    // An anonymous poll: numbers, but no names for anyone, its creator included.
    send(&mut bob, C2S::CreatePoll { channel: ch, poll: draft("Snacks?", &["Crisps", "Fruit", "Cake"], true, true), invitees: vec![] }).await;
    let second = wait(&mut bob, 5, |m| match m {
        S2C::Polls(p) if p[0].id != first.id => Some(p[0].clone()),
        _ => None,
    })
    .await
    .expect("no second poll");
    assert!(second.anonymous && second.multiple);
    send(&mut alice, vote(second.id, &[2, 0, 2])).await;
    let p = wait(&mut bob, 5, |m| match m {
        S2C::Polls(p) if p[0].voters == 1 => Some(p[0].clone()),
        _ => None,
    })
    .await
    .expect("no result");
    assert_eq!((votes(&p), p.mine.is_empty()), (vec![1, 0, 1], true));
    send(&mut bob, C2S::GetPollVoters { channel: ch, id: second.id }).await;
    println!("7. who voted in Bob's own anonymous poll: \"{}\"", error(&mut bob).await);
    send(&mut carol, vote(second.id, &[0])).await;
    println!("7. Carol, invited to the first poll only, voting: \"{}\"", error(&mut carol).await);

    // A deleted message takes its poll and the invitations to it along.
    send(&mut alice, C2S::DeleteMessage { target: TextTarget::Channel(ch), id: first.id }).await;
    let left = wait(&mut carol, 5, |m| if let S2C::PollInvitations(list) = m { Some(list) } else { None }).await.expect("the invitation stayed");
    assert!(left.is_empty());
    send(&mut bob, vote(first.id, &[0])).await;
    println!("8. the message was deleted, and voting in its poll: \"{}\"", error(&mut bob).await);
    println!("POLL TEST PASSED");
}
