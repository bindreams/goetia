//! A test Task Scheduler: a table of stated replies and the list of calls made, and nothing else. It
//! models no scheduler (it does not know that a task it was told to register is there to read); a
//! test states what each call it expects answers, in the order each method is called. [`Fake::on_every_get`] states
//! one answer for every other `get`, for a test that cannot know how many there are.
//!
//! A call with no stated reply is recorded and panics. [`Fake::finish`] then fails the test for that
//! call and for every reply never used, so a panic swallowed on a thread the code under test made
//! still fails the test.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::api::{Instance, Registered, Registration, Started, TaskApi, TaskInfo};
use crate::backend::scm::instance::{InstanceId, Principal, TaskPath};
use crate::error::Result;

/// One call on the boundary, with the arguments it was made with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Call {
    Get(String),
    Names,
    Register {
        path: String,
        xml: String,
        who: Principal,
        password: Option<String>,
        update: bool,
    },
    SetEnabled(String, bool),
    Delete(String),
    Instances(String),
    Info(String),
    Start(String),
    Run(String),
    Stop(String, InstanceId),
}

/// Gives the reply a [`Fake::state`] queued last its effect: the one way back to it.
type Setter = Box<dyn FnOnce(&mut Script, Effect) + Send>;

#[derive(Default)]
struct Script {
    /// How to give the reply stated last an effect, until one is given ([`Fake::during`]).
    last: Option<Setter>,
    calls: Vec<Call>,
    unstated: Vec<Call>,
    get: VecDeque<Reply<Option<Registered>>>,
    /// What each `get` answers once the replies in `get` are used up, and whether one did.
    every_get: Option<(Option<Registered>, bool)>,
    names: VecDeque<Reply<Vec<String>>>,
    register: VecDeque<Reply<Registration>>,
    set_enabled: VecDeque<Reply<()>>,
    delete: VecDeque<Reply<bool>>,
    instances: VecDeque<Reply<Vec<Instance>>>,
    info: VecDeque<Reply<TaskInfo>>,
    start: VecDeque<Reply<()>>,
    run: VecDeque<Reply<Result<Started>>>,
    stop: VecDeque<Reply<()>>,
}

/// What happens in the world while a call is answered: a run that ends, a record the shim writes, a
/// marker that is placed.
type Effect = Box<dyn FnOnce() + Send>;

/// A stated reply, `Ok` or `Err`, and the effect that happens when the call is made, before the reply is
/// given and whichever it is.
struct Reply<T> {
    result: Result<T>,
    during: Option<Effect>,
}

/// The test [`TaskApi`]. Clones share one script, so a test keeps a handle after the manager takes one.
#[derive(Clone, Default)]
pub(crate) struct Fake(Arc<Mutex<Script>>);

