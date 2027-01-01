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

use crate::children;
use crate::handlers::world::{self, SnapshotScope, MAX_CHAIN_DEPTH};
use crate::objectdefinition::ObjectDefinition;
use dashmap::DashMap;
use ds_common::events::{InterestPoint, InterestQuery, LocateQuery, SnapshotItem};
use ds_common::zone::is_world_object;
use horizon_event_system::{GorcInstanceManager, GorcObjectId, Vec3};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Godot's `[streaming] load_factor`: an object is wanted within this × its zone-6 distance.
pub const LOAD_FACTOR: f64 = 1.2;

/// Within how far (m) of a point a Godot server needs an object of `definition`. None for a
/// type without an existence channel (players: they come with the server simulating them).
pub fn load_radius(definition: &ObjectDefinition) -> Option<f64> {
    definition.channels.iter().find(|c| c.zone == 6).map(|c| c.distance * LOAD_FACTOR)
}

/// `point` in universe coordinates, where GORC keeps every object: its planet's position
/// (a planet ends a parent chain unrotated, crate::frame) plus the planet-local offset. None
/// for a planet Horizon does not hold.
async fn universe(point: &InterestPoint, props: &DashMap<String, GorcObjectId>, gorc: &GorcInstanceManager) -> Option<Vec3> {
    let local = Vec3::new(point.x, point.y, point.z);
    if point.planet.is_empty() {
        return Some(local);
    }
    let id = props.get(&point.planet).map(|id| *id)?;
    let origin = gorc.get_object_position(id).await?;
    Some(Vec3::new(origin.x + local.x, origin.y + local.y, origin.z + local.z))
}

