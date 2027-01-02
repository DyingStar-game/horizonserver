use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use futures::future::BoxFuture;
use horizon_event_system::{EventSystem, GorcInstanceManager, GorcObject, GorcObjectId, PlayerId, EventError, Vec3};
use tracing::{debug, info, warn, error};
use tokio::sync::RwLock;

use ds_common::events::GenericPropsRequest;
use crate::objectdefinition::ObjectDefinition;
use crate::genericprops::GenericProps;
use crate::handlers::{new_player, world};
use crate::streaming::Objects;

/// An object to create.
#[derive(Debug, Clone)]
pub struct Create {
	pub request: GenericPropsRequest,
	/// Sent to the Godot servers as well. Not what is read from persistence on demand: a server
	/// gets it with what surrounds its points (crate::interest).
	pub to_godot: bool,
	/// The Godot server that created it, when one did: it has it already, the others are sent it.
	pub source_server: Option<String>,
}

/// A create waiting for its parent.
#[derive(Debug)]
pub struct Waiting {
	pub since: Instant,
	pub create: Create,
}

/// Creates waiting for their parent, by parent uuid. Every create used to scan the
/// whole queue, cloning and parsing each waiting create, under the write lock: 4 031
/// children waited at a preprod start (2026-11-03), whose world took 12 minutes to load
/// on 37 busy cores.
pub type PendingChildren = Arc<RwLock<HashMap<String, Vec<Waiting>>>>;

/// Holds `create` until `parent_uuid` is created. A child queued again replaces its
/// earlier create.
async fn wait_for_parent(queue: &PendingChildren, parent_uuid: &str, create: Create) {
	let mut queue = queue.write().await;
	let waiting = queue.entry(parent_uuid.to_string()).or_default();
	let create = Waiting { since: Instant::now(), create };
	match waiting.iter().position(|queued| queued.create.request.object_uuid == create.create.request.object_uuid) {
		Some(index) => waiting[index] = create,
		None => waiting.push(create),
	}
}

/// Takes the create of `child_uuid` back from the queue. None when its parent took it.
async fn wait_no_more(queue: &PendingChildren, parent_uuid: &str, child_uuid: &str) -> Option<Create> {
	let mut queue = queue.write().await;
	let waiting = queue.get_mut(parent_uuid)?;
	let index = waiting.iter().position(|queued| queued.create.request.object_uuid == child_uuid)?;
	let create = waiting.swap_remove(index).create;
	if waiting.is_empty() {
		queue.remove(parent_uuid);
	}
	Some(create)
}

/// The parent `data` names, when its type has one (see `GenericProps::parent_id`).
fn parent_in(definition: &ObjectDefinition, data: &serde_json::Value) -> Option<String> {
	definition.index.get("parent_id")?;
	data["parent_id"].as_str().filter(|parent| !parent.is_empty()).map(str::to_string)
}

/// Whether an object cannot be a parent yet. Horizon registers an object, then its position: a
/// child created in between stood at the origin of the universe.
async fn is_missing(gorc: &GorcInstanceManager, uuid: &str) -> bool {
	match GorcObjectId::from_str(uuid) {
		Ok(gorc_id) => gorc.get_object_type(gorc_id).await.is_none() || gorc.get_object_position(gorc_id).await.is_none(),
		Err(_) => false, // nothing to wait for: placed without it
	}
}

/// A create event, done by a task of its own. `to_godot`: see `Create`; the server it comes from
/// is its `_source_server`.
pub fn handle_object_create(
		objects: &Arc<Objects>,
		event: serde_json::Value,
		to_godot: bool,
	) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
		let source_server = event["_source_server"].as_str().map(str::to_string);
		let request = serde_json::from_value::<GenericPropsRequest>(event)
		.map_err(|e| {
			error!("🚀 Plugin: ❌ Failed to parse GenericPropsRequest: {}", e);
			EventError::HandlerExecution("Invalid create request format".to_string())
		})?;

		debug!("🎮 GenericPropsPlugin: Handling object create {:?}", request);
		objects.note_created(&request.object_uuid);
		objects.tasks.spawn(create(Arc::clone(objects), Create { request, to_godot, source_server }));
		Ok(())
	}

