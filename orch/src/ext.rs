//! The seam between the daemon's core (jobs) and its other modules: lanes, integration and the bench. Each module owns
//! its records in the store, its words on the socket and its words on the command line.
use crate::daemon::Inner;
use crate::proto::Reply;
use crate::{bench, integrate, lanes};
use serde_json::Value;

/// What a background task does to the state once it is done, under the daemon's lock.
pub type Apply = Box<dyn FnOnce(&mut Inner) + Send>;
/// Slow work (git, mostly): runs on a thread of its own, without the lock.
pub type Task = Box<dyn FnOnce() -> Apply + Send>;

/// Answer a word of one of the modules. None = not theirs. Runs under the lock: no slow work here.
pub fn answer(inner: &mut Inner, op: &str, arg: &Value) -> Option<Reply> {
    match op.split('.').next()? {
        "lane" => lanes::answer(inner, op, arg),
        "integrate" => integrate::answer(inner, op, arg),
        "bench" => bench::answer(inner, op, arg),
        _ => None,
    }
}

/// Called on every turn of the daemon's loop, after jobs were reaped. Must be cheap when there is nothing to do, and
/// must mark what it hands out, so the next turn does not hand it out again.
pub fn tick(inner: &mut Inner) -> Vec<Task> {
    integrate::tick(inner)
}
