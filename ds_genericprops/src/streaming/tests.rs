//! Against a persistence and Godot servers played by the tests.

use super::*;
use crate::handlers::{delete, update};
use ds_common::events::{HeldAnswer, HeldQuery, InterestItems, InterestQuery};
use ds_common::zone::Zone;

/// Persistence: its rows, and what it is asked.
#[derive(Default)]
struct Database {
    rows: Mutex<HashMap<String, GenericPropsRequest>>,
    planets: Mutex<HashSet<String>>,
    asked: Mutex<Vec<Place>>,
    silent: AtomicBool,
    not_ready: AtomicBool,
    /// Between reading its rows and answering (ms).
    slow: AtomicU64,
}

impl Database {
    fn put(&self, object_type: &str, uuid: &str, object_data: Value) {
        let row = GenericPropsRequest { object_type: object_type.into(), object_uuid: uuid.into(), object_data, broadcast_only: None };
        self.rows.lock().unwrap().insert(uuid.to_string(), row);
    }

    /// An `update_object`: what it does not know stays unknown.
    fn merge(&self, uuid: &str, changes: &Value) {
        if let (Some(row), Some(changes)) = (self.rows.lock().unwrap().get_mut(uuid), changes.as_object()) {
            row.object_data.as_object_mut().unwrap().extend(changes.clone());
        }
    }

    /// None for a player.
    fn place_of(&self, row: &GenericPropsRequest) -> Option<Place> {
        let frame = match row.object_data["parent_id"].as_str().unwrap_or_default() {
            _ if row.object_type == "player" => return None,
            "" => "space",
            planet if self.planets.lock().unwrap().contains(planet) => planet,
            parent => return Some(format!("in:{parent}")),
        };
        let cell = |axis: &str| (row.object_data["position"][axis].as_f64().unwrap_or(0.0) / 2048.0).floor() as i64;
        Some(format!("{frame}:{}:{}:{}", cell("x"), cell("y"), cell("z")))
    }

    /// Everything at `places`, a holder before what it holds, each row once.
    fn at(&self, places: &[Place]) -> Vec<GenericPropsRequest> {
        let rows = self.rows.lock().unwrap();
        let (mut found, mut seen, mut next): (Vec<GenericPropsRequest>, HashSet<String>, Vec<Place>) = (Vec::new(), HashSet::new(), places.to_vec());
        while !next.is_empty() {
            let here = |row: &&GenericPropsRequest| self.place_of(row).is_some_and(|place| next.contains(&place));
            let level: Vec<_> = rows.values().filter(here).filter(|row| seen.insert(row.object_uuid.clone())).cloned().collect();
            next = level.iter().map(|row| format!("in:{}", row.object_uuid)).collect();
            found.extend(level);
        }
        found
    }

    fn find(&self, uuid: &str) -> Option<Value> {
        let rows = self.rows.lock().unwrap();
        let mut root = rows.get(uuid)?;
        loop {
            let place = self.place_of(root);
            match place.as_deref().and_then(|place| place.strip_prefix("in:")).and_then(|holder| rows.get(holder)) {
                Some(holder) => root = holder,
                None => return Some(json!({"uuid": uuid, "root": root.object_uuid, "place": place})),
            }
        }
    }
}

/// A planet with its database, and the servers that simulate it.
struct Universe {
    objects: Arc<Objects>,
    db: Arc<Database>,
    /// What the Godot servers hold.
    held: Arc<Mutex<HashSet<String>>>,
    /// What they were told: the event and its payload.
    told: Arc<Mutex<Vec<(&'static str, Value)>>>,
    planet: String,
}

fn definition(name: &str, existence: f64) -> ObjectDefinition {
    let mut channels = vec![json!({"zone": 0, "distance": 50.0, "frequency": 10.0, "properties":
        ["position", "rotation", "parent_id", "charge", "spawn_requested", "is_spawned"]})];
    if existence > 0.0 {
        channels.push(json!({"zone": 6, "distance": existence, "frequency": 1.0, "properties": ["scenename", "name"]}));
    }
    ObjectDefinition::new(name.to_string(), json!({ "channels": channels }))
}

fn new_id() -> String {
    GorcObjectId::new().to_string()
}

const UNLOAD_AFTER: Duration = Duration::from_millis(150);

impl Universe {
    async fn new() -> Universe {
        let definitions = Arc::new(DashMap::new());
        for (name, existence) in [("planet", 2e9), ("star", 4e11), ("village", 10_000.0), ("hab", 10_001.0), ("depot", 400.0),
            ("truck", 200.0), ("rock", 200.0), ("crate", 150.0), ("player", 0.0)] {
            definitions.insert(name.to_string(), definition(name, existence));
        }
        let gorc = Arc::new(GorcInstanceManager::new());
        let events = Arc::new(EventSystem::with_gorc(Arc::clone(&gorc)));
        let config = Config { on: true, look_ahead: 10.0, max_speed: 600.0, unload_after: UNLOAD_AFTER };
        let tasks = tokio::runtime::Handle::current();
        let objects = Objects::new(definitions, Default::default(), gorc, events, tasks, Default::default(), config);
        objects.listen().await.unwrap();
        let universe = Universe { objects, db: Default::default(), held: Default::default(), told: Default::default(), planet: new_id() };
        universe.play_persistence().await;
        universe.play_servers().await;
        universe.play_plugin().await;
        universe.db.planets.lock().unwrap().insert(universe.planet.clone());
        universe.create("planet", &universe.planet, json!({"position": {"x": 1e9, "y": 0.0, "z": 0.0}})).await;
        universe.objects.open_world();
        universe
    }

