//! What a Godot server sends, in the order it must be processed.

use crate::handlers::initial_objects::ManagedObjects;
use crate::server::GameServerMessage;
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedReceiver;

/// How long what a server says of an object that existed is still about the copy it made: the state sent
/// back replaces that copy after its way there and a frame, which is long on a loaded server.
const ITS_COPY_FOR: Duration = Duration::from_millis(250);

/// The uuid of an object a server asked for with `props/create_if_absent`, and whether it was created
/// (false: it existed, or nobody could tell).
pub type Answer = (String, bool);

/// The messages of one server. What it says of an object it asked to create `if_absent` waits until
/// genericprops, which asks persistence first, has answered: heard before the create, a change is lost
/// for persistence and a delete deletes nothing.
pub struct Inbox {
    messages: UnboundedReceiver<GameServerMessage>,
    answers: UnboundedReceiver<Answer>,
    /// How many of its messages are not read yet (`Server::pending`).
    pending: Arc<AtomicUsize>,
    /// What the server holds (`Server::managed_objects`).
    held: ManagedObjects,
    /// The objects asked for and not answered yet, each with what was said of it since.
    asked: HashMap<String, Vec<GameServerMessage>>,
    /// The ones that existed, and when it was told so.
    existed: HashMap<String, Instant>,
    ready: VecDeque<GameServerMessage>,
}

impl Inbox {
    pub fn new(
        messages: UnboundedReceiver<GameServerMessage>,
        answers: UnboundedReceiver<Answer>,
        pending: Arc<AtomicUsize>,
        held: ManagedObjects,
    ) -> Self {
        Self { messages, answers, pending, held, asked: HashMap::new(), existed: HashMap::new(), ready: VecDeque::new() }
    }

    /// The next message to process, None once the server is disconnected.
    pub async fn next(&mut self) -> Option<GameServerMessage> {
        loop {
            if let Some(msg) = self.ready.pop_front() {
                return Some(msg);
            }
            tokio::select! {
                // First: what waited is older than any message not read yet.
                biased;
                Some((uuid, created)) = self.answers.recv() => self.answered(&uuid, created),
                msg = self.messages.recv() => {
                    let msg = msg?;
                    self.pending.fetch_sub(1, Ordering::Relaxed);
                    self.received(msg);
                }
            }
        }
    }

    fn received(&mut self, msg: GameServerMessage) {
        match &msg {
            GameServerMessage::PropCreateIfAbsent(data) => {
                // One it holds already is not a new copy: what it says of it is right in any case.
                let new = data["uuid"].as_str().filter(|uuid| !self.held.lock().unwrap().contains(*uuid));
                if let Some(uuid) = new {
                    self.asked.entry(uuid.to_string()).or_default();
                }
            }
            GameServerMessage::ObjectUpdate(data) | GameServerMessage::PropPosition(data) | GameServerMessage::PropDelete(data) => {
                let uuid = data["uuid"].as_str().unwrap_or_default();
                let of_its_copy = self.existed.get(uuid).is_some_and(|told| told.elapsed() < ITS_COPY_FOR);
                if of_its_copy && !matches!(msg, GameServerMessage::PropDelete(_)) {
                    return;
                }
                if let Some(said) = self.asked.get_mut(uuid) {
                    // Changes that follow each other are one: the answer may take seconds.
                    match (said.last_mut(), msg) {
                        (Some(GameServerMessage::ObjectUpdate(Value::Object(known))), GameServerMessage::ObjectUpdate(Value::Object(newer))) => {
                            known.extend(newer)
                        }
                        (_, msg) => said.push(msg),
                    }
                    return;
                }
            }
            _ => {}
        }
        self.ready.push_back(msg);
    }