/// The top of `uuid`'s parent chain below its world (the planet or star it stands on): the
/// object a server is sent with everything under it. None when the chain goes through a
/// player: what a player carries or rides with comes with them.
async fn root_of(
    uuid: &str,
    props: &DashMap<String, GorcObjectId>,
    gorc: &GorcInstanceManager,
    types: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let mut current = uuid.to_string();
    for _ in 0..MAX_CHAIN_DEPTH {
        let Some(parent) = children::parent(&current) else { return Some(current) };
        let parent_type = match types.get(&parent) {
            Some(known) => known.clone(),
            None => {
                let id = props.get(&parent).map(|id| *id);
                let found = match id {
                    Some(id) => gorc.get_object_type(id).await,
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

/// The roots `query` asks for: near its points, or holding its uuids. In the order found.
async fn roots(
    query: &InterestQuery,
    props: &DashMap<String, GorcObjectId>,
    gorc: &GorcInstanceManager,
    definitions: &DashMap<String, ObjectDefinition>,
    exclude: &HashSet<&str>,
) -> Vec<String> {
    let mut types: HashMap<String, Option<String>> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for uuid in &query.uuids {
        if let Some(root) = root_of(uuid, props, gorc, &mut types).await {
            if seen.insert(root.clone()) {
                out.push(root);
            }
        }
    }
    if query.points.is_empty() {
        return out;
    }
    let mut points: Vec<Vec3> = Vec::with_capacity(query.points.len());
    for point in &query.points {
        if let Some(at) = universe(point, props, gorc).await {
            points.push(at);
        }
    }
    let mut radius_of: HashMap<String, Option<f64>> = HashMap::new();
    // Ids first: iterating the DashMap holds a shard lock, and the loop awaits on GORC. Ids,
    // not uuids: 50k String copies were a third of the scan.
    let candidates: Vec<GorcObjectId> = props
        .iter()
        .filter(|entry| !exclude.contains(entry.key().as_str()))
        .map(|entry| *entry.value())
        .collect();
    for id in candidates {
        let Some(object_type) = gorc.get_object_type(id).await else { continue };
        if object_type == "player" || is_world_object(&object_type) {
            continue;
        }
        let radius = match radius_of.get(&object_type) {
            Some(r) => *r,
            None => {
                let r = definitions.get(&object_type).and_then(|d| load_radius(&d));
                radius_of.insert(object_type.clone(), r);
                r
            }
        };
        let Some(radius) = radius else { continue };
        let Some(position) = gorc.get_object_position(id).await else { continue };
        let r2 = radius * radius;
        if !points.iter().any(|p| position.distance_squared(*p) <= r2) {
            continue;
        }
        if let Some(root) = root_of(&id.to_string(), props, gorc, &mut types).await {
            if seen.insert(root.clone()) {
                out.push(root);
            }
        }
    }
    out
}

/// What `query` asks for and the server does not hold, inside its zones: each root then its
/// descendants, parents first.
pub async fn answer(
    query: &InterestQuery,
    props: &DashMap<String, GorcObjectId>,
    gorc: &Arc<GorcInstanceManager>,
    definitions: &DashMap<String, ObjectDefinition>,
) -> Vec<SnapshotItem> {
    let exclude: HashSet<&str> = query.exclude.iter().map(String::as_str).collect();
    let mut uuids: Vec<String> = Vec::new();
    for root in roots(query, props, gorc, definitions, &exclude).await {
        if exclude.contains(root.as_str()) {
            continue; // held already, with what hangs from it
        }
        uuids.push(root.clone());
        for (_, child) in children::descendants_of(&root, MAX_CHAIN_DEPTH) {
            if !exclude.contains(child.as_str()) {
                uuids.push(child);
            }
        }
    }
    let scope = SnapshotScope { zones: query.zones.clone(), also: HashSet::new() };
    world::snapshot_ordered(gorc, uuids, Some(&scope)).await
}

/// The object `query` asks for: the one it names, or the nearest of its type to the vertical of its
/// point, standing on that planet itself. Whatever the zones. None when there is none.
pub async fn locate(
    query: &LocateQuery,
    props: &DashMap<String, GorcObjectId>,
    gorc: &Arc<GorcInstanceManager>,
) -> Option<SnapshotItem> {
    if let Some(uuid) = &query.object_uuid {
        return world::snapshot_ordered(gorc, vec![uuid.clone()], None).await.pop();
    }
    let origin = gorc.get_object_position(props.get(&query.point.planet).map(|id| *id)?).await?;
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
    use ds_common::zone::Zone;
    use serde_json::{json, Value};

    fn definition(name: &str, existence: f64) -> ObjectDefinition {
        ObjectDefinition::new(name.to_string(), json!({"channels": [
            {"zone": 0, "distance": 100.0, "frequency": 10.0, "properties": ["position", "parent_id"]},
            {"zone": 6, "distance": existence, "frequency": 1.0, "properties": ["scenename", "name", "positions"]},
        ]}))
    }

    struct World {
        gorc: Arc<GorcInstanceManager>,
        props: DashMap<String, GorcObjectId>,
        definitions: DashMap<String, ObjectDefinition>,
    }

    impl World {
        fn new() -> Self {
            let definitions = DashMap::new();
            for (name, existence) in [("planet", 2e9), ("rock", 200.0), ("depot", 400.0), ("crate", 150.0), ("player", 0.0)] {
                let mut d = definition(name, existence);
                if name == "player" {
                    d.channels.retain(|c| c.zone != 6);
                }
                definitions.insert(name.to_string(), d);
            }
            World { gorc: Arc::new(GorcInstanceManager::new()), props: DashMap::new(), definitions }
        }

        /// Registers an object at universe `at`, parented to `parent` (recorded in the children index).
        async fn add(&self, object_type: &str, at: Vec3, parent: Option<&str>) -> String {
            let id = GorcObjectId::new();
            let mut data: Value = json!({"position": {"x": at.x, "y": at.y, "z": at.z}, "scenename": object_type});
            if let Some(parent) = parent {
                data["parent_id"] = json!(parent);
            }
            let object = GenericProps::new(self.definitions.get(object_type).unwrap().clone(), data, id.to_string());
            self.gorc.register_object_with_uuid(object, at, Some(id)).await;
            self.props.insert(id.to_string(), id);
            children::set_parent(&id.to_string(), parent);
            id.to_string()
        }

        async fn ask(&self, query: InterestQuery) -> Vec<String> {
            answer(&query, &self.props, &self.gorc, &self.definitions).await.into_iter().map(|i| i.object_uuid).collect()
        }
    }

    fn at(x: f64) -> Vec3 {
        Vec3::new(1e9 + x, 0.0, 0.0)
    }

    /// A point `x` m from the planet registered at `at(0.0)`, on that planet.
    fn near_on(planet: &str, x: f64, zones: Vec<Zone>, exclude: Vec<String>) -> InterestQuery {
        let point = InterestPoint { planet: planet.to_string(), x, y: 0.0, z: 0.0 };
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
            point: InterestPoint { planet: planet.to_string(), x: 6e6, y, z: 0.0 },
            within,
        };
        let found = locate(&ask(&planet, 0.0, 30.0), &w.props, &w.gorc).await.expect("the village");
        assert_eq!(found.object_uuid, village);
        assert!(found.object_data.get().contains("scenename"), "with its properties");
        assert!(locate(&ask(&planet, 200.0, 30.0), &w.props, &w.gorc).await.is_none(), "200 m beside it");
        assert!(locate(&ask("no-such-planet", 0.0, 30.0), &w.props, &w.gorc).await.is_none());
        let mut centre = ask(&planet, 0.0, 30.0);
        centre.point.x = 0.0;
        assert!(locate(&centre, &w.props, &w.gorc).await.is_none(), "no direction");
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
        let found = locate(&ask(&sandbox), &w.props, &w.gorc).await.expect("the sandbox");
        assert_eq!((found.object_uuid, found.world.planet_uuid), (sandbox, None));
        assert_eq!(found.world.local_position.y, -1.5e11);
        let found = locate(&ask(&depot), &w.props, &w.gorc).await.expect("the depot");
        assert_eq!(found.world.planet_uuid, Some(planet));
        assert!(locate(&ask(&GorcObjectId::new().to_string()), &w.props, &w.gorc).await.is_none(), "gone");
        assert!(locate(&ask("not a uuid"), &w.props, &w.gorc).await.is_none());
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
        let points: Vec<InterestPoint> = (0..24).map(|i| InterestPoint { planet: planet.clone(), x: 400.0 * i as f64, y: 0.0, z: 0.0 }).collect();
        let query = InterestQuery { request_id: "cost".into(), points, zones, ..Default::default() };
        let mut held = Vec::new();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let items = answer(&query, &w.props, &w.gorc, &w.definitions).await;
            println!("interest_cost: {} items of 50 000 in {:?}", items.len(), started.elapsed());
            held = items.into_iter().map(|i| i.object_uuid).collect();
        }
        // The steady state: the players moved a little, everything around them is held already.
        let query = InterestQuery { exclude: held, ..query };
        let started = std::time::Instant::now();
        let items = answer(&query, &w.props, &w.gorc, &w.definitions).await;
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