    async fn play_persistence(&self) {
        let events = &self.objects.events;
        let (db, answers) = (Arc::clone(&self.db), Arc::clone(events));
        events.on_plugin("bridge_persistence", "get_places", move |request: Value| {
            let places: Vec<Place> = serde_json::from_value(request["places"].clone()).unwrap();
            db.asked.lock().unwrap().extend(places.clone());
            if db.silent.load(Ordering::SeqCst) {
                return Ok(());
            }
            let (ready, slow) = (!db.not_ready.load(Ordering::SeqCst), db.slow.load(Ordering::SeqCst));
            let items = if ready { db.at(&places) } else { Vec::new() };
            let answers = Arc::clone(&answers);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(slow)).await;
                let id = &request["request_id"];
                for (index, chunk) in items.chunks(3).enumerate() {
                    let chunk = json!({"request_id": id, "items": chunk, "chunk_index": index});
                    answers.emit_plugin("genericprops", "places_chunk", &chunk).await.unwrap();
                }
                let end = json!({"request_id": id, "ready": ready, "total_items": items.len()});
                answers.emit_plugin("genericprops", "places_end", &end).await.unwrap();
            });
            Ok(())
        }).await.unwrap();

        let (db, answers) = (Arc::clone(&self.db), Arc::clone(events));
        events.on_plugin("bridge_persistence", "find_places", move |request: Value| {
            if db.silent.load(Ordering::SeqCst) {
                return Ok(());
            }
            let uuids: Vec<String> = serde_json::from_value(request["uuids"].clone()).unwrap();
            let found: Vec<Value> = uuids.iter().filter_map(|uuid| db.find(uuid)).collect();
            let answer = json!({"request_id": request["request_id"], "ready": true, "found": found});
            let answers = Arc::clone(&answers);
            tokio::spawn(async move { answers.emit_plugin("genericprops", "places_found", &answer).await.unwrap() });
            Ok(())
        }).await.unwrap();
    }

    async fn play_servers(&self) {
        let events = &self.objects.events;
        let (held, answers) = (Arc::clone(&self.held), Arc::clone(events));
        events.on_plugin("gameserver", "held_query", move |query: HeldQuery| {
            let held = held.lock().unwrap();
            let uuids = query.uuids.into_iter().filter(|uuid| held.contains(uuid)).collect();
            let answer = HeldAnswer { request_id: query.request_id, uuids, servers: vec!["server".to_string()] };
            let answers = Arc::clone(&answers);
            tokio::spawn(async move { answers.emit_plugin("genericprops", "held_answer", &answer).await.unwrap() });
            Ok(())
        }).await.unwrap();
        for (plugin, name) in [("gameserverplugin", "spawn_object"), ("gameserverplugin", "update_prop"), ("gameserverplugin", "created_if_absent"), ("plugingameserver", "new_player")] {
            let told = Arc::clone(&self.told);
            events.on_plugin(plugin, name, move |event: Value| {
                told.lock().unwrap().push((name, event));
                Ok(())
            }).await.unwrap();
        }
    }

    /// The handlers of the plugin, and the bridge that passes the same events on to persistence.
    async fn play_plugin(&self) {
        let events = &self.objects.events;
        let (objects, db) = (Arc::clone(&self.objects), Arc::clone(&self.db));
        events.on_plugin("genericprops", "create_object_from_gameserver", move |event: Value| {
            db.put(event["object_type"].as_str().unwrap(), event["object_uuid"].as_str().unwrap(), event["object_data"].clone());
            create::handle_object_create(&objects, event, false).unwrap();
            Ok(())
        }).await.unwrap();
        for (name, to_godot) in [("update_object", false), ("update_object_from_external", true)] {
            let (objects, db) = (Arc::clone(&self.objects), Arc::clone(&self.db));
            events.on_plugin("genericprops", name, move |event: Value| {
                db.merge(event["object_uuid"].as_str().unwrap(), &event["object_data"]);
                update::handle_object_update(&objects, event, to_godot).unwrap();
                Ok(())
            }).await.unwrap();
        }
        let (objects, db) = (Arc::clone(&self.objects), Arc::clone(&self.db));
        events.on_plugin("genericprops", "delete_object", move |event: Value| {
            db.rows.lock().unwrap().remove(event["object_uuid"].as_str().unwrap());
            delete::handle_object_delete(&objects, event).unwrap();
            Ok(())
        }).await.unwrap();
    }

    /// `x` m from the centre of the planet, or in `parent`.
    fn data(&self, x: f64, parent: Option<&str>) -> Value {
        json!({"position": {"x": x, "y": 0.0, "z": 0.0}, "parent_id": parent.unwrap_or(&self.planet), "charge": 1})
    }

    /// A row persistence has and Horizon does not.
    fn store(&self, object_type: &str, x: f64, parent: Option<&str>) -> String {
        let uuid = new_id();
        self.db.put(object_type, &uuid, self.data(x, parent));
        uuid
    }

    async fn create(&self, object_type: &str, uuid: &str, object_data: Value) {
        let request = GenericPropsRequest { object_type: object_type.into(), object_uuid: uuid.into(), object_data, broadcast_only: None };
        create::create(Arc::clone(&self.objects), Create { request, to_godot: false, source_server: None }).await;
    }

    async fn emit(&self, name: &str, object_type: &str, uuid: &str, object_data: Value) {
        let event = json!({"object_type": object_type, "object_uuid": uuid, "object_data": object_data, "_source_server": "server"});
        self.objects.events.emit_plugin("genericprops", name, &event).await.unwrap();
    }

    fn point(&self, x: f64, speed: f64) -> InterestPoint {
        InterestPoint { planet: self.planet.clone(), x, vx: speed, ..Default::default() }
    }

    async fn ask(&self, points: Vec<InterestPoint>, uuids: Vec<String>) -> InterestItems {
        let query = InterestQuery {
            request_id: "q".into(),
            server: "server".into(),
            points,
            uuids,
            zones: vec![Zone::planet(&self.planet, "P")],
            exclude: self.held.lock().unwrap().iter().cloned().collect(),
        };
        interest::answer(&query, &self.objects).await
    }

    /// What a server with somebody at `x`, going at `speed` along x, is sent.
    async fn near(&self, x: f64, speed: f64) -> Vec<String> {
        let answered = self.ask(vec![self.point(x, speed)], vec![]).await;
        assert!(answered.skipped.is_empty(), "nothing read around {x}");
        answered.items.into_iter().map(|item| item.object_uuid).collect()
    }

    /// Nobody is anywhere any more, for as long as it takes, and the servers let everything go.
    async fn everybody_leaves(&self) {
        self.objects.points.clear();
        self.held.lock().unwrap().clear();
        tokio::time::sleep(UNLOAD_AFTER + Duration::from_millis(50)).await;
    }

    async fn sweep(&self) {
        self.objects.sweep(&mut HashMap::new(), Duration::ZERO).await;
    }

    fn has(&self, uuid: &str) -> bool {
        let (known, filed) = (self.objects.props.contains_key(uuid), self.objects.filed.contains_key(uuid));
        assert_eq!(known, filed, "{uuid}: in memory and filed nowhere, or the reverse");
        known
    }

    async fn charge(&self, uuid: &str) -> Value {
        world::full_item(&self.objects.gorc, uuid).await.expect("in memory").object_data["charge"].clone()
    }

    /// Waits for what a task of its own does.
    async fn until(&self, what: &str, done: impl Fn() -> bool) {
        for _ in 0..300 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never {what}");
    }

    fn told_of(&self, name: &str, uuid: &str) -> Vec<Value> {
        let told = self.told.lock().unwrap();
        told.iter().filter(|(told, event)| *told == name && event["object_uuid"] == uuid).map(|(_, event)| event.clone()).collect()
    }
}

