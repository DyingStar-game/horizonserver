//! The objects Horizon holds, read from persistence when somebody comes near them.
//!
//! Horizon used to read every object at start (`get_all_items`) and to keep it: several KB each, tens
//! of GB for a database of 9.5 million crates. With `load_on_demand` ([ds_genericprops] in
//! plugins.toml) its memory follows what surrounds the players:
//! * the worlds, then the LARGE places (`is_large`: seen from further than a cell, as villages,
//!   buildings, mines, stations) are read at start and stay: placing a new player reads them all;
//! * the rest is read by cells of 2 km (`CELL`) around the points of the Godot servers and along their
//!   way (crate::interest), each object with everything inside it (a truck and its crates);
//! * what a large place holds (`in:<uuid>`) is read before a server is sent that place;
//! * what nobody needed for `unload_after`, and no Godot server holds, leaves (unload.rs). Nothing is
//!   saved then: persistence gets every change as it happens.
//!
//! An object is filed by its PLACE, the same text here and in persistence (services/persistence,
//! src/db/places.rs): `<planet uuid>:<x>:<y>:<z>`, a cell in that planet's own frame; `space:<x>:<y>:<z>`;
//! or `in:<uuid>`, inside another object. The two must stay the same, the size of a cell included.
//!
//! An object in memory is never replaced by what is read: memory is always the more recent of the two.

mod ask;
#[cfg(test)]
mod tests;
mod unload;

use crate::children;
use crate::genericprops::GenericProps;
use crate::handlers::create::{self, Create, PendingChildren};
use crate::handlers::world::{self, MAX_CHAIN_DEPTH};
use crate::handlers::{new_player, update};
use crate::interest;
use crate::objectdefinition::ObjectDefinition;
use dashmap::{DashMap, DashSet};
use ds_common::events::{GenericPropsRequest, InterestPoint};
use ds_common::zone::is_world_object;
use horizon_event_system::{EventSystem, GorcInstanceManager, GorcObjectId, PlayerId, Vec3};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};
use tracing::{debug, error, info, warn};

/// Edge of a cell (m). Persistence files the objects by the same cells: changing it means placing the
/// whole database again.
pub const CELL: f64 = 2048.0;

/// The frame of open space, and of what stands on a star (at the origin).
const SPACE: &str = "space";

/// Places asked for in one request.
const PLACES_PER_REQUEST: usize = 100;
/// Wait before asking again for what could not be read, doubled each time up to the second one.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(10);
/// A place nobody asked for since is not asked for again.
const STILL_WANTED: Duration = Duration::from_secs(15);
/// How long the world read at start may stay silent before it is asked for again (doubled up to
/// WORLD_WAIT_MAX): persistence reads its whole table for it while its index by type is not built.
const WORLD_WAIT: Duration = Duration::from_secs(60);
const WORLD_WAIT_MAX: Duration = Duration::from_secs(300);
/// What a player stands in is read before they are created, for this long at most.
const PLAYER_WAIT: Duration = Duration::from_secs(5);
/// What the villages sent with the zones of a server hold, before the snapshot of these is answered.
const VILLAGES_WAIT: Duration = Duration::from_secs(2);

/// Between two looks at something another task is at.
const TURN: Duration = Duration::from_millis(10);

/// Where an object is filed (see the module).
pub type Place = String;

/// The place of what is inside `uuid`.
pub fn inside(uuid: &str) -> Place {
    format!("in:{uuid}")
}

/// The object `place` is the inside of; None for a cell.
fn holder(place: &str) -> Option<&str> {
    place.strip_prefix("in:")
}

fn cell_index(at: f64) -> i64 {
    (at / CELL).floor() as i64
}

fn cell_at(frame: &str, at: Vec3) -> Place {
    format!("{frame}:{}:{}:{}", cell_index(at.x), cell_index(at.y), cell_index(at.z))
}

/// Seen from further than a cell: read at start and kept, where the rest is read by the cells around
/// the players. No list to maintain: the definition's own distance tells.
pub fn is_large(definition: &ObjectDefinition) -> bool {
    interest::load_radius(definition).is_some_and(|radius| radius > CELL)
}

/// The cells of `planet` ("" in space) less than a cell away from the way `from` → `to`: whatever is
/// not large is needed from closer than that.
pub fn cells_along(planet: &str, from: Vec3, to: Vec3) -> Vec<Place> {
    let frame = if planet.is_empty() { SPACE } else { planet };
    let span = |a: f64, b: f64| cell_index(a.min(b) - CELL)..=cell_index(a.max(b) + CELL);
    let mut cells = Vec::new();
    for x in span(from.x, to.x) {
        for y in span(from.y, to.y) {
            for z in span(from.z, to.z) {
                if distance_squared_to_cell([x, y, z], from, to) <= CELL * CELL {
                    cells.push(format!("{frame}:{x}:{y}:{z}"));
                }
            }
        }
    }
    cells
}

/// Between a cell and the nearest point of the way `from` → `to`. The distance to a box only falls then
/// rises along a straight line: the lowest point is closed in on by thirds.
fn distance_squared_to_cell(cell: [i64; 3], from: Vec3, to: Vec3) -> f64 {
    let (a, b) = ([from.x, from.y, from.z], [to.x, to.y, to.z]);
    let at = |t: f64| -> f64 {
        (0..3)
            .map(|i| {
                let (v, low) = (a[i] + (b[i] - a[i]) * t, cell[i] as f64 * CELL);
                (low - v).max(v - (low + CELL)).max(0.0).powi(2)
            })
            .sum()
    };
    if a == b {
        return at(0.0);
    }
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..32 {
        let third = (high - low) / 3.0;
        if at(low + third) <= at(high - third) { high -= third } else { low += third }
    }
    at((low + high) / 2.0)
}

