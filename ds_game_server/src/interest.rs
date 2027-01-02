//! Interest management for the Godot servers: a server that announces `interest` in its
//! serverinfo (and `server_interest = true` here) is sent the objects near what it
//! simulates, not every object of its zones. The only way there is when genericprops reads
//! the objects on demand (`load_on_demand`): see `on_demand`.
//!
//! A Godot server used to receive its whole zones at start and keep every object as data
//! for its lifetime, players or not: a mining planet's registry grew by ~3 300 rocks per
//! wave of players and never shrank (DyingStar test/perf/server_memory_soak, 2026-12-02).
//! Now, like GORC for the clients:
//! * the server publishes the points it needs the surroundings of (`props/interest`: its
//!   players, its NPCs, the bodies still moving; planet-local, with their velocity), and gets what lies near
//!   them that it does not hold (genericprops `interest_query`, see ds_common::events::InterestQuery), then
//!   `server/interest_ready {seq, skipped}`: from then on, what it does not hold near those points
//!   does not exist; but near the ones of `skipped` (their indexes), not read yet, which it
//!   publishes again;
//! * it lets go of what has been far from every point for a while, after sending its last
//!   state (`props/released {uuids}`): forgotten here, sent again when someone comes back;
//! * `props/fetch {request_id, uuids}` asks for given objects wherever they are in its
//!   zones (a teleporter's destination), answered by `server/fetch_done {request_id}`.
//! * `props/locate` asks what stands at a point of a planet, or where a given object is, in
//!   its zones or not, answered by
//!   `server/located`: told, not held (`locate`). Whatever the mode: a server that gets its
//!   whole zones knows nothing of the others' either.
//! What a server holds is its `managed_objects`; the zones still say who simulates what.
//! genericprops asks for it (`gameserver:held_query`) before taking anything out of memory.

use crate::handlers::{initial_objects, send_ws};
use crate::server::Server;
use ds_common::events::{HeldAnswer, HeldQuery, InterestItems, InterestPoint, InterestQuery, LocateQuery, SnapshotItem};
use horizon_event_system::EventSystem;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

/// How long a query may take before the server is told its points were skipped (it asks
/// again).
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

/// `server_interest` in plugins.toml ([ds_game_server]), read once. Off by default: every
/// server then gets its whole zones, as before.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let config = ds_common::config::Config::new("ds_game_server");
        let on = on_demand() || config.get_value("server_interest").and_then(|v| v.as_bool()).unwrap_or(false);
        info!("[interest] server_interest = {}", on);
        on
    })
}

/// `load_on_demand` in plugins.toml ([ds_genericprops]), read once: Horizon holds only what
/// surrounds the points the servers publish. No server can be sent its whole zones then, and
/// one that publishes no point is refused (ServerManager::refuse).
pub fn on_demand() -> bool {
    static ON_DEMAND: OnceLock<bool> = OnceLock::new();
    *ON_DEMAND.get_or_init(|| {
        let config = ds_common::config::Config::new("ds_genericprops");
        config.get_value("load_on_demand").and_then(|v| v.as_bool()).unwrap_or(false)
    })
}

/// One request of a server, run in turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    /// The surroundings of `points` (`props/interest`), acknowledged with `interest_ready {seq}`.
    Near { seq: u64, points: Vec<InterestPoint> },
    /// Given objects (`props/fetch`), acknowledged with `fetch_done {request_id}`.
    Fetch { request_id: String, uuids: Vec<String> },
}

/// What a server asked for and was not answered yet. Its points are coalesced (only the
/// latest matter); fetches all run.
#[derive(Debug, Default)]
pub struct InterestState {
    running: bool,
    near: Option<Request>,
    fetches: VecDeque<Request>,
}

impl InterestState {
    /// Queues `request`. True when no runner is on it: the caller starts one.
    pub fn push(&mut self, request: Request) -> bool {
        match request {
            Request::Near { .. } => self.near = Some(request),
            Request::Fetch { .. } => self.fetches.push_back(request),
        }
        if self.running {
            return false;
        }
        self.running = true;
        true
    }