// ---------------------------------------------------------------- places

/// The examples of services/persistence (src/db/places.rs): the two must write the same places.
#[tokio::test]
async fn places_are_written_as_persistence_does() {
    let u = Universe::new().await;
    let planet = &u.planet;
    u.objects.learn_body("star", "sun");
    let place = |parent: &str, x: f64, y: f64, z: f64| {
        let data = json!({"parent_id": parent, "position": {"x": x, "y": y, "z": z}});
        u.objects.place_of(&GenericProps::new(definition("crate", 150.0), data, new_id()))
    };
    assert_eq!(place(planet, 0.0, 2047.9, 2048.0), format!("{planet}:0:0:1"));
    assert_eq!(place(planet, -0.1, -2048.0, -2048.1), format!("{planet}:-1:-1:-2"));
    assert_eq!(place(planet, 6_378_137.0, 0.0, -6.0), format!("{planet}:3114:0:-1"));
    assert_eq!(place("", 0.0, -1.5e11, 1.0), "space:0:-73242188:0");
    assert_eq!(place("sun", 1.0, 1.0, 1.0), "space:0:0:0");
    assert_eq!(place("truck", 1e6, 1.0, 1.0), "in:truck");
    let nowhere = GenericProps::new(definition("crate", 150.0), json!({ "parent_id": planet }), new_id());
    assert_eq!(u.objects.place_of(&nowhere), format!("{planet}:0:0:0"), "no position: its origin");
}

#[test]
fn the_cells_along_a_way_hold_all_that_is_near_it() {
    let mut seed = 42u64;
    let mut random = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as f64 / (1u64 << 31) as f64 // 0..1
    };
    for _ in 0..200 {
        let from = Vec3::new((random() - 0.5) * 1e7, (random() - 0.5) * 1e7, (random() - 0.5) * 1e7);
        let way = Vec3::new((random() - 0.5) * 12_000.0, (random() - 0.5) * 12_000.0, (random() - 0.5) * 12_000.0);
        let to = Vec3::new(from.x + way.x, from.y + way.y, from.z + way.z);
        let cells: HashSet<Place> = cells_along("p", from, to).into_iter().collect();
        for _ in 0..50 {
            let (along, distance) = (random(), random() * (CELL - 0.01));
            let side = Vec3::new(random() - 0.5, random() - 0.5, random() - 0.5);
            let scale = distance / (side.x.powi(2) + side.y.powi(2) + side.z.powi(2)).sqrt();
            let offset = Vec3::new(side.x * scale, side.y * scale, side.z * scale);
            let near = Vec3::new(from.x + way.x * along + offset.x, from.y + way.y * along + offset.y, from.z + way.z * along + offset.z);
            assert!(cells.contains(&cell_at("p", near)), "{near:?}, {distance} m from the way {from:?} -> {to:?}");
        }
    }
    let here = Vec3::new(1.0, 1.0, 1.0);
    let standing = cells_along("", here, here);
    assert!(standing.contains(&"space:0:0:0".to_string()) && standing.contains(&"space:1:0:0".to_string()));
    assert!(!standing.contains(&"space:1:1:0".to_string()), "2 895 m away");
    // The fastest way read: a bounded number of cells.
    let fast = cells_along("p", Vec3::zero(), Vec3::new(6000.0, 0.0, 0.0));
    assert!(fast.len() < 70, "{}", fast.len());
}

