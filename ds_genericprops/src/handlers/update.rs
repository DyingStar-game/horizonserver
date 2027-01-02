use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use horizon_event_system::{
    EventSystem, PlayerId, GorcEvent, GorcObject, GorcObjectId, ClientConnectionRef, ObjectInstance,
    EventError,
};
use luminal::Handle;
use tracing::{debug, info, error, warn};
use serde_json;
use dashmap::DashMap;

use crate::events::GenericPropsGORCUpdateRequest;
use ds_common::events::GenericPropsRequest;
use crate::genericprops::GenericProps;
use crate::handlers::world;
use crate::streaming::Objects;

pub fn handle_client_update_request(
    gorc_event: GorcEvent,
    _client_player: PlayerId,
    _connection: ClientConnectionRef,
    object_instance: &mut ObjectInstance,
    _events: Arc<EventSystem>,
	_luminal_handle: Handle,
) -> Result<(), EventError> {
	
	// The payload is JSON or bitcode, as the client's listener speaks.
    let request = horizon_event_system::protocol::payload::decode_packed::<ds_protocol::PropUpdateRequest>(
        gorc_event.format,
        &gorc_event.data,
    )
    .map_err(|e| {
        error!("🚀 GORC: ❌ Failed to parse {} update request: {}", gorc_event.format, e);
        EventError::HandlerExecution("Invalid update request format".to_string())
    })?;
    let req_data = GenericPropsGORCUpdateRequest {
        object_uuid: request.object_uuid,
        new_data: request.new_data.to_value().map_err(|e| {
            error!("🚀 GORC: ❌ Malformed update request data: {}", e);
            EventError::HandlerExecution("Invalid update request format".to_string())
        })?,
        channel: request.channel,
    };
    
    let object_type = object_instance.type_name.clone();

    // Update the object instance directly (this is the authoritative update)
    object_instance.get_object_mut::<GenericProps>().expect("TODO").update(req_data.new_data.clone());

    // Queueing is synchronous and cheap, so no task is spawned: the delivery
    // loop decides who gets this payload and how often.
    broadcast_object_update(&gorc_event.object_id, &object_type, &req_data);
    Ok(())
}

/// Hand a channel payload to the rate-limited delivery loop.
///
/// Replaces a direct `emit_gorc_instance(..., Dest::Client)`: subscribers close
/// to the object are served at the channel's full rate, distant ones at the
/// slower rate their `lod` tier allows. The server-side (`Dest::Server`) half of
/// `emit_gorc_instance` is not lost here — this path only ever used
/// `Dest::Client`, and no `on_gorc_instance` handler is registered anywhere.
fn broadcast_object_update(
    object_id_str: &str,
    object_type: &str,
    update_data: &GenericPropsGORCUpdateRequest,
) {
    if let Ok(gorc_id) = GorcObjectId::from_str(object_id_str) {
        crate::lod::queue(
            gorc_id,
            update_data.channel,
            object_type,
            "gorc_info",
            &serde_json::json!(&update_data),
        );
    } else {
        error!("🚀 GORC: ❌ Invalid GORC object ID format: {}", object_id_str);
    }
}

/// The payload of a game server update without the `type` key its envelope carries: Godot sends
/// every entry of props/update_object as `{"uuid", "type": <prop type>, ...}`, and a prop whose def
/// whitelists a property of that name (poi_village: "mining" / "factory") had it overwritten with
/// "poi_village" by the first update of the village (its is_spawned, its ground snap). The new
/// player logic then no longer saw it as a mining village, orphaned its habs, and woke two new
/// villages for every player (minikube, 2026-10-05). A value equal to the prop type itself is
/// never a real property value.
fn without_type_echo(object_data: &serde_json::Value, object_type: &str) -> serde_json::Value {
	let mut data = object_data.clone();
	if let Some(map) = data.as_object_mut() {
		if map.get("type").and_then(|t| t.as_str()) == Some(object_type) {
			map.remove("type");
		}
	}
	data
}

