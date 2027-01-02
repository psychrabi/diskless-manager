//! Messages on their way to the user of a client.
//!
//! They live only in memory, so no backup holds one and none outlives a server
//! restart. A client gets a message at most once and answers with a receipt.

use serde::{Deserialize, Serialize};
use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{timeout_at, Instant};

/// Longest message, in characters.
const MAX_LENGTH: usize = 500;
/// How long a message waits for the client's next check-in.
const PICKUP: Duration = Duration::from_secs(12);
/// How long the client may take to show it and say so.
const RECEIPT: Duration = Duration::from_secs(15);
/// Each waiting send occupies a request, so only a few may wait at once.
const MAX_WAITING: usize = 8;

/// What a client gets to show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Message {
    pub id: String,
    pub text: String,
}

/// What became of a message, as the client reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Receipt {
    /// The desktop accepted it, which does not mean that somebody read it.
    Shown,
    NobodySignedIn,
    Refused,
    Invalid,
    /// The desktop did not answer in time and may still show it.
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Receipt(Receipt),
    /// The client did not fetch it in time and can no longer get it.
    NotTaken,
    /// The client got it, or its answer was lost, but sent no receipt.
    Unknown,
    /// Another message is on its way to this client.
    Busy,
    TooManyWaiting,
}

/// Whether `text` may be shown to a client's user: short, not blank, and
/// without control characters other than line breaks.
pub fn is_valid(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= MAX_LENGTH
        && !text
            .chars()
            .any(|character| character.is_control() && character != '\n')
}

struct Waiting {
    id: String,
    /// Gone once the client has fetched it.
    text: Option<String>,
    /// End of the current step: fetching it, then the receipt.
    deadline: Instant,
    receipt: oneshot::Sender<Receipt>,
}

/// At most one message per client.
#[derive(Default)]
pub struct ClientMessages(Mutex<HashMap<String, Waiting>>);

/// Forgets the message when its sender stops waiting for any reason.
struct Forget<'a> {
    messages: &'a ClientMessages,
    client_id: &'a str,
    id: String,
}

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        // After a receipt, another message may already have taken the place.
        let mut waiting = self.messages.lock();
        if waiting
            .get(self.client_id)
            .is_some_and(|message| message.id == self.id)
        {
            waiting.remove(self.client_id);
        }
    }
}

impl ClientMessages {
    /// Every change is a single step, so a panic elsewhere leaves no half of one.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Waiting>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Offer a message to the client and wait for its receipt. The caller has
    /// checked the text with [`is_valid`].
    pub async fn send(&self, client_id: &str, text: &str) -> Outcome {
        let (sender, mut receipt) = oneshot::channel();
        let id = uuid::Uuid::new_v4().to_string();
        let pickup = Instant::now() + PICKUP;
        {
            let mut waiting = self.lock();
            let count = waiting.len();
            let Entry::Vacant(entry) = waiting.entry(client_id.to_owned()) else {
                return Outcome::Busy;
            };
            if count >= MAX_WAITING {
                return Outcome::TooManyWaiting;
            }
            entry.insert(Waiting {
                id: id.clone(),
                text: Some(text.to_owned()),
                deadline: pickup,
                receipt: sender,
            });
        }
        let forget = Forget {
            messages: self,
            client_id,
            id,
        };
        if let Ok(Ok(receipt)) = timeout_at(pickup, &mut receipt).await {
            return Outcome::Receipt(receipt);
        }
        let Err(deadline) = self.withdraw(client_id, &forget.id) else {
            return Outcome::NotTaken;
        };
        match timeout_at(deadline, &mut receipt).await {
            Ok(Ok(receipt)) => Outcome::Receipt(receipt),
            _ => Outcome::Unknown,
        }
    }

    /// Take the message back. When the client already has it, the error says
    /// how long to wait for the receipt.
    fn withdraw(&self, client_id: &str, id: &str) -> Result<(), Instant> {
        let mut waiting = self.lock();
        match waiting.get_mut(client_id).filter(|found| found.id == id) {
            Some(message) => message.text.take().map(drop).ok_or(message.deadline),
            // The receipt came just now and is ready to be read.
            None => Err(Instant::now()),
        }
    }

    /// Hand the client its message, once and only before the deadline.
    pub fn take(&self, client_id: &str) -> Option<Message> {
        let mut waiting = self.lock();
        let message = waiting.get_mut(client_id)?;
        let now = Instant::now();
        if now >= message.deadline {
            return None;
        }
        let text = message.text.take()?;
        message.deadline = now + RECEIPT;
        Some(Message {
            id: message.id.clone(),
            text,
        })
    }