/// On the definitions of the game: placing a player reads every village and hab, and the station tells
/// that the startup items were imported; what there are millions of is read on demand.
#[test]
fn what_players_are_placed_with_is_read_at_start() {
    let real = |name: &str| {
        let path = format!("{}/props/{}_def.json", env!("CARGO_MANIFEST_DIR"), name);
        ObjectDefinition::new(name.to_string(), serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
    };
    for name in ["poi_village", "spawnbuilding", "station", "city", "building", "mine", "cave", "discovery"] {
        assert!(is_read_at_start(&real(name)), "{name}");
    }
    for name in ["crate_container", "vehicle", "miningrock", "miningzone", "simple_building", "storage_area", "player", "planet", "star", "weather_system"] {
        assert!(!is_read_at_start(&real(name)), "{name}");
    }
    let startup = format!("{}/startup_items.json", env!("CARGO_MANIFEST_DIR"));
    let startup: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(startup).unwrap()).unwrap();
    let first = startup.iter().find(|item| item["object_uuid"].as_str().is_some_and(|uuid| !uuid.is_empty())).unwrap();
    assert!(is_read_at_start(&real(first["object_type"].as_str().unwrap())), "imported twice otherwise: {first}");
}

// ---------------------------------------------------------------- bringing them in

#[tokio::test]
async fn what_surrounds_a_point_is_read_then_sent_whole() {
    let u = Universe::new().await;
    let truck = u.store("truck", 100.0, None);
    let in_truck = u.store("depot", 1.0, Some(&truck));
    let in_depot = u.store("crate", 1.0, Some(&in_truck));
    let far = u.store("rock", 300.0, None);
    let elsewhere = u.store("rock", 90_000.0, None);
    assert!(!u.has(&truck));

    assert_eq!(u.near(0.0, 0.0).await, vec![truck.clone(), in_truck, in_depot], "a holder first");
    assert!(u.has(&far), "in memory with its cell, sent to nobody: beyond 1.2 × its 200 m");
    assert!(!u.has(&elsewhere));
    assert_eq!(u.near(0.0, 0.0).await.len(), 3);
    let asked = u.db.asked.lock().unwrap();
    assert_eq!(asked.len(), asked.iter().collect::<HashSet<_>>().len(), "each place read once: {asked:?}");
}

#[tokio::test]
async fn what_a_large_place_holds_comes_with_it() {
    let u = Universe::new().await;
    let hab = u.store("hab", 5_000.0, None);
    let furniture = u.store("crate", 1.0, Some(&hab));
    u.create("hab", &hab, u.data(5_000.0, None)).await;
    assert!(!u.objects.is_complete(&hab));
    // 5 km away: within 1.2 × 10 001 m, and far from the cell it stands on.
    assert_eq!(u.near(0.0, 0.0).await, vec![hab.clone(), furniture.clone()]);
    assert!(u.objects.is_complete(&hab));
    // Given objects, wherever they are: with the whole of what they are in.
    let truck = u.store("truck", 1e6, None);
    let crate_in_truck = u.store("crate", 1.0, Some(&truck));
    let sent = u.ask(vec![], vec![crate_in_truck.clone(), new_id()]).await.items;
    assert_eq!(sent.iter().map(|item| &item.object_uuid).collect::<Vec<_>>(), vec![&truck, &crate_in_truck], "the one that does not exist is not");
}

