//! What one Godot server needs: the objects near what it simulates, not every object of
//! its zones (see `ds_common::events::InterestQuery`).
//!
//! A server used to be sent its whole zones at start and kept every object as data for
//! its lifetime: on a mining planet that grew by ~3 300 rocks per wave of players and was
//! never given back (DyingStar test/perf/server_memory_soak, 2026-12-02). Now it publishes
//! the points it needs the surroundings of; each object counts within its type's
//! existence distance (zone 6) × `LOAD_FACTOR` of one, the radius Godot itself loads it at
//! (ItemDefs.load_radius), and goes with its whole subtree. The server lets go of what it
//! no longer needs itself (`props/released`).
//!
//! With `load_on_demand` (crate::streaming) what surrounds the points is read from persistence
//! first, and what surrounds their way for the next seconds with it: an object is sent a little
//! before it is needed. A point nothing could be read for is answered `skipped`.

use crate::children;
use crate::handlers::world::{self, SnapshotScope, MAX_CHAIN_DEPTH};
use crate::objectdefinition::ObjectDefinition;
use crate::streaming::{self, Objects, Place, Presence};
use ds_common::events::{InterestItems, InterestPoint, InterestQuery, LocateQuery, SnapshotItem};
use ds_common::zone::is_world_object;
use futures::future::join_all;
use horizon_event_system::{GorcObjectId, Vec3};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

/// Godot's `[streaming] load_factor`: an object is wanted within this × its zone-6 distance.
pub const LOAD_FACTOR: f64 = 1.2;

/// How long a server waits for what surrounds its points: it publishes them again at once for the
/// ones skipped, and meanwhile keeps asleep what it has there.
const NEAR_WAIT: Duration = Duration::from_secs(2);
/// For given objects: a player waits for them. Below ds_game_server's ANSWER_TIMEOUT.
const FETCH_WAIT: Duration = Duration::from_secs(8);
/// From this speed (m/s) a point is moving: an object read while it was in range already came late.
const MOVING: f64 = 1.0;

/// Within how far (m) of a point a Godot server needs an object of `definition`. None for a
/// type without an existence channel (players: they come with the server simulating them).
pub fn load_radius(definition: &ObjectDefinition) -> Option<f64> {
    definition.channels.iter().find(|c| c.zone == 6).map(|c| c.distance * LOAD_FACTOR)
}

/// A point of a server and what has to be in memory to answer it.
#[derive(Debug)]
pub struct Surroundings {
    /// The cells around its way, and the inside of the large places near it.
    pub places: Vec<Place>,
    /// Its way, in universe coordinates: from where it is to where it will be `look_ahead` s later.
    from: Vec3,
    to: Vec3,
    moving: bool,
}

impl Surroundings {
    /// Does an object at `position`, needed within `radius`, count for this point?
    fn needs(&self, position: Vec3, radius: f64) -> bool {
        distance_squared_to_way(position, self.from, self.to) <= radius * radius
    }

    /// Was an object that had to be read needed already?
    fn is_late(&self, position: Vec3, radius: f64) -> bool {
        self.moving && position.distance_squared(self.from) <= radius * radius
    }
}

/// Between `position` and the nearest point of the way `from` → `to`.
fn distance_squared_to_way(position: Vec3, from: Vec3, to: Vec3) -> f64 {
    let (way, offset) = (minus(to, from), minus(position, from));
    let length_squared = dot(way, way);
    let along = if length_squared > 0.0 { (dot(offset, way) / length_squared).clamp(0.0, 1.0) } else { 0.0 };
    position.distance_squared(plus(from, times(way, along)))
}

fn minus(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x - b.x, a.y - b.y, a.z - b.z)
}

fn plus(a: Vec3, b: Vec3) -> Vec3 {
    Vec3::new(a.x + b.x, a.y + b.y, a.z + b.z)
}

fn times(a: Vec3, factor: f64) -> Vec3 {
    Vec3::new(a.x * factor, a.y * factor, a.z * factor)
}

fn dot(a: Vec3, b: Vec3) -> f64 {
    a.x * b.x + a.y * b.y + a.z * b.z
}

/// `point` in universe coordinates, where GORC keeps every object: its planet's position
/// (a planet ends a parent chain unrotated, crate::frame) plus the planet-local offset. None
/// for a planet Horizon does not hold.
async fn universe(point: &InterestPoint, objects: &Objects) -> Option<Vec3> {
    let local = Vec3::new(point.x, point.y, point.z);
    if point.planet.is_empty() {
        return Some(local);
    }
    let id = objects.props.get(&point.planet).map(|id| *id)?;
    Some(plus(objects.gorc.get_object_position(id).await?, local))
}