    /// The next request to run, fetches first; None (and the runner stops) when all are done.
    pub fn pop(&mut self) -> Option<Request> {
        let next = self.fetches.pop_front().or_else(|| self.near.take());
        if next.is_none() {
            self.running = false;
        }
        next
    }
}

pub type SharedState = Arc<Mutex<InterestState>>;

fn pending() -> &'static Mutex<HashMap<String, oneshot::Sender<InterestItems>>> {
    static PENDING: OnceLock<Mutex<HashMap<String, oneshot::Sender<InterestItems>>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Hands genericprops' `gameserver:interest_items` to the request waiting for it.
pub fn deliver(answer: InterestItems) {
    match pending().lock().unwrap().remove(&answer.request_id) {
        Some(sender) => {
            let _ = sender.send(answer);
        }
        None => debug!("[interest] answer for unknown request {}", answer.request_id),
    }
}

/// Queues `request` for `server` and starts its runner if none is on it.
pub fn submit(server: &Server, events: &Arc<EventSystem>, request: Request) {
    if !server.interest.lock().unwrap().push(request) {
        return;
    }
    let server = server.clone();
    let events = Arc::clone(events);
    crate::plugin_rt().spawn(async move {
        loop {
            let next = server.interest.lock().unwrap().pop();
            let Some(request) = next else { break };
            run(&server, &events, request).await;
        }
    });
}

/// What the server holds: never sent again.
fn held(server: &Server) -> Vec<String> {
    let mut uuids: Vec<String> = server.managed_objects.lock().unwrap().iter().cloned().collect();
    uuids.extend(server.managed_players.lock().unwrap().iter().cloned());
    uuids
}

/// `gameserver:held_query`: genericprops is about to take objects out of memory, which of them
/// does a server hold? And which servers are at work.
pub fn answer_held(events: &Arc<EventSystem>, servers: &[Server], query: HeldQuery) {
    let answer = held_by(servers, query);
    let events = Arc::clone(events);
    crate::plugin_rt().spawn(async move {
        if let Err(e) = events.emit_plugin("genericprops", "held_answer", &answer).await {
            error!("[interest] held_answer not sent: {}", e);
        }
    });
}

fn held_by(servers: &[Server], query: HeldQuery) -> HeldAnswer {
    let mut answer = HeldAnswer { request_id: query.request_id, ..Default::default() };
    let mut left = query.uuids;
    for server in servers {
        if server.is_running() {
            answer.servers.push(server.uuid.clone());
        }
        let players: HashSet<String> = server.managed_players.lock().unwrap().iter().cloned().collect();
        let objects = server.managed_objects.lock().unwrap();
        let (held, others) = left.into_iter().partition(|uuid| objects.contains(uuid) || players.contains(uuid));
        answer.uuids.extend::<Vec<String>>(held);
        left = others;
    }
    answer
}

/// Sends `query` (an `InterestQuery`, a `LocateQuery`) to genericprops as `event`, and waits for
/// what it answers `request_id` with.
async fn ask<Q: horizon_event_system::Event>(events: &EventSystem, event: &str, request_id: &str, query: &Q) -> Result<InterestItems, String> {
    let (tx, rx) = oneshot::channel();
    pending().lock().unwrap().insert(request_id.to_string(), tx);
    if let Err(e) = events.emit_plugin("genericprops", event, query).await {
        pending().lock().unwrap().remove(request_id);
        return Err(format!("emit {} failed: {}", event, e));
    }
    match tokio::time::timeout(ANSWER_TIMEOUT, rx).await {
        Ok(Ok(answer)) => Ok(answer),
        Ok(Err(_)) => Err("interest answer dropped".to_string()),
        Err(_) => {
            pending().lock().unwrap().remove(request_id);
            Err(format!("no interest answer after {:?}", ANSWER_TIMEOUT))
        }
    }
}

