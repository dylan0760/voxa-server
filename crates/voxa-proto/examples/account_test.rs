//! Accounts and hidden channels (servers 1.32.0+): optional enrolment, concurrent
//! prompts, authenticated admission, MFA, remembered devices and hidden channels.
//! `cargo run -p voxa-proto --example account_test -- 127.0.0.1:9988 <server data dir>`
//! Must be built from the client repository (it reports the client version).

use std::time::Duration;

use hmac::{Hmac, Mac};
use tokio::net::TcpStream;
use tokio::time::timeout;
use voxa_proto::identity::KeyPair;
use voxa_proto::transport::{self, SecureReader, SecureWriter};
use voxa_proto::*;

type R = tokio::net::tcp::OwnedReadHalf;
type W = tokio::net::tcp::OwnedWriteHalf;

const NORMAL: GroupId = 2;

struct User {
    r: SecureReader<R>,
    w: SecureWriter<W>,
    id: ClientId,
    /// What arrived while logging in.
    welcome: Vec<S2C>,
    uid: String,
    channels: Vec<ChannelId>,
}

async fn begin(addr: &str, kp: &KeyPair, nick: &str) -> (SecureReader<R>, SecureWriter<W>, S2C) {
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
    let first = timeout(Duration::from_secs(5), r.recv::<S2C>()).await.unwrap().unwrap();
    (r, w, first)
}

async fn login(addr: &str, kp: &KeyPair, nick: &str) -> User {
    let (mut r, mut w, first) = begin(addr, kp, nick).await;
    if let S2C::SignInRequired { uid, .. } = first {
        assert_eq!(uid, voxa_proto::identity::uid_from_public(&kp.public));
        return User { r, w, id: 0, uid, welcome: Vec::new(), channels: Vec::new() };
    }
    let S2C::Welcome { your_id, your_uid, channels, .. } = first else { panic!("refused") };
    w.send(&C2S::Hardware(vec![hardware_token("x", nick)])).await.unwrap();
    let mut welcome = Vec::new();
    while let Ok(Ok(m)) = timeout(Duration::from_millis(400), r.recv::<S2C>()).await {
        welcome.push(m);
    }
    User { r, w, id: your_id, uid: your_uid, welcome, channels: channels.iter().map(|c| c.id).collect() }
}

async fn wait<T>(u: &mut User, secs: u64, mut f: impl FnMut(S2C) -> Option<T>) -> Option<T> {
    timeout(Duration::from_secs(secs), async {
        loop {
            let message = u.r.recv::<S2C>().await.unwrap();
            if let S2C::Welcome { your_id, ref your_uid, ref channels, .. } = message {
                assert_eq!(u.id, 0);
                assert_eq!(your_uid, &u.uid);
                u.id = your_id;
                u.channels = channels.iter().map(|c| c.id).collect();
                u.w.send(&C2S::Hardware(vec![hardware_token("x", &u.uid)])).await.unwrap();
            } else if u.id == 0 {
                assert!(matches!(message, S2C::Error(_) | S2C::Pong(_) | S2C::Refused(_) | S2C::Notice(_)), "session data before sign-in");
            }
            if let Some(t) = f(message) {
                return t;
            }
        }
    })
    .await
    .ok()
}

async fn error(u: &mut User) -> String {
    wait(u, 5, |m| if let S2C::Error(e) = m { Some(e) } else { None }).await.expect("no error")
}

async fn state(u: &mut User) -> AccountState {
    wait(u, 5, |m| if let S2C::AccountState(a) = m { Some(a) } else { None }).await.expect("no account state")
}

fn welcome_state(u: &User) -> AccountState {
    u.welcome.iter().rev().find_map(|m| if let S2C::AccountState(a) = m { Some(a.clone()) } else { None }).expect("no account state after welcome")
}