/// What has to be in memory around each of `points`, but the inside of the large places of `held`
/// (the server has it). None for a point nothing is read for: going faster than `max_speed`, or on
/// a planet Horizon does not hold.
pub async fn surroundings(objects: &Objects, points: &[InterestPoint], held: &HashSet<&str>) -> Vec<Option<Surroundings>> {
    let config = &objects.config;
    let mut radii = HashMap::new();
    let mut large: Vec<(Place, Vec3, f64)> = Vec::new();
    for uuid in objects.large_places() {
        let Some((root, place)) = objects.unit_of(&uuid) else { continue };
        let Some(id) = objects.props.get(&uuid).map(|id| *id).filter(|_| !held.contains(root.as_str())) else { continue };
        if let Some((position, radius)) = reach_of(objects, id, &mut radii).await {
            large.push((place, position, radius));
        }
    }
    let mut out = Vec::with_capacity(points.len());
    for point in points {
        let velocity = Vec3::new(point.vx, point.vy, point.vz);
        let speed = dot(velocity, velocity).sqrt();
        let from = universe(point, objects).await.filter(|_| !config.on || speed <= config.max_speed);
        out.push(from.map(|from| {
            let way = if config.on { times(velocity, config.look_ahead) } else { Vec3::zero() };
            let mut around = Surroundings { places: Vec::new(), from, to: plus(from, way), moving: speed >= MOVING };
            if config.on {
                let local = Vec3::new(point.x, point.y, point.z);
                let near = large.iter().filter(|(_, position, radius)| around.needs(*position, *radius));
                let mut places: HashSet<Place> = near.map(|(place, _, _)| place.clone()).collect();
                places.extend(streaming::cells_along(&point.planet, local, plus(local, way)));
                around.places = places.into_iter().collect();
            }
            around
        }));
    }
    out
}

/// The position of an object and its load radius; None for what a server is not sent for being
/// near (a player, a world). `radii`: those of the types met already.
async fn reach_of(objects: &Objects, id: GorcObjectId, radii: &mut HashMap<String, Option<f64>>) -> Option<(Vec3, f64)> {
    let object_type = objects.gorc.get_object_type(id).await?;
    let radius = match radii.get(&object_type) {
        Some(known) => *known,
        None => {
            let wanted = object_type != "player" && !is_world_object(&object_type);
            let radius = wanted.then(|| objects.definitions.get(&object_type).and_then(|d| load_radius(&d))).flatten();
            radii.insert(object_type, radius);
            radius
        }
    }?;
    Some((objects.gorc.get_object_position(id).await?, radius))
}

/// The top of `uuid`'s parent chain below its world (the planet or star it stands on): the
/// object a server is sent with everything under it. None when the chain goes through a
/// player: what a player carries or rides with comes with them.
async fn root_of(uuid: &str, objects: &Objects, types: &mut HashMap<String, Option<String>>) -> Option<String> {
    let mut current = uuid.to_string();
    for _ in 0..MAX_CHAIN_DEPTH {
        let Some(parent) = children::parent(&current) else { return Some(current) };
        let parent_type = match types.get(&parent) {
            Some(known) => known.clone(),
            None => {
                let id = objects.props.get(&parent).map(|id| *id);
                let found = match id {
                    Some(id) => objects.gorc.get_object_type(id).await,
                    None => None,
                };
                types.insert(parent.clone(), found.clone());
                found
            }
        };
        match parent_type.as_deref() {
            None => return Some(current), // a parent Horizon does not hold: as good as a root
            Some(t) if is_world_object(t) => return Some(current),
            Some("player") => return None,
            Some(_) => current = parent,
        }
    }
    Some(current)
}