async fn run(server: &Server, events: &EventSystem, request: Request) {
    let mut query = InterestQuery {
        request_id: uuid::Uuid::new_v4().to_string(),
        server: server.uuid.clone(),
        zones: server.zones(),
        exclude: held(server),
        ..Default::default()
    };
    match &request {
        Request::Near { points, .. } => query.points = points.clone(),
        Request::Fetch { uuids, .. } => query.uuids = uuids.clone(),
    }
    let started = std::time::Instant::now();
    let asked = match server.is_running() {
        true => ask(events, "interest_query", &query.request_id, &query).await,
        false => Err("it runs no zone".to_string()),
    };
    let answer = asked.unwrap_or_else(|e| {
        error!("[interest] {}: {}", server.server_name, e);
        nothing_known(query.points.len())
    });
    let mut sent = 0usize;
    for item in &answer.items {
        match initial_objects::send_held(item, server) {
            Ok(()) => sent += 1,
            Err(e) => warn!("[interest] {} not sent to {}: {}", item.object_uuid, server.server_name, e),
        }
    }
    match &request {
        Request::Near { points, .. } if sent > 0 => {
            info!("[interest] {}: {} object(s) near {} point(s) in {:?}, {} held now",
                server.server_name, sent, points.len(), started.elapsed(), query.exclude.len() + sent);
        }
        Request::Near { .. } => {}
        Request::Fetch { uuids, .. } => {
            info!("[interest] {}: fetch of {} uuid(s): {} object(s) sent", server.server_name, uuids.len(), sent);
        }
    }
    let (event, data) = done(&request, sent, &answer.skipped);
    let _ = send_ws(&server.websocket_sender, event, &json!({ "namespace": "server", "event": event, "data": data }));
}

/// The answer when there is none: nothing says that nothing is near these points.
fn nothing_known(points: usize) -> InterestItems {
    InterestItems { skipped: (0..points).collect(), ..Default::default() }
}

/// What tells the server that all there was to send for `request` was.
fn done(request: &Request, sent: usize, skipped: &[usize]) -> (&'static str, serde_json::Value) {
    match request {
        Request::Near { seq, .. } => ("interest_ready", json!({ "seq": seq, "sent": sent, "mode": "near", "skipped": skipped })),
        Request::Fetch { request_id, .. } => ("fetch_done", json!({ "request_id": request_id, "sent": sent })),
    }
}

/// `props/locate`: asks genericprops and tells the server, `object` null when nothing stands
/// there. Beside the queue of `submit`: a player waits for it, and it reads a few objects.
pub fn locate(server: &Server, events: &Arc<EventSystem>, mut query: LocateQuery) {
    let server = server.clone();
    let events = Arc::clone(events);
    crate::plugin_rt().spawn(async move {
        // The server's own id goes back to it; ours is unique among all the servers'.
        let asked = std::mem::replace(&mut query.request_id, uuid::Uuid::new_v4().to_string());
        let found = ask(&events, "locate_query", &query.request_id, &query).await.map(|answer| answer.items).unwrap_or_else(|e| {
            error!("[interest] {}: {}", server.server_name, e);
            Vec::new()
        });
        let data = located(&asked, found.first());
        let what = query.object_uuid.clone().unwrap_or_else(|| format!("{} at a point of {}", query.object_type, query.point.planet));
        info!("[interest] {}: where is {}: {}", server.server_name, what,
            found.first().map_or("none", |item| item.object_uuid.as_str()));
        let _ = send_ws(&server.websocket_sender, "located", &json!({ "namespace": "server", "event": "located", "data": data }));
    });
}

/// `server/located`'s data.
fn located(request_id: &str, found: Option<&SnapshotItem>) -> serde_json::Value {
    json!({
        "request_id": request_id,
        "object": found.map(|item| json!({
            "object_uuid": item.object_uuid,
            "object_type": item.object_type,
            // Where it is, as an InterestPoint: what the server tests against its own zones.
            "world": {
                "planet": item.world.planet_uuid.as_deref().unwrap_or_default(),
                "x": item.world.local_position.x, "y": item.world.local_position.y, "z": item.world.local_position.z,
            },
            "object_data": serde_json::from_str::<serde_json::Value>(item.object_data.get()).unwrap_or_default(),
        })),
    })
}

