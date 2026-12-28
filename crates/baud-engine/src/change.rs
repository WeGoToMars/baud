//! One change to a VM by this app: its reservation, the check that the VM is still the
//! machine the user meant, the task followed to its end, and the reread.

use std::future::Future;
use std::sync::Arc;

use baud_core::{Error, ObjectRef, Revision, TaskHandle, VM_CHANGED};

use crate::connection::Session;
use crate::history::follow;
use crate::state::digest;
use crate::vm::{Guard, VmRecord};
use crate::{Op, Reply, Seen, Shared, caught, later, refresh_vm};

/// A change by a dialog meant for one record of the VM, refused once the VM has another.
pub(crate) const REPLACED: &str = "This VM was replaced. Check it and try again.";

const UNCONFIRMED: &str = "Couldn't confirm this is still the same VM. Try again.";

/// Refuses a change confirmed for one machine once the platform has made another under the
/// same id (the feed may not know yet); the old machine's permissions go, to be read again.
/// One that's `lasting` goes only to the exact VM it was confirmed for, and to none where the
/// platform gives ids out again and which VM this is can't be read.
pub(crate) async fn same_machine(
    sh: &Shared,
    s: &Session,
    vm: &ObjectRef,
    seen: Seen,
    lasting: bool,
) -> Result<(), String> {
    if seen.identity.is_none() && !lasting {
        return Ok(());
    }
    let now = s.allowed_actions(vm).await.map_err(|e| e.user_message())?;
    // The list may still name the machine this one replaced, which is then what the user saw.
    let named = |name: &String| seen.name.is_none_or(|was| was == digest(name));
    let named = now.name.as_ref().is_none_or(named);
    let refused = match (seen.identity, now.identity) {
        (Some(was), Some(now)) if was != now => REPLACED,
        (Some(_), None) => return Err(UNCONFIRMED.into()),
        _ if !lasting => return Ok(()),
        _ => match (seen.revision, now.revision) {
            (_, Revision::NotNeeded) => return Ok(()),
            (Some(was), Revision::At(now)) if was == now && named => return Ok(()),
            (Some(_), Revision::At(_)) => VM_CHANGED,
            (None, _) | (_, Revision::Unreadable) => UNCONFIRMED,
        },
    };
    sh.update_live(s, |_, l| l.record_mut(vm).map(VmRecord::forget).is_some());
    Err(refused.into())
}

/// How [`change`] runs one change to a VM.
pub(crate) struct How {
    /// The reservation it holds.
    pub(crate) op: Op,
    /// The record and machine it was meant for.
    pub(crate) seen: Seen,
    /// It can't be undone ([`same_machine`]).
    pub(crate) lasting: bool,
    /// Why not, when the platform can't make this change.
    pub(crate) needs: fn(&Session) -> Option<Error>,
    /// With a subject ("Renew lease of ubuntu"), a failure also shows as the notice "{subject}
    /// failed", with why under it.
    pub(crate) notice: Option<String>,
}

/// Runs one change to `vm` under a `how.op` reservation and tells `done` how it went.
///
/// It's refused at once, saying why, without a session, when the platform can't make it, or
/// when the reservation can't be taken on the record `how.seen` names; else `mark` shows it
/// pending. Then, on the engine runtime, if the VM is still the machine `how.seen` names and
/// its record still holds the reservation, `send` asks the platform and the task is followed.
/// `reread` (told whether it worked) shows what's there now, even after a failure: part of it
/// may have gone through. The reservation goes before `done` hears, except that a power change
/// tells `done` as soon as its task ends, so a console waiting for it opens at once. A panic is
/// a failure too.
pub(crate) fn change<S, R>(
    shared: &Arc<Shared>,
    vm: ObjectRef,
    how: How,
    mark: impl FnOnce(&mut VmRecord),
    send: impl FnOnce(Session, ObjectRef, Guard) -> S + Send + 'static,
    reread: impl FnOnce(Arc<Shared>, Session, ObjectRef, Guard, bool) -> R + Send + 'static,
    done: impl FnOnce(Result<(), String>) + Send + 'static,
) where
    S: Future<Output = Result<TaskHandle, String>> + Send + 'static,
    R: Future<Output = ()> + Send + 'static,
{
    let Some(session) = shared.session(vm.conn) else {
        return later(shared, done, Err(Error::Canceled.user_message()));
    };
    let (sh, s, notice) = (shared.clone(), session.clone(), how.notice);
    let done = move |result: Result<(), String>| {
        if let (Err(why), Some(subject)) = (&result, notice) {
            sh.notify_for(&s, format!("{subject} failed\n{why}"));
        }
        done(result);
    };
    let reserved = match (how.needs)(&session) {
        Some(e) => Err(e.user_message()),
        None => shared.reserve(&session, &vm, how.op, |r| {
            if how.seen.record.is_some_and(|id| id != r.id) {
                return Err(REPLACED.into());
            }
            how.op.clash(r.view())?;
            mark(r);
            Ok(())
        }),
    };
    let ticket = match reserved {
        Ok(ticket) => ticket,
        Err(why) => return later(shared, done, Err(why)),
    };
    let (sh, s) = (shared.clone(), session.clone());
    let work = move |reply: Reply<Result<(), String>>| async move {
        let guard = ticket.guard();
        let result = async {
            same_machine(&sh, &s, &vm, how.seen, how.lasting).await?;
            guard.record(&sh, &s, &vm)?;
            let task = send(s.clone(), vm.clone(), guard).await?;
            let origin = Some((vm.clone(), guard));
            follow(&sh, &s, task, origin).await.map_or(Ok(()), Err)
        };
        let result = result.await;
        if how.op == Op::Power {
            reply.send(result.clone());
        }
        // The change's own result is what `done` hears, even if the reread panics.
        let _ = caught(reread(sh, s, vm, guard, result.is_ok())).await;
        drop(ticket);
        reply.send(result);
    };
    shared.spawn_for_reply(&session, done, |e| Err(e.user_message()), work);
}

/// A provider's answer to a change, with its error in the user's words.
pub(crate) async fn says(
    sent: impl Future<Output = baud_core::Result<TaskHandle>>,
) -> Result<TaskHandle, String> {
    sent.await.map_err(|e| e.user_message())
}

/// Rereads the VM a change acted on, while the change holds.
pub(crate) async fn reread_vm(sh: Arc<Shared>, s: Session, vm: ObjectRef, guard: Guard, _: bool) {
    refresh_vm(&sh, &s, &vm, guard).await;
}