/// The roots asked for: holding one of `uuids`, or near one of `points`. In the order found, each
/// once. `held`: what the server has, its points do not ask for it. Counts on the way the objects
/// of the places `read` for this answer that came late.
async fn roots(objects: &Objects, uuids: &[String], points: &[&Surroundings], held: &HashSet<&str>, read: &HashSet<Place>) -> Vec<String> {
    let mut types: HashMap<String, Option<String>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for uuid in uuids {
        if let Some(root) = root_of(uuid, objects, &mut types).await {
            if seen.insert(root.clone()) {
                out.push(root);
            }
        }
    }
    if points.is_empty() {
        return out;
    }
    // Ids first: iterating the DashMap holds a shard lock, and the loop awaits on GORC. Ids,
    // not uuids: 50k String copies were a third of the scan.
    let candidates: Vec<GorcObjectId> = if objects.on_demand() {
        let places: HashSet<&Place> = points.iter().flat_map(|point| &point.places).collect();
        let near = objects.objects_near(places.into_iter(), held);
        near.iter().filter_map(|uuid| objects.props.get(uuid).map(|id| *id)).collect()
    } else {
        objects.props.iter().filter(|entry| !held.contains(entry.key().as_str())).map(|entry| *entry.value()).collect()
    };
    let mut radii: HashMap<String, Option<f64>> = HashMap::new();
    let mut late = 0;
    for id in candidates {
        let Some((position, radius)) = reach_of(objects, id, &mut radii).await else { continue };
        if !points.iter().any(|point| point.needs(position, radius)) {
            continue;
        }
        let uuid = id.to_string();
        if !read.is_empty() && objects.is_filed_in(&uuid, read) && points.iter().any(|point| point.is_late(position, radius)) {
            late += 1;
        }
        if let Some(root) = root_of(&uuid, objects, &mut types).await {
            if seen.insert(root.clone()) {
                out.push(root);
            }
        }
    }
    objects.note_late(late);
    out
}

/// What `query` asks for and the server does not hold, inside its zones: each root then its
/// descendants, parents first. Read from persistence first when it is not in memory.
pub async fn answer(query: &InterestQuery, objects: &Arc<Objects>) -> InterestItems {
    let held: HashSet<&str> = query.exclude.iter().map(String::as_str).collect();
    let mut answered = InterestItems { request_id: query.request_id.clone(), items: Vec::new(), skipped: Vec::new() };
    let mut read = HashSet::new();
    let mut missing = HashSet::new();
    if objects.on_demand() {
        let wait = if query.uuids.is_empty() { NEAR_WAIT } else { FETCH_WAIT };
        if !objects.wait_for_world(wait).await {
            info!("[streaming] {} has to wait: the large places are not read yet", query.server);
            answered.skipped = (0..query.points.len()).collect();
            return answered;
        }
        // None at all: the last one it simulated left. Given objects say nothing of its points.
        if query.uuids.is_empty() {
            objects.note_points(&query.server, &query.points);
        }
        for (uuid, presence) in join_all(query.uuids.iter().map(|uuid| async move { (uuid, objects.ensure_object(uuid, FETCH_WAIT).await) })).await {
            if presence != Presence::Here {
                warn!("[streaming] {} asks for {}: {:?}", query.server, uuid, presence);
            }
        }
    }
    let around = surroundings(objects, &query.points, &held).await;
    if objects.on_demand() {
        let places: HashSet<&Place> = around.iter().flatten().flat_map(|point| &point.places).collect();
        let ensured = objects.ensure(places, NEAR_WAIT).await;
        (read, missing) = (ensured.read, ensured.missing);
    }
    let mut points = Vec::new();
    for (index, point) in around.iter().enumerate() {
        match point {
            Some(point) if point.places.iter().all(|place| !missing.contains(place)) => points.push(point),
            _ if objects.on_demand() => answered.skipped.push(index),
            _ => {}
        }
    }

    let mut roots = roots(objects, &query.uuids, &points, &held, &read).await;
    roots.retain(|root| !held.contains(root.as_str())); // held already, with what hangs from it
    // A server is sent a root once, whole. Read already, but for something large asked for by what it
    // holds: a given object, or one standing far from it.
    let partial: Vec<Place> = roots.iter().filter(|root| !objects.is_complete(root)).map(|root| streaming::inside(root)).collect();
    if !partial.is_empty() && !objects.ensure(&partial, NEAR_WAIT).await.missing.is_empty() {
        warn!("[streaming] {} waits for what some of {} object(s) hold", query.server, roots.len());
        roots.retain(|root| objects.is_complete(root));
        answered.skipped = (0..query.points.len()).collect();
    }
    let mut uuids: Vec<String> = Vec::new();
    for root in roots {
        let inside = children::descendants_of(&root, MAX_CHAIN_DEPTH).into_iter().map(|(_, child)| child);
        uuids.push(root);
        uuids.extend(inside.filter(|child| !held.contains(child.as_str())));
    }
    let scope = SnapshotScope { zones: query.zones.clone(), also: HashSet::new() };
    answered.items = world::snapshot_ordered(&objects.gorc, uuids, Some(&scope)).await;
    answered
}