    fn answered(&mut self, uuid: &str, created: bool) {
        let Some(said) = self.asked.remove(uuid) else { return };
        // One that existed keeps its state, which goes back to the server: the changes were those of a new one.
        self.ready.extend(said.into_iter().filter(|msg| created || matches!(msg, GameServerMessage::PropDelete(_))));
        self.existed.retain(|_, told| told.elapsed() < ITS_COPY_FOR);
        if !created {
            self.existed.insert(uuid.to_string(), Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::collections::HashSet;
    use std::sync::Mutex;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
    use GameServerMessage::{ObjectUpdate, PropCreateIfAbsent, PropDelete};

    struct Godot {
        inbox: Inbox,
        say: UnboundedSender<GameServerMessage>,
        answer: UnboundedSender<Answer>,
        pending: Arc<AtomicUsize>,
    }

    impl Godot {
        fn holding(uuids: &[&str]) -> Self {
            let ((say, messages), (answer, answers)) = (unbounded_channel(), unbounded_channel());
            let (pending, held) = (Arc::new(AtomicUsize::new(0)), Arc::new(Mutex::new(uuids.iter().map(|uuid| uuid.to_string()).collect::<HashSet<_>>())));
            Self { inbox: Inbox::new(messages, answers, Arc::clone(&pending), held), say, answer, pending }
        }

        fn says(&self, messages: impl IntoIterator<Item = GameServerMessage>) {
            for msg in messages {
                self.pending.fetch_add(1, Ordering::Relaxed);
                self.say.send(msg).unwrap();
            }
        }

        fn is_answered(&self, uuid: &str, created: bool) {
            self.answer.send((uuid.to_string(), created)).unwrap();
        }

        /// What is to process now.
        async fn processed(&mut self) -> Vec<String> {
            let mut messages = Vec::new();
            while let Ok(Some(msg)) = tokio::time::timeout(std::time::Duration::from_millis(20), self.inbox.next()).await {
                messages.push(match msg {
                    PropCreateIfAbsent(data) => format!("create {}", data["uuid"]),
                    ObjectUpdate(data) => format!("update {data}"),
                    PropDelete(data) => format!("delete {}", data["uuid"]),
                    other => format!("{other:?}"),
                });
            }
            assert_eq!(self.pending.load(Ordering::Relaxed), 0, "every message read is counted");
            messages
        }
    }

    fn create(uuid: &str) -> GameServerMessage {
        PropCreateIfAbsent(json!({"uuid": uuid}))
    }

    fn update(uuid: &str, key: &str, value: i32) -> GameServerMessage {
        ObjectUpdate(json!({"uuid": uuid, key: value}))
    }

    #[tokio::test]
    async fn what_is_said_of_an_object_comes_after_its_create() {
        let mut godot = Godot::holding(&[]);
        godot.says([create("a"), update("a", "x", 1), update("b", "x", 1), update("a", "y", 1), update("a", "x", 2)]);
        assert_eq!(godot.processed().await, [r#"create "a""#, r#"update {"uuid":"b","x":1}"#]);
        godot.is_answered("a", true);
        godot.says([update("a", "x", 3)]);
        assert_eq!(godot.processed().await, [r#"update {"uuid":"a","x":2,"y":1}"#, r#"update {"uuid":"a","x":3}"#]);

        godot.says([create("c"), update("c", "x", 1), PropDelete(json!({"uuid": "c"}))]);
        assert_eq!(godot.processed().await, [r#"create "c""#]);
        godot.is_answered("c", true);
        assert_eq!(godot.processed().await, [r#"update {"uuid":"c","x":1}"#, r#"delete "c""#]);
    }

    #[tokio::test]
    async fn an_object_that_existed_keeps_its_state() {
        let mut godot = Godot::holding(&[]);
        godot.says([create("a"), update("a", "cuts", 0), create("b"), update("b", "cuts", 0), PropDelete(json!({"uuid": "b"}))]);
        godot.processed().await;
        godot.is_answered("a", false);
        godot.is_answered("b", false);
        assert_eq!(godot.processed().await, [r#"delete "b""#], "the server wants it gone in any case");
        godot.says([update("a", "cuts", 0), update("c", "cuts", 1)]);
        assert_eq!(godot.processed().await, [r#"update {"cuts":1,"uuid":"c"}"#], "sent before it got the state");
        tokio::time::sleep(ITS_COPY_FOR).await;
        godot.says([update("a", "cuts", 2)]);
        assert_eq!(godot.processed().await, [r#"update {"cuts":2,"uuid":"a"}"#]);
    }

    #[tokio::test]
    async fn an_object_the_server_holds_waits_for_nothing() {
        let mut godot = Godot::holding(&["a"]);
        godot.says([create("a"), update("a", "x", 1)]);
        assert_eq!(godot.processed().await, [r#"create "a""#, r#"update {"uuid":"a","x":1}"#]);
        godot.is_answered("a", false);
        assert!(godot.processed().await.is_empty());
    }

    #[tokio::test]
    async fn it_ends_when_the_server_leaves() {
        let Godot { mut inbox, say, answer, .. } = Godot::holding(&[]);
        drop(answer);
        say.send(create("a")).unwrap();
        drop(say);
        assert!(matches!(inbox.next().await, Some(PropCreateIfAbsent(_))));
        assert!(inbox.next().await.is_none());
    }
}