/// A server that publishes points while this Horizon sends it whole zones (`server_interest`
/// off, or it did not announce `interest`): told so, it keeps everything and waits for nothing.
pub fn answer_zones(server: &Server, request: &Request) {
    let (event, data) = match request {
        Request::Near { seq, .. } => ("interest_ready", json!({ "seq": seq, "sent": 0, "mode": "zones" })),
        Request::Fetch { request_id, .. } => ("fetch_done", json!({ "request_id": request_id, "sent": 0 })),
    };
    let _ = send_ws(&server.websocket_sender, event, &json!({ "namespace": "server", "event": event, "data": data }));
}

/// `props/released`: the server let go of these (sent its last state first); they are sent
/// again when it needs them.
pub fn released(server: &Server, uuids: &[String]) {
    let mut held = server.managed_objects.lock().unwrap();
    for uuid in uuids {
        held.remove(uuid);
    }
    debug!("[interest] {} released {} object(s), {} held", server.server_name, uuids.len(), held.len());
}

/// Parses `props/interest`'s data: `{seq, points: [{planet, x, y, z, vx, vy, vz}]}` (no velocity:
/// standing still).
pub fn parse_near(data: &serde_json::Value) -> Option<Request> {
    let seq = data.get("seq")?.as_u64()?;
    let points: Vec<InterestPoint> = serde_json::from_value(data.get("points")?.clone()).ok()?;
    Some(Request::Near { seq, points })
}

/// Parses `props/fetch`'s data: `{request_id, uuids: [..]}`.
pub fn parse_fetch(data: &serde_json::Value) -> Option<Request> {
    let request_id = data.get("request_id")?.as_str()?.to_string();
    let uuids: Vec<String> = serde_json::from_value(data.get("uuids")?.clone()).ok()?;
    Some(Request::Fetch { request_id, uuids })
}