#[tokio::test]
async fn what_lies_on_the_way_is_read_ahead() {
    let u = Universe::new().await;
    let ahead = u.store("rock", 5_900.0, None);
    let behind = u.store("rock", -500.0, None);
    assert!(u.near(0.0, 0.0).await.is_empty());
    assert!(u.near(0.0, 83.0).await.is_empty(), "830 m in the next 10 s");
    assert_eq!(u.near(0.0, 590.0).await, vec![ahead], "5 900 m");
    assert!(u.has(&behind), "within the cells around");
    assert_eq!(u.objects.stats.late.load(Ordering::Relaxed), 0);
    // Somebody going fast where nothing was read yet: what is in range already came late.
    let late = u.store("rock", 1e6, None);
    assert_eq!(u.near(1e6 + 100.0, 83.0).await, vec![late]);
    assert_eq!(u.objects.stats.late.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn a_point_is_skipped_rather_than_taken_for_empty() {
    let u = Universe::new().await;
    let rock = u.store("rock", 50.0, None);
    // Faster than any read.
    let answered = u.ask(vec![u.point(0.0, 601.0), InterestPoint { planet: "unknown".into(), ..Default::default() }], vec![]).await;
    assert_eq!((answered.skipped, answered.items.len()), (vec![0, 1], 0));
    assert!(u.db.asked.lock().unwrap().is_empty());
    // Persistence has not filed everything yet, then it has.
    u.db.not_ready.store(true, Ordering::SeqCst);
    let answered = u.ask(vec![u.point(0.0, 0.0), u.point(0.0, 700.0)], vec![]).await;
    assert_eq!((answered.skipped, answered.items.len()), (vec![0, 1], 0));
    u.db.not_ready.store(false, Ordering::SeqCst);
    u.until("read", || u.has(&rock)).await;
    assert_eq!(u.near(0.0, 0.0).await, vec![rock]);
    // What is in memory is still sent when persistence is lost.
    u.db.silent.store(true, Ordering::SeqCst);
    let answered = u.ask(vec![u.point(0.0, 0.0), u.point(1e6, 0.0)], vec![]).await;
    assert_eq!((answered.skipped, answered.items.len()), (vec![1], 1));
}

#[tokio::test]
async fn nobody_is_answered_before_the_large_places_are_there() {
    let u = Universe::new().await;
    u.objects.world_read.send_replace(false);
    let rock = u.store("rock", 50.0, None);
    assert_eq!(u.ask(vec![u.point(0.0, 0.0)], vec![]).await.skipped, vec![0]);

    let village = u.store("village", 3_000.0, None);
    u.db.merge(&village, &json!({"spawn_requested": true}));
    let hab = u.store("hab", 4_000.0, None);
    let nested = u.store("hab", 1.0, Some(&hab));
    let depot = u.store("depot", 50_000.0, None);
    let in_depot = u.store("hab", 1.0, Some(&depot));
    let rows = |uuids: &[&String]| -> Vec<GenericPropsRequest> { uuids.iter().map(|uuid| u.db.rows.lock().unwrap()[*uuid].clone()).collect() };
    u.objects.world_chunk(rows(&[&nested, &village]));
    assert!(!u.objects.create_world(4).await, "two are missing");
    assert!(!u.objects.wait_for_world(Duration::ZERO).await);

    u.objects.world_chunk(rows(&[&nested, &village, &in_depot]));
    u.objects.world_chunk(rows(&[&hab]));
    assert!(u.objects.create_world(4).await);
    for uuid in [&nested, &village, &hab, &in_depot, &depot] {
        assert!(u.has(uuid), "{uuid}: a holder after what it holds, or one that is not large");
    }
    assert!(!u.has(&rock));
    assert_eq!(u.told_of("update_prop", &village).len(), 1, "its habs are awaited: a server is told to get it");
    assert!(u.told_of("update_prop", &hab).is_empty());
    u.objects.open_world();
    assert!(u.near(0.0, 0.0).await.contains(&rock));
}

// ---------------------------------------------------------------- what happens meanwhile

#[tokio::test]
async fn what_changes_during_a_read_is_not_lost() {
    let u = Universe::new().await;
    let (changed, deleted, moved) = (u.store("rock", 10.0, None), u.store("rock", 20.0, None), u.store("rock", 30.0, None));
    u.db.slow.store(100, Ordering::SeqCst); // it read its rows, and does not answer yet
    let reading = async { u.near(0.0, 0.0).await };
    let meanwhile = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        u.emit("update_object", "rock", &changed, json!({"charge": 2})).await;
        u.emit("update_object_from_external", "rock", &changed, json!({"name": "a rock"})).await;
        u.emit("delete_object", "rock", &deleted, json!({})).await;
        u.emit("update_object", "rock", &moved, json!({"position": {"x": 5_000.0, "y": 0.0, "z": 0.0}})).await;
    };
    let (sent, _) = tokio::join!(reading, meanwhile);
    assert_eq!(sent, vec![changed.clone()], "not {deleted}, gone, nor {moved}, 5 km away");
    assert_eq!(u.charge(&changed).await, 2);
    assert_eq!(u.told_of("update_prop", &changed).len(), 1, "once it is there, its server is told");
    assert!(!u.has(&deleted) && u.has(&moved));
    assert_eq!(u.objects.filed.get(&moved).unwrap().place, format!("{}:2:0:0", u.planet));
    assert!(u.objects.held_back.is_empty());
}

/// A service puts an object somewhere that was read already: nobody would read it there again.
#[tokio::test]
async fn what_is_moved_to_a_place_in_memory_comes() {
    let u = Universe::new().await;
    assert!(u.near(0.0, 0.0).await.is_empty());
    let rock = u.store("rock", 1e6, None);
    u.emit("update_object_from_external", "rock", &rock, json!({"position": {"x": 10.0, "y": 0.0, "z": 0.0}})).await;
    u.until("brought", || u.has(&rock)).await;
    assert_eq!(u.near(0.0, 0.0).await, vec![rock]);
    // Elsewhere: it is read when somebody goes there.
    let other = u.store("rock", 1e6, None);
    u.emit("update_object_from_external", "rock", &other, json!({"position": {"x": 2e6, "y": 0.0, "z": 0.0}})).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!u.has(&other));
    // Then here after all: not its first change, and the last one wins.
    u.emit("update_object_from_external", "rock", &other, json!({"charge": 5, "position": {"x": 20.0, "y": 0.0, "z": 0.0}})).await;
    u.until("brought", || u.has(&other)).await;
    assert_eq!(u.charge(&other).await, 5);
}

/// The same while that place is being read, as it was before.
#[tokio::test]
async fn what_is_moved_to_a_place_being_read_comes() {
    let u = Universe::new().await;
    let rock = u.store("rock", 1e6, None);
    u.db.slow.store(60, Ordering::SeqCst);
    let moved = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        u.emit("update_object_from_external", "rock", &rock, json!({"position": {"x": 10.0, "y": 0.0, "z": 0.0}})).await;
    };
    tokio::join!(u.near(0.0, 0.0), moved);
    u.until("brought", || u.has(&rock)).await;
    assert_eq!(u.near(0.0, 0.0).await, vec![rock]);
}

#[tokio::test]
async fn an_object_is_created_if_absent_from_persistence_too() {
    let u = Universe::new().await;
    let (mined, fresh, unsure) = (u.store("rock", 1e6, None), new_id(), new_id());
    u.db.merge(&mined, &json!({"charge": 0}));
    let create = |uuid: &str, source: &str, wait: Duration| {
        let event = json!({"object_type": "rock", "object_uuid": uuid, "object_data": u.data(1e6, None), "_source_server": source});
        Arc::clone(&u.objects).create_if_absent(event, wait)
    };
    // (server, created) for each who asked.
    let answers = |uuid: &str| {
        let told = u.told_of("created_if_absent", uuid);
        told.iter().map(|answer| (answer["server"].as_str().unwrap().to_string(), answer["created"] == true)).collect::<Vec<_>>()
    };
    create(&mined, "one", Duration::from_secs(5)).await;
    assert_eq!(u.charge(&mined).await, 0, "as it was left");
    assert_eq!(answers(&mined), [("one".to_string(), false)]);
    let told = u.told_of("update_prop", &mined);
    assert_eq!((told.len(), &told[0]["_only_server"], &told[0]["object_data"]["charge"]), (1, &json!("one"), &json!(0)));

    // Two servers at once.
    tokio::join!(create(&fresh, "one", Duration::from_secs(5)), create(&fresh, "two", Duration::from_secs(5)));
    assert!(u.has(&fresh) && u.db.rows.lock().unwrap().contains_key(&fresh), "before they are answered");
    assert_eq!(answers(&fresh), [("one".to_string(), true), ("two".to_string(), false)]);
    let created = u.told_of("spawn_object", &fresh);
    assert_eq!((created.len(), &created[0]["_except_server"]), (1, &json!("one")));
    assert_eq!(u.told_of("update_prop", &fresh).len(), 1, "the second is told it exists");

    u.db.silent.store(true, Ordering::SeqCst);
    create(&unsure, "one", Duration::from_millis(50)).await;
    assert!(!u.has(&unsure), "it may exist");
    assert_eq!(answers(&unsure), [("one".to_string(), false)]);
}