/// Update the global positions of every descendant of a parent that moved.
///
/// Descendants, not only the children: what rides a moving prop is often two levels below it. A
/// vehicle lift moves its Platform System, the Platform hangs from it, and the players and crates on
/// the Platform are its children; one level left them at the top of the shaft for the whole descent
/// (their zones, and the viewer of a riding player, 180 m off). A visit costs what a direct child
/// cost before (the index gives the children, one instance read, one zone update), and only an
/// object that moves gets here, so the extra work is the riders of riders and nothing else. Bounded
/// by MAX_CHAIN_DEPTH and a visited set, so a cycle in the parent ids cannot loop.
async fn update_children_positions(
    parent_gorc_id: GorcObjectId,
    parent_position: horizon_event_system::Vec3,
    props: Arc<DashMap<String, GorcObjectId>>,
    gorc_instances: &horizon_event_system::GorcInstanceManager,
    events: Arc<EventSystem>,
) {
    let mut visited: HashSet<GorcObjectId> = HashSet::new();
    visited.insert(parent_gorc_id);
    // Each level carries its own frame's orientation down: a child is placed by its parent's position
    // AND basis, and passes `parent basis × its own rotation` to its children (crate::frame).
    let root_basis = crate::frame::global_basis_of(gorc_instances, &parent_gorc_id.to_string()).await;
    let mut queue: VecDeque<(GorcObjectId, horizon_event_system::Vec3, crate::frame::Basis, usize)> = VecDeque::new();
    queue.push_back((parent_gorc_id, parent_position, root_basis, 0));

    while let Some((parent_gorc_id, parent_position, parent_basis, depth)) = queue.pop_front() {
        if depth >= world::MAX_CHAIN_DEPTH {
            warn!("🚀 GORC: descendants of {} deeper than {}, not followed", parent_gorc_id, world::MAX_CHAIN_DEPTH);
            continue;
        }
        let parent_id_str = parent_gorc_id.to_string();

        // Only the indexed children are visited, never the whole props map: this
        // runs on every positioned update_property, and a scan of ~850 props at
        // ~480 updates/s was enough to pin every handler thread on preprod.
        for child_uuid in crate::children::children_of(&parent_id_str) {
            let child_gorc_id = match props.get(&child_uuid) {
                Some(gorc_id) => *gorc_id,
                None => match GorcObjectId::from_str(&child_uuid) {
                    Ok(gorc_id) => gorc_id,
                    Err(_) => continue,
                },
            };
            if !visited.insert(child_gorc_id) {
                continue;
            }

            // Read what we need under the instance lock, without cloning the object.
            let child = gorc_instances
                .with_object_mut(child_gorc_id, |instance| {
                    instance.get_object::<GenericProps>().and_then(|child_props| {
                        // The index is what brought us here; the stored parent_id is
                        // the truth, so a stale entry is skipped rather than trusted.
                        if child_props.parent_id().as_deref() != Some(parent_id_str.as_str()) {
                            return None;
                        }
                        // The child's LOCAL position (NOT global_position, which would
                        // produce parent_new_pos + child_global_pos instead of
                        // parent_new_pos + child_local_pos).
                        let child_local_position = child_props.data.values()
                            .filter_map(|zone_data| zone_data.get("position"))
                            .filter_map(|v| serde_json::from_value::<horizon_event_system::Vec3>(v.clone()).ok())
                            .next()
                            .unwrap_or(horizon_event_system::Vec3::zero());
                        Some((child_local_position, crate::frame::local_basis(child_props),
                                child_props.type_name() == "player", child_props.uuid.clone()))
                    })
                })
                .await
                .flatten();
            let Some((child_local_position, child_rotation, is_player, uuid)) = child else {
                continue;
            };

            // Calculate the new global position, turned by the parent's frame
            let new_global_position = crate::frame::compose(parent_position, &parent_basis, child_local_position);

            debug!(
                "🚀 GORC: Updating child object {} global position to {:?}",
                child_gorc_id.to_string(),
                new_global_position
            );

            // Update the child's position in the GORC system and send zone
            // entry/exit messages so nearby players get subscribed/unsubscribed.
            if let Err(e) = events.update_object_position(child_gorc_id, new_global_position).await {
                error!("🚀 GORC: ❌ Failed to update child object position with zone events: {}", e);
            }

            // A player riding this parent (seated in a vehicle) is also a VIEWER, and the
            // viewer position is a separate store (player_positions) that only
            // handle_player_movement refreshes — and a seated player, motionless in its
            // seat, sends no movement at all. Left alone, the viewer stayed at the
            // boarding point while the body drove away: 200 m later it "exited" the zone
            // of the very vehicle it sat in, and of its own body, and the client obeyed by
            // deleting both (a camera left behind a truck that stopped moving).
            if is_player {
                if let Ok(player_id) = PlayerId::from_str(&uuid) {
                    if let Err(e) = events.update_player_position(player_id, new_global_position).await {
                        error!("🚀 GORC: ❌ Failed to update child player viewer position: {}", e);
                    }
                }
            }

            queue.push_back((child_gorc_id, new_global_position, parent_basis.mul(&child_rotation), depth + 1));
        }
    }
}