/// [ds_genericprops] in plugins.toml.
#[derive(Debug, Clone)]
pub struct Config {
    /// `load_on_demand`. Off: every object is read at start and kept, as before.
    pub on: bool,
    /// `stream_look_ahead_secs`: how far ahead of a moving point its surroundings are read (s of its way).
    pub look_ahead: f64,
    /// `stream_max_speed` (m/s): nothing is read around a point going faster, no read would keep up.
    pub max_speed: f64,
    /// `stream_unload_after_secs`: what nobody needed for this long leaves memory.
    pub unload_after: Duration,
}

impl Config {
    pub fn read() -> Config {
        let config = ds_common::config::Config::new("ds_genericprops");
        let number = |key: &str, default: f64| {
            config
                .get_value(key)
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .map_or(default, |v| v.max(0.0))
        };
        Config {
            on: config.get_value("load_on_demand").and_then(|v| v.as_bool()).unwrap_or(false),
            look_ahead: number("stream_look_ahead_secs", 10.0),
            max_speed: number("stream_max_speed", 600.0),
            unload_after: Duration::from_secs_f64(number("stream_unload_after_secs", 180.0)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// Not read: what it holds in memory may not be everything.
    Absent,
    Reading,
    /// Everything persistence has there is in memory.
    Read,
    /// On its way out of memory (unload.rs): whoever asks for it waits, then reads it again.
    Leaving,
}

/// One place, and what is in memory there.
#[derive(Debug)]
struct Area {
    state: State,
    /// Last time it was needed: a point near, an object arriving, something held in it.
    wanted: Instant,
    /// What is directly there (what is inside these has its own places).
    objects: HashSet<String>,
}

impl Area {
    fn new() -> Self {
        Area { state: State::Absent, wanted: Instant::now(), objects: HashSet::new() }
    }

    /// Nothing is under way in it.
    fn settled(&self) -> bool {
        matches!(self.state, State::Absent | State::Read)
    }
}

#[derive(Debug, Clone)]
struct Filed {
    place: Place,
    large: bool,
}

/// Changes to an object that is not in memory, waiting for it to be there.
struct HeldBack {
    since: Instant,
    update: GenericPropsRequest,
    /// Comes from elsewhere than the Godot server simulating it: to be sent to that server.
    to_godot: bool,
    /// It changed place since `follow` looked where it is.
    moved: bool,
    /// `follow` is at it.
    followed: bool,
}

/// What `Objects::ensure` leaves the caller with.
#[derive(Debug, Default)]
pub struct Ensured {
    /// Not in memory in time.
    pub missing: HashSet<Place>,
    /// Was not in memory when asked for.
    pub read: HashSet<Place>,
}

/// What `Objects::ensure_object` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Presence {
    /// In memory, with everything it goes with.
    Here,
    /// Persistence does not know it.
    Nowhere,
    /// It exists but could not be brought, for this reason.
    OutOfReach(String),
}

/// Counted between two `[streaming] state` lines.
#[derive(Default)]
struct Stats {
    reads: AtomicU64,
    read_ms: AtomicU64,
    read_ms_max: AtomicU64,
    objects_read: AtomicU64,
    retries: AtomicU64,
    unloaded: AtomicU64,
    unload_ms: AtomicU64,
    /// Objects read while a moving point was near enough to need them already.
    late: AtomicU64,
}

/// Every object in memory, and what brings them in and out.
pub struct Objects {
    pub definitions: Arc<DashMap<String, ObjectDefinition>>,
    pub props: Arc<DashMap<String, GorcObjectId>>,
    pub gorc: Arc<GorcInstanceManager>,
    pub events: Arc<EventSystem>,
    /// Where the plugin's own tasks run (see GenericPropsPlugin::runtime).
    pub tasks: tokio::runtime::Handle,
    /// The players connected, by their final uuid.
    pub live_players: Arc<DashSet<PlayerId>>,
    pub waiting: PendingChildren,
    pub config: Config,

    areas: DashMap<Place, Area>,
    /// Every object in memory but the worlds and the players.
    filed: DashMap<String, Filed>,
    /// The large ones among them.
    large: DashSet<String>,
    /// Planets and stars, with the frame of what stands on them.
    frames: DashMap<String, String>,
    /// Being created, or taken out of memory, by one task: a second create of the same object meanwhile
    /// is the same create, and the changes to it wait (`held_back`).
    busy: DashSet<String>,
    /// Deleted a moment ago: a read started before must not bring them back.
    deleted: DashMap<String, Instant>,
    held_back: DashMap<String, HeldBack>,
    /// The last points of each Godot server. One whose players stand still publishes nothing: what
    /// surrounds them stays needed.
    points: DashMap<String, Vec<InterestPoint>>,
    /// The large places are in memory.
    world_read: watch::Sender<bool>,
    world_asked: AtomicBool,
    world_items: Mutex<Vec<GenericPropsRequest>>,
    /// Some place was read, or left.
    changed: Notify,
    exchange: ask::Exchange,
    stats: Stats,
}

impl Objects {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        definitions: Arc<DashMap<String, ObjectDefinition>>,
        props: Arc<DashMap<String, GorcObjectId>>,
        gorc: Arc<GorcInstanceManager>,
        events: Arc<EventSystem>,
        tasks: tokio::runtime::Handle,
        live_players: Arc<DashSet<PlayerId>>,
        config: Config,
    ) -> Arc<Objects> {
        Arc::new(Objects {
            definitions,
            props,
            gorc,
            events,
            tasks,
            live_players,
            waiting: PendingChildren::default(),
            config,
            areas: DashMap::new(),
            filed: DashMap::new(),
            large: DashSet::new(),
            frames: DashMap::new(),
            busy: DashSet::new(),
            deleted: DashMap::new(),
            held_back: DashMap::new(),
            points: DashMap::new(),
            world_read: watch::Sender::new(false),
            world_asked: AtomicBool::new(false),
            world_items: Mutex::new(Vec::new()),
            changed: Notify::new(),
            exchange: ask::Exchange::default(),
            stats: Stats::default(),
        })
    }

    pub fn on_demand(&self) -> bool {
        self.config.on
    }

    // ------------------------------------------------------------ where the objects are

    /// A planet or a star was created: what stands on it is filed by cells from now on.
    pub fn learn_body(&self, object_type: &str, uuid: &str) {
        match object_type {
            "planet" => self.frames.insert(uuid.to_string(), uuid.to_string()),
            "star" => self.frames.insert(uuid.to_string(), SPACE.to_string()),
            _ => None,
        };
    }

    fn place_of(&self, object: &GenericProps) -> Place {
        let frame = match object.parent_id() {
            None => SPACE.to_string(),
            Some(parent) => match self.frames.get(&parent) {
                Some(frame) => frame.clone(),
                None => return inside(&parent),
            },
        };
        let position = object.data.values().find_map(|properties| properties.get("position"));
        cell_at(&frame, position.and_then(|p| serde_json::from_value(p.clone()).ok()).unwrap_or_else(Vec3::zero))
    }

    /// Worlds and players are filed nowhere: neither is ever read by place.
    fn is_filed_type(&self, object_type: &str) -> bool {
        self.config.on && object_type != "player" && !is_world_object(object_type)
    }

    /// Files `object`, just created, where it is. Called with its instance locked.
    pub fn file(&self, object: &GenericProps) {
        if !self.is_filed_type(&object.object_def.name) {
            return;
        }
        let (place, large) = (self.place_of(object), is_large(&object.object_def));
        if let Some(previous) = self.filed.insert(object.uuid.clone(), Filed { place: place.clone(), large }) {
            self.take_out(&previous.place, &object.uuid);
        }
        if large {
            self.large.insert(object.uuid.clone());
        }
        self.put_in(place, &object.uuid);
    }

    /// `object` changed: files it again if it moved. Called with its instance locked. False when it is
    /// filed nowhere any more: it is leaving memory (`evict`), and was not expected where it goes.
    pub fn refile(&self, object: &GenericProps) -> bool {
        if !self.is_filed_type(&object.object_def.name) {
            return true;
        }
        let place = self.place_of(object);
        let previous = match self.filed.get_mut(&object.uuid) {
            Some(filed) if filed.place == place => return true,
            Some(mut filed) => std::mem::replace(&mut filed.place, place.clone()),
            None => return false,
        };
        self.take_out(&previous, &object.uuid);
        self.put_in(place, &object.uuid);
        true
    }

    fn put_in(&self, place: Place, uuid: &str) {
        let mut area = self.areas.entry(place).or_insert_with(Area::new);
        area.objects.insert(uuid.to_string());
        area.wanted = Instant::now();
    }

    fn take_out(&self, place: &str, uuid: &str) {
        if let Some(mut area) = self.areas.get_mut(place) {
            area.objects.remove(uuid);
        }
    }

    /// Forgets where `uuid` was. What was inside it, if it stays, leaves later like anything nobody
    /// needs (unload.rs).
    fn unfile(&self, uuid: &str) {
        if let Some((_, filed)) = self.filed.remove(uuid) {
            self.take_out(&filed.place, uuid);
            self.large.remove(uuid);
        }
        self.touch(&inside(uuid));
    }

    /// Takes note that `place` is needed, when something is known of it.
    fn touch(&self, place: &str) {
        if let Some(mut area) = self.areas.get_mut(place) {
            area.wanted = Instant::now();
        }
    }

    fn is_read(&self, place: &str) -> bool {
        self.areas.get(place).is_some_and(|area| area.state == State::Read)
    }

    /// Read, or being read, maybe as it was before something came there: nobody will read it again.
    fn is_known(&self, place: &str) -> bool {
        self.areas.get(place).is_some_and(|area| matches!(area.state, State::Read | State::Reading))
    }

    /// Is `uuid` in memory and filed nowhere, without being a world: a player who is there?
    fn is_player_here(&self, uuid: &str) -> bool {
        self.props.contains_key(uuid) && !self.filed.contains_key(uuid) && !self.frames.contains_key(uuid)
    }

    /// What is in memory directly at `place`.
    fn objects_at(&self, place: &str) -> Vec<String> {
        self.areas.get(place).map(|area| area.objects.iter().cloned().collect()).unwrap_or_default()
    }

    /// What `uuid` comes and goes with: the topmost object it is in (itself on the ground), and the place
    /// to read for the whole of it, the inside of that one when it is large, the cell it stands on
    /// otherwise. None when it is not in memory, or filed nowhere.
    pub fn unit_of(&self, uuid: &str) -> Option<(String, Place)> {
        let mut root = uuid.to_string();
        let mut filed = self.filed.get(&root)?.clone();
        for _ in 0..MAX_CHAIN_DEPTH {
            let Some(parent) = holder(&filed.place).map(str::to_string) else { break };
            let Some(above) = self.filed.get(&parent).map(|f| f.clone()) else { break }; // carried by a player, or orphan
            (root, filed) = (parent, above);
        }
        let place = if filed.large { inside(&root) } else { filed.place };
        Some((root, place))
    }

    /// Is everything `root` holds in memory? A Godot server is sent a root once, whole.
    pub fn is_complete(&self, root: &str) -> bool {
        !self.config.on || !self.large.contains(root) || self.is_read(&inside(root))
    }

    /// The large places in memory.
    pub fn large_places(&self) -> Vec<String> {
        self.large.iter().map(|uuid| uuid.clone()).collect()
    }

    /// Is `uuid` directly in one of these places?
    pub fn is_filed_in(&self, uuid: &str, places: &HashSet<Place>) -> bool {
        self.filed.get(uuid).is_some_and(|filed| places.contains(&filed.place))
    }

    /// What is in memory at `places`, with what it holds and with the large places they are the inside
    /// of; but not what stands on the ground and is among `held`, nor what that holds.
    pub fn objects_near<'a>(&self, places: impl Iterator<Item = &'a Place>, held: &HashSet<&str>) -> HashSet<String> {
        let mut found = HashSet::new();
        for place in places {
            let tops = match holder(place) {
                Some(large) => vec![large.to_string()],
                None => self.objects_at(place),
            };
            for top in tops.into_iter().filter(|top| !held.contains(top.as_str())) {
                found.extend(children::descendants_of(&top, MAX_CHAIN_DEPTH).into_iter().map(|(_, child)| child));
                found.insert(top);
            }
        }
        found
    }