/// Parses `props/locate`'s data: `{request_id, object_uuid}`, or
/// `{request_id, object_type, point: {planet, x, y, z}, within}`.
pub fn parse_locate(data: &serde_json::Value) -> Option<LocateQuery> {
    let query: LocateQuery = serde_json::from_value(data.clone()).ok()?;
    let asks = query.object_uuid.is_some() || !query.object_type.is_empty();
    (asks && !query.request_id.is_empty()).then_some(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn near(seq: u64) -> Request {
        Request::Near { seq, points: vec![InterestPoint { planet: "p".into(), x: seq as f64, ..Default::default() }] }
    }

    #[test]
    fn points_coalesce_and_fetches_all_run_first() {
        let mut state = InterestState::default();
        assert!(state.push(near(1)), "nobody runs: start one");
        assert!(!state.push(near(2)), "one runs already");
        assert!(!state.push(Request::Fetch { request_id: "a".into(), uuids: vec!["u".into()] }));
        assert!(!state.push(near(3)));
        assert_eq!(state.pop(), Some(Request::Fetch { request_id: "a".into(), uuids: vec!["u".into()] }));
        assert_eq!(state.pop(), Some(near(3)), "only the latest points");
        assert_eq!(state.pop(), None);
        assert!(state.push(near(4)), "the runner stopped: start another");
    }

    #[test]
    fn messages_parse() {
        let near = parse_near(&json!({"seq": 7, "points": [{"planet": "p", "x": 1.0, "y": 2.0, "z": 3.0},
            {"x": 4.0, "y": 5.0, "z": 6.0, "vx": 30.0, "vy": 0.0, "vz": -1.5}]})).unwrap();
        assert_eq!(near, Request::Near { seq: 7, points: vec![
            InterestPoint { planet: "p".into(), x: 1.0, y: 2.0, z: 3.0, ..Default::default() },
            InterestPoint { planet: "".into(), x: 4.0, y: 5.0, z: 6.0, vx: 30.0, vy: 0.0, vz: -1.5 },
        ] });
        assert!(parse_near(&json!({"points": []})).is_none(), "no seq");
        let fetch = parse_fetch(&json!({"request_id": "r", "uuids": ["a", "b"]})).unwrap();
        assert_eq!(fetch, Request::Fetch { request_id: "r".into(), uuids: vec!["a".into(), "b".into()] });
    }

    #[test]
    fn a_locate_parses_and_is_answered_with_the_object_or_null() {
        let query = parse_locate(&json!({"request_id": "r", "object_type": "poi_village",
            "point": {"planet": "p", "x": 1.0, "y": 2.0, "z": 3.0}, "within": 30.0})).unwrap();
        assert_eq!((query.object_type.as_str(), query.within), ("poi_village", 30.0));
        assert_eq!(query.point, InterestPoint { planet: "p".into(), x: 1.0, y: 2.0, z: 3.0, ..Default::default() });
        assert!(parse_locate(&json!({"object_type": "t", "point": {"x": 1.0, "y": 2.0, "z": 3.0}, "within": 1.0})).is_none(), "no id");
        let given = parse_locate(&json!({"request_id": "r", "object_uuid": "u"})).unwrap();
        assert_eq!(given.object_uuid.as_deref(), Some("u"));
        assert!(parse_locate(&json!({"request_id": "r"})).is_none(), "asks for nothing");
        assert!(located("r", None)["object"].is_null());
        let item = SnapshotItem {
            object_type: "poi_village".into(),
            object_uuid: "v".into(),
            world: ds_common::world::ObjectWorld::space_at(ds_common::world::Point3::new(0.0, -5.0, 0.0)),
            parent_id: None, seat: None, poi_uuid: None, name: None,
            object_data: serde_json::value::to_raw_value(&json!({"spawn_scene": "s.tscn"})).unwrap(),
        };
        let told = located("r", Some(&item));
        assert_eq!(told["request_id"], "r");
        assert_eq!(told["object"]["object_uuid"], "v");
        assert_eq!(told["object"]["world"], json!({"planet": "", "x": 0.0, "y": -5.0, "z": 0.0}));
        assert_eq!(told["object"]["object_data"]["spawn_scene"], "s.tscn");
    }

    #[tokio::test]
    async fn an_answer_reaches_its_request() {
        let (tx, rx) = oneshot::channel();
        pending().lock().unwrap().insert("req".into(), tx);
        deliver(InterestItems { request_id: "other".into(), ..Default::default() });
        deliver(InterestItems { request_id: "req".into(), skipped: vec![1], ..Default::default() });
        let answer = rx.await.unwrap();
        assert_eq!((answer.items.len(), answer.skipped), (0, vec![1]));
        assert!(pending().lock().unwrap().is_empty());
    }

    /// Ready with nothing was told before: the server took the place for empty.
    #[test]
    fn without_an_answer_every_point_is_skipped() {
        let request = Request::Near { seq: 3, points: vec![InterestPoint::default(); 2] };
        let (event, data) = done(&request, 0, &nothing_known(2).skipped);
        assert_eq!((event, data), ("interest_ready", json!({"seq": 3, "sent": 0, "mode": "near", "skipped": [0, 1]})));
    }

    #[test]
    fn what_any_server_holds_is_held() {
        let (at_work, idle) = (Server::new("a".into()), Server::new("b".into()));
        at_work.set_state(crate::server::ServerState::Running);
        idle.set_state(crate::server::ServerState::Online);
        at_work.managed_objects.lock().unwrap().insert("crate".into());
        at_work.managed_players.lock().unwrap().push("player".into());
        idle.managed_objects.lock().unwrap().insert("truck".into());
        let uuids = ["rock", "crate", "player", "truck"].map(String::from).to_vec();
        let answer = held_by(&[at_work.clone(), idle], HeldQuery { request_id: "r".into(), uuids });
        assert_eq!(answer.request_id, "r");
        assert_eq!(answer.uuids, ["crate", "player", "truck"]);
        assert_eq!(answer.servers, [at_work.uuid], "only those at work have points");
    }
}