/// Creates an object, then those that waited for it: all are in memory when it returns. Nothing
/// when it is there already. (Boxed: a player's create reads what they stand in, which creates.)
pub fn create(objects: Arc<Objects>, create: Create) -> BoxFuture<'static, ()> {
	Box::pin(async move {
		let mut to_create = VecDeque::from([create]);
		while let Some(mut create) = to_create.pop_front() {
			if create.request.object_uuid.is_empty() {
				create.request.object_uuid = uuid::Uuid::new_v4().to_string();
			}
			let uuid = create.request.object_uuid.clone();
			let created = create_one(&objects, create).await;
			// What changed in it while it was not in memory.
			Arc::clone(&objects).catch_up(uuid.clone()).await;
			if !created {
				continue;
			}
			let waited = objects.waiting.write().await.remove(&uuid).unwrap_or_default();
			if !waited.is_empty() {
				debug!("[QUEUE] {} queued child(ren) of {} created now", waited.len(), uuid);
			}
			to_create.extend(waited.into_iter().map(|waiting| waiting.create));
			if objects.was_deleted(&uuid) {
				objects.remove(&uuid).await; // meanwhile
			}
		}
	})
}

/// False when it is not created here: there already, or waiting for its parent.
async fn create_one(objects: &Arc<Objects>, create: Create) -> bool {
	let gorc_instances = &objects.gorc;
	let uuid = create.request.object_uuid.clone();
	let Some(mut claim) = objects.claim(&uuid) else { return false };
	if objects.props.contains_key(&uuid) {
		return false;
	}
	// The definition of its type (json files of the folder ds_genericprops/props).
	let Some(definition) = objects.definitions.get(&create.request.object_type).map(|d| d.clone()) else {
		error!("🎮 GORC: ❌ Object definition not found for type: {}", create.request.object_type);
		return false;
	};
	let is_player = create.request.object_type == "player";
	// The position from attributes or default to (0,0,0), local to its parent
	let position = definition.get_position(&create.request.object_data);
	let parent_id = parent_in(&definition, &create.request.object_data);

	if is_player && objects.on_demand() {
		objects.prepare_player(parent_id.as_deref(), position).await;
		if !new_player::player_connected(&objects.events, &uuid).await {
			info!("🎮 genericprops: player {} left while what surrounds them was read", uuid);
			return false;
		}
	}

	let mut create = create;
	if let Some(parent) = &parent_id {
		while is_missing(gorc_instances, parent).await {
			warn!("🚀 GORC: ⚠️ Parent object {} for child {} not found in GORC instances during creation", parent, uuid);
			// Not claimed while it waits: who creates the parent creates this one next, at once.
			drop(claim);
			wait_for_parent(&objects.waiting, parent, create).await;
			if is_missing(gorc_instances, parent).await {
				return false;
			}
			// Created in between, maybe too early to have seen this one waiting.
			match wait_no_more(&objects.waiting, parent, &uuid).await {
				Some(back) => create = back,
				None => return false,
			}
			match objects.claim(&uuid) {
				Some(again) if !objects.props.contains_key(&uuid) => claim = again,
				_ => return false,
			}
		}
	}
	let Create { request, to_godot, source_server } = create;

	let mut obj = GenericProps::new(definition, request.object_data.clone(), uuid.clone());
	obj.global_position = global_position_of(gorc_instances, parent_id.as_deref(), position, &uuid).await;
	debug!("Creating object {} at global position {:?}", uuid, obj.global_position);

	let player_id = is_player.then(|| PlayerId::from_str(&uuid).unwrap_or_else(|_| PlayerId::new()));
	if let Some(player_id) = player_id {
		// Record the player as live BEFORE add_player, so that an object
		// registered concurrently never prunes them as a ghost.
		objects.live_players.insert(player_id);
		gorc_instances.add_player(player_id, obj.global_position).await;
		debug!("🎮 GORC: ✅ Player {} added to spatial tracking BEFORE object registration", player_id);
	}

	objects.learn_body(&request.object_type, &uuid);
	let global_position = obj.position();
	let gorc_id = gorc_instances.register_object_with_uuid(obj, global_position, GorcObjectId::from_str(&uuid).ok()).await;
	debug!("🚀 GORC: object {} registered with id {} at {:?}", uuid, gorc_id, global_position);
	objects.props.insert(uuid.clone(), gorc_id);
	if request.object_type == "spawnbuilding" {
		// Habs of a village: the players waiting for an apartment look again.
		new_player::habs_arrived();
	}
	if is_player {
		// A player back within the LOD idle retention reuses its id: start its
		// delivery streams over rather than inherit the last session's.
		crate::lod::forget_object(gorc_id);
	}
	let pruned = gorc_instances.with_object_mut(gorc_id, |instance| {
		// Drop subscribers that are no longer connected.
		//
		// `register_object_with_uuid` subscribes every player found in GORC's
		// `player_positions` map without checking that they are still connected
		// (Horizon: gorc/instance.rs, "Pre-calculate subscriptions"), and
		// `update_player_position` re-inserts a player into that map with no such
		// check either. So a movement event still in flight when a player
		// disconnects resurrects them there, `remove_player` has already run and
		// never runs again, and from then on EVERY newly registered object
		// re-subscribes the dead player and replicates to them forever — observed
		// on preprod as ~30 failed sends/s per ghost, 13 CPU cores burnt and the
		// live clients' message channels overflowing ("Message channel full").
		let mut pruned = 0usize;
		for subscribers in instance.subscribers.values_mut() {
			let before = subscribers.len();
			subscribers.retain(|player_id| objects.live_players.contains(player_id));
			pruned += before - subscribers.len();
		}
		let mut zones = Vec::new();
		if let Some(object) = instance.get_object::<GenericProps>() {
			objects.file(object);
			zones.extend(object.object_def.channels.iter().map(|channel| channel.zone));
		}
		for zone in zones {
			instance.mark_needs_update(zone);
		}
		pruned
	}).await;
	let Some(pruned) = pruned else {
		objects.props.remove(&uuid); // deleted in between
		return true;
	};
	if pruned > 0 {
		debug!("🎮 GORC: pruned {} stale subscriber(s) from newly registered object {}", pruned, gorc_id);
	}

	if let Some(player_id) = player_id {
		present_player(objects, gorc_id, player_id, &request, position, parent_id, global_position).await;
		if objects.on_demand() {
			// What they were given while away may be in memory: it comes back with the rest, for their
			// Godot server to be sent all of it.
			objects.player_left(&uuid).await;
			objects.tasks.spawn(Arc::clone(objects).bring_carried(uuid));
		}
		// Players are already forwarded to the game server by the
		// `plugingameserver:new_player` emit above (spawn_player), whose payload
		// carries `_global_position`. Emitting `spawn_object` for them as well makes
		// the Godot server create the player a second time from a payload without
		// `_global_position`, which drops the first instance
		// ("Player reconnecting, removing stale instance").
		return true;
	}

	// notifiy to send gorc_zone_enter
	let _ = objects.events.notify_players_for_new_gorc_object(gorc_id).await;
	// A prop a Godot server created (a village's habs) lives on the server owning
	// its own position, which may not be its creator: sent on to every server but
	// the creator, ds_game_server keeps the one whose zones hold it. Without it,
	// players given an apartment in a hab across a zone border landed on a server
	// without the hab ("parent_id not found", preprod 2026-10-20).
	if to_godot || source_server.is_some() {
		// Send to ds_game_server to spawn in game world. A copy carries the
		// object's world + global position (Horizon-internal keys, stripped
		// before the Godot wire); the persisted event stays untouched.
		let mut spawn_event = serde_json::to_value(&request).unwrap_or_default();
		if let (false, Some(source)) = (to_godot, source_server) {
			spawn_event["_except_server"] = serde_json::Value::String(source);
		}
		let object_world = world::resolve_world(gorc_instances, position, parent_id).await;
		world::inject_global_position(&mut spawn_event["object_data"], global_position);
		world::inject_world(&mut spawn_event["object_data"], &object_world);
		if let Err(e) = objects.events.emit_plugin("gameserverplugin", "spawn_object", &spawn_event).await {
			error!("🚀 Plugin: ❌ Failed to emit generic prop to DsGameServerPlugin: {}", e);
		} else {
			debug!("🚀 Plugin: ✅ Emitted generic prop to DsGameServerPlugin for object {}", uuid);
		}
	}
	true
}