    // ------------------------------------------------------------ bringing them in

    /// Reads from persistence those of `places` that are not in memory, and waits for them for `wait` at
    /// most (the reads go on). `Duration::ZERO` starts the reads and returns at once.
    pub async fn ensure<'a>(self: &Arc<Self>, places: impl IntoIterator<Item = &'a Place>, wait: Duration) -> Ensured {
        let mut left: HashSet<Place> = places.into_iter().cloned().collect();
        let deadline = tokio::time::Instant::now() + wait;
        let mut read: Option<HashSet<Place>> = None;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable(); // before looking: a read ending in between is not missed
            let mut to_read = Vec::new();
            left.retain(|place| {
                let mut area = self.areas.entry(place.clone()).or_insert_with(Area::new);
                area.wanted = Instant::now();
                if area.state == State::Absent {
                    area.state = State::Reading;
                    to_read.push(place.clone());
                }
                area.state != State::Read
            });
            for group in to_read.chunks(PLACES_PER_REQUEST) {
                self.tasks.spawn(Arc::clone(self).read(group.to_vec()));
            }
            let read = read.get_or_insert_with(|| left.clone());
            if left.is_empty() || tokio::time::timeout_at(deadline, changed).await.is_err() {
                return Ensured { missing: left, read: std::mem::take(read) };
            }
        }
    }

    /// Reads `places`, again and again as long as somebody wants them.
    async fn read(self: Arc<Self>, mut places: Vec<Place>) {
        let mut retry = RETRY_FIRST;
        loop {
            let started = Instant::now();
            match self.ask_places(&places).await {
                Ok(items) => {
                    let (received, created) = (items.len(), self.create_read(items).await);
                    self.settle(&places, State::Read);
                    let ms = started.elapsed().as_millis() as u64;
                    self.stats.reads.fetch_add(1, Ordering::Relaxed);
                    self.stats.read_ms.fetch_add(ms, Ordering::Relaxed);
                    self.stats.read_ms_max.fetch_max(ms, Ordering::Relaxed);
                    self.stats.objects_read.fetch_add(created as u64, Ordering::Relaxed);
                    debug!("[streaming] {} place(s) read in {} ms: {} object(s), {} new", places.len(), ms, received, created);
                    return;
                }
                Err(why) => {
                    self.stats.retries.fetch_add(1, Ordering::Relaxed);
                    warn!("[streaming] {} place(s) not read ({}), asked again in {:?}", places.len(), why, retry);
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(RETRY_MAX);
                    let (wanted, dropped): (Vec<Place>, Vec<Place>) = places.into_iter().partition(|place| {
                        self.areas.get(place).is_some_and(|area| area.wanted.elapsed() < STILL_WANTED)
                    });
                    self.settle(&dropped, State::Absent);
                    if wanted.is_empty() {
                        return;
                    }
                    places = wanted;
                }
            }
        }
    }

    fn settle(&self, places: &[Place], state: State) {
        for place in places {
            if let Some(mut area) = self.areas.get_mut(place) {
                area.state = state;
            }
        }
        self.changed.notify_waiters();
    }

    /// Creates what was read, in order (persistence sends a holder before what it holds). Returns how
    /// many were not in memory.
    async fn create_read(self: &Arc<Self>, items: Vec<GenericPropsRequest>) -> usize {
        let before = self.filed.len();
        for item in items {
            self.create_one_read(item, false).await;
        }
        self.filed.len().saturating_sub(before)
    }

    async fn create_one_read(self: &Arc<Self>, item: GenericPropsRequest, to_godot: bool) {
        if item.object_type == "player" || is_world_object(&item.object_type) || self.was_deleted(&item.object_uuid) {
            return;
        }
        create::create(Arc::clone(self), Create { request: item, to_godot, source_server: None }).await;
    }

    /// Brings `uuid` in memory wherever it is, with everything it goes with: what it holds, and the
    /// whole of what it is in.
    pub async fn ensure_object(self: &Arc<Self>, uuid: &str, wait: Duration) -> Presence {
        if !self.config.on {
            return if self.props.contains_key(uuid) { Presence::Here } else { Presence::Nowhere };
        }
        match tokio::time::timeout(wait, self.bring(uuid, wait)).await {
            Ok(presence) => presence,
            Err(_) => Presence::OutOfReach(format!("not read within {wait:?}")),
        }
    }

    async fn bring(self: &Arc<Self>, uuid: &str, wait: Duration) -> Presence {
        while self.busy.contains(uuid) {
            tokio::time::sleep(TURN).await;
        }
        if let Some((_, place)) = self.unit_of(uuid) {
            self.ensure([&place], wait).await; // and if it was about to leave memory, it is read again
        }
        if self.props.contains_key(uuid) {
            return Presence::Here;
        }
        let found = match self.look_up(uuid).await {
            Ok(Some(found)) => found,
            Ok(None) => return Presence::Nowhere,
            Err(why) => return Presence::OutOfReach(why),
        };
        // In the hands of a player who is not connected, or in something that no longer exists.
        let Some(place) = self.place_to_read(&found) else {
            return Presence::OutOfReach(format!("it is in {}, out of the world", found.root));
        };
        self.ensure([&place], wait).await;
        if !self.props.contains_key(uuid) && self.is_read(&place) {
            // Put there by somebody else since that place was read.
            self.settle(std::slice::from_ref(&place), State::Absent);
            self.ensure([&place], wait).await;
        }
        match self.props.contains_key(uuid) {
            true => Presence::Here,
            false => Presence::OutOfReach(format!("it was not in {place}")),
        }
    }

    /// The place to read to get what persistence has found there; None when it is nowhere to be seen.
    fn place_to_read(&self, found: &ask::Found) -> Option<Place> {
        if self.large.contains(&found.root) {
            return Some(inside(&found.root));
        }
        found.place.clone().filter(|place| holder(place).is_none())
    }

    /// A Godot server creates `event` under a stable uuid: done when nobody did before. What exists stays
    /// as it is, and its state goes back to that server, which has its own copy. It is told which of the
    /// two: what it says of the object waits for that (ds_game_server::inbox).
    pub async fn create_if_absent(self: Arc<Self>, event: Value, wait: Duration) {
        let uuid = event["object_uuid"].as_str().unwrap_or_default().to_string();
        let source = event["_source_server"].as_str().unwrap_or_default().to_string();
        // One server at a time: the next one finds what this one creates.
        let turn = format!("absent:{uuid}");
        let _turn = loop {
            match self.claim(&turn) {
                Some(turn) => break turn,
                None => tokio::time::sleep(TURN).await,
            }
        };
        let presence = self.ensure_object(&uuid, wait).await;
        match &presence {
            Presence::Here => {
                if let Some(item) = world::full_item(&self.gorc, &uuid).await {
                    info!("plugin genericprops (create_object_if_absent): {} {} exists, its state goes back to {}", item.object_type, uuid, source);
                    let mut update = serde_json::to_value(&item).unwrap_or_default();
                    update["_only_server"] = json!(source);
                    if let Err(e) = self.events.emit_plugin("gameserverplugin", "update_prop", &update).await {
                        error!("plugin genericprops (create_object_if_absent): failed to send {} back: {}", uuid, e);
                    }
                }
            }
            Presence::Nowhere => {
                if let Err(e) = self.events.emit_plugin("genericprops", "create_object_from_gameserver", &event).await {
                    error!("plugin genericprops (create_object_if_absent): failed to create {}: {}", uuid, e);
                }
                let created = Instant::now();
                while !self.props.contains_key(&uuid) && created.elapsed() < Duration::from_secs(1) {
                    tokio::time::sleep(TURN).await;
                }
            }
            Presence::OutOfReach(why) => error!("[streaming] {} of {} not created, it may exist: {}", uuid, source, why),
        }
        let answer = json!({"object_uuid": uuid, "server": source, "created": presence == Presence::Nowhere});
        if let Err(e) = self.events.emit_plugin("gameserverplugin", "created_if_absent", &answer).await {
            error!("plugin genericprops (create_object_if_absent): failed to answer {} about {}: {}", source, uuid, e);
        }
    }

    /// Before `player` is created in `parent` at `position`: the whole of what they stand in, which the
    /// Godot server is sent with them, is waited for; what surrounds them is read meanwhile.
    pub async fn prepare_player(self: &Arc<Self>, parent: Option<&str>, position: Vec3) {
        if let Some(parent) = parent.filter(|parent| !self.frames.contains_key(*parent)) {
            if let Presence::OutOfReach(why) = self.ensure_object(parent, PLAYER_WAIT).await {
                warn!("[streaming] a player joins in {}, not read: {}", parent, why);
            }
        }
        let world = world::resolve_player_world(&self.gorc, position, parent.map(str::to_string)).await;
        let point = InterestPoint {
            planet: world.planet_uuid.unwrap_or_default(),
            x: world.local_position.x,
            y: world.local_position.y,
            z: world.local_position.z,
            ..Default::default()
        };
        let around = interest::surroundings(self, &[point], &HashSet::new()).await;
        self.ensure(around.iter().flatten().flat_map(|around| &around.places), Duration::ZERO).await;
    }

    /// `player` was just created: what they carried comes back from persistence, and goes to their Godot
    /// server.
    pub async fn bring_carried(self: Arc<Self>, player: String) {
        let mut retry = RETRY_FIRST;
        while self.props.contains_key(&player) {
            match self.ask_places(&[inside(&player)]).await {
                Ok(items) => {
                    for item in items {
                        self.create_one_read(item, true).await;
                    }
                    return;
                }
                Err(why) => {
                    warn!("[streaming] what {} carries not read ({}), asked again in {:?}", player, why, retry);
                    tokio::time::sleep(retry).await;
                    retry = (retry * 2).min(RETRY_MAX);
                }
            }
        }
    }

    /// `player` left, with what they carry: nobody sees it until they come back (`bring_carried`).
    pub async fn player_left(self: &Arc<Self>, player: &str) {
        let hands = inside(player);
        for uuid in self.objects_at(&hands) {
            self.evict_whole(&uuid, &hands).await;
        }
    }

    // ------------------------------------------------------------ the world at start

    /// `genericprops:load_world`: the worlds exist, what stands on them can be read. Everything when
    /// nothing is read on demand, as before; the large places otherwise.
    pub async fn load_world(self: Arc<Self>) {
        if !self.config.on {
            if let Err(e) = self.ask("get_all_items", json!({})).await {
                error!("plugin genericprops (load_world): {}", e);
            }
            return;
        }
        if self.world_asked.swap(true, Ordering::SeqCst) {
            return; // the services tell the worlds again each time they reconnect
        }
        let mut types: Vec<String> = self.definitions.iter().filter(|d| is_read_at_start(d.value())).map(|d| d.key().clone()).collect();
        types.sort();
        let mut wait = WORLD_WAIT;
        loop {
            info!("[streaming] reading the large places: {}", types.join(", "));
            self.world_items.lock().unwrap().clear();
            if let Err(e) = self.ask("get_types", json!({ "types": types })).await {
                error!("[streaming] the large places could not be asked for: {}", e);
            }
            if self.wait_for_world(wait).await {
                return;
            }
            error!("[streaming] persistence did not send the large places within {:?}: asked again. No player can join meanwhile", wait);
            wait = (wait * 2).min(WORLD_WAIT_MAX);
        }
    }

    /// True once the large places are in memory, false when they are not within `wait`.
    pub async fn wait_for_world(&self, wait: Duration) -> bool {
        tokio::time::timeout(wait, self.world_read.subscribe().wait_for(|read| *read)).await.is_ok_and(|read| read.is_ok())
    }

    /// Some of the large places.
    pub fn world_chunk(&self, items: Vec<GenericPropsRequest>) {
        self.world_items.lock().unwrap().extend(items);
    }

    /// All of them were received (`total`): creates them. They go to the Godot servers that need them, as
    /// the rest (crate::interest). False when some are missing: they are asked for again.
    pub async fn create_world(self: &Arc<Self>, total: usize) -> bool {
        let started = Instant::now();
        let items = holders_first(std::mem::take(&mut *self.world_items.lock().unwrap()));
        if items.len() < total {
            error!("[streaming] {} large place(s) received of {}", items.len(), total);
            return false;
        }
        let received: Vec<String> = items.iter().map(|item| item.object_uuid.clone()).collect();
        for item in items {
            self.create_one_read(item, false).await;
        }
        // In something that is not large itself: comes with it.
        for uuid in received.iter().filter(|uuid| !self.props.contains_key(*uuid)) {
            if let Presence::OutOfReach(why) = self.ensure_object(uuid, PLAYER_WAIT).await {
                warn!("[streaming] large place {} not created: {}", uuid, why);
            }
        }
        info!("[streaming] {} large place(s) in memory after {:?}", self.large.len(), started.elapsed());
        // Nobody comes near the villages waiting for their habs before they have some: the servers at
        // work are told to come and get them, the next ones get them with their zones.
        for village in self.villages_awaiting_habs().await {
            let Some(item) = world::full_item(&self.gorc, &village).await else { continue };
            if let Err(e) = self.events.emit_plugin("gameserverplugin", "update_prop", &item).await {
                error!("[streaming] no server is told that {} waits for its habs: {}", village, e);
            }
        }
        true
    }

    /// The villages asked to spawn their habs (`spawn_requested`) that have not done so yet.
    async fn villages_awaiting_habs(&self) -> Vec<String> {
        let mut villages = Vec::new();
        for uuid in self.large_places() {
            let Some(id) = self.props.get(&uuid).map(|id| *id) else { continue };
            let awaiting = self.gorc.with_object_mut(id, |instance| {
                let is = |key: &str| {
                    let object = instance.get_object::<GenericProps>()?;
                    object.data.values().find_map(|properties| properties.get(key)?.as_bool())
                };
                is("spawn_requested") == Some(true) && is("is_spawned") != Some(true)
            });
            if awaiting.await == Some(true) {
                villages.push(uuid);
            }
        }
        villages
    }

    /// A Godot server is about to be sent, whole, the villages awaiting their habs: what they hold is
    /// read first. (So is what its players stand in, since they came: `prepare_player`.)
    pub async fn complete_villages(self: &Arc<Self>) {
        if self.config.on {
            let places: Vec<Place> = self.villages_awaiting_habs().await.iter().map(|village| inside(village)).collect();
            self.ensure(&places, VILLAGES_WAIT).await;
        }
    }

    /// The world can be joined.
    pub fn open_world(&self) {
        self.world_read.send_replace(true);
        new_player::world_read();
    }

    // ------------------------------------------------------------ what happens to an object meanwhile

    /// One task at a time creates `uuid` or takes it out of memory: None when another one is at it.
    /// `catch_up` after giving it back.
    pub fn claim(&self, uuid: &str) -> Option<Claim<'_>> {
        self.busy.insert(uuid.to_string()).then(|| Claim { busy: &self.busy, uuid: uuid.to_string() })
    }

    pub fn was_deleted(&self, uuid: &str) -> bool {
        self.deleted.contains_key(uuid)
    }

    /// `uuid` was deleted: a read under way must not create it again.
    pub fn note_deleted(&self, uuid: &str) {
        if self.config.on {
            self.deleted.insert(uuid.to_string(), Instant::now());
        }
    }

    /// `uuid` is created, not read: whatever was deleted under that name before.
    pub fn note_created(&self, uuid: &str) {
        self.deleted.remove(uuid);
    }

    /// Gives `update` back when it can be applied now. Otherwise keeps it: its object is not in memory,
    /// is being created, or has older changes waiting.
    pub fn admit(self: &Arc<Self>, update: GenericPropsRequest, to_godot: bool) -> Option<(GenericPropsRequest, bool)> {
        if !self.config.on {
            return Some((update, to_godot));
        }
        let uuid = &update.object_uuid;
        let here = self.props.contains_key(uuid);
        let free = here && !self.busy.contains(uuid) && !self.held_back.contains_key(uuid);
        // `broadcast_only` changes nothing: it shows what is in memory.
        if free || (here && update.broadcast_only == Some(true)) {
            return Some((update, to_godot));
        }
        self.hold_back(update, to_godot);
        None
    }

    /// Keeps a change to an object that is not in memory, for when it is: it may be on its way.
    /// Persistence has the change already, sent by the bridge. Dropped after a while.
    pub fn hold_back(self: &Arc<Self>, update: GenericPropsRequest, to_godot: bool) {
        let uuid = update.object_uuid.clone();
        // A player comes with what persistence has of them, this change included.
        let unexpected = update.object_type == "player" && !self.busy.contains(&uuid);
        if unexpected || update.broadcast_only == Some(true) || self.was_deleted(&uuid) {
            return;
        }
        let moved = ["parent_id", "position"].iter().any(|key| update.object_data.get(key).is_some());
        let follow = {
            let mut held = self.held_back.entry(uuid.clone()).or_insert_with(|| HeldBack {
                since: Instant::now(),
                update: GenericPropsRequest { object_data: json!({}), ..update.clone() },
                to_godot: false,
                moved: false,
                followed: false,
            });
            if let (Some(known), Value::Object(newer)) = (held.update.object_data.as_object_mut(), update.object_data) {
                known.extend(newer);
            }
            held.to_godot |= to_godot;
            held.moved |= moved;
            let follow = held.moved && !held.followed;
            held.followed |= follow;
            follow
        };
        // In memory after all: who was at it may have looked at what is held back before this.
        if self.props.contains_key(&uuid) && !self.busy.contains(&uuid) {
            self.tasks.spawn(Arc::clone(self).catch_up(uuid.clone()));
        }
        if follow {
            self.tasks.spawn(Arc::clone(self).follow(uuid));
        }
    }

    /// The changes held back for `uuid`, now that it is in memory: one update, and whether its Godot
    /// server must be sent it.
    fn take_held_back(&self, uuid: &str) -> Option<(GenericPropsRequest, bool)> {
        self.held_back.remove(uuid).map(|(_, held)| (held.update, held.to_godot))
    }

    /// Applies to `uuid`, if it is in memory, what was held back. The changes that come meanwhile wait
    /// for their turn: the newest is the last one applied.
    pub async fn catch_up(self: Arc<Self>, uuid: String) {
        while self.held_back.contains_key(&uuid) && self.props.contains_key(&uuid) {
            let Some(_claim) = self.claim(&uuid) else { return }; // who is at it does this next
            if let Some((changes, to_godot)) = self.take_held_back(&uuid) {
                update::apply(Arc::clone(&self), changes, to_godot).await;
            }
        }
    }

    /// A service moves `uuid`, which is not in memory: brings it if it goes where everything was read
    /// already, or in the hands of a player who is there. Nobody would read it there again.
    async fn follow(self: Arc<Self>, uuid: String) {
        loop {
            tokio::time::sleep(TURN).await; // most often it is being created
            match self.held_back.get_mut(&uuid) {
                Some(mut held) if held.moved => held.moved = false,
                Some(mut held) => {
                    held.followed = false;
                    return;
                }
                None => return,
            }
            let Ok(Some(found)) = self.look_up(&uuid).await else { continue };
            if self.place_to_read(&found).is_some_and(|place| self.is_known(&place)) {
                self.ensure_object(&uuid, PLAYER_WAIT).await;
            } else if self.is_player_here(&found.root) {
                Arc::clone(&self).bring_carried(found.root).await;
            }
        }
    }

    /// Takes `uuid` out of memory with what it holds, unless it is no longer at `place`, something is
    /// happening to it or a player is in it. Returns what left.
    async fn evict_whole(self: &Arc<Self>, uuid: &str, place: &str) -> Vec<GorcObjectId> {
        let inside_it = children::descendants_of(uuid, MAX_CHAIN_DEPTH);
        if inside_it.iter().any(|(_, held)| self.is_player_here(held)) {
            return Vec::new();
        }
        let mut gone = Vec::new();
        for (_, held) in inside_it.iter().rev() {
            if let Some(holder) = children::parent(held) {
                gone.extend(self.evict(held, &inside(&holder)).await);
            }
        }
        gone.extend(self.evict(uuid, place).await);
        gone
    }

    async fn evict(self: &Arc<Self>, uuid: &str, place: &str) -> Option<GorcObjectId> {
        let claim = self.claim(uuid)?;
        // From here on `refile` tells whoever moves it that it is not there any more.
        let leaves = self.filed.remove_if(uuid, |_, filed| filed.place == place).is_some();
        let mut gone = None;
        if leaves {
            self.take_out(place, uuid);
            gone = self.props.remove(uuid).map(|(_, gorc_id)| gorc_id);
            children::leave(uuid);
            if let Some(gorc_id) = gone {
                self.unregister(uuid, gorc_id).await;
            }
        }
        drop(claim);
        if !leaves {
            Arc::clone(self).catch_up(uuid.to_string()).await;
        }
        gone
    }

    /// `uuid` was deleted, takes it out of memory. False when it was not there.
    pub async fn remove(&self, uuid: &str) -> bool {
        let known = self.props.remove(uuid).map(|(_, gorc_id)| gorc_id);
        children::forget(uuid);
        self.unfile(uuid);
        let gorc_id = match known {
            Some(gorc_id) => gorc_id,
            // Registered by another plugin.
            None => match GorcObjectId::from_str(uuid) {
                Ok(gorc_id) if self.gorc.get_object_type(gorc_id).await.is_some() => gorc_id,
                _ => return false,
            },
        };
        self.unregister(uuid, gorc_id).await
    }

    /// Tells every client `uuid` is shown to that it is gone, then nobody knows it.
    async fn unregister(&self, uuid: &str, gorc_id: GorcObjectId) -> bool {
        if self.gorc.get_subscriber_count(gorc_id, 6).await > 0 {
            if let Err(e) = self.events.emit_gorc_instance_packed(
                gorc_id,
                6,
                "gorc_zone_exit",
                // DynValue: the JSON object for JSON clients, carried as is by bitcode.
                &ds_protocol::DynValue::from(&json!({})),
                horizon_event_system::Dest::Client,
                None,
            ).await {
                error!("🎮 GORC: ❌ Failed to tell the clients that {} is gone: {}", uuid, e);
            }
        }
        self.gorc.unregister_object(gorc_id).await
    }

    /// The last points of `server`.
    pub fn note_points(&self, server: &str, points: &[InterestPoint]) {
        self.points.insert(server.to_string(), points.to_vec());
    }

    pub fn note_late(&self, objects: u64) {
        self.stats.late.fetch_add(objects, Ordering::Relaxed);
    }

    /// The `[streaming] state` line: what is in memory, and what happened since the last one.
    fn log_state(&self) {
        let count = |state: State| self.areas.iter().filter(|area| area.state == state).count();
        let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
        let (reads, read_ms) = (take(&self.stats.reads), take(&self.stats.read_ms));
        info!("[streaming] state {}", json!({
            "places": self.areas.len(),
            "read": count(State::Read),
            "reading": count(State::Reading),
            "leaving": count(State::Leaving),
            "objects": self.filed.len(),
            "large": self.large.len(),
            "reads": reads,
            "objects_read": take(&self.stats.objects_read),
            "read_ms_avg": read_ms.checked_div(reads).unwrap_or(0),
            "read_ms_max": take(&self.stats.read_ms_max),
            "retries": take(&self.stats.retries),
            "unloaded": take(&self.stats.unloaded),
            "unload_ms": take(&self.stats.unload_ms),
            "held_back": self.held_back.len(),
            "late": take(&self.stats.late),
        }));
    }
}

/// See `Objects::claim`.
pub struct Claim<'a> {
    busy: &'a DashSet<String>,
    uuid: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.busy.remove(&self.uuid);
    }
}

/// Large, and kept by persistence: the worlds and the weather come from their own services.
fn is_read_at_start(definition: &ObjectDefinition) -> bool {
    is_large(definition) && !is_world_object(&definition.name) && !matches!(definition.name.as_str(), "player" | "weather_system")
}

/// `items`, what holds something before what it holds.
fn holders_first(items: Vec<GenericPropsRequest>) -> Vec<GenericPropsRequest> {
    let parents: HashMap<String, String> = items
        .iter()
        .filter_map(|item| Some((item.object_uuid.clone(), item.object_data["parent_id"].as_str()?.to_string())))
        .collect();
    let depth = |uuid: &str| {
        let above = std::iter::successors(parents.get(uuid), |parent| parents.get(*parent));
        above.take(MAX_CHAIN_DEPTH).count()
    };
    let mut items: Vec<(usize, GenericPropsRequest)> = items.into_iter().map(|item| (depth(&item.object_uuid), item)).collect();
    items.sort_by_key(|(depth, _)| *depth);
    items.into_iter().map(|(_, item)| item).collect()
}
