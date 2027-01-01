use async_trait::async_trait;
use dashmap::{DashMap, DashSet};
use horizon_event_system::gorc::instance;
use horizon_event_system::{
    create_simple_plugin,
    EventSystem,
    GorcEvent,
    GorcObjectId,
    LogLevel,
    PluginError,
    ServerContext,
    SimplePlugin,
    PlayerDisconnectedEvent,
    PlayerId,
    Vec3,
};
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{ info, debug, error, warn };
use serde::{Deserialize, Serialize};
use std::fs;
// Public modules for external access
pub mod genericprops;
pub mod events;
pub mod objectdefinition;
pub mod lod;
pub mod children;
pub mod frame;
pub mod memtrim;
pub mod interest;
// Internal imports
mod handlers;
use handlers::*;

use crate::objectdefinition::ObjectDefinition;
use crate::genericprops::GenericProps;
use std::collections::HashMap;
use ds_common::events::GenericPropsRequest;
use serde_json::{json, Value};

/// Worker threads of the plugin's runtime (see `GenericPropsPlugin::runtime`).
const TASK_THREADS: usize = 16;

pub struct GenericPropsPlugin {
    name: String,
	props: Arc<DashMap<String, GorcObjectId>>,
	definitions: Arc<DashMap<String, ObjectDefinition>>,
	/// Players currently connected, by their final (post `update_player_id`) uuid.
	/// Used to prune ghost subscribers off every newly registered GORC object — see
	/// the comment in `handlers::create::handle_object_create`.
	live_players: Arc<DashSet<PlayerId>>,
	/// Where the plugin's own tasks run (creates, updates, deletes, moves, snapshots).
	/// Luminal re-queues a pending task at once instead of waiting for its waker
	/// (luminal_rt 0.4 `WorkerThread::run_task`): every task waiting on a lock or a
	/// reply was polled in a loop by its 26 workers. Its CPU followed the number of
	/// waiting tasks, not the work: 34-41 cores while the world loaded, ~13 at rest
	/// with 120 events/min (preprod 2026-11-03, gdb: WorkerThread::run / Injector::push).
	runtime: Arc<tokio::runtime::Runtime>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistenceItemsChunkPayloadEvent {
    pub items: Vec<GenericPropsRequest>,
    pub chunk_index: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistenceItemsChunkEvent {
    pub event_type: String,
    pub namespace: Option<String>,
    pub name: String,
    pub payload: PersistenceItemsChunkPayloadEvent,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistenceItemsEndPayloadEvent {
    pub total_chunks: usize,
    pub total_items: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PersistenceItemsEndEvent {
    pub event_type: String,
    pub namespace: Option<String>,
    pub name: String,
    pub payload: PersistenceItemsEndPayloadEvent,
}

impl GenericPropsPlugin {
    
    pub fn new() -> Self {
        debug!("🎮 GenericPropsPlugin: Creating new instance with GORC architecture");
		
        Self {
            name: "GenericPropsPlugin".to_string(),
            props: Arc::new(DashMap::with_capacity_and_shard_amount(64, 32)),
            definitions: Arc::new(DashMap::with_capacity_and_shard_amount(64, 32)),
            live_players: Arc::new(DashSet::new()),
            runtime: Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(TASK_THREADS)
                    .thread_name("gp-rt")
                    .enable_all()
                    .build()
                    .expect("failed to build the genericprops runtime"),
            ),
        }
    }
	pub fn new_definition(&mut self, name: String, definition_data: serde_json::Value) {
		self.definitions.insert(name.clone(), ObjectDefinition::new(name, definition_data));
	}
}

impl Default for GenericPropsPlugin {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SimplePlugin for GenericPropsPlugin {

    fn name(&self) -> &str {
        &self.name
    }

    fn version(&self) -> &str {
        "1.0.0"
    }
  
    async fn register_handlers(
        &mut self,
        events: Arc<EventSystem>,
        context: Arc<dyn ServerContext>
    ) -> Result<(), PluginError> {
        debug!("🎮 GenericPropsPlugin: Registering comprehensive GORC event handlers...");
        // Short ids for bitcode clients, frozen at the first connection: the GORC
        // events of props, and the messages every plugin sends (ds_common::client).
        for event in ["move", "update_property", "gorc_info"] {
            ds_common::client::declare_events(&events, &[event, &ds_protocol::transform_event(event)]);
        }
        ds_common::client::declare_events(&events, &["gorc_zone_enter", "gorc_zone_exit"]);
        ds_common::client::declare_events(&events, ds_protocol::messages::server_events::ALL);
        context.log(
            LogLevel::Info,
            "🎮 GenericPropsPlugin: Initializing multi-channel player management system..."
        );

        // The core's GORC client handlers still want its luminal handle; every task of
        // this plugin runs on its own runtime.
        let luminal_handle = context.luminal_handle();
        let tasks = self.runtime.handle().clone();
		//Register core server event handlers for player lifecycle management
        self.register_plugin_handlers(
            Arc::clone(&events),
            tasks,
            context.clone(),
        ).await?;
		
		self.register_gorc_handler(Arc::clone(&events), luminal_handle.clone(), 0).await?;
		self.register_gorc_handler(Arc::clone(&events), luminal_handle.clone(), 1).await?;
		self.register_gorc_handler(Arc::clone(&events), luminal_handle.clone(), 2).await?;
		self.register_gorc_handler(Arc::clone(&events), luminal_handle.clone(), 3).await?;
        
        context.log(
            LogLevel::Info,
            "🎮 GenericPropsPlugin: ✅ All GORC object handlers registered successfully!"
        );
        Ok(())
    }

  
    async fn on_init(&mut self, context: Arc<dyn ServerContext>) -> Result<(), PluginError> {
        let config = ds_common::config::Config::new("ds_genericprops");
        // get the log level from plugin.toml config file
        let log_level = config.get_value("log_level")
            .and_then(|v| v.as_str())
            .unwrap_or("info");
       

        let defaults = new_player::VillageConfig::default();
        new_player::set_village_config(new_player::VillageConfig {
            max_players_per_village: config.get_value("max_players_per_village")
                .and_then(|v| v.as_integer())
                .map_or(defaults.max_players_per_village, |v| v.max(0) as usize),
            free_reserve: config.get_value("village_free_reserve")
                .and_then(|v| v.as_integer())
                .map_or(defaults.free_reserve, |v| v.max(0) as usize),
            admit_per_server: config.get_value("queue_admit_per_server")
                .and_then(|v| v.as_integer())
                .map_or(defaults.admit_per_server, |v| v.max(0) as usize),
            reserve_per_server: config.get_value("village_reserve_per_server")
                .and_then(|v| v.as_integer())
                .map_or(defaults.reserve_per_server, |v| v.max(0) as usize),
            village_radius: config.get_value("village_radius")
                .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|i| i as f64)))
                .map_or(defaults.village_radius, |v| v.max(0.0)),
            prespawn_villages: config.get_value("prespawn_villages")
                .and_then(|v| v.as_integer())
                .map_or(defaults.prespawn_villages, |v| v.max(0) as usize),
        });
        if config.get_value("queue_max_secs").is_some() {
            warn!("plugin genericprops: queue_max_secs is ignored: a queued player waits for its server however long it takes");
        }
        let player_save_interval = std::time::Duration::from_secs(
            config.get_value("player_save_interval_secs")
                .and_then(|v| v.as_integer())
                .unwrap_or(60)
                .max(0) as u64,
        );
        player_state::start_periodic(
            context.events(),
            Arc::clone(&self.props),
            Arc::clone(&self.live_players),
            player_save_interval,
        );
        ds_common::logging::init(log_level);

        let props_path = if fs::metadata("props").is_ok() {
            "props/"
        } else {
            "../ds_genericprops/props/"
        };

        // Definitions are mandatory: without them create_object cannot resolve an
        // object type and the server comes up healthy but unable to spawn anything.
        // Swallowing a read_dir error here used to make that failure silent, which is
        // hard to trace back from the symptom — so count and report either way.
        let mut loaded = 0usize;
        if let Ok(directory) = fs::read_dir(props_path) {
			for entry in directory {
				if let Ok(entry) = entry {
					if let Some(name) = entry.file_name().to_str() {
						if name.ends_with("_def.json") {
							let file = fs::File::open(entry.path())
							.expect("file should open read only");
							let json: serde_json::Value = serde_json::from_reader(file)
							.expect("file should be proper JSON");
							self.new_definition(name.get(0..(name.len()-9)).unwrap().into(), json);
							loaded += 1;
							context.log(
								LogLevel::Info,
								&format!("🎮 GenericPropsPlugin: definition loaded from {}", name)
							);
						}
					}
				}
			}
		} else {
			error!(
				"🎮 GenericPropsPlugin: cannot read props directory {:?} (cwd {:?}) - no object \
				 definitions will be available. In Kubernetes this directory comes from the \
				 horizon-data image via the copy-props init container: check dataImage in the \
				 horizon chart values.",
				props_path,
				std::env::current_dir().ok()
			);
		}

        if loaded == 0 {
            error!("🎮 GenericPropsPlugin: 0 object definitions loaded from {:?} - object creation will fail", props_path);
        } else {
            info!("🎮 GenericPropsPlugin: {} object definitions loaded from {:?}", loaded, props_path);
        }

        info!("🎮 GenericPropsPlugin: GORC player management system activated and ready!");
        Ok(())
    }

   
    async fn on_shutdown(&mut self, context: Arc<dyn ServerContext>) -> Result<(), PluginError> {
        context.log(
            LogLevel::Info,
            &format!(
                "🎮 GenericPropsPlugin: Shutting down gracefully."
            )
        );

        Ok(())
    }
}

// Implementation of individual handler registration methods
impl GenericPropsPlugin {
    // Registers GORC channel handler
	async fn register_plugin_handlers(
        &self,
        events: Arc<EventSystem>,
        tasks: tokio::runtime::Handle,
        context: Arc<dyn ServerContext>,
    ) -> Result<(), PluginError> {
        println!("🎮 GenericPropsPlugin: Registering GORC handler");
		
        let queue_objects_create: handlers::create::PendingChildren = Arc::new(RwLock::new(HashMap::new()));

        // Clone for first handler
        let update_events1 = events.clone();
        let handle1 = tasks.clone();
        let definitions1 = Arc::clone(&self.definitions);
        let props1 = Arc::clone(&self.props);

        events.on_plugin("genericprops", "update_object", move |event: serde_json::Value| {
            debug!("plugin genericprops (update): Receive object message {:?}", event);
            if let Err(e) = update::handle_object_update(
                                definitions1.clone(),
                                props1.clone(),
                                update_events1.clone(),
                                event.clone(),
                                handle1.clone(),
                                false,
                            )
                        {
                            error!("🎮 Failed to handle object update: {}", e);
                        }
        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let definitions1a = Arc::clone(&self.definitions);
        let props1a = Arc::clone(&self.props);
        let update_events1a = events.clone();
        let handle1a = tasks.clone();
        events.on_plugin("genericprops", "update_object_from_external", move |event: serde_json::Value| {
            debug!("plugin genericprops (update from external): Receive object message {:?}", event);
            if let Err(e) = update::handle_object_update(
                                definitions1a.clone(),
                                props1a.clone(),
                                update_events1a.clone(),
                                event.clone(),
                                handle1a.clone(),
                                true,
                            )
                        {
                            error!("🎮 Failed to handle object update: {}", e);
                        }
        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;



        // Clone for second handler
        let update_events2 = events.clone();
        let handle2 = tasks.clone();
        let definitions2 = Arc::clone(&self.definitions);
        let props2 = Arc::clone(&self.props);
        let queue_objects_create2 = Arc::clone(&queue_objects_create);
        let live_players2 = Arc::clone(&self.live_players);
        
        events.on_plugin("genericprops", "create_object", move |event: serde_json::Value| {
            debug!("plugin genericprops (create): Receive object message {:?}", event);
            // A player is created once the placement thread let it through (new players, and
            // the ones persistence sends back from an earlier session): the others wait there
            // for their apartment and for the server owning it to take players.
            if event["object_type"].as_str() == Some("player")
                && !new_player::take_admitted(event["object_uuid"].as_str().unwrap_or_default())
            {
                new_player::enqueue_returning(&event);
                return Ok(());
            }
            if let Err(e) = create::handle_object_create(
                                definitions2.clone(),
                                props2.clone(),
                                update_events2.clone(),
                                event.clone(),
                                handle2.clone(),
                                true,
                                queue_objects_create2.clone(),
                                live_players2.clone(),
                            )
                        {
                            error!("🎮 Failed to handle object update: {}", e);
                        }
        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let update_events3 = events.clone();
        let handle3 = tasks.clone();
        let definitions3 = Arc::clone(&self.definitions);
        let props3 = Arc::clone(&self.props);
        let queue_objects_create3 = Arc::clone(&queue_objects_create);
        let live_players3 = Arc::clone(&self.live_players);

        events.on_plugin("genericprops", "create_object_from_gameserver", move |event: serde_json::Value| {
            debug!("plugin genericprops (create from gameserver): Receive object message {:?}", event);
            if let Err(e) = create::handle_object_create(
                                definitions3.clone(),
                                props3.clone(),
                                update_events3.clone(),
                                event.clone(),
                                handle3.clone(),
                                false,
                                queue_objects_create3.clone(),
                                live_players3.clone(),
                            )
                        {
                            error!("🎮 Failed to handle object update: {}", e);
                        }
        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let delete_events = events.clone();
        let handle_delete = tasks.clone();
        let definitions_delete = Arc::clone(&self.definitions);
        let props_delete = Arc::clone(&self.props);

        events.on_plugin("genericprops", "delete_object", move |event: serde_json::Value| {
            debug!("plugin genericprops (delete): Receive object message {:?}", event);
            if let Err(e) = delete::handle_object_delete(
                                definitions_delete.clone(),
                                props_delete.clone(),
                                delete_events.clone(),
                                event.clone(),
                                handle_delete.clone()
                            )
                        {
                            error!("🎮 Failed to handle object delete: {}", e);
                        }
        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        // What one Godot server needs near what it simulates (crate::interest): ds_game_server
        // emits `genericprops:interest_query` (ds_common::events::InterestQuery) and awaits
        // `gameserver:interest_items {request_id, items}`.
        {
            let props = Arc::clone(&self.props);
            let definitions = Arc::clone(&self.definitions);
            let gorc_instances = context.events().get_gorc_instances().unwrap();
            let tasks_interest = tasks.clone();
            let interest_events = Arc::clone(&events);
            events.on_plugin("genericprops", "interest_query", move |event: serde_json::Value| {
                let query: ds_common::events::InterestQuery = match serde_json::from_value(event) {
                    Ok(query) => query,
                    Err(e) => {
                        error!("plugin genericprops (interest_query): unreadable query: {}", e);
                        return Ok(());
                    }
                };
                let props = Arc::clone(&props);
                let definitions = Arc::clone(&definitions);
                let gorc_instances = Arc::clone(&gorc_instances);
                let events = Arc::clone(&interest_events);
                tasks_interest.spawn(async move {
                    let started = std::time::Instant::now();
                    let items = interest::answer(&query, &props, &gorc_instances, &definitions).await;
                    info!("plugin genericprops (interest_query): {} point(s), {} uuid(s), {} held: {} item(s) in {:?}",
                        query.points.len(), query.uuids.len(), query.exclude.len(), items.len(), started.elapsed());
                    let answer = ds_common::events::InterestItems { request_id: query.request_id, items };
                    if let Err(e) = events.emit_plugin("gameserver", "interest_items", &answer).await {
                        error!("plugin genericprops (interest_query): failed to emit interest_items: {}", e);
                    }
                });
                Ok(())
            }).await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;
        }

        // What stands at a point of a planet, whoever simulates it (interest::locate):
        // ds_game_server emits `genericprops:locate_query` (ds_common::events::LocateQuery) and
        // awaits `gameserver:interest_items`, with the object or nothing.
        {
            let props = Arc::clone(&self.props);
            let gorc_instances = context.events().get_gorc_instances().unwrap();
            let tasks_locate = tasks.clone();
            let locate_events = Arc::clone(&events);
            events.on_plugin("genericprops", "locate_query", move |event: serde_json::Value| {
                let query: ds_common::events::LocateQuery = match serde_json::from_value(event) {
                    Ok(query) => query,
                    Err(e) => {
                        error!("plugin genericprops (locate_query): unreadable query: {}", e);
                        return Ok(());
                    }
                };
                let props = Arc::clone(&props);
                let gorc_instances = Arc::clone(&gorc_instances);
                let events = Arc::clone(&locate_events);
                tasks_locate.spawn(async move {
                    let items: Vec<_> = interest::locate(&query, &props, &gorc_instances).await.into_iter().collect();
                    let answer = ds_common::events::InterestItems { request_id: query.request_id, items };
                    if let Err(e) = events.emit_plugin("gameserver", "interest_items", &answer).await {
                        error!("plugin genericprops (locate_query): failed to emit interest_items: {}", e);
                    }
                });
                Ok(())
            }).await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;
        }

        // A Godot server creating an object under a STABLE uuid (a mining zone of a chunk, a
        // field's rocks, a building's fixtures...) while it does not hold everything around: one
        // that already exists must not be created again — the persistence service would replace
        // its row (a mined zone back to `generated: false`, an approved discovery name wiped). So
        // a create the server sends `if_absent` comes here first: a new object goes the plain way
        // (`create_object_from_gameserver`, persisted), an existing one is left untouched and its
        // current state is sent to the creator instead (`update_prop` to that server only).
        {
            let props = Arc::clone(&self.props);
            let gorc_instances = context.events().get_gorc_instances().unwrap();
            let tasks_absent = tasks.clone();
            let absent_events = Arc::clone(&events);
            events.on_plugin("genericprops", "create_object_if_absent", move |event: serde_json::Value| {
                let uuid = event["object_uuid"].as_str().unwrap_or_default().to_string();
                let source = event["_source_server"].as_str().unwrap_or_default().to_string();
                let exists = props.contains_key(&uuid);
                let gorc_instances = Arc::clone(&gorc_instances);
                let events = Arc::clone(&absent_events);
                tasks_absent.spawn(async move {
                    if !exists {
                        if let Err(e) = events.emit_plugin("genericprops", "create_object_from_gameserver", &event).await {
                            error!("plugin genericprops (create_object_if_absent): failed to create {}: {}", uuid, e);
                        }
                        return;
                    }
                    let Some(item) = world::full_item(&gorc_instances, &uuid).await else { return };
                    info!("plugin genericprops (create_object_if_absent): {} {} exists, its state goes back to {}",
                        item.object_type, uuid, source);
                    let mut update = serde_json::to_value(&item).unwrap_or_default();
                    update["_only_server"] = serde_json::Value::String(source);
                    if let Err(e) = events.emit_plugin("gameserverplugin", "update_prop", &update).await {
                        error!("plugin genericprops (create_object_if_absent): failed to send {} back: {}", uuid, e);
                    }
                });
                Ok(())
            }).await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;
        }

        let props = Arc::clone(&self.props);
        let gorc_instances = context.events().get_gorc_instances().unwrap();
        let handle_snapshot = tasks.clone();
        let snapshot_events = Arc::clone(&events);

        // Snapshot of every object: its flattened properties as JSON text, its world
        // (space / planet + local position) and the fields a mesh op reads
        // (ds_common::events::SnapshotItem). Request/response pair used
        // by ds_game_server's ServerManager to plan a split or a merge: it emits
        // `genericprops:get_objects_snapshot {request_id}` and awaits
        // `gameserver:objects_snapshot {request_id, items}`. With `uuids`, only those
        // objects (the players and vehicles of a hand-over, refreshed after its
        // warm-up: the whole world took ~2.5 s under load). With `zones`, only the
        // objects lying there, the world objects and the uuids of `also` (what one
        // server simulates): see world::snapshot.
        events.on_plugin("genericprops", "get_objects_snapshot", move |event: serde_json::Value| {
            let request_id = event.get("request_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let strings = |key: &str| -> Option<Vec<String>> {
                event.get(key).and_then(|v| v.as_array()).map(|values| {
                    values.iter().filter_map(|u| u.as_str().map(str::to_string)).collect()
                })
            };
            let only = strings("uuids");
            let scope = match event.get("zones").map(|zones| serde_json::from_value::<Vec<ds_common::zone::Zone>>(zones.clone())) {
                Some(Ok(zones)) => Some(world::SnapshotScope {
                    zones,
                    also: strings("also").unwrap_or_default().into_iter().collect(),
                }),
                Some(Err(e)) => {
                    error!("plugin genericprops (get_objects_snapshot): request {} has unreadable zones ({}): whole world", request_id, e);
                    None
                }
                None => None,
            };
            info!("plugin genericprops (get_objects_snapshot): request {} for {} props{}", request_id,
                only.as_ref().map_or(props.len(), |u| u.len()),
                scope.as_ref().map_or(String::new(), |s| format!(" in [{}]", ds_common::zone::zones_label(&s.zones))));

            let props = Arc::clone(&props);
            let gorc_instances = Arc::clone(&gorc_instances);
            let events = Arc::clone(&snapshot_events);

            handle_snapshot.spawn(async move {
                let started = std::time::Instant::now();
                // Keys first: iterating the DashMap holds a shard read lock, and the
                // loop awaits on GORC — any insert/remove of a prop on that shard
                // (a create, a player joining) would block its thread until then.
                let uuids: Vec<String> = match only {
                    Some(only) => only.into_iter().filter(|uuid| props.contains_key(uuid)).collect(),
                    None => props.iter().map(|entry| entry.key().clone()).collect(),
                };
                let items = world::snapshot(&gorc_instances, uuids, scope.as_ref()).await;

                info!("plugin genericprops (get_objects_snapshot): request {} answered with {} items in {:?}",
                    request_id, items.len(), started.elapsed());
                let answer = ds_common::events::ObjectsSnapshot { request_id, items };
                if let Err(e) = events.emit_plugin("gameserver", "objects_snapshot", &answer).await {
                    error!("plugin genericprops (get_objects_snapshot): failed to emit objects_snapshot: {}", e);
                }
            });

        Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;


    
        let events_player_move = Arc::clone(&events);
        let props_player_move = Arc::clone(&self.props);
        let handle_player_move = tasks.clone();
        // events
        //     .on_gorc_instance(
        //         // "GorcPlayer",
        //         "GorcGenericProps",
        //         0, // Channel 0: Critical movement data
        //         "move",
        //         move |gorc_event: GorcEvent, object_instance| {
        //             info!("🎮 PlayerPlugin: received GORC channel 0 (movement) event!");                    
        //             // Use the dedicated movement handler
        //             player_movement::handle_movement_request_sync(
        //                 gorc_event,
        //                 object_instance,
        //                 events_player_move.clone(),
        //             )
        //         }
        //     ).await
        //     .map_err(|e| PluginError::ExecutionError(e.to_string()))?;
        use std::sync::atomic::{AtomicU64, Ordering};
        static PLAYERMOVE_COUNTER: AtomicU64 = AtomicU64::new(0);
        
        events.on_plugin("genericprops", "playermove", move |event: serde_json::Value| {
            let count = PLAYERMOVE_COUNTER.fetch_add(1, Ordering::Relaxed);
            let player_uuid = event["object_uuid"].as_str().unwrap_or("unknown");
            debug!("🔄 PLAYERMOVE #{}: Received for player {}", count, player_uuid);
            
            let start = std::time::Instant::now();
            let result = player_movement::handle_movement_request_sync(
                event.clone(),
                props_player_move.clone(),
                events_player_move.clone(),
                handle_player_move.clone(),
            );
            let elapsed = start.elapsed();
            
            if elapsed.as_millis() > 10 {
                warn!("🔄 PLAYERMOVE #{}: Slow processing took {:?} for player {}", count, elapsed, player_uuid);
            }
            
            match &result {
                Ok(_) => debug!("🔄 PLAYERMOVE #{}: ✅ Completed in {:?} for player {}", count, elapsed, player_uuid),
                Err(e) => error!("🔄 PLAYERMOVE #{}: ❌ Failed: {} for player {}", count, e, player_uuid),
            }
            
            result.map(|_| ())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let props_player_remove = Arc::clone(&self.props);
        let handle_player_remove = tasks.clone();
        let events_core = Arc::clone(&events);
        let live_players_remove = Arc::clone(&self.live_players);
        events.on_core("player_disconnected", move |event: PlayerDisconnectedEvent| {
            let props_player_remove = Arc::clone(&props_player_remove);
            let events_core = Arc::clone(&events_core);
            let live_players_remove = Arc::clone(&live_players_remove);
            let event = event.clone();
            // Mark the player dead synchronously, before the spawned cleanup runs: any
            // GORC object registered in the meantime must not pick them up as a
            // subscriber (see handlers::create::handle_object_create).
            live_players_remove.remove(&event.player_id);
            handle_player_remove.spawn(async move {
                // Remove player from props and get their GORC object ID
                if let Some((_, gorc_id)) = props_player_remove.remove(&event.player_id.to_string()) {
                    debug!("🎮 GORC: ✅ Player {} disconnected and unregistered (GORC ID {:?})", 
                        event.player_id, gorc_id);
                } else {
                    // This could happen if the player was never successfully registered
                    error!("🎮 GORC: Player {} disconnected but was not in props", event.player_id);
                }

                // Send GORC object info to client on channel 0
                let gorc_id = match GorcObjectId::from_str(event.player_id.to_string().as_str()) {
                    Ok(id) => id,
                    Err(e) => {
                        error!("🎮 GORC: ❌ Failed to parse player ID as GORC ID: {}", e);
                        return Ok(());
                    }
                };
                if let Err(e) = events_core.emit_gorc_instance_packed(
                    gorc_id,
                    0, // Channel 0 for critical info
                    "gorc_zone_exit",
                    // DynValue: the JSON object for JSON clients, carried as is by bitcode.
                    &ds_protocol::DynValue::from(&serde_json::json!({})),
                    horizon_event_system::Dest::Client,
                    None,
                ).await {
                    error!("🎮 GORC: ❌ Failed to send GORC info to client: {}", e);
                } else {
                    println!("🎮 GORC: ✅ Sent GORC zone exit info to client");
                }

                // Verify GORC instances manager is available
                let Some(gorc_instances) = events_core.get_gorc_instances() else {
                    error!("🎮 GORC: ❌ No GORC instances manager available for diconnect player");
                    return Ok(()); // Not a fatal error, just log and continue
                };

                // Where it was, for persistence, before its instance is gone.
                player_state::save(&events_core, &gorc_instances, &event.player_id.to_string(), gorc_id).await;

                gorc_instances.remove_player(event.player_id).await;
                gorc_instances.unregister_object(gorc_id).await;
                children::forget(&event.player_id.to_string());

                // TODO create real delete event for servers
                let mut prop_properties = HashMap::new();
                prop_properties.insert("_global_position".to_string(), serde_json::to_value(Vec3::new(1000000000000.0, 1000000000000.0, 1000000000000.0)).unwrap_or(Value::Null));
                let item = GenericPropsRequest  {
                    object_type: "player".to_string(),
                    object_uuid: event.player_id.to_string(),
                    object_data: serde_json::to_value(&prop_properties).unwrap_or(Value::Null),
                    broadcast_only: None,
                };

                // loop on all props and check if zone match
                // then return the list of objects found to the gameserver that requested it
                events_core.emit_plugin(
                    "gameserverplugin",
                    "player_quit",
                    &json!({
                        "item": item,
                    }),
                ).await.unwrap();
                // End of the TODO block

                Ok::<(), PluginError>(())
            });

            Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let handle_items_chunk = tasks.clone();
        let definitions_items_chunk = Arc::clone(&self.definitions);
        let props_items_chunk = Arc::clone(&self.props);
        let queue_objects_create_items_chunk = Arc::clone(&queue_objects_create);
        let live_players_items_chunk = Arc::clone(&self.live_players);
        let events_items_chunk = Arc::clone(&events);
        events.on_plugin("genericprops", "items_chunk", move |event: PersistenceItemsChunkPayloadEvent| {
            debug!("plugin genericprops (items_chunk): Receive items chunk message with {} items", event.items.len());

            for item in event.items {
                if matches!(item.object_type.as_str(), "planet" | "player" | "star" | "weather_system") {
                    debug!("plugin genericprops (items_chunk): skipping object_type '{}'", item.object_type);
                    continue;
                }

                let item_value = match serde_json::to_value(&item) {
                    Ok(v) => v,
                    Err(e) => {
                        error!("plugin genericprops (items_chunk): failed to serialize item: {}", e);
                        continue;
                    }
                };

                if let Err(e) = create::handle_object_create(
                    definitions_items_chunk.clone(),
                    props_items_chunk.clone(),
                    events_items_chunk.clone(),
                    item_value,
                    handle_items_chunk.clone(),
                    true,
                    queue_objects_create_items_chunk.clone(),
                    live_players_items_chunk.clone(),
                ) {
                    error!("plugin genericprops (items_chunk): failed to create object: {}", e);
                }
            }

            Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        let handle_items_end = tasks.clone();
        let events_items_end = Arc::clone(&events);
        let gorc_instances_items_end = context.events().get_gorc_instances().unwrap();
        let definitions_items_end = Arc::clone(&self.definitions);
        let props_items_end = Arc::clone(&self.props);
        let queue_objects_create_items_end = Arc::clone(&queue_objects_create);
        events.on_plugin("genericprops", "items_end", move |event: PersistenceItemsEndPayloadEvent| {
            debug!("plugin genericprops (items_end): Receive items end message {:?}", event);

            let events = Arc::clone(&events_items_end);
            let gorc_instances = Arc::clone(&gorc_instances_items_end);
            let definitions = Arc::clone(&definitions_items_end);
            let props = Arc::clone(&props_items_end);
            let queue_objects_create = Arc::clone(&queue_objects_create_items_end);
            let handle_for_create = handle_items_end.clone();

            handle_items_end.spawn(async move {
                // Locate startup_items.json relative to the working directory.
                let json_paths = ["ds_genericprops/startup_items.json", "startup_items.json"];
                let raw = json_paths.iter()
                    .find_map(|p| fs::read_to_string(p).ok());

                let raw = match raw {
                    Some(r) => r,
                    None => {
                        error!("plugin genericprops: startup_items.json not found");
                        return Ok::<(), PluginError>(());
                    }
                };

                let items: Vec<serde_json::Value> = match serde_json::from_str(&raw) {
                    Ok(v) => v,
                    Err(e) => {
                        error!("plugin genericprops: failed to parse startup_items.json: {}", e);
                        return Ok::<(), PluginError>(());
                    }
                };

                // Check if startup items have already been imported by testing the first
                // item that carries a non-null UUID against the live GORC instance registry.
                if let Some(first_with_uuid) = items.iter().find(|item| {
                    item["object_uuid"].as_str().map_or(false, |s| !s.is_empty())
                }) {
                    if let Some(uuid_str) = first_with_uuid["object_uuid"].as_str() {
                        if let Ok(gorc_id) = GorcObjectId::from_str(uuid_str) {
                            if gorc_instances.get_object_type(gorc_id).await.is_some() {
                                debug!(
                                    "plugin genericprops (items_end): startup items already imported (found UUID {}), skipping",
                                    uuid_str
                                );
                                return Ok::<(), PluginError>(());
                            }
                        }
                    }
                }

                // Build planet name→uuid map from already-registered GORC objects (planets
                // loaded from persistence in a previous run will be found here).
                let mut planet_name_to_uuid: HashMap<String, String> = HashMap::new();
                for gorc_id in gorc_instances.get_objects_by_type("planet").await {
                    if let Some(mut instance) = gorc_instances.get_object(gorc_id).await {
                        if let Some(gp) = instance.get_object_mut::<GenericProps>() {
                            // The name field lives inside the channel-ordered data map.
                            let name_opt = gp.data.values()
                                .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
                                .next()
                                .map(str::to_string);
                            if let Some(name) = name_opt {
                                planet_name_to_uuid.insert(name, gp.uuid.clone());
                            }
                        }
                    }
                }

                // Second pass: resolve parent_id and emit create_object for each item.
                for mut item in items {
                    // Generate UUID if null or empty.
                    if item["object_uuid"].is_null()
                        || item["object_uuid"].as_str().map_or(true, str::is_empty)
                    {
                        item["object_uuid"] =
                            serde_json::Value::String(uuid::Uuid::new_v4().to_string());
                    }

                    // Resolve _planet_<name> parent_id.
                    // parent_id can be null, missing, or empty — skip all those cases.
                    if let Some(parent_id) = item["object_data"]["parent_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                    {
                        if let Some(planet_name) = parent_id.strip_prefix("_planet_") {
                            match planet_name_to_uuid.get(planet_name) {
                                Some(planet_uuid) => {
                                    item["object_data"]["parent_id"] =
                                        serde_json::Value::String(planet_uuid.clone());
                                }
                                None => {
                                    warn!(
                                        "plugin genericprops: could not resolve parent planet '{}' for item {:?}",
                                        planet_name, item["object_data"]["name"]
                                    );
                                }
                            }
                        }
                    }

                    debug!(
                        "plugin genericprops (items_end): creating object {:?}",
                        item["object_uuid"]
                    );
                    events.emit_plugin(
                        "genericprops",
                        "create_object",
                        &item,
                    ).await.unwrap_or_else(|e| {
                        error!(
                            "plugin genericprops (items_end): failed to emit create_object event: {}",
                            e
                        );
                    });
                }
                Ok(())
            });

            Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;
        
        // Load of the Godot servers, from ds_game_server every 5 s: where new players go.
        events.on_plugin("genericprops", "servers_load", move |event: serde_json::Value| {
            match serde_json::from_value::<ds_common::mesh_load::PoolLoad>(event) {
                Ok(load) => {
                    handlers::mesh_load::set(load);
                    new_player::load_updated();
                }
                Err(e) => warn!("plugin genericprops (servers_load): unreadable load: {}", e),
            }
            Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        // Queued for the placement thread (new_player::start_placement): a player waiting for its
        // apartment is no luminal task re-polled forever.
        new_player::start_placement(Arc::clone(&events));
        events.on_plugin("genericprops", "new_player", move |event: serde_json::Value| {
            debug!("plugin genericprops (new_player): Receive new player message {:?}", event);
            new_player::enqueue_new_player(&event);
            Ok(())
        }).await
        .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        // let gorc_instances = context.events().get_gorc_instances().unwrap();
        // let handle_out_of_zone = tasks.clone();
        // let events_out_of_zone = Arc::clone(&events);
        // events.on_plugin("genericprops", "player_out_of_zone", move |event: serde_json::Value| {
        //     info!("plugin genericprops (player_out_of_zone): Receive object message {:?}", event);

        //     let gorc_instances = Arc::clone(&gorc_instances);
        //     let events = Arc::clone(&events_out_of_zone);

        //     handle_out_of_zone.spawn(async move {
        //         let prop_uuid_string = event["object_data"]["player_uuid"].as_str().unwrap_or_default();
        //         let mut prop_properties = HashMap::new();
        //         let mut object_type = String::new();
        //         let global_position = gorc_instances.get_object_position(GorcObjectId::from_str(prop_uuid_string).unwrap()).await;
        //         if let Some(mut object_instance) = gorc_instances.get_object(GorcObjectId::from_str(prop_uuid_string).unwrap()).await {
        //             if let Some(generic_props) = object_instance.get_object_mut::<GenericProps>() {
        //                 object_type = generic_props.object_def.name.clone();
        //                 for properties in generic_props.data.values() {
        //                     match properties {
        //                         Value::Null => warn!("property null"),
        //                         Value::Object(map) => {
        //                             for(key, value) in map.iter() {
        //                                 prop_properties.insert(key.to_string(), value.clone());
        //                             }
        //                         },
        //                         _ => warn!("no properties"),
        //                     }
        //                 }
        //                 prop_properties.insert("_global_position".to_string(), serde_json::to_value(&generic_props.global_position).unwrap_or(Value::Null));
        //             }
        //         }
        //         debug!("plugin genericprops (get_objects_on_zone): Found prop uuid {:?} with properties {:?}", prop_uuid_string, prop_properties);
        //         let item = GenericPropsRequest  {
        //             object_type: object_type,
        //             object_uuid: prop_uuid_string.to_string(),
        //             object_data: serde_json::to_value(&prop_properties).unwrap_or(Value::Null),
        //         };

        //         // loop on all props and check if zone match
        //         // then return the list of objects found to the gameserver that requested it
        //         events.emit_plugin(
        //             "gameserverplugin",
        //             "player_out_of_zone",
        //             &json!({
        //                 "server_uuid": event["object_data"]["server_uuid"].as_str().unwrap_or_default(),
        //                 "item": item,
        //                 "global_position": global_position,
        //             }),
        //         ).await.unwrap();
        //     });

        //     Ok(())
        // }).await
        // .map_err(|e| PluginError::ExecutionError(e.to_string()))?;

        // Channel payloads are queued rather than emitted, and delivered from
        // here at the rate each recipient's distance earns it. Started last so
        // the loop only comes up once every handler that feeds it is live.
        let lod_workers = ds_common::config::Config::new("ds_genericprops")
            .get_value("lod_workers")
            .and_then(|v| v.as_integer())
            .map_or(lod::DEFAULT_WORKERS, |v| v.max(1) as usize);
        lod::start(Arc::clone(&events), Arc::clone(&self.definitions), lod_workers);
        // Free memory back to the system: glibc keeps it otherwise (see memtrim).
        memtrim::start();

        debug!("🎮 GenericPropsPlugin: handler registered");
        Ok(())
    }
							
	async fn register_gorc_handler(
        &self,
        events: Arc<EventSystem>,
        luminal_handle: luminal::Handle,
		channel: u8
    ) -> Result<(), PluginError> {
        debug!("🎮 GenericPropsPlugin: Registering GORC channel {} (movement) handler", channel);
		
		let events_update = Arc::clone(&events);
        let luminal_handle = luminal_handle.clone();
        events
            .on_gorc_client(
                luminal_handle.clone(),
                "GorcGenericProps",
                channel,
                "update",
                move |gorc_event, client_player, connection, object_instance| {
                    // Use the dedicated movement handler
                    update::handle_client_update_request(
                        gorc_event,
                        client_player,
                        connection,
                        object_instance,
                        events_update.clone(),
                        luminal_handle.clone(),
                    )
                }
            ).await
            .map_err(|e| PluginError::ExecutionError(e.to_string()))?;


		debug!("🎮 GenericPropsPlugin: GORC channel {} handler registered", channel);
        Ok(())
    }
	
}

// Create the plugin using our macro - zero unsafe code!
create_simple_plugin!(GenericPropsPlugin);
