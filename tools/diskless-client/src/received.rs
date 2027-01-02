//! A message from the administrator, as this computer received it: the checks
//! before it is shown and the receipt for it. Linux and Windows share this
//! file; only showing the text differs.

use serde::{Deserialize, Serialize};
use std::sync::mpsc::{sync_channel, SyncSender};

pub const TITLE: &str = "Message from the administrator";
/// Longest message, in characters. The server has the same limit.
const MAX_LENGTH: usize = 500;

#[derive(Debug, Clone, Deserialize)]
pub struct Message {
    pub id: String,
    pub text: String,
}

/// What became of a message. Always one of these fixed values: an error of the
/// desktop could repeat the text, which belongs in no log or report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The desktop accepted it. Nobody waits for a person to read it.
    Shown,
    NobodySignedIn,
    Refused,
    /// Too long, blank, or with control characters.
    Invalid,
    /// The desktop did not answer in time and may still show it.
    #[cfg_attr(windows, allow(dead_code))]
    Unconfirmed,
}

#[derive(Serialize)]
pub struct Receipt<'a> {
    pub target_iqn: &'a str,
    pub id: &'a str,
    pub outcome: Outcome,
}

/// Passes messages to one worker thread, so that neither a slow desktop nor a
/// slow receipt delays the check-ins. Nothing waits for the worker to finish:
/// it ends with the process, or after its work once the inbox is dropped.
pub struct Inbox {
    /// The same message is never shown twice.
    last: Option<String>,
    worker: SyncSender<Message>,
}

impl Inbox {
    pub fn new(mut show: impl FnMut(Message) + Send + 'static) -> Self {
        // One may wait, as the server sends the next only after the previous
        // one was answered or given up.
        let (worker, messages) = sync_channel(1);
        // Without a thread the channel is closed, and `accept` says so.
        let _ = std::thread::Builder::new().spawn(move || messages.into_iter().for_each(&mut show));
        Self { last: None, worker }
    }

    /// Hand over a message without waiting. `false` when the worker cannot take
    /// it; the server then gets no receipt.
    pub fn accept(&mut self, message: Message) -> bool {
        if self.last.as_ref() == Some(&message.id) {
            return true;
        }
        self.last = Some(message.id.clone());
        self.worker.try_send(message).is_ok()
    }
}

/// Show `text` to everybody in `people`, each through `show`.
pub fn deliver<T: Copy>(text: &str, people: &[T], show: impl Fn(T, &str) -> Outcome) -> Outcome {
    let valid = !text.trim().is_empty()
        && text.chars().count() <= MAX_LENGTH
        && !text
            .chars()
            .any(|character| character.is_control() && character != '\n');
    if !valid {
        return Outcome::Invalid;
    }
    if people.is_empty() {
        return Outcome::NobodySignedIn;
    }
    let outcomes: Vec<Outcome> = people.iter().map(|&person| show(person, text)).collect();
    [Outcome::Shown, Outcome::Unconfirmed]
        .into_iter()
        .find(|outcome| outcomes.contains(outcome))
        .unwrap_or(Outcome::Refused)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Duration;

    fn message(id: &str) -> Message {
        Message {
            id: id.into(),
            text: "hello".into(),
        }
    }

    const LIMIT: Duration = Duration::from_secs(5);

    #[test]
    fn a_repeated_message_is_ignored() {
        let (shown, seen) = channel();
        let mut inbox = Inbox::new(move |message| shown.send(message.id).unwrap());
        assert!(inbox.accept(message("a")));
        assert_eq!(seen.recv_timeout(LIMIT).unwrap(), "a");
        assert!(inbox.accept(message("a")));
        assert!(inbox.accept(message("b")));
        assert_eq!(seen.recv_timeout(LIMIT).unwrap(), "b");
    }

    #[test]
    fn a_stalled_worker_holds_up_neither_check_ins_nor_shutdown() {
        let (started, running) = channel();
        let (release, stalled) = channel::<()>();
        let mut inbox = Inbox::new(move |message| {
            started.send(message.id).unwrap();
            let _ = stalled.recv();
        });
        assert!(inbox.accept(message("a")));
        assert_eq!(running.recv_timeout(LIMIT).unwrap(), "a");
        // One waits; more are refused instead of piling up.
        assert!(inbox.accept(message("b")));
        assert!(!inbox.accept(message("c")));
        drop(inbox);
        assert!(running.try_recv().is_err(), "the worker is still stalled");
        drop(release);
        assert_eq!(running.recv_timeout(LIMIT).unwrap(), "b");
        // The worker then ends by itself.
        assert!(running.recv_timeout(LIMIT).is_err());
    }

    #[test]
    fn unsuitable_text_never_reaches_the_desktop() {
        let show = |_: u32, _: &str| panic!("must not be shown");
        let long = "é".repeat(MAX_LENGTH + 1);
        for text in ["", " \n", "a\0b", "a\tb", "\u{1b}[31m", &long] {
            assert_eq!(deliver(text, &[1], show), Outcome::Invalid, "{text:?}");
        }
        let longest = "é".repeat(MAX_LENGTH);
        assert_eq!(
            deliver(&longest, &[1], |_, _| Outcome::Shown),
            Outcome::Shown
        );
    }

    #[test]
    fn the_receipt_says_whether_anybody_got_it() {
        let show = |person: Outcome, _: &str| person;
        assert_eq!(deliver("hi", &[], show), Outcome::NobodySignedIn);
        for (people, expected) in [
            (&[Outcome::Refused, Outcome::Shown][..], Outcome::Shown),
            (
                &[Outcome::Unconfirmed, Outcome::Refused],
                Outcome::Unconfirmed,
            ),
            (&[Outcome::Refused], Outcome::Refused),
        ] {
            assert_eq!(deliver("hi", people, show), expected);
        }
        let receipt = Receipt {
            target_iqn: "iqn",
            id: "a",
            outcome: Outcome::NobodySignedIn,
        };
        assert_eq!(
            serde_json::to_value(receipt).unwrap(),
            serde_json::json!({"target_iqn": "iqn", "id": "a", "outcome": "nobody_signed_in"})
        );
    }
}