/// An update event, applied by a task of its own. `to_godot`: it comes from elsewhere than the Godot
/// server simulating the object, which is sent it too.
pub fn handle_object_update(
		objects: &Arc<Objects>,
		event: serde_json::Value,
		to_godot: bool,
	) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
		// Parse request first
		debug!("🎮 GenericPropsPlugin: Handling object update event {:?}", event);
		let req_data = serde_json::from_value::<GenericPropsRequest>(event)
		.map_err(|e| {
			error!("🚀 Plugin: ❌ Failed to parse GenericPropsRequest: {}", e);
			EventError::HandlerExecution("Invalid update request format".to_string())
		})?;
		debug!("🎮 GenericPropsPlugin: Handling object update req_data {:?}", req_data);

		// Spawn an async task to perform awaitable operations so this function can remain synchronous
		if let Some((req_data, to_godot)) = objects.admit(req_data, to_godot) {
			objects.tasks.spawn(apply(Arc::clone(objects), req_data, to_godot));
		}
		Ok(())
	}

/// The gorc id of `uuid`, None when it is not in memory.
async fn gorc_id_of(objects: &Objects, uuid: &str) -> Option<GorcObjectId> {
	if let Some(gorc_id) = objects.props.get(uuid) {
		return Some(*gorc_id);
	}
	if objects.on_demand() {
		// Being created, or leaving memory: known to GORC only.
		return None;
	}
	// Fallback: Try to parse UUID as GORC ID directly (for externally created objects)
	let gorc_id = GorcObjectId::from_str(uuid).ok()?;
	// Check if this GORC ID actually exists in the instance manager
	objects.gorc.get_object_type(gorc_id).await?;
	debug!("🎮 GORC: ✅ Found object via direct GORC ID lookup: {}", uuid);
	// Add to props map for faster future lookups
	objects.props.insert(uuid.to_string(), gorc_id);
	Some(gorc_id)
}