/// What a player carries leaves with them, and comes back with them, in their server as well.
#[tokio::test]
async fn a_player_comes_with_what_they_carry() {
    let u = Universe::new().await;
    let hab = u.store("hab", 1_000.0, None);
    let furniture = u.store("crate", 1.0, Some(&hab));
    u.create("hab", &hab, u.data(1_000.0, None)).await;
    let player = new_id();
    let bag = u.store("crate", 0.5, Some(&player));
    let in_bag = u.store("crate", 0.1, Some(&bag));
    let outside = u.store("rock", 1_500.0, None);

    u.create("player", &player, u.data(2.0, Some(&hab))).await;
    assert!(u.has(&furniture), "what they stand in is there before them");
    u.until("brought", || u.told_of("spawn_object", &in_bag).len() == 1).await;
    u.until("read", || u.has(&outside)).await;
    let told: Vec<String> = u.told.lock().unwrap().iter().map(|(_, event)| event["object_uuid"].as_str().unwrap().to_string()).collect();
    assert_eq!(told, vec![player.clone(), bag.clone(), in_bag.clone()], "the player, then what they carry");

    u.objects.props.remove(&player);
    u.objects.gorc.unregister_object(GorcObjectId::from_str(&player).unwrap()).await;
    u.objects.player_left(&player).await;
    assert!(!u.has(&bag) && !u.has(&in_bag));
    assert_eq!(u.objects.ensure_object(&bag, Duration::from_secs(5)).await, Presence::OutOfReach(format!("it is in {bag}, out of the world")));
    u.create("player", &player, u.data(2.0, Some(&hab))).await;
    u.until("brought back", || u.has(&in_bag)).await;
}

/// A service gives a player something, wherever it was: their server is sent it.
#[tokio::test]
async fn a_player_gets_what_they_are_given() {
    let u = Universe::new().await;
    let player = u.store("player", 1.0, None);
    let (stored, beside) = (u.store("crate", 1e6, None), u.store("crate", 3.0, None));
    u.near(0.0, 0.0).await;
    // While they are away, out of what is in memory. Then while they are there, out of what is not.
    u.emit("update_object_from_external", "crate", &beside, json!({"parent_id": player})).await;
    u.until("given", || children::parent(&beside).as_deref() == Some(player.as_str())).await;
    u.create("player", &player, u.data(1.0, None)).await;
    u.until("sent", || u.told_of("spawn_object", &beside).len() == 1).await;
    assert!(u.has(&beside));
    u.emit("update_object_from_external", "crate", &stored, json!({"parent_id": player})).await;
    u.until("sent", || u.told_of("spawn_object", &stored).len() == 1).await;
    assert!(u.has(&stored));
    assert_eq!(u.told_of("spawn_object", &beside).len(), 1, "sent once");
}

// ---------------------------------------------------------------- letting them go

#[tokio::test]
async fn what_nobody_needs_leaves_and_comes_back_as_it_was_left() {
    let u = Universe::new().await;
    let hab = u.store("hab", 500.0, None);
    let furniture = u.store("crate", 1.0, Some(&hab));
    u.create("hab", &hab, u.data(500.0, None)).await;
    let truck = u.store("truck", 10.0, None);
    let cargo = u.store("crate", 1.0, Some(&truck));
    let (moved, deleted) = (u.store("crate", 20.0, None), u.store("crate", 30.0, None));
    assert_eq!(u.near(0.0, 0.0).await.len(), 6);

    u.emit("update_object", "crate", &moved, json!({"position": {"x": 40.0, "y": 0.0, "z": 0.0}, "charge": 3})).await;
    u.emit("update_object", "crate", &cargo, json!({"parent_id": u.planet, "position": {"x": 11.0, "y": 0.0, "z": 0.0}})).await;
    u.emit("delete_object", "crate", &deleted, json!({})).await;
    u.until("gone", || !u.has(&deleted)).await;
    u.everybody_leaves().await;
    u.sweep().await;
    for uuid in [&truck, &cargo, &moved, &furniture] {
        assert!(!u.has(uuid));
    }
    assert!(u.has(&hab), "a large place stays");
    assert_eq!(u.objects.stats.unloaded.load(Ordering::Relaxed), 4);

    let back: HashSet<String> = u.near(0.0, 0.0).await.into_iter().collect();
    assert_eq!(back, HashSet::from([truck.clone(), cargo.clone(), moved.clone(), hab, furniture]), "not {deleted}");
    assert_eq!(u.charge(&moved).await, 3);
    assert_eq!(children::parent(&cargo).as_deref(), Some(u.planet.as_str()), "out of the truck, as it was left");

    // And nothing at all stays of what is left behind.
    u.everybody_leaves().await;
    u.sweep().await;
    u.everybody_leaves().await;
    u.sweep().await;
    assert_eq!(u.objects.filed.len(), 1);
    assert_eq!(u.objects.areas.len(), 1, "{:?}", u.objects.areas);
    assert!(u.objects.props.len() == 2 && u.objects.gorc.get_objects_by_type("crate").await.is_empty());
}