fn unbase32(s: &str) -> Vec<u8> {
    const A: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let (mut buf, mut bits, mut out) = (0u32, 0u32, Vec::new());
    for c in s.chars() {
        buf = (buf << 5) | A.find(c).unwrap() as u32;
        bits += 5;
        if bits >= 8 {
            out.push((buf >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    out
}

/// The 6-digit code an authenticator app would show now (RFC 6238).
fn totp(secret: &[u8], offset: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let step = (now / 30) as i64 + offset;
    let mut m = Hmac::<sha1::Sha1>::new_from_slice(secret).unwrap();
    m.update(&(step as u64).to_be_bytes());
    let h = m.finalize().into_bytes();
    let o = (h[19] & 0xf) as usize;
    let bin = ((h[o] as u32 & 0x7f) << 24) | ((h[o + 1] as u32) << 16) | ((h[o + 2] as u32) << 8) | h[o + 3] as u32;
    format!("{:06}", bin % 1_000_000)
}

#[tokio::main]
async fn main() {
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:9988".into());
    let dir = std::env::args().nth(2).unwrap_or_default();
    let alice_key = KeyPair::generate();
    let mut alice = login(&addr, &alice_key, "Alice").await;
    let key = std::fs::read_to_string(std::path::Path::new(&dir).join("privilege_key.txt"))
        .ok()
        .and_then(|t| t.lines().map(str::trim).find(|l| l.len() >= 20 && !l.contains(' ')).map(String::from))
        .expect("privilege key");
    alice.w.send(&C2S::UsePrivilegeKey(key)).await.unwrap();
    wait(&mut alice, 5, |m| matches!(m, S2C::Notice(_)).then_some(())).await;
    let st = welcome_state(&alice);
    assert!(st.username.is_none() && !st.limited);
    let mut bob = login(&addr, &KeyPair::generate(), "Bob").await;
    println!("1. accounts are off by default: nobody is limited");

    // Accounts off: none can be made.
    bob.w.send(&C2S::CreateAccount { username: "bob".into(), password: "0123456789".into() }).await.unwrap();
    println!("2. making an account while they are off: \"{}\"", error(&mut bob).await);

    // An admin cannot require accounts for staff without one (they would lose their rights).
    let staff = AccountPolicy { mode: AccountMode::RequiredForStaff, mfa_for_staff: false };
    alice.w.send(&C2S::SetAccountPolicy(staff)).await.unwrap();
    println!("3. requiring accounts without one: \"{}\"", error(&mut alice).await);

    alice.w.send(&C2S::SetAccountPolicy(AccountPolicy { mode: AccountMode::Optional, ..staff })).await.unwrap();
    let p = wait(&mut bob, 5, |m| if let S2C::AccountPolicy(p) = m { Some(p) } else { None }).await.expect("no policy");
    assert_eq!(p.mode, AccountMode::Optional);

    // Weak passwords and bad names are refused.
    alice.w.send(&C2S::CreateAccount { username: "alice".into(), password: "short".into() }).await.unwrap();
    println!("4. a short password: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::CreateAccount { username: "a l".into(), password: "0123456789".into() }).await.unwrap();
    println!("4. a bad username: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::CreateAccount { username: "alice".into(), password: "correct horse 1".into() }).await.unwrap();
    let st = wait(&mut alice, 5, |m| match m {
        S2C::AccountState(a) if a.signed_in => Some(a),
        _ => None,
    }).await.expect("account not created");
    assert!(st.signed_in && st.username.as_deref() == Some("alice") && !st.must_change);
    println!("4. made an account, signed in");

    let (_, _, reply) = begin(&addr, &alice_key, "Other device").await;
    assert!(matches!(reply, S2C::Refused(reason) if reason.contains("already connected")));
    alice.w.send(&C2S::Ping(77)).await.unwrap();
    wait(&mut alice, 5, |m| matches!(m, S2C::Pong(77)).then_some(())).await.expect("first session was disconnected");
    let old_id = alice.id;
    alice.w.send(&C2S::Disconnect("Switching devices".into())).await.unwrap();
    drop(alice);
    wait(&mut bob, 5, |m| matches!(m, S2C::ClientLeft {id,..} if id == old_id).then_some(())).await.expect("Alice did not leave");
    let mut pending = login(&addr, &alice_key, "Pending").await;
    assert_eq!(pending.id, 0, "an enrolled user joined Optional without signing in");
    pending.w.send(&C2S::GetPeople).await.unwrap();
    assert_eq!(error(&mut pending).await, "Sign in first");
    pending.w.send(&C2S::SignIn { username: "alice".into(), password: "not the password".into(), code: None, remember: false }).await.unwrap();
    assert!(error(&mut pending).await.contains("Wrong"));
    let mut alice = login(&addr, &alice_key, "Alice").await;
    assert_eq!(alice.id, 0, "a pending dialog reserved the account");
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "correct horse 1".into(), code: None, remember: false }).await.unwrap();
    assert!(state(&mut alice).await.signed_in && alice.id != 0);
    pending.w.send(&C2S::Ping(78)).await.unwrap();
    wait(&mut pending, 5, |m| matches!(m, S2C::Refused(_)).then_some(())).await.expect("losing prompt was not refused");
    alice.w.send(&C2S::Ping(79)).await.unwrap();
    wait(&mut alice, 5, |m| matches!(m, S2C::Pong(79)).then_some(())).await.expect("session displaced by stale prompt");
    println!("4. Optional: new devices wait for sign-in; duplicate connections and racing prompts leave the signed-in session intact");

    // Usernames are unique (any case).
    bob.w.send(&C2S::CreateAccount { username: "ALICE".into(), password: "0123456789x".into() }).await.unwrap();
    println!("5. a taken username: \"{}\"", error(&mut bob).await);

    // Requiring MFA for staff needs it first.
    alice.w.send(&C2S::SetAccountPolicy(AccountPolicy { mfa_for_staff: true, ..staff })).await.unwrap();
    println!("6. requiring MFA without it: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::StartMfa).await.unwrap();
    let (secret, uri) = wait(&mut alice, 5, |m| if let S2C::MfaSetup { secret, uri } = m { Some((secret, uri)) } else { None }).await.expect("no MFA setup");
    assert!(uri.starts_with("otpauth://totp/") && uri.contains(&secret));
    let secret = unbase32(&secret);
    alice.w.send(&C2S::ConfirmMfa("000000".into())).await.unwrap();
    println!("6. a wrong code: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::ConfirmMfa(totp(&secret, 0))).await.unwrap();
    let codes = wait(&mut alice, 5, |m| if let S2C::RecoveryCodes(c) = m { Some(c) } else { None }).await.expect("no recovery codes");
    assert_eq!(codes.len(), 10);
    let st = state(&mut alice).await;
    assert!(st.mfa && st.recovery_left == 10);
    println!("6. authenticator app on, 10 recovery codes");
    alice.w.send(&C2S::SetAccountPolicy(AccountPolicy { mfa_for_staff: true, ..staff })).await.unwrap();
    let p = wait(&mut bob, 5, |m| if let S2C::AccountPolicy(p) = m { Some(p) } else { None }).await.expect("no policy");
    assert_eq!(p.mode, AccountMode::RequiredForStaff);
    let st = state(&mut bob).await;
    assert!(!st.limited, "members (the default group) are not staff");
    println!("7. accounts required for staff, with MFA; Bob (a member) is not limited");

    // A channel hidden from members: Bob loses it and Alice in it.
    let mut e = ChannelEdit::new_default(None);
    e.name = "Staff room".into();
    alice.w.send(&C2S::CreateChannel(e)).await.unwrap();
    let aid = alice.id;
    let secret_ch = wait(&mut alice, 5, |m| match m {
        S2C::ClientMoved { id, channel, .. } if id == aid => Some(channel),
        _ => None,
    })
    .await
    .expect("no channel");
    alice.w.send(&C2S::SetChannelHidden { channel: secret_ch, groups: vec![NORMAL] }).await.unwrap();
    let hidden = wait(&mut alice, 5, |m| if let S2C::HiddenChannels(h) = m { Some(h) } else { None }).await.expect("no hidden list");
    assert_eq!(hidden, vec![(secret_ch, vec![NORMAL])]);
    let (mut lost_ch, mut lost_alice) = (false, false);
    wait(&mut bob, 5, |m| {
        match m {
            S2C::ChannelsVisible { hidden, .. } if hidden.contains(&secret_ch) => lost_ch = true,
            S2C::ClientLeft { id, .. } if id == aid => lost_alice = true,
            _ => {}
        }
        (lost_ch && lost_alice).then_some(())
    })
    .await
    .expect("Bob still sees the channel or Alice");
    bob.w.send(&C2S::SwitchChannel { channel: secret_ch, password: None }).await.unwrap();
    println!("8. hidden from members: Bob lost the channel and Alice; joining it: \"{}\"", error(&mut bob).await);
    bob.w.send(&C2S::FetchHistory { target: TextTarget::Channel(secret_ch), before: None, limit: 10 }).await.unwrap();
    println!("8. reading its chat: \"{}\"", error(&mut bob).await);
    bob.w.send(&C2S::GetCalendar(secret_ch)).await.unwrap();
    println!("8. opening its calendar: \"{}\"", error(&mut bob).await);
    let bob2 = login(&addr, &KeyPair::generate(), "Bob2").await;
    assert!(!bob2.channels.contains(&secret_ch), "a newcomer was told about the hidden channel");
    assert!(!bob2.welcome.iter().any(|m| matches!(m, S2C::ClientJoined(c) if c.id == aid)));
    println!("8. a newcomer does not get it either");

    // An enrolled identity sees neither the staff channel nor the default one until sign-in.
    drop(alice);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut alice = login(&addr, &alice_key, "Alice").await;
    assert!(alice.id == 0 && alice.channels.is_empty() && alice.welcome.is_empty());
    alice.w.send(&C2S::SetChannelHidden { channel: secret_ch, groups: vec![] }).await.unwrap();
    assert_eq!(error(&mut alice).await, "Sign in first");
    // The right password alone must not make recovery codes (they would replace the app).
    alice.w.send(&C2S::NewRecoveryCodes { password: "correct horse 1".into() }).await.unwrap();
    println!("9. new recovery codes with only the password: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "wrong password".into(), code: None, remember: false }).await.unwrap();
    println!("10. a wrong password: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "correct horse 1".into(), code: None, remember: false }).await.unwrap();
    println!("10. without the code: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "correct horse 1".into(), code: Some(codes[0].to_lowercase()), remember: true }).await.unwrap();
    let token = wait(&mut alice, 5, |m| if let S2C::AccountToken(t) = m { Some(t) } else { None }).await.expect("no token");
    let st = state(&mut alice).await;
    assert!(st.signed_in && !st.limited && st.recovery_left == 9);
    assert!(alice.channels.contains(&secret_ch));
    println!("10. signed in with a recovery code (9 left), this device remembered");
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "correct horse 1".into(), code: Some(codes[0].clone()), remember: false }).await.unwrap();
    println!("10. the same recovery code again: \"{}\"", error(&mut alice).await);

    // A remembered device signs in without the password.
    drop(alice);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut alice = login(&addr, &alice_key, "Alice").await;
    alice.w.send(&C2S::ResumeAccount("not a token".into())).await.unwrap();
    println!("11. a bad token: \"{}\"", error(&mut alice).await);
    // As Voxa does: the token first, then what needs the permissions (the Server tab's
    // history needs "See server events", which Guests lack). No "Insufficient permissions".
    alice.w.send(&C2S::ResumeAccount(token.clone())).await.unwrap();
    alice.w.send(&C2S::FetchHistory { target: TextTarget::Server, before: None, limit: 10 }).await.unwrap();
    let (mut signed, mut history) = (false, false);
    wait(&mut alice, 5, |m| {
        match m {
            S2C::AccountState(a) if a.signed_in && !a.limited => signed = true,
            S2C::History { target: TextTarget::Server, .. } => history = true,
            S2C::Error(e) => panic!("error after signing in by token: {e}"),
            _ => {}
        }
        (signed && history).then_some(())
    })
    .await
    .expect("not signed in by token, or no history");
    println!("11. the remembered device signed in by itself, before its first request");

    // Showing the channel again: Bob gets it back.
    alice.w.send(&C2S::SetChannelHidden { channel: secret_ch, groups: vec![] }).await.unwrap();
    wait(&mut bob, 5, |m| matches!(&m, S2C::ChannelsVisible { shown, .. } if shown.iter().any(|c| c.id == secret_ch)).then_some(())).await.expect("Bob did not get the channel back");
    println!("12. no longer hidden: Bob sees the channel again");

    // A forgotten password, reset with a recovery code; other devices must sign in again.
    alice.w.send(&C2S::ResetPassword { username: "alice".into(), code: "AAAAA-AAAAA".into(), password: "a new password".into() }).await.unwrap();
    println!("13. a wrong recovery code: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::ResetPassword { username: "alice".into(), code: codes[1].clone(), password: "a new password".into() }).await.unwrap();
    wait(&mut alice, 5, |m| matches!(m, S2C::Notice(_)).then_some(())).await.expect("no reset notice");
    alice.w.send(&C2S::ResumeAccount(token)).await.unwrap();
    println!("13. password reset; the old device token: \"{}\"", error(&mut alice).await);
    // (The code of the next 30 seconds: the current one was used to turn the app on.)
    alice.w.send(&C2S::SignIn { username: "alice".into(), password: "a new password".into(), code: Some(totp(&secret, 1)), remember: false }).await.unwrap();
    let st = wait(&mut alice, 5, |m| match m {
        S2C::AccountState(a) if a.signed_in => Some(a),
        _ => None,
    })
    .await
    .expect("could not sign in with the new password");
    assert!(st.recovery_left == 8);

    // An administrator resets a forgotten password (accounts required for everyone now).
    alice.w.send(&C2S::SetAccountPolicy(AccountPolicy { mode: AccountMode::Required, mfa_for_staff: true })).await.unwrap();
    bob.w.send(&C2S::CreateAccount { username: "bobby".into(), password: "bob password 1".into() }).await.unwrap();
    wait(&mut bob, 5, |m| matches!(m, S2C::AccountState(a) if a.signed_in && !a.limited).then_some(())).await.expect("Bob could not make an account");
    bob.w.send(&C2S::ResetAccount { uid: alice.uid.clone(), remove_mfa: true }).await.unwrap();
    println!("14. a member resetting an admin: \"{}\"", error(&mut bob).await);
    alice.w.send(&C2S::ResetAccount { uid: alice.uid.clone(), remove_mfa: false }).await.unwrap();
    println!("14. resetting yourself: \"{}\"", error(&mut alice).await);
    alice.w.send(&C2S::ResetAccount { uid: bob.uid.clone(), remove_mfa: false }).await.unwrap();
    let (user, temp) = wait(&mut alice, 5, |m| if let S2C::AccountReset { username, password, .. } = m { Some((username, password)) } else { None }).await.expect("no temporary password");
    assert_eq!(user, "bobby");
    let st = wait(&mut bob, 5, |m| match m {
        S2C::AccountState(a) if !a.signed_in => Some(a),
        _ => None,
    })
    .await
    .expect("Bob was not signed out");
    assert!(st.limited);
    bob.w.send(&C2S::SignIn { username: "bobby".into(), password: "bob password 1".into(), code: None, remember: false }).await.unwrap();
    println!("14. reset by an admin; the old password: \"{}\"", error(&mut bob).await);
    bob.w.send(&C2S::SignIn { username: "bobby".into(), password: temp.clone(), code: None, remember: true }).await.unwrap();
    let st = wait(&mut bob, 5, |m| match m {
        S2C::AccountState(a) if a.signed_in => Some(a),
        _ => None,
    })
    .await
    .expect("could not sign in with the temporary password");
    assert!(st.must_change && st.limited, "the temporary password must be changed first");
    println!("14. signed in with the temporary password: still limited (\"{}\")", st.reason);
    bob.w.send(&C2S::ChangePassword { old: temp.clone(), new: temp.clone() }).await.unwrap();
    println!("14. keeping the temporary password: \"{}\"", error(&mut bob).await);
    bob.w.send(&C2S::ChangePassword { old: temp, new: "bob new password".into() }).await.unwrap();
    let st = wait(&mut bob, 5, |m| match m {
        S2C::AccountState(a) if !a.must_change => Some(a),
        _ => None,
    })
    .await
    .expect("the password was not changed");
    assert!(st.signed_in && !st.limited);
    println!("14. new password chosen: Bob has his permissions again");

    // Turning accounts off again: nobody is limited.
    alice.w.send(&C2S::SetAccountPolicy(AccountPolicy::default())).await.unwrap();
    wait(&mut alice, 5, |m| matches!(m, S2C::AccountPolicy(p) if p.mode == AccountMode::Off).then_some(())).await.expect("no policy");
    println!("ACCOUNT TEST PASSED");
}
