//! What is asked of persistence (services/persistence, websocket/places.rs) and its answers, and the
//! question to ds_game_server of what the Godot servers hold.
//!
//! Persistence is reached through ds_bridge, which drops what its queue cannot take: whoever asks here
//! asks again when nothing comes.

use super::{Objects, Place};
use dashmap::DashMap;
use ds_common::events::{GenericPropsRequest, HeldAnswer, HeldQuery};
use horizon_event_system::EventError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, warn};

/// Silence after which a request is taken for lost.
const SILENCE: Duration = Duration::from_secs(5);
/// Objects looked up within this time go in one request: a chunk creates hundreds at once.
const LOOK_UP_WINDOW: Duration = Duration::from_millis(10);
const LOOK_UPS_PER_REQUEST: usize = 500;
/// Waits before each try of a look up.
const LOOK_UP_TRIES: [Duration; 5] =
    [Duration::ZERO, Duration::from_secs(1), Duration::from_secs(2), Duration::from_secs(5), Duration::from_secs(10)];

/// Where persistence has an object: the topmost object it is in (itself on the ground), and the place
/// of that one (None for a player or a world, filed nowhere).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Found {
    pub uuid: String,
    pub root: String,
    pub place: Option<Place>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlacesChunk {
    request_id: String,
    items: Vec<GenericPropsRequest>,
}

/// `ready` false: persistence has not filed all its objects by place yet, or could not read them.
#[derive(Debug, Serialize, Deserialize)]
struct PlacesEnd {
    request_id: String,
    ready: bool,
    total_items: usize,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlacesFound {
    request_id: String,
    ready: bool,
    found: Vec<Found>,
}

#[derive(Debug)]
enum Answer {
    Items(Vec<GenericPropsRequest>),
    End { ready: bool, total_items: usize },
    Found { ready: bool, found: Vec<Found> },
    Held(HeldAnswer),
}

/// The requests waiting for their answers.
#[derive(Default)]
pub(super) struct Exchange {
    open: DashMap<String, mpsc::UnboundedSender<Answer>>,
    look_ups: Mutex<Vec<(String, oneshot::Sender<Option<Found>>)>>,
}

/// One of them. Closed when dropped: what comes later answers nobody.
struct Request<'a> {
    id: String,
    answers: mpsc::UnboundedReceiver<Answer>,
    exchange: &'a Exchange,
}

impl Exchange {
    fn open(&self) -> Request<'_> {
        let (tx, answers) = mpsc::unbounded_channel();
        let id = uuid::Uuid::new_v4().to_string();
        self.open.insert(id.clone(), tx);
        Request { id, answers, exchange: self }
    }

    fn deliver(&self, request_id: &str, answer: Answer) {
        match self.open.get(request_id) {
            Some(request) => {
                let _ = request.send(answer);
            }
            None => debug!("[streaming] answer to {} too late", request_id),
        }
    }
}

impl Request<'_> {
    async fn next(&mut self) -> Result<Answer, String> {
        match tokio::time::timeout(SILENCE, self.answers.recv()).await {
            Ok(Some(answer)) => Ok(answer),
            _ => Err(format!("no answer within {SILENCE:?}")),
        }
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        self.exchange.open.remove(&self.id);
    }
}

impl Objects {
    /// Subscribes to the answers.
    pub async fn listen(self: &Arc<Self>) -> Result<(), EventError> {
        let objects = Arc::clone(self);
        self.events.on_plugin("genericprops", "places_chunk", move |chunk: PlacesChunk| {
            objects.exchange.deliver(&chunk.request_id, Answer::Items(chunk.items));
            Ok(())
        }).await?;
        let objects = Arc::clone(self);
        self.events.on_plugin("genericprops", "places_end", move |end: PlacesEnd| {
            objects.exchange.deliver(&end.request_id, Answer::End { ready: end.ready, total_items: end.total_items });
            Ok(())
        }).await?;
        let objects = Arc::clone(self);
        self.events.on_plugin("genericprops", "places_found", move |answer: PlacesFound| {
            objects.exchange.deliver(&answer.request_id, Answer::Found { ready: answer.ready, found: answer.found });
            Ok(())
        }).await?;
        let objects = Arc::clone(self);
        self.events.on_plugin("genericprops", "held_answer", move |answer: HeldAnswer| {
            objects.exchange.deliver(&answer.request_id.clone(), Answer::Held(answer));
            Ok(())
        }).await
    }