#[tokio::test]
async fn nothing_leaves_while_somebody_counts_on_it() {
    let u = Universe::new().await;
    let hab = u.store("hab", 1e6, None);
    let furniture = u.store("crate", 1.0, Some(&hab));
    u.create("hab", &hab, u.data(1e6, None)).await;
    let (near, truck, held) = (u.store("rock", 0.0, None), u.store("truck", 1e5, None), u.store("rock", 2e5, None));
    let beside = u.store("rock", 2e5 + 500.0, None);
    for x in [0.0, 1e5, 2e5, 1e6] {
        u.near(x, 0.0).await;
    }
    // Somebody standing at 0, a player seated in the truck, a server holding one of two rocks, and the hab.
    let player = new_id();
    u.create("player", &player, u.data(1.0, Some(&truck))).await;
    u.everybody_leaves().await;
    u.objects.note_points("server", &[u.point(0.0, 0.0)]);
    u.held.lock().unwrap().extend([held.clone(), hab.clone()]);
    u.sweep().await;
    for uuid in [&near, &truck, &held, &beside, &furniture] {
        assert!(u.has(uuid));
    }
    // A player in the hab keeps what it holds as well.
    u.emit("update_object", "player", &player, json!({"parent_id": hab})).await;
    u.until("in the hab", || children::parent(&player).as_deref() == Some(hab.as_str())).await;
    u.everybody_leaves().await;
    u.sweep().await;
    assert!(u.has(&furniture) && !u.has(&truck) && !u.has(&held) && !u.has(&near));
}

/// A server whose players stand still publishes nothing more; one whose last player left says so.
#[tokio::test]
async fn what_surrounds_the_last_points_of_a_server_stays_until_it_has_none() {
    let u = Universe::new().await;
    let rock = u.store("rock", 0.0, None);
    u.near(0.0, 0.0).await;
    u.held.lock().unwrap().clear();
    let later = || tokio::time::sleep(UNLOAD_AFTER + Duration::from_millis(50));
    later().await;
    u.sweep().await;
    u.ask(vec![], vec![rock.clone()]).await; // given objects are no points
    later().await;
    u.sweep().await;
    assert!(u.has(&rock), "somebody stands there");
    u.ask(vec![], vec![]).await;
    later().await;
    u.sweep().await;
    assert!(!u.has(&rock));
}

/// An object passing from a server to another is held by neither for an instant.
#[tokio::test]
async fn what_is_free_once_is_looked_at_again_first() {
    let u = Universe::new().await;
    let rock = u.store("rock", 0.0, None);
    u.near(0.0, 0.0).await;
    u.everybody_leaves().await;
    let (mut free_since, twice) = (HashMap::new(), Duration::from_millis(50));
    u.objects.sweep(&mut free_since, twice).await;
    assert!(u.has(&rock) && free_since.len() == 1);
    u.held.lock().unwrap().insert(rock.clone());
    u.objects.sweep(&mut free_since, twice).await;
    assert!(free_since.is_empty(), "held again: from the start");
    u.everybody_leaves().await;
    u.objects.sweep(&mut free_since, twice).await;
    tokio::time::sleep(twice).await;
    u.objects.sweep(&mut free_since, twice).await;
    assert!(!u.has(&rock));
}

/// A holder and what it holds created by two tasks at once: the fork registers an object before its
/// position, and what it holds then stood at the origin of the universe, where nobody ever sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn what_comes_while_its_holder_is_registered_stands_in_it() {
    let u = Arc::new(Universe::new().await);
    let mut creating = Vec::new();
    let mut held = Vec::new();
    for _ in 0..4_000 {
        let (truck, crate_) = (new_id(), new_id());
        for (object_type, uuid, data) in [("truck", &truck, u.data(50.0, None)), ("crate", &crate_, u.data(1.0, Some(&truck)))] {
            let (u, uuid) = (Arc::clone(&u), uuid.clone());
            creating.push(tokio::spawn(async move { u.create(object_type, &uuid, data).await }));
        }
        held.push(crate_);
    }
    for task in creating {
        task.await.unwrap();
    }
    let mut astray = 0;
    for uuid in &held {
        let gorc_id = *u.objects.props.get(uuid).expect("created");
        let position = u.objects.gorc.get_object_position(gorc_id).await.unwrap();
        astray += usize::from(position != Vec3::new(1e9 + 51.0, 0.0, 0.0));
    }
    assert_eq!(astray, 0, "of {}", held.len());
}

