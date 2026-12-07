//! One client's sign-in state, shared by its requests.

use std::future::Future;
use std::sync::{Mutex, MutexGuard};

use baud_core::{AuthError, Error, Result};

/// A client's session (a token, a ticket, a cookie). Each login gets a new generation, so the
/// requests that all find their session ended sign in once. A terminal authentication
/// error or logout ends the cell and leaves its last session available for logout.
pub struct SessionCell<T> {
    state: Mutex<State<T>>,
    /// Serialises logins with each other and with logout.
    login: tokio::sync::Mutex<()>,
}

enum State<T> {
    Out,
    In { session: T, generation: u64 },
    Ended { reason: AuthError, kept: Option<T> },
}

impl<T> Default for SessionCell<T> {
    fn default() -> Self {
        Self {
            state: Mutex::new(State::Out),
            login: tokio::sync::Mutex::new(()),
        }
    }
}

impl<T: Clone> SessionCell<T> {
    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The session to send and its generation, `None` before the first login; or why no
    /// request may be made.
    pub fn current(&self) -> Result<Option<(T, u64)>> {
        match &*self.state() {
            State::Out => Ok(None),
            State::In {
                session,
                generation,
            } => Ok(Some((session.clone(), *generation))),
            State::Ended { reason, .. } => Err(reason.clone().into()),
        }
    }

    /// The session to send, signing in with `login` first if there is none yet.
    pub async fn get<F>(&self, login: impl FnOnce() -> F) -> Result<(T, u64)>
    where
        F: Future<Output = Result<T>>,
    {
        match self.current()? {
            Some(session) => Ok(session),
            None => self.relogin(0, login).await,
        }
    }

    /// Signs in with `login` and returns the new session, unless another request already
    /// replaced the session of generation `seen` (0: none). Authentication errors are final.
    pub async fn relogin<F>(&self, seen: u64, login: impl FnOnce() -> F) -> Result<(T, u64)>
    where
        F: Future<Output = Result<T>>,
    {
        let _guard = self.login.lock().await;
        if let Some((session, generation)) = self.current()?
            && generation != seen
        {
            return Ok((session, generation));
        }
        let signed_in = login().await;
        let mut state = self.state();
        match (signed_in, &mut *state) {
            (signed_in, State::Ended { reason, kept }) => {
                if let Ok(session) = signed_in {
                    *kept = Some(session);
                }
                Err(reason.clone().into())
            }
            (Ok(session), state) => {
                let generation = match state {
                    State::In { generation, .. } => *generation + 1,
                    _ => 1,
                };
                *state = State::In {
                    session: session.clone(),
                    generation,
                };
                Ok((session, generation))
            }
            (Err(Error::Auth(reason)), state) => Err(Self::end(state, reason)),
            (Err(e), _) => Err(e),
        }
    }

    /// Ends authentication after a rejected token or a rejected retry with a fresh session.
    pub fn refuse(&self, reason: AuthError) -> Error {
        let mut state = self.state();
        match &*state {
            State::Ended { reason, .. } => reason.clone().into(),
            _ => Self::end(&mut state, reason),
        }
    }

    fn end(state: &mut State<T>, reason: AuthError) -> Error {
        let kept = match std::mem::replace(state, State::Out) {
            State::In { session, .. } => Some(session),
            State::Ended { kept, .. } => kept,
            State::Out => None,
        };
        *state = State::Ended {
            reason: reason.clone(),
            kept,
        };
        reason.into()
    }

    pub fn is_closed(&self) -> bool {
        matches!(
            *self.state(),
            State::Ended {
                reason: AuthError::SignedOut,
                ..
            }
        )
    }

    /// Logout: refuses every later login at once, waits for one in flight, and returns the
    /// session to end on the server, if there is one.
    pub async fn close(&self) -> Option<T> {
        Self::end(&mut *self.state(), AuthError::SignedOut);
        let _guard = self.login.lock().await;
        match &mut *self.state() {
            State::Ended { kept, .. } => kept.take(),
            _ => None,
        }
    }
}
