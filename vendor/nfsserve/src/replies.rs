//! ntfsw: the answers to calls that change something, kept to give again.
//!
//! A client that got no answer connects again and sends the same call again. Carried out twice, a
//! REMOVE can delete the file that took the name in between, and an exclusive CREATE says that the
//! file it made itself was there already. So such a call is carried out once for as long as the
//! mount lives, whichever connections it comes in on, and its repeats get the first one's answer.

use std::collections::hash_map::{DefaultHasher, Entry};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Mutex;
use std::time::Duration;

/// How many answers are kept. A client has far fewer calls in the air at once.
const KEPT: usize = 4096;

/// A call: its number, and a sum over what it asks, as numbers start over at some point.
pub type Call = (u32, u64);

#[derive(Default)]
pub struct Replies {
    /// `None` while the call is being carried out.
    kept: Mutex<(HashMap<Call, Option<Vec<u8>>>, VecDeque<Call>)>,
}

/// `body` is what follows the RPC header. Its length and start are enough: they hold the file, the
/// name and the place, and a WRITE's data can be 1 MiB.
pub fn call_of(xid: u32, proc: u32, body: &[u8]) -> Call {
    let mut h = DefaultHasher::new();
    (proc, body.len(), &body[..body.len().min(4096)]).hash(&mut h);
    (xid, h.finish())
}

impl Replies {
    /// The answer given before, after waiting for a first one still being carried out. `None`
    /// means the call is new: carry it out, then tell [`Replies::done`].
    pub async fn before(&self, call: Call) -> Option<Vec<u8>> {
        loop {
            {
                let mut kept = self.kept.lock().unwrap_or_else(|p| p.into_inner());
                match kept.0.entry(call) {
                    Entry::Vacant(e) => {
                        e.insert(None);
                        return None;
                    },
                    Entry::Occupied(e) => {
                        if let Some(answer) = e.get() {
                            return Some(answer.clone());
                        }
                    },
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// `answer` is `None` for a call that was not understood: sent again, it is looked at again.
    pub fn done(&self, call: Call, answer: Option<Vec<u8>>) {
        let mut kept = self.kept.lock().unwrap_or_else(|p| p.into_inner());
        let (answers, order) = &mut *kept;
        if answer.is_none() {
            answers.remove(&call);
            return;
        }
        answers.insert(call, answer);
        order.push_back(call);
        while order.len() > KEPT {
            if let Some(old) = order.pop_front() {
                answers.remove(&old);
            }
        }
    }
}

/// Tells [`Replies::done`] when dropped, also when the call panics: its repeats must not wait for good.
pub struct Turn<'a> {
    pub replies: &'a Replies,
    pub call: Call,
    pub answer: Option<Vec<u8>>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.replies.done(self.call, self.answer.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_call_is_carried_out_once_and_its_repeats_get_the_same_answer() {
        let r = std::sync::Arc::new(Replies::default());
        let call = call_of(7, 12, b"dir name");
        assert!(r.before(call).await.is_none());
        let (again, r2) = (r.clone(), r.clone());
        let repeat = tokio::spawn(async move { again.before(call).await });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!repeat.is_finished(), "a repeat waits while the first is at work");
        r2.done(call, Some(b"ok".to_vec()));
        assert_eq!(repeat.await.unwrap().unwrap(), b"ok");
        assert_eq!(r.before(call).await.unwrap(), b"ok");
        // The same number for something else is another call.
        assert!(r.before(call_of(7, 12, b"dir other")).await.is_none());
        assert!(r.before(call_of(7, 13, b"dir name")).await.is_none());
        // One that failed is looked at again, and the oldest answers go.
        let bad = call_of(8, 12, b"");
        assert!(r.before(bad).await.is_none());
        r.done(bad, None);
        assert!(r.before(bad).await.is_none());
        for n in 0..KEPT as u32 {
            r.done(call_of(100 + n, 12, b""), Some(Vec::new()));
        }
        assert!(r.kept.lock().unwrap().0.len() <= KEPT + 3);
        assert!(r.before(call).await.is_none());
    }
}