/// Applies `update` to its object, tells the clients, and the Godot server simulating it when
/// `to_godot`. See `Objects::admit` before.
pub async fn apply(objects: Arc<Objects>, mut req_data: GenericPropsRequest, to_godot: bool) {
	let gorc_instances = &objects.gorc;
	let events = &objects.events;
	let gorc_id_opt = gorc_id_of(&objects, &req_data.object_uuid).await;
	if gorc_id_opt.is_none() && objects.on_demand() {
		objects.hold_back(req_data, to_godot); // it left memory in between
		return;
	}

	if let Some(gorc_id) = gorc_id_opt {
		let broadcast_only = req_data.broadcast_only.unwrap_or(false);

		if broadcast_only {
			// The caller has already committed the authoritative GORC state via a
			// direct update_object call.  Our job here is only to replicate the
			// current (fresh) state to nearby clients — do NOT call update_object,
			// which would overwrite the authoritative state with a stale snapshot.
			if let Some(object_instance) = gorc_instances.get_object(gorc_id).await {
				if let Some(props) = object_instance.get_object::<GenericProps>() {
					for layer in props.get_layers().iter() {
						let layer_data = props.get_data_for_layer(layer).unwrap_or(serde_json::Value::Null);
						crate::lod::queue(
							gorc_id,
							layer.channel,
							&object_instance.type_name,
							"update_property",
							&layer_data,
						);
					}
				}
			}
		} else if gorc_instances.get_object_type(gorc_id).await.is_some() {
			// Apply the incoming properties IN PLACE, under the instance lock, and take
			// back the set of dirty zones. Cloning the instance, mutating the clone and
			// writing it back would race with handle_player_movement, which touches this
			// same object at ~30 Hz: whichever write lands last silently reverts the
			// other's change. A one-shot field such as the reparent `parent_id` is then
			// lost for good and every later global position is resolved against the wrong
			// parent. Working in place also leaves the live zone_manager and subscriber
			// lists untouched.
			// A new parent, not the same one sent again: the object's next frames go out
			// under a new epoch (lod::new_frame), read before the payload replaces it.
			let declared_parent = req_data.object_data.get("parent_id").and_then(|v| v.as_str()).map(str::to_string);
			let moves = req_data.object_data.get("position").is_some() || declared_parent.is_some();
			let applied = gorc_instances.with_object_mut(gorc_id, |instance| {
				let props = instance.get_object_mut::<GenericProps>().expect("Object must exists");
				if let Some(declared) = &declared_parent {
					let previous = props.data.values()
						.filter_map(|zone_data| zone_data.get("parent_id"))
						.filter_map(|v| v.as_str())
						.find(|s| !s.is_empty())
						.unwrap_or("");
					if previous != declared {
						crate::lod::new_frame(gorc_id);
					}
				}
				let zone_set = props
					.update(without_type_echo(&req_data.object_data, &req_data.object_type));
				for zone in &zone_set {
					instance.mark_needs_update(*zone);
				}
				let filed = !moves || instance.get_object::<GenericProps>().is_none_or(|props| objects.refile(props));
				(zone_set, filed)
			}).await;
			let (zone_set, filed) = applied.unwrap_or_else(|| (Default::default(), !moves));
			if !filed && objects.on_demand() {
				objects.hold_back(req_data, to_godot); // leaving memory: looked for where it goes
				return;
			}

			// Resolve the new global position ONCE (it does not depend on the zone being
			// iterated) and apply it only after the payload is in place, so the parent_id
			// read here is the one this very update may have just set.
			let mut pending_global_position: Option<horizon_event_system::Vec3> = None;
			if !zone_set.is_empty() {
				if let Some(position_value) = req_data.object_data.get("position") {
					if let Ok(position) = serde_json::from_value::<horizon_event_system::Vec3>(position_value.clone()) {
						let parent_id = gorc_instances.with_object_mut(gorc_id, |instance| {
							instance.get_object::<GenericProps>().and_then(|props| {
								props.data.values()
									.filter_map(|zone_data| zone_data.get("parent_id"))
									.filter_map(|v| v.as_str())
									.find(|s| !s.is_empty())
									.map(|s| s.to_string())
							})
						}).await.flatten();
						let mut final_position = position;

						if let Some(parent_id_str) = &parent_id {
							if let Ok(parent_gorc_id) = GorcObjectId::from_str(parent_id_str) {
								if let Some(parent_global_position) = gorc_instances.get_object_position(parent_gorc_id).await {
									// Turned by the parent's frame, as Godot places it (crate::frame).
									let parent_basis = crate::frame::global_basis_of(gorc_instances, parent_id_str).await;
									final_position = crate::frame::compose(parent_global_position, &parent_basis, position);
								}
							}
						}

						pending_global_position = Some(final_position);
					}
				}
			}

			// Broadcast the freshly stored payload, read back from the live instance.
			if let Some(snapshot) = gorc_instances.get_object(gorc_id).await {
				if let Some(props) = snapshot.get_object::<GenericProps>() {
					let layers = props.get_layers();
					for zone in &zone_set {
						for replicationlayer in layers.iter() {
							if replicationlayer.channel == *zone {
								let layer_data = props
									.get_data_for_layer(replicationlayer)
									.unwrap_or(serde_json::Value::Null);
								crate::lod::queue(
									gorc_id,
									*zone,
									&snapshot.type_name,
									"update_property",
									&layer_data,
								);
							}
						}
					}
				}
			}

			if let Some(final_position) = pending_global_position {
				// Use events.update_object_position to update position AND send zone
				// entry/exit messages to players. Using gorc_instances.update_object_position
				// directly would compute zone changes but discard them, so players near
				// the new position would never receive zone entry messages.
				if let Err(e) = events.update_object_position(gorc_id, final_position).await {
					error!("🚀 GORC: ❌ Failed to update object position with zone events: {}", e);
				}

				// Update children objects' global positions
				update_children_positions(gorc_id, final_position, Arc::clone(&objects.props), gorc_instances, Arc::clone(events)).await;
			}
		} else {
			error!("🎮 GORC: ❌ Object instance not found in GORC for uuid: {}", req_data.object_uuid);
		}
	} else {
		error!("🎮 GORC: ❌ Unknown props uuid in request (not in props map and not a valid GORC ID): {}", req_data.object_uuid);
	}

	// The Godot server flags a prop that drove out of its zones with
	// `out_of_zone: <its server uuid>` (the same contract as players). Read it
	// before the payload is consumed below.
	let out_of_zone = req_data.object_data.get("out_of_zone").and_then(|v| v.as_str()).map(|s| s.to_string());
	let (object_uuid, object_type) = (req_data.object_uuid.clone(), req_data.object_type.clone());

	if to_godot {
		// Forward the update event to the game server plugin, with the object's
		// world (space / planet + local position) so it can route the update to
		// the Godot server owning that zone. Read back AFTER the in-place update
		// so a reparent carried by this very payload is already visible.
		if let Some(gorc_id) = gorc_id_opt {
			let stored = gorc_instances
				.with_object_mut(gorc_id, |instance| {
					instance.get_object::<GenericProps>().map(|gp| (world::read_own_local_and_parent(gp), gp.global_position))
				})
				.await
				.flatten();
			if let Some(((own_local, parent_id), global_position)) = stored {
				let object_world = world::resolve_world(gorc_instances, own_local, parent_id).await;
				world::inject_world(&mut req_data.object_data, &object_world);
				world::inject_global_position(&mut req_data.object_data, global_position);
			}
		}
		if let Err(e) = events.emit_plugin("gameserverplugin", "update_prop", &req_data).await {
			error!("🎮 GORC: ❌ Failed to emit plugin event: {}", e);
		}

	}

	// The whole subtree travels with an out-of-zone prop — seated players, cargo,
	// whatever is parented under it — so the game-server plugin gets the item AND
	// its descendants, parents first, each with its world.
	if let Some(source_uuid) = out_of_zone {
		if let Some(item) = world::full_item(gorc_instances, &object_uuid).await {
			let children = world::descendants_of(&objects.props, gorc_instances, &object_uuid).await;
			info!("🚚 object {} ({}) out of zone of server {} with {} descendant(s)",
				object_uuid, object_type, source_uuid, children.len());
			if let Err(e) = events.emit_plugin("gameserverplugin", "object_out_of_zone", &serde_json::json!({
				"server_uuid": source_uuid,
				"item": item,
				"children": children,
			})).await {
				error!("🎮 GORC: ❌ Failed to emit object_out_of_zone: {}", e);
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::without_type_echo;
	use serde_json::json;

	#[test]
	fn the_envelope_type_never_overwrites_a_type_property() {
		let update = json!({"uuid": "u", "type": "poi_village", "is_spawned": true});
		assert_eq!(without_type_echo(&update, "poi_village"), json!({"uuid": "u", "is_spawned": true}));
		let real = json!({"type": "factory"});
		assert_eq!(without_type_echo(&real, "poi_village"), real, "a real value is kept");
	}
}