/// Servers run through a field whose crates services move, delete and create, while places come and go as
/// fast as they can: at the end memory says the same as persistence, and what nobody needs is all gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_storm_leaves_memory_as_persistence_is() {
    let u = Arc::new(Universe::new().await);
    u.db.slow.store(3, Ordering::SeqCst);
    let field = 60_000.0;
    let crates: Vec<String> = (0..600).map(|i| u.store("crate", i as f64 * field / 600.0, None)).collect();
    let trucks: Vec<String> = (0..20).map(|i| u.store("truck", i as f64 * 3_000.0, None)).collect();
    let cargo: Vec<String> = trucks.iter().flat_map(|truck| [u.store("crate", 1.0, Some(truck)), u.store("crate", 2.0, Some(truck))]).collect();
    let stop = Arc::new(AtomicBool::new(false));
    let mut running = Vec::new();
    for server in 0..3 {
        let (u, stop) = (Arc::clone(&u), Arc::clone(&stop));
        running.push(tokio::spawn(async move {
            let mut x = server as f64 * 20_000.0;
            while !stop.load(Ordering::SeqCst) {
                x = (x + 700.0) % 60_000.0;
                u.ask(vec![u.point(x, 300.0), u.point(field - x, 0.0)], vec![]).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));
    }
    {
        let (u, stop) = (Arc::clone(&u), Arc::clone(&stop));
        running.push(tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                u.objects.points.clear();
                u.sweep().await;
                tokio::time::sleep(Duration::from_millis(7)).await;
            }
        }));
    }
    let services = {
        let (u, crates, trucks, cargo) = (Arc::clone(&u), crates.clone(), trucks.clone(), cargo.clone());
        tokio::spawn(async move {
            let mut made = Vec::new();
            for round in 0..1_500usize {
                let crate_ = &crates[(round * 7919) % crates.len()];
                let x = (round * 104_729 % 60_000) as f64;
                match round % 6 {
                    0 => u.emit("update_object_from_external", "crate", crate_, json!({"charge": round})).await,
                    1 => u.emit("update_object_from_external", "crate", crate_, json!({"position": {"x": x, "y": 0.0, "z": 0.0}})).await,
                    2 => {
                        let truck = &trucks[round % trucks.len()];
                        u.emit("update_object_from_external", "truck", truck, json!({"position": {"x": x, "y": 0.0, "z": 0.0}})).await;
                    }
                    3 => u.emit("update_object_from_external", "crate", &cargo[round % cargo.len()], json!({"charge": round})).await,
                    4 if round % 5 == 0 => u.emit("delete_object", "crate", crate_, json!({})).await,
                    _ => {
                        let uuid = new_id();
                        u.emit("create_object_from_gameserver", "crate", &uuid, u.data(x, None)).await;
                        made.push(uuid);
                    }
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            made
        })
    };
    let made = services.await.unwrap();
    stop.store(true, Ordering::SeqCst);
    for task in running {
        task.await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(300)).await; // the last tasks

    // All of the field, in one answer.
    let points = (0..=60).map(|i| u.point(i as f64 * 1_000.0, 0.0)).collect();
    let answered = u.ask(points, vec![]).await;
    assert!(answered.skipped.is_empty());
    let rows = u.db.rows.lock().unwrap().clone();
    for row in rows.values() {
        let uuid = &row.object_uuid;
        let place = u.db.place_of(row).unwrap();
        let state = u.objects.areas.get(&place).map(|area| area.state);
        assert!(u.has(uuid), "{} {uuid} {} is missing from a place {state:?}", row.object_type, row.object_data);
        let (known, data) = (world::full_item(&u.objects.gorc, uuid).await.unwrap().object_data, &row.object_data);
        assert_eq!((&known["charge"], &known["position"], &known["parent_id"]), (&data["charge"], &data["position"], &data["parent_id"]), "{uuid}");
        assert_eq!(u.objects.filed.get(uuid).unwrap().place, place);
    }
    assert_eq!(u.objects.filed.len(), rows.len(), "and nothing else");
    assert!(made.iter().any(|uuid| rows.contains_key(uuid)) && u.objects.busy.is_empty());

    for _ in 0..3 {
        u.everybody_leaves().await;
        u.sweep().await;
    }
    assert!(u.objects.filed.is_empty() && u.objects.areas.is_empty(), "{:?}", u.objects.areas);
    assert_eq!(u.objects.props.len(), 1, "the planet");
}

/// Timing only: `cargo test --release -p dyingstar_generic_props streaming_cost -- --ignored --nocapture`.
/// 10 000 crates of one cell in and out, while 5 000 others move in front of 50 players.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore]
async fn streaming_cost() {
    let u = Arc::new(Universe::new().await);
    for i in 0..10_000 {
        u.store("crate", 1e6 + (i % 2_000) as f64, None);
    }
    let moving: Vec<String> = (0..5_000).map(|i| u.store("crate", (i % 100) as f64, None)).collect();
    u.near(0.0, 0.0).await;
    for i in 0..50 {
        u.objects.gorc.add_player(PlayerId::new(), Vec3::new(1e9 + i as f64, 0.0, 0.0)).await;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let mover = {
        let (u, stop) = (Arc::clone(&u), Arc::clone(&stop));
        tokio::spawn(async move {
            let (mut moves, mut slowest) = (0u64, Duration::ZERO);
            while !stop.load(Ordering::SeqCst) {
                for (i, uuid) in moving.iter().enumerate().step_by(10) {
                    let started = Instant::now();
                    let update = GenericPropsRequest {
                        object_type: "crate".into(), object_uuid: uuid.clone(), broadcast_only: None,
                        object_data: json!({"position": {"x": (i % 100) as f64, "y": (moves % 7) as f64, "z": 0.0}}),
                    };
                    update::apply(Arc::clone(&u.objects), update, false).await;
                    (moves, slowest) = (moves + 1, slowest.max(started.elapsed()));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            (moves, slowest)
        })
    };
    let started = Instant::now();
    let sent = u.near(1e6 + 1_000.0, 0.0).await.len();
    println!("streaming_cost: {} objects read, {} sent in {:?}", u.objects.stats.objects_read.load(Ordering::Relaxed), sent, started.elapsed());
    u.objects.note_points("server", &[u.point(0.0, 0.0)]);
    tokio::time::sleep(UNLOAD_AFTER).await;
    let started = Instant::now();
    u.sweep().await;
    println!("streaming_cost: {} unloaded in {:?}, {} ms of work", u.objects.stats.unloaded.load(Ordering::Relaxed),
        started.elapsed(), u.objects.stats.unload_ms.load(Ordering::Relaxed));
    stop.store(true, Ordering::SeqCst);
    let (moves, slowest) = mover.await.unwrap();
    println!("streaming_cost: {moves} moves meanwhile, the slowest {slowest:?}");
}
