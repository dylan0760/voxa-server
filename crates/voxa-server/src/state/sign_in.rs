//! A proved identity with an account is not yet an online user. Until its second
//! step succeeds it only owns an outbox and an ID lease, never a Session.
use super::*;
use crate::accounts as acc;
use std::time::Duration;

const SIGN_IN_WINDOW: Duration = Duration::from_secs(5 * 60);
const EXPIRED: &str = "Account sign-in timed out. Connect again.";
const FORGOTTEN: &str = "This device's sign-in has expired: sign in again";

pub(super) struct PendingLogin {
    pub uid: String,
    pub ip: IpAddr,
    pub tx: Outbox,
    pub web: bool,
    pub nickname: String,
    pub version: String,
    pub platform: String,
    pub default_channel: Option<String>,
    pub channel_hash: Option<String>,
    pub server_hash: Option<String>,
    pub started: Instant,
    pub budget: (f32, Instant),
}

impl PendingLogin {
    pub(super) fn check(&self, st: &State) -> Res {
        if self.started.elapsed() >= SIGN_IN_WINDOW || self.server_hash != st.settings.password_hash {
            return Err(EXPIRED.into());
        }
        // App and web sessions can coexist. A second connection of the same kind
        // must never close the first, even when two prompts race to sign in.
        if st.sessions.values().any(|s| s.web == self.web && s.info.uid == self.uid) {
            return Err("This identity is already connected. Disconnect the other session first.".into());
        }
        Ok(())
    }

    pub(super) fn accepts(&self, msg: &C2S) -> Res {
        if self.started.elapsed() >= SIGN_IN_WINDOW {
            return Err(EXPIRED.into());
        }
        match msg {
            C2S::Ping(_) | C2S::Disconnect(_) | C2S::SignIn { .. } | C2S::ResumeAccount(_) | C2S::ResetPassword { .. } => Ok(()),
            _ => Err("Sign in first".into()),
        }
    }

    fn refuse(&self, reason: String) {
        self.tx.send(Out::Msg(S2C::Refused(reason)));
        self.tx.close.notify_one();
    }
}

#[derive(Default)]
pub(super) struct Grant {
    pub mfa: bool,
    pub must_change: bool,
    pub token: Option<String>,
}

impl Server {
    /// Web requests can finish after cancellation. Check the lease of the
    /// specific stream, including when its ID belongs to a pending sign-in.
    pub fn owns_login(&self, id: ClientId, lease: &Arc<Notify>) -> bool {
        self.state.lock().issued.get(&id).is_some_and(|held| held.ptr_eq(&Arc::downgrade(lease)))
    }

    pub(super) fn handle_pending(&self, st: &mut State, id: ClientId, msg: C2S) {
        let Some(mut p) = st.pending.remove(&id) else { return };
        if let Err(e) = p.check(st) {
            p.refuse(e);
            return;
        }
        let result = (|| -> Res<Option<Grant>> {
            p.accepts(&msg)?;
            if let C2S::Ping(t) = msg {
                p.tx.send(Out::Msg(S2C::Pong(t)));
                return Ok(None);
            }
            if !spend(&mut p.budget, CHAT_BURST, CHAT_RATE) {
                return Err("You are sending messages too fast. Please wait a moment.".into());
            }
            match msg {
                C2S::ResetPassword { username, code, password } => {
                    self.recover_password(&p.uid, &username, &code, &password)?;
                    p.tx.send(Out::Msg(S2C::Notice("Your password was reset. Sign in with the new one.".into())));
                    Ok(None)
                }
                _ => self.authenticate(&p.uid, msg).map(Some),
            }
        })();
        match result {
            Ok(Some(grant)) => {
                let tx = p.tx.clone();
                if let Err(e) = self.admit(st, id, p, Some(grant)) {
                    tx.send(Out::Msg(S2C::Refused(e)));
                    tx.close.notify_one();
                }
            }
            other => {
                if let Err(error) = other {
                    p.tx.send(Out::Msg(S2C::Error(error)));
                }
                st.pending.insert(id, p);
            }
        }
    }

    /// Applies equally to the idle login screen, a remembered device and an
    /// open session's account page. Called with the server state locked: a
    /// one-time code cannot be spent by two concurrent attempts.
    pub(super) fn authenticate(&self, uid: &str, msg: C2S) -> Res<Grant> {
        let now = now_unix();
        match msg {
            C2S::SignIn { username, password, code, remember } => {
                let wrong = "Wrong username or password (or the account belongs to another identity)";
                let mut rec = db(self.store.account(uid))?.ok_or(wrong)?;
                if db(self.store.account_uid(username.trim()))?.as_deref() != Some(uid) {
                    return Err(wrong.into());
                }
                Self::check_lock(&rec)?;
                if !self.pw_verified(&password, &rec.password_hash) {
                    return self.account_failed(uid, rec, wrong);
                }
                let mfa = rec.totp.is_some();
                if mfa {
                    let code = code
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or("Enter the code from your authenticator app (or a recovery code)")?;
                    if !Self::second_factor(&mut rec, code) {
                        return self.account_failed(uid, rec, "That code is not right");
                    }
                }
                rec.failures = 0;
                let token = (remember && !rec.must_change).then(acc::new_token);
                if let Some(t) = &token {
                    rec.tokens.retain(|(_, until)| *until > now);
                    rec.tokens.push((acc::sha256_hex(t), now + TOKEN_DAYS * 86_400));
                    rec.tokens.drain(..rec.tokens.len().saturating_sub(10));
                }
                self.save_account(uid, &rec)?;
                Ok(Grant { mfa, must_change: rec.must_change, token })
            }
            C2S::ResumeAccount(token) => {
                let rec = db(self.store.account(uid))?.ok_or(FORGOTTEN)?;
                let hash = acc::sha256_hex(token.trim());
                if rec.must_change || !rec.tokens.iter().any(|(t, until)| *until > now && acc::same(t, &hash)) {
                    return Err(FORGOTTEN.into());
                }
                Ok(Grant { mfa: rec.totp.is_some(), ..Grant::default() })
            }
            _ => Err("Sign in first".into()),
        }
    }

    pub(super) fn recover_password(&self, uid: &str, username: &str, code: &str, password: &str) -> Res {
        let wrong = "That recovery code is not right";
        if db(self.store.account_uid(username.trim()))?.as_deref() != Some(uid) {
            return Err(wrong.into());
        }
        let mut rec = db(self.store.account(uid))?.ok_or(wrong)?;
        if !valid_account_password(password) {
            return Err("A password needs at least 10 characters".into());
        }
        let digest = acc::sha256_hex(&acc::normalize_code(code));
        let i = rec.recovery.iter().position(|r| acc::same(r, &digest)).ok_or(wrong)?;
        rec.recovery.remove(i);
        rec.password_hash = self.pw_hash(password);
        rec.must_change = false;
        rec.tokens.clear();
        rec.failures = 0;
        rec.locked_until = 0;
        self.save_account(uid, &rec)?;
        info!("the password of account {} was reset with a recovery code", rec.username);
        Ok(())
    }

    pub fn expire_sign_ins(&self) {
        self.state.lock().pending.retain(|_, p| {
            if p.started.elapsed() < SIGN_IN_WINDOW {
                true
            } else {
                p.refuse(EXPIRED.into());
                false
            }
        });
    }
}