    /// Sends one request to persistence.
    pub(super) async fn ask(&self, name: &str, payload: Value) -> Result<(), String> {
        self.events.emit_plugin("bridge_persistence", name, &payload).await.map_err(|e| format!("{name} not sent: {e}"))
    }

    /// Everything at `places`, with what it holds: a holder before what it holds, each object once.
    pub(super) async fn ask_places(&self, places: &[Place]) -> Result<Vec<GenericPropsRequest>, String> {
        let mut request = self.exchange.open();
        self.ask("get_places", json!({ "request_id": request.id, "places": places })).await?;
        let mut items = Vec::new();
        loop {
            match request.next().await? {
                Answer::Items(chunk) => items.extend(chunk),
                Answer::End { ready: false, .. } => return Err("persistence is not ready".to_string()),
                Answer::End { total_items, .. } if total_items != items.len() => {
                    return Err(format!("{} object(s) received of {}", items.len(), total_items));
                }
                Answer::End { .. } => return Ok(items),
                other => debug!("[streaming] not an answer to get_places: {:?}", other),
            }
        }
    }

    /// Where persistence has `uuid`; None when it does not exist.
    pub(super) async fn look_up(self: &Arc<Self>, uuid: &str) -> Result<Option<Found>, String> {
        let (tx, rx) = oneshot::channel();
        let first = {
            let mut look_ups = self.exchange.look_ups.lock().unwrap();
            look_ups.push((uuid.to_string(), tx));
            look_ups.len() == 1
        };
        if first {
            let objects = Arc::clone(self);
            self.tasks.spawn(async move {
                tokio::time::sleep(LOOK_UP_WINDOW).await;
                let mut look_ups = std::mem::take(&mut *objects.exchange.look_ups.lock().unwrap());
                while !look_ups.is_empty() {
                    let group = look_ups.split_off(look_ups.len().saturating_sub(LOOK_UPS_PER_REQUEST));
                    objects.tasks.spawn(Arc::clone(&objects).look_up_group(group));
                }
            });
        }
        rx.await.map_err(|_| "persistence does not answer".to_string())
    }

    async fn look_up_group(self: Arc<Self>, group: Vec<(String, oneshot::Sender<Option<Found>>)>) {
        let uuids: Vec<&str> = group.iter().map(|(uuid, _)| uuid.as_str()).collect();
        for wait in LOOK_UP_TRIES {
            tokio::time::sleep(wait).await;
            match self.ask_found(&uuids).await {
                Ok(found) => {
                    let found: HashMap<String, Found> = found.into_iter().map(|f| (f.uuid.clone(), f)).collect();
                    for (uuid, tx) in group {
                        let _ = tx.send(found.get(&uuid).cloned());
                    }
                    return;
                }
                Err(why) => warn!("[streaming] {} object(s) not looked up: {}", uuids.len(), why),
            }
        }
        error!("[streaming] persistence does not tell where {} object(s) are: given up", group.len());
    }

    async fn ask_found(&self, uuids: &[&str]) -> Result<Vec<Found>, String> {
        let mut request = self.exchange.open();
        self.ask("find_places", json!({ "request_id": request.id, "uuids": uuids })).await?;
        loop {
            match request.next().await? {
                Answer::Found { ready: true, found } => return Ok(found),
                Answer::Found { .. } => return Err("persistence is not ready".to_string()),
                other => debug!("[streaming] not an answer to find_places: {:?}", other),
            }
        }
    }

    /// Which of `uuids` a Godot server holds, and the servers at work.
    pub(super) async fn ask_held(&self, uuids: Vec<String>) -> Result<HeldAnswer, String> {
        let mut request = self.exchange.open();
        let query = HeldQuery { request_id: request.id.clone(), uuids };
        self.events.emit_plugin("gameserver", "held_query", &query).await.map_err(|e| format!("held_query not sent: {e}"))?;
        loop {
            match request.next().await? {
                Answer::Held(answer) => return Ok(answer),
                other => debug!("[streaming] not an answer to held_query: {:?}", other),
            }
        }
    }
}