/// The object `query` asks for: the one it names, or the nearest of its type to the vertical of its
/// point, standing on that planet itself. Whatever the zones. None when there is none.
pub async fn locate(query: &LocateQuery, objects: &Arc<Objects>) -> Option<SnapshotItem> {
    let gorc = &objects.gorc;
    if let Some(uuid) = &query.object_uuid {
        if let Presence::OutOfReach(why) = objects.ensure_object(uuid, FETCH_WAIT).await {
            warn!("[streaming] {} is looked for: {}", uuid, why);
        }
        return world::snapshot_ordered(gorc, vec![uuid.clone()], None).await.pop();
    }
    if objects.on_demand() {
        objects.wait_for_world(FETCH_WAIT).await;
        if !objects.definitions.get(&query.object_type).is_some_and(|d| streaming::is_large(&d)) {
            warn!("[streaming] a {} is looked for at a point of {}: only those in memory can be found", query.object_type, query.point.planet);
        }
    }
    let origin = gorc.get_object_position(objects.props.get(&query.point.planet).map(|id| *id)?).await?;
    let (x, y, z) = (query.point.x, query.point.y, query.point.z);
    let length = (x * x + y * y + z * z).sqrt();
    if !(length > 0.0) {
        return None;
    }
    let up = Vec3::new(x / length, y / length, z / length);
    let mut best: Option<(f64, String)> = None;
    for id in gorc.get_objects_by_type(&query.object_type).await {
        let uuid = id.to_string();
        if children::parent(&uuid).as_deref() != Some(query.point.planet.as_str()) {
            continue;
        }
        let Some(position) = gorc.get_object_position(id).await else { continue };
        let at = Vec3::new(position.x - origin.x, position.y - origin.y, position.z - origin.z);
        let height = at.x * up.x + at.y * up.y + at.z * up.z;
        if height <= 0.0 {
            continue; // the other side of the planet
        }
        let away = at.distance_squared(Vec3::new(up.x * height, up.y * height, up.z * height)).sqrt();
        if away <= query.within && best.as_ref().map_or(true, |(nearest, _)| away < *nearest) {
            best = Some((away, uuid));
        }
    }
    world::snapshot_ordered(gorc, vec![best?.1], None).await.pop()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::genericprops::GenericProps;
    use dashmap::{DashMap, DashSet};
    use ds_common::zone::Zone;
    use horizon_event_system::{EventSystem, GorcInstanceManager};
    use serde_json::{json, Value};

    fn definition(name: &str, existence: f64) -> ObjectDefinition {
        ObjectDefinition::new(name.to_string(), json!({"channels": [
            {"zone": 0, "distance": 100.0, "frequency": 10.0, "properties": ["position", "parent_id"]},
            {"zone": 6, "distance": existence, "frequency": 1.0, "properties": ["scenename", "name", "positions"]},
        ]}))
    }

    /// Everything in memory, as without `load_on_demand` (with it: streaming/tests.rs).
    struct World {
        objects: Arc<Objects>,
    }

    impl World {
        fn new() -> Self {
            let definitions = Arc::new(DashMap::new());
            for (name, existence) in [("planet", 2e9), ("rock", 200.0), ("depot", 400.0), ("crate", 150.0), ("player", 0.0)] {
                let mut d = definition(name, existence);
                if name == "player" {
                    d.channels.retain(|c| c.zone != 6);
                }
                definitions.insert(name.to_string(), d);
            }
            let gorc = Arc::new(GorcInstanceManager::new());
            let events = Arc::new(EventSystem::with_gorc(Arc::clone(&gorc)));
            let config = streaming::Config { on: false, look_ahead: 10.0, max_speed: 600.0, unload_after: Duration::from_secs(180) };
            let (props, players) = (Arc::new(DashMap::new()), Arc::new(DashSet::new()));
            World { objects: Objects::new(definitions, props, gorc, events, tokio::runtime::Handle::current(), players, config) }
        }

        /// Registers an object at universe `at`, parented to `parent` (recorded in the children index).
        async fn add(&self, object_type: &str, at: Vec3, parent: Option<&str>) -> String {
            let id = GorcObjectId::new();
            let mut data: Value = json!({"position": {"x": at.x, "y": at.y, "z": at.z}, "scenename": object_type});
            if let Some(parent) = parent {
                data["parent_id"] = json!(parent);
            }
            let object = GenericProps::new(self.objects.definitions.get(object_type).unwrap().clone(), data, id.to_string());
            self.objects.gorc.register_object_with_uuid(object, at, Some(id)).await;
            self.objects.props.insert(id.to_string(), id);
            children::set_parent(&id.to_string(), parent);
            id.to_string()
        }

        async fn ask(&self, query: InterestQuery) -> Vec<String> {
            let answered = answer(&query, &self.objects).await;
            assert!(answered.skipped.is_empty(), "nothing to read");
            answered.items.into_iter().map(|i| i.object_uuid).collect()
        }
    }

    fn at(x: f64) -> Vec3 {
        Vec3::new(1e9 + x, 0.0, 0.0)
    }

    /// A point `x` m from the planet registered at `at(0.0)`, on that planet.
    fn near_on(planet: &str, x: f64, zones: Vec<Zone>, exclude: Vec<String>) -> InterestQuery {
        let point = InterestPoint { planet: planet.to_string(), x, ..Default::default() };
        InterestQuery { request_id: "q".into(), points: vec![point], zones, exclude, ..Default::default() }
    }

    #[tokio::test]
    async fn an_object_comes_within_its_existence_distance_with_its_subtree() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let zones = vec![Zone::planet(&planet, "P")];
        let rock_near = w.add("rock", at(200.0), Some(&planet)).await; // 200 m <= 240
        let rock_far = w.add("rock", at(300.0), Some(&planet)).await; // 300 m > 240
        let depot = w.add("depot", at(450.0), Some(&planet)).await; // 450 m <= 480
        let crate_in_depot = w.add("crate", at(450.0), Some(&depot)).await; // 450 m > 180, comes with the depot

        let got = w.ask(near_on(&planet, 0.0, zones.clone(), vec![])).await;
        assert!(got.contains(&rock_near), "{:?}", got);
        assert!(!got.contains(&rock_far), "beyond 1.2 × its 200 m");
        assert!(!got.contains(&planet), "worlds are not interest content");
        let d = got.iter().position(|u| *u == depot).expect("the depot");
        let c = got.iter().position(|u| *u == crate_in_depot).expect("its crate, with it");
        assert!(d < c, "parents first");

        // A crate found near the point brings its depot (the root) and the whole subtree.
        let got = w.ask(near_on(&planet, 450.0, zones.clone(), vec![])).await;
        assert!(got.contains(&depot) && got.contains(&crate_in_depot));
    }

    #[tokio::test]
    async fn what_the_server_holds_is_not_sent_again() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let zones = vec![Zone::planet(&planet, "P")];
        let depot = w.add("depot", at(10.0), Some(&planet)).await;
        let crate_in_depot = w.add("crate", at(10.0), Some(&depot)).await;
        let rock = w.add("rock", at(20.0), Some(&planet)).await;

        let got = w.ask(near_on(&planet, 0.0, zones.clone(), vec![depot.clone(), crate_in_depot.clone()])).await;
        assert_eq!(got, vec![rock.clone()]);
        let got = w.ask(near_on(&planet, 0.0, zones.clone(), vec![depot.clone(), crate_in_depot.clone(), rock.clone()])).await;
        assert!(got.is_empty(), "{:?}", got);
    }

    #[tokio::test]
    async fn nothing_outside_the_zones_nor_under_a_player() {
        let w = World::new();
        let mine = w.add("planet", at(0.0), None).await;
        let other = w.add("planet", at(50.0), None).await;
        let theirs = w.add("rock", at(10.0), Some(&other)).await;
        let player = w.add("player", at(5.0), Some(&mine)).await;
        let carried = w.add("crate", at(5.0), Some(&player)).await;
        let ours = w.add("rock", at(10.0), Some(&mine)).await;

        let got = w.ask(near_on(&mine, 0.0, vec![Zone::planet(&mine, "M")], vec![])).await;
        assert_eq!(got, vec![ours.clone()], "not {} (other planet), {} (player), {} (carried)", theirs, player, carried);
    }

    /// A village is asked for by its longitude and latitude, the height of its ground unknown,
    /// by a server that does not simulate it.
    #[tokio::test]
    async fn a_village_is_located_wherever_it_is_and_whatever_its_height() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let other = w.add("planet", at(5e7), None).await;
        let on = |x: f64, y: f64| Vec3::new(1e9 + x, y, 0.0);
        let village = w.add("depot", on(6_002_000.0, 4.0), Some(&planet)).await;
        w.add("depot", on(6_002_000.0, 20.0), Some(&planet)).await; // further from the vertical
        w.add("depot", on(-6_002_000.0, 0.0), Some(&planet)).await; // the antipodes
        w.add("rock", on(6_002_000.0, 0.0), Some(&planet)).await; // not what is asked for
        w.add("depot", on(6_002_000.0, 0.0), Some(&other)).await; // another planet's
        let house = w.add("rock", on(6_002_000.0, 1.0), Some(&planet)).await;
        w.add("depot", on(6_002_000.0, 1.0), Some(&house)).await; // inside something, not on the ground

        let ask = |planet: &str, y: f64, within: f64| LocateQuery {
            request_id: "q".into(),
            object_uuid: None,
            object_type: "depot".into(),
            point: InterestPoint { planet: planet.to_string(), x: 6e6, y, ..Default::default() },
            within,
        };
        let found = locate(&ask(&planet, 0.0, 30.0), &w.objects).await.expect("the village");
        assert_eq!(found.object_uuid, village);
        assert!(found.object_data.get().contains("scenename"), "with its properties");
        assert!(locate(&ask(&planet, 200.0, 30.0), &w.objects).await.is_none(), "200 m beside it");
        assert!(locate(&ask("no-such-planet", 0.0, 30.0), &w.objects).await.is_none());
        let mut centre = ask(&planet, 0.0, 30.0);
        centre.point.x = 0.0;
        assert!(locate(&centre, &w.objects).await.is_none(), "no direction");
    }

    /// The level designers' sandbox stands in open space, a building on its planet: each told with
    /// the world it is in. One that is gone is not found.
    #[tokio::test]
    async fn a_given_object_is_located_with_its_world() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let depot = w.add("depot", at(10.0), Some(&planet)).await;
        let sandbox = w.add("depot", Vec3::new(0.0, -1.5e11, 0.0), None).await;
        let ask = |uuid: &str| LocateQuery { object_uuid: Some(uuid.to_string()), ..Default::default() };
        let found = locate(&ask(&sandbox), &w.objects).await.expect("the sandbox");
        assert_eq!((found.object_uuid, found.world.planet_uuid), (sandbox, None));
        assert_eq!(found.world.local_position.y, -1.5e11);
        let found = locate(&ask(&depot), &w.objects).await.expect("the depot");
        assert_eq!(found.world.planet_uuid, Some(planet));
        assert!(locate(&ask(&GorcObjectId::new().to_string()), &w.objects).await.is_none(), "gone");
        assert!(locate(&ask("not a uuid"), &w.objects).await.is_none());
    }

    /// Timing only: `cargo test -p dyingstar_generic_props interest_cost -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore]
    async fn interest_cost() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let zones = vec![Zone::planet(&planet, "P")];
        // 50 000 rocks over a 100 km strip, 24 players walking in its first 10 km.
        for i in 0..50_000 {
            w.add("rock", Vec3::new(1e9 + (i as f64) * 2.0, (i % 7) as f64, 0.0), Some(&planet)).await;
        }
        let points: Vec<InterestPoint> = (0..24).map(|i| InterestPoint { planet: planet.clone(), x: 400.0 * i as f64, ..Default::default() }).collect();
        let query = InterestQuery { request_id: "cost".into(), points, zones, ..Default::default() };
        let mut held = Vec::new();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let items = answer(&query, &w.objects).await.items;
            println!("interest_cost: {} items of 50 000 in {:?}", items.len(), started.elapsed());
            held = items.into_iter().map(|i| i.object_uuid).collect();
        }
        // The steady state: the players moved a little, everything around them is held already.
        let query = InterestQuery { exclude: held, ..query };
        let started = std::time::Instant::now();
        let items = answer(&query, &w.objects).await.items;
        println!("interest_cost: nothing new ({} items) in {:?}", items.len(), started.elapsed());
    }

    #[tokio::test]
    async fn asked_by_uuid_wherever_it_is_in_the_zones() {
        let w = World::new();
        let planet = w.add("planet", at(0.0), None).await;
        let depot = w.add("depot", at(90_000.0), Some(&planet)).await;
        let crate_in_depot = w.add("crate", at(90_000.0), Some(&depot)).await;
        let query = InterestQuery {
            request_id: "fetch".into(),
            uuids: vec![crate_in_depot.clone()],
            zones: vec![Zone::planet(&planet, "P")],
            ..Default::default()
        };
        assert_eq!(w.ask(query).await, vec![depot, crate_in_depot], "the crate's root, then the crate");
    }
}