/// Where an object standing at `position` in `parent` is, in universe coordinates: turned by the
/// parent's frame, as Godot places it (see crate::frame).
async fn global_position_of(gorc: &GorcInstanceManager, parent: Option<&str>, position: Vec3, uuid: &str) -> Vec3 {
	let Some(parent) = parent else { return position };
	let Ok(parent_gorc_id) = GorcObjectId::from_str(parent) else {
		error!("🚀 GORC: ❌ Invalid parent GORC ID for child {}", uuid);
		return position;
	};
	match gorc.get_object_position(parent_gorc_id).await {
		Some(parent_position) => {
			let parent_basis = crate::frame::global_basis_of(gorc, parent).await;
			crate::frame::compose(parent_position, &parent_basis, position)
		}
		None => {
			error!("🚀 GORC: ❌ Parent object {} position not found for child {} - using local position as fallback", parent, uuid);
			position
		}
	}
}

/// A player's object was registered: shows it, subscribes them to what surrounds them, and hands
/// them to the Godot server of the place.
async fn present_player(
	objects: &Arc<Objects>,
	gorc_id: GorcObjectId,
	player_id: PlayerId,
	request: &GenericPropsRequest,
	position: Vec3,
	parent_id: Option<String>,
	global_position: Vec3,
) {
	let events = &objects.events;
	// Send GORC object info to client on channel 0 (player's own object)
	if let Err(e) = announce_new_player(events, gorc_id, &request.object_data).await {
		error!("🎮 GORC: ❌ Failed to send GORC info to client: {}", e);
	} else {
		debug!("🎮 GORC: ✅ Sent GORC object info to client: {}", &request.object_data);
	}

	// CRITICAL: Subscribe the new player to all existing objects they're within range of
	// This detects zones for planets, cities, etc. that existed before the player connected
	if let Err(e) = events.subscribe_player_to_existing_objects(player_id, global_position).await {
		error!("🎮 GORC: ❌ Failed to subscribe player to existing objects: {}", e);
	} else {
		debug!("🎮 GORC: ✅ Player {} subscribed to existing objects successfully", request.object_uuid);
	}

	// now send player data to the game server, with its world
	// (space / planet + local position) so ds_game_server can pick
	// the Godot server owning that zone.
	let mut event_with_position = serde_json::to_value(request).unwrap_or_default();
	let object_world = world::resolve_player_world(&objects.gorc, position, parent_id).await;
	world::inject_global_position(&mut event_with_position["object_data"], global_position);
	world::inject_world(&mut event_with_position["object_data"], &object_world);

	info!("🎮 genericprops: EMIT plugingameserver:new_player uuid={:?} global_position=({}, {}, {})",
		request.object_uuid, global_position.x, global_position.y, global_position.z);
	if let Err(e) = events.emit_plugin("plugingameserver", "new_player", &event_with_position).await {
		error!("Failed to emit plugin event to player plugin: {}", e);
	}
}