/// Poison is recovered from: the `Fake` panics for an unstated call, and the calls after it must
/// still be recorded.
fn lock(script: &Mutex<Script>) -> MutexGuard<'_, Script> {
    script.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Fake {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The calls made so far, in order, unstated ones included.
    pub(crate) fn calls(&self) -> Vec<Call> {
        lock(&self.0).calls.clone()
    }

    /// Fails the test if a call had no stated reply or a stated reply was never used.
    pub(crate) fn finish(&self) {
        let script = lock(&self.0);
        assert!(
            script.unstated.is_empty(),
            "calls with no stated reply: {:?}",
            script.unstated
        );
        let unused = [
            ("get", script.get.len()),
            ("every get", script.every_get.iter().filter(|(_, used)| !used).count()),
            ("names", script.names.len()),
            ("register", script.register.len()),
            ("set_enabled", script.set_enabled.len()),
            ("delete", script.delete.len()),
            ("instances", script.instances.len()),
            ("info", script.info.len()),
            ("start", script.start.len()),
            ("run", script.run.len()),
            ("stop", script.stop.len()),
        ];
        let unused: Vec<_> = unused.into_iter().filter(|(_, left)| *left > 0).collect();
        assert!(unused.is_empty(), "stated replies never used: {unused:?}");
    }

    pub(crate) fn on_get(&self, reply: Result<Option<Registered>>) -> &Self {
        self.state(|s| &mut s.get, reply)
    }

    /// Answers every `get` that no [`Self::on_get`] is left for.
    pub(crate) fn on_every_get(&self, reply: Option<Registered>) -> &Self {
        lock(&self.0).every_get = Some((reply, false));
        self
    }

    pub(crate) fn on_names(&self, reply: Result<Vec<String>>) -> &Self {
        self.state(|s| &mut s.names, reply)
    }

    pub(crate) fn on_register(&self, reply: Result<Registration>) -> &Self {
        self.state(|s| &mut s.register, reply)
    }

    pub(crate) fn on_set_enabled(&self, reply: Result<()>) -> &Self {
        self.state(|s| &mut s.set_enabled, reply)
    }

    pub(crate) fn on_delete(&self, reply: Result<bool>) -> &Self {
        self.state(|s| &mut s.delete, reply)
    }

    pub(crate) fn on_instances(&self, reply: Result<Vec<Instance>>) -> &Self {
        self.state(|s| &mut s.instances, reply)
    }

    pub(crate) fn on_info(&self, reply: Result<TaskInfo>) -> &Self {
        self.state(|s| &mut s.info, reply)
    }

    pub(crate) fn on_start(&self, reply: Result<()>) -> &Self {
        self.state(|s| &mut s.start, reply)
    }

    /// An accepted start that named this run, or one that was not accepted.
    pub(crate) fn on_run(&self, reply: Result<Started>) -> &Self {
        self.state(|s| &mut s.run, reply.map(Ok))
    }

    /// An accepted start whose instance could not be read.
    pub(crate) fn on_run_unread(&self, failed: crate::error::Error) -> &Self {
        self.state(|s| &mut s.run, Ok(Err(failed)))
    }

    pub(crate) fn on_stop(&self, reply: Result<()>) -> &Self {
        self.state(|s| &mut s.stop, reply)
    }

    /// Attaches `effect` to the last-stated reply; runs when the call is made, before the reply is given. One per
    /// reply. Panics if there is no unused reply.
    pub(crate) fn during(&self, effect: impl FnOnce() + Send + 'static) -> &Self {
        let mut script = lock(&self.0);
        let set = script.last.take().expect("`during` follows a stated reply");
        set(&mut script, Box::new(effect));
        drop(script);
        self
    }

    fn state<T: 'static>(
        &self,
        queue: impl Fn(&mut Script) -> &mut VecDeque<Reply<T>> + Send + 'static,
        result: Result<T>,
    ) -> &Self {
        let mut script = lock(&self.0);
        queue(&mut script).push_back(Reply { result, during: None });
        script.last = Some(Box::new(move |script, effect| {
            queue(script)
                .back_mut()
                .expect("the reply stated last was already used: `during` must come before the call it answers")
                .during = Some(effect);
        }));
        drop(script);
        self
    }

    /// Records `call` and takes the next reply `queue` holds, or records it as unstated and panics. The
    /// reply's effect happens first, with the script unlocked, whether the reply is `Ok` or `Err`.
    fn answer<T>(&self, call: Call, queue: impl FnOnce(&mut Script) -> &mut VecDeque<Reply<T>>) -> Result<T> {
        let mut script = lock(&self.0);
        script.calls.push(call.clone());
        match queue(&mut script).pop_front() {
            Some(Reply { result, during }) => {
                drop(script);
                if let Some(during) = during {
                    during();
                }
                result
            }
            None => {
                script.unstated.push(call.clone());
                drop(script);
                panic!("no reply stated for {call:?}");
            }
        }
    }
}

impl TaskApi for Fake {
    fn get(&self, path: &TaskPath) -> Result<Option<Registered>> {
        let call = Call::Get(path.as_str().to_owned());
        let mut guard = lock(&self.0);
        let script = &mut *guard;
        if let (true, Some((reply, used))) = (script.get.is_empty(), &mut script.every_get) {
            *used = true;
            script.calls.push(call);
            return Ok(reply.clone());
        }
        drop(guard);
        self.answer(call, |s| &mut s.get)
    }

    fn names(&self) -> Result<Vec<String>> {
        self.answer(Call::Names, |s| &mut s.names)
    }

    fn register(
        &self,
        path: &TaskPath,
        xml: &str,
        who: &Principal,
        password: Option<&str>,
        update: bool,
    ) -> Result<Registration> {
        let call = Call::Register {
            path: path.as_str().to_owned(),
            xml: xml.to_owned(),
            who: who.clone(),
            password: password.map(str::to_owned),
            update,
        };
        self.answer(call, |s| &mut s.register)
    }

    fn set_enabled(&self, path: &TaskPath, enabled: bool) -> Result<()> {
        self.answer(Call::SetEnabled(path.as_str().to_owned(), enabled), |s| {
            &mut s.set_enabled
        })
    }

    fn delete(&self, path: &TaskPath) -> Result<bool> {
        self.answer(Call::Delete(path.as_str().to_owned()), |s| &mut s.delete)
    }

    fn instances(&self, path: &TaskPath) -> Result<Vec<Instance>> {
        self.answer(Call::Instances(path.as_str().to_owned()), |s| &mut s.instances)
    }

    fn info(&self, path: &TaskPath) -> Result<TaskInfo> {
        self.answer(Call::Info(path.as_str().to_owned()), |s| &mut s.info)
    }

    fn start(&self, path: &TaskPath) -> Result<()> {
        self.answer(Call::Start(path.as_str().to_owned()), |s| &mut s.start)
    }

    fn run(&self, path: &TaskPath) -> Result<Result<Started>> {
        self.answer(Call::Run(path.as_str().to_owned()), |s| &mut s.run)
    }

    fn stop(&self, path: &TaskPath, instance: &InstanceId) -> Result<()> {
        self.answer(Call::Stop(path.as_str().to_owned(), *instance), |s| &mut s.stop)
    }
}