    /// Record the client's receipt. One for another message, or one that comes
    /// too late, is ignored.
    pub fn confirm(&self, client_id: &str, id: &str, receipt: Receipt) {
        let mut waiting = self.lock();
        let Entry::Occupied(entry) = waiting.entry(client_id.to_owned()) else {
            return;
        };
        if entry.get().id == id && entry.get().text.is_none() {
            // The sender may have stopped waiting at this very moment.
            let _ = entry.remove().receipt.send(receipt);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;
    use tokio::time::advance;

    /// Time stands still, so a test moves it exactly to a deadline.
    macro_rules! start {
        ($send:expr) => {{
            let mut send = Box::pin($send);
            assert!((&mut send).now_or_never().is_none(), "it must wait");
            send
        }};
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_receipt_ends_the_wait() {
        let messages = ClientMessages::default();
        let mut send = start!(messages.send("pc", "hello"));
        let message = messages.take("pc").unwrap();
        assert_eq!(message.text, "hello");
        assert_eq!(messages.take("pc"), None);
        messages.confirm("pc", "other", Receipt::Shown);
        messages.confirm("other", &message.id, Receipt::Shown);
        assert!((&mut send).now_or_never().is_none());
        messages.confirm("pc", &message.id, Receipt::NobodySignedIn);
        messages.confirm("pc", &message.id, Receipt::Shown);
        assert_eq!(send.await, Outcome::Receipt(Receipt::NobodySignedIn));
        assert!(messages.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_response_leaves_the_outcome_unknown() {
        let messages = ClientMessages::default();
        let send = start!(messages.send("pc", "hello"));
        // Fetched at the last moment, but the answer never reached the client.
        advance(PICKUP - Duration::from_millis(1)).await;
        let message = messages.take("pc").unwrap();
        let fetched = Instant::now();
        assert_eq!(send.await, Outcome::Unknown);
        assert!(fetched.elapsed() >= RECEIPT);
        messages.confirm("pc", &message.id, Receipt::Shown);
        assert!(messages.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_handed_out_from_the_deadline_on() {
        let messages = ClientMessages::default();
        let send = start!(messages.send("pc", "hello"));
        advance(PICKUP).await;
        // The sender has not run yet, so the message is still there.
        assert!(!messages.lock().is_empty());
        assert_eq!(messages.take("pc"), None);
        assert_eq!(send.await, Outcome::NotTaken);
        assert_eq!(messages.take("pc"), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_send_takes_the_message_back() {
        let messages = ClientMessages::default();
        drop(start!(messages.send("pc", "hello")));
        assert_eq!(messages.take("pc"), None);
        assert!(messages.lock().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_finished_send_leaves_the_next_message_alone() {
        let messages = ClientMessages::default();
        let first = start!(messages.send("pc", "first"));
        let message = messages.take("pc").unwrap();
        messages.confirm("pc", &message.id, Receipt::Shown);
        let _second = start!(messages.send("pc", "second"));
        assert_eq!(first.await, Outcome::Receipt(Receipt::Shown));
        assert_eq!(messages.take("pc").unwrap().text, "second");
    }

    #[tokio::test(start_paused = true)]
    async fn sends_are_limited_per_client_and_in_total() {
        let messages = ClientMessages::default();
        let first = start!(messages.send("pc0", "first"));
        assert_eq!(messages.send("pc0", "second").await, Outcome::Busy);
        // The refused one must not remove the one that waits.
        assert_eq!(messages.take("pc0").unwrap().text, "first");

        let clients: Vec<String> = (1..MAX_WAITING).map(|n| format!("pc{n}")).collect();
        let others: Vec<_> = clients
            .iter()
            .map(|client| start!(messages.send(client, "hello")))
            .collect();
        assert_eq!(messages.send("more", "x").await, Outcome::TooManyWaiting);
        drop((first, others));
        let _again = start!(messages.send("more", "x"));
    }

    #[test]
    fn only_short_plain_text_is_valid() {
        assert!(is_valid("Line one\nline two & <more>"));
        assert!(is_valid(&"é".repeat(MAX_LENGTH)));
        for text in ["", " \n ", "a\tb", "a\rb", "a\0b", "\u{1b}[31m", "\u{85}"] {
            assert!(!is_valid(text), "{text:?}");
        }
        assert!(!is_valid(&"é".repeat(MAX_LENGTH + 1)));
    }
}