/// Shows a new player's object to the subscribers of its channel 0: the player itself,
/// and the players already around.
///
/// A JSON client gets the GORC event `gorc_zone_enter` it has always got, which names
/// the object. A bitcode client gets a `ZoneEnter` frame instead: it learns an object's
/// handle only there, so the same event as a GORC frame named a handle it had never
/// seen, waited for that zone entry in vain and was dropped — the player never spawned
/// (7002).
async fn announce_new_player(
	events: &EventSystem,
	gorc_id: GorcObjectId,
	object_data: &serde_json::Value,
) -> Result<(), String> {
	use horizon_event_system::protocol::{bitcode, encode_server, json, ServerFrame};
	use horizon_event_system::{Format, Outbound};

	let gorc_instances = events.get_gorc_instances().ok_or("no GORC instances manager")?;
	let sender = events.get_client_response_sender().ok_or("no client response sender")?;
	let instance = gorc_instances
		.get_object(gorc_id)
		.await
		.ok_or_else(|| format!("object instance {} not found", gorc_id))?;
	let subscribers = instance.get_subscribers(0);
	if subscribers.is_empty() {
		return Ok(());
	}

	let object_id = gorc_id.to_string();
	let json_frame: bytes::Bytes = serde_json::to_vec(&json::GorcEvent {
		channel: 0,
		data: object_data,
		event_type: "gorc_zone_enter",
		object_id: object_id.clone(),
		object_type: &instance.type_name,
		player_id: object_id,
		seq: None,
		timestamp: horizon_event_system::utils::current_timestamp(),
	})
	.map_err(|e| e.to_string())?
	.into();
	let bitcode_frame = gorc_instances.object_handle(gorc_id).map(|handle| {
		encode_server(&ServerFrame::ZoneEnter {
			handle,
			object_id: *gorc_id.0.as_bytes(),
			object_type: instance.type_name.clone(),
			channel: 0,
			zone_data: bitcode::encode(&crate::genericprops::prop_state(object_data)),
		})
	});

	for player_id in subscribers {
		let format = sender.connection_profile(player_id).await.map(|profile| profile.format).unwrap_or_default();
		let frame = match format {
			Format::Json => json_frame.clone(),
			Format::Bitcode => match &bitcode_frame {
				Some(frame) => frame.clone(),
				None => {
					warn!("🎮 GORC: player object {} has no wire handle, not shown to bitcode player {}", gorc_id, player_id);
					continue;
				}
			},
		};
		if let Err(e) = sender.send_frame(player_id, Outbound::reliable(frame)).await {
			debug!("🎮 GORC: player object {} not shown to player {}: {}", gorc_id, player_id, e);
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn create_of(uuid: &str, version: i32) -> Create {
		let request = serde_json::from_value(json!({"object_type": "crate", "object_uuid": uuid, "object_data": {"v": version}})).unwrap();
		Create { request, to_godot: false, source_server: None }
	}

	#[tokio::test]
	async fn children_wait_by_parent_and_a_requeue_replaces() {
		let queue: PendingChildren = Default::default();
		wait_for_parent(&queue, "hab", create_of("crate-1", 1)).await;
		wait_for_parent(&queue, "hab", create_of("crate-2", 1)).await;
		wait_for_parent(&queue, "hab", create_of("crate-1", 2)).await;
		wait_for_parent(&queue, "other", create_of("crate-3", 1)).await;

		let back = wait_no_more(&queue, "other", "crate-3").await.expect("still waiting");
		assert_eq!(back.request.object_uuid, "crate-3");
		assert!(wait_no_more(&queue, "other", "crate-3").await.is_none(), "taken once");

		let children = queue.write().await.remove("hab").unwrap();
		assert_eq!(children.len(), 2);
		assert_eq!(children[0].create.request.object_data["v"], 2, "queued again: the latest create");
		assert!(queue.read().await.is_empty(), "nothing left behind for a parent nobody waits for");
	}
}
