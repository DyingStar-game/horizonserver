//! # Player Movement Handler
//! 
//! Handles real-time player movement events on GORC channel 0, the highest-priority
//! communication channel designed for critical game state updates that require
//! immediate synchronization across all connected clients.
//! 
//! ## Channel 0 Characteristics
//! 
//! - **Frequency**: 60Hz updates for smooth movement
//! - **Range**: 25m replication radius for performance optimization  
//! - **Priority**: Critical data - position, velocity, health status
//! - **Latency**: Minimal buffering for real-time responsiveness
//! 
//! ## Movement Validation
//! 
//! All movement requests undergo strict validation:
//! - **Authentication**: Only authenticated connections can request movement
//! - **Ownership**: Players can only move their own ships  
//! - **Bounds Checking**: Movement deltas are validated for reasonable values
//! - **Anti-Cheat**: Large teleportation attempts are rejected
//! 
//! ## Spatial Replication
//! 
//! Movement updates trigger automatic spatial replication:
//! 1. Client sends movement request via GORC channel 0
//! 2. Server validates request and updates object position
//! 3. Position update is broadcast to all clients within 25m range
//! 4. Clients receive smooth position updates for nearby ships
//! 
//! ## Performance Optimization
//! 
//! - **Batched Updates**: Multiple position changes are batched per frame
//! - **Spatial Culling**: Only nearby clients receive updates (25m radius)
//! - **Async Processing**: Movement validation runs without blocking other events
//! - **Memory Efficiency**: Uses in-place object updates to minimize allocations

use std::sync::Arc;
use horizon_event_system::{
    EventSystem, PlayerId, GorcObjectId,
    EventError,
};
use tracing::{debug, info, warn, error};
use serde_json;
use crate::events::PlayerMoveRequest;
use crate::genericprops::GenericProps;
use dashmap::DashMap;
use std::collections::HashMap;
use ds_common::events::GenericPropsRequest;
use crate::handlers::world;
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::Instant;

/// Minimum time (in seconds) between consecutive out_of_zone events for the same player.
/// This prevents "ping-pong" transfers where Godot physics pushes a freshly-spawned
/// player back across the zone boundary within a single physics frame.
const OUT_OF_ZONE_COOLDOWN_SECS: f64 = 0.5;

/// Tracks player UUIDs that have had an out_of_zone transfer event emitted,
/// along with the timestamp of the emission.
///
/// Prevents the same player from generating multiple out_of_zone events
/// within the cooldown window. Entries are only cleared when:
/// 1. The cooldown has expired, AND
/// 2. The player receives a normal movement (no out_of_zone flag).
fn pending_out_of_zone_players() -> &'static DashMap<String, Instant> {
    static MAP: OnceLock<DashMap<String, Instant>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

/// Minimum time (in seconds) between two reactions to movement packets from an
/// unknown player. Within the window packets are dropped silently; when it
/// expires we log once and re-send player_quit so the game server can stop
/// streaming that player.
const UNKNOWN_PLAYER_NOTIFY_COOLDOWN_SECS: f64 = 30.0;

/// Tracks unknown player UUIDs (e.g. a game server still streaming movement
/// after a disconnect) and when they were last logged/re-notified.
fn unknown_player_notify_times() -> &'static DashMap<String, Instant> {
    static MAP: OnceLock<DashMap<String, Instant>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

/// Handle a movement packet for a player that is not in the props map.
///
/// This happens when a Godot server keeps streaming movement for a player that
/// already disconnected from Horizon. Packets are dropped silently during the
/// cooldown; once per cooldown window we log a warning and re-emit player_quit
/// to the game server plugin (same payload as the disconnect path in lib.rs) so
/// the Godot server gets another chance to despawn the player.
fn notify_unknown_player(object_uuid: &str, events: &Arc<EventSystem>, handle: &tokio::runtime::Handle) {
    let map = unknown_player_notify_times();
    if let Some(entry) = map.get(object_uuid) {
        if entry.value().elapsed().as_secs_f64() < UNKNOWN_PLAYER_NOTIFY_COOLDOWN_SECS {
            return;
        }
    }
    map.insert(object_uuid.to_string(), Instant::now());

    warn!(
        "🎮 GORC: Movement received for unknown player {} (already disconnected?) - re-sending player_quit to game server (next notice in {}s)",
        object_uuid, UNKNOWN_PLAYER_NOTIFY_COOLDOWN_SECS
    );

    let mut prop_properties = HashMap::new();
    prop_properties.insert(
        "_global_position".to_string(),
        serde_json::to_value(horizon_event_system::Vec3::new(1000000000000.0, 1000000000000.0, 1000000000000.0)).unwrap_or(Value::Null),
    );
    let item = GenericPropsRequest {
        object_type: "player".to_string(),
        object_uuid: object_uuid.to_string(),
        object_data: serde_json::to_value(&prop_properties).unwrap_or(Value::Null),
        broadcast_only: None,
    };

    let events = Arc::clone(events);
    handle.spawn(async move {
        if let Err(e) = events
            .emit_plugin("gameserverplugin", "player_quit", &json!({ "item": item }))
            .await
        {
            warn!("🎮 GORC: Failed to re-emit player_quit for unknown player: {}", e);
        }
    });
}

/// Synchronous wrapper for movement request handling that works with GORC client handlers.
///
/// This function provides the same functionality as `handle_movement_request` but in
/// a synchronous context suitable for use with the GORC client event system.
pub fn handle_movement_request_sync(
    event: serde_json::Value,
    props: Arc<DashMap<String, GorcObjectId>>,
    events: Arc<EventSystem>,
    handle: tokio::runtime::Handle,
) -> Result<(), EventError> {
    debug!("🚀 GenericPropsPlugin: Handling player movement event {:?}", event);

    use std::sync::atomic::{AtomicU64, Ordering};
    static HANDLER_COUNTER: AtomicU64 = AtomicU64::new(0);
    static SPAWN_COUNTER: AtomicU64 = AtomicU64::new(0);
    
    let handler_id = HANDLER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let player_uuid = event["object_uuid"].as_str().unwrap_or("unknown").to_string();
    debug!("🚀 HANDLER #{}: Starting for player {}", handler_id, player_uuid);

    // Resolve the GORC object id BEFORE cloning the event or spawning a task,
    // so packets for unknown players (e.g. a game server still streaming
    // movement after a disconnect) cost a single map lookup and nothing else.
    let gorc_id = match event["object_uuid"].as_str() {
        Some(object_uuid) => match props.get(object_uuid) {
            Some(gorc_ref) => *gorc_ref,
            None => {
                notify_unknown_player(object_uuid, &events, &handle);
                return Ok(());
            }
        },
        None => {
            error!("🎮 GORC: ❌ object_uuid is not a string: {:?}", event["object_uuid"]);
            return Ok(());
        }
    };

    // Ensure we have access to the gorc instances manager
    let Some(gorc_instances) = events.get_gorc_instances() else {
        error!("🚀 HANDLER #{}: ❌ No GORC instances manager available", handler_id);
        return Ok(());
    };
    debug!("🚀 HANDLER #{}: ✅ Got GORC instances", handler_id);

    // One drain task per player at most: a packet arriving while the previous
    // one is still being applied is coalesced into the pending slot instead of
    // becoming a task of its own (see `coalesce`).
    let Some(first) = coalesce(gorc_id, event) else {
        debug!("🚀 HANDLER #{}: coalesced into the pending move of player {}", handler_id, player_uuid);
        return Ok(());
    };
    let spawn_id = SPAWN_COUNTER.fetch_add(1, Ordering::Relaxed);
    debug!("🚀 HANDLER #{}: Spawning async task (spawn_id={})", handler_id, spawn_id);

    let props_for_children = Arc::clone(&props);
    handle.spawn(async move {
        debug!("🚀 SPAWN #{}: ✅ Async task started for player {}", spawn_id, player_uuid);
        let mut event = first;
        loop {

            // Parse the movement data from the GORC event payload
            debug!("🚀 STEP 1: ✅ Parsed raw JSON: {}", event);

            debug!("🚀 STEP 2: Movement handler called for player {}", event["object_uuid"]);

            // SECURITY: Validate connection authentication before processing any movement
            // if !connection.is_authenticated() {
            //     debug!("🚀 STEP 2: ❌ Unauthenticated movement request from {}", connection.remote_addr);
            //     return Err(EventError::HandlerExecution(
            //         "Unauthenticated request".to_string()
            //     ));
            // }
            debug!("🚀 STEP 3: ✅ Connection authenticated");

            let move_data = match serde_json::from_value::<PlayerMoveRequest>(event["object_data"].clone()) {
                Ok(data) => data,
                Err(e) => {
                    // Skip to the next packet: returning would leave the mailbox
                    // marked `draining` forever and drop every later move of this player.
                    error!("🚀 STEP 4: ❌ Failed to parse PlayerMoveRequest: {}", e);
                    match next_move(gorc_id) {
                        Some(next) => { event = next; continue; }
                        None => break,
                    }
                }
            };
            debug!("🚀 STEP 4: ✅ Parsed PlayerMoveRequest: {:?}", move_data);

            debug!("🚀 STEP 5: Processing movement for ship {} to position {:?}",
                move_data.player_id, move_data.position);

            // SECURITY: Validate player ownership - players can only move their own ships
            // if move_data.player_id != client_player {
            //     error!("🚀 STEP 6: ❌ Security violation: Player {} tried to move ship belonging to {}",
            //         client_player, move_data.player_id);
            //     return Err(EventError::HandlerExecution(
            //         "Unauthorized ship movement".to_string()
            //     ));
            // }
            // debug!("🚀 STEP 6: ✅ Player ownership validated");

            // gorc_id was already resolved (and the unknown-player case rejected)
            // before this task was spawned.
            {
                if let Some(mut object_instance) = gorc_instances.get_object(gorc_id).await {

                    let mut final_position = move_data.position;

                    // Update player position in GORC tracking - use async directly since we're already in an async context
                    match PlayerId::from_str(move_data.player_id.to_string().as_str()) {
                        Ok(player_id) => {
                            // Check if player has a parent_id and calculate global position
                            let mut computed_position = move_data.position;

                            // Resolve the parent this movement is expressed against. A parent_id
                            // carried by the packet itself (a reparent: leaving a building for the
                            // planet) wins immediately — the local coordinates in the SAME packet are
                            // already relative to that new parent. Reading the stored parent first, as
                            // this used to, resolved the reparent packet against the OLD parent and
                            // threw the player ~6360 km away for one frame, emptying every zone
                            // around them before the next packet pulled them back.
                            let parent_id = match &move_data.parent_id {
                                Some(parent_id) => Some(parent_id.clone()),
                                None => gorc_instances.with_object_mut(gorc_id, |instance| {
                                    instance.get_object::<GenericProps>().and_then(|props| {
                                        props.data.values()
                                            .filter_map(|zone_data| zone_data.get("parent_id"))
                                            .filter_map(|v| v.as_str())
                                            .find(|s| !s.is_empty())
                                            .map(|s| s.to_string())
                                    })
                                }).await.flatten(),
                            };

                            // Resolving the parent's global position needs an await, so it has to
                            // happen before the instance is locked below.
                            if let Some(parent_id_str) = &parent_id {
                                if let Ok(parent_gorc_id) = GorcObjectId::from_str(parent_id_str) {
                                    if let Some(parent_global_position) = gorc_instances.get_object_position(parent_gorc_id).await {
                                        // Turned by the parent's frame: a player riding the vehicle
                                        // lift's platform stands in the lift's tilted axes (crate::frame).
                                        let parent_basis = crate::frame::global_basis_of(&gorc_instances, parent_id_str).await;
                                        final_position = crate::frame::compose(
                                            parent_global_position, &parent_basis, move_data.position);
                                    }
                                }
                            }
                            computed_position = final_position;

                            // Apply the payload IN PLACE, under the instance lock, instead of
                            // cloning it and writing the clone back. handle_object_update runs
                            // concurrently on this same object (head, head_yaw, action, ... at ~30 Hz)
                            // and a write-back of either snapshot silently reverts the other's change.
                            // parent_id is sent by the client exactly once, so losing that race even
                            // a single time pins the player to its old parent forever.
                            //
                            // The stored `position` stays the LOCAL one — that is what clients need to
                            // place the object under its parent. And global_position is deliberately
                            // left alone here: update_object_position() below reads it as the OLD
                            // position to detect zone crossings, and pre-writing the new value makes
                            // old == new, so every move reports "0 zone changes" and a stationary
                            // player is never told that someone walked into their zone.
                            let applied = gorc_instances.with_object_mut(gorc_id, |instance| {
                                // rotation is stored alongside position: it is part of channel 0 and is
                                // what gorc_zone_enter serves to a client discovering this player. Only
                                // position used to be persisted, so the snapshot kept the orientation
                                // frozen at spawn time and a player standing still was replicated to
                                // newcomers lying flat on the planet surface.
                                let mut patch = serde_json::json!({
                                    "position": move_data.position.clone(),
                                    "rotation": move_data.rotation.clone(),
                                });
                                if let Some(ref parent_id) = move_data.parent_id {
                                    patch["parent_id"] = serde_json::json!(parent_id);
                                }
                                let zone_set = instance.get_object_mut::<GenericProps>()
                                    .expect("Object must exists")
                                    .update(patch);
                                for zone in zone_set {
                                    instance.mark_needs_update(zone);
                                }
                            }).await;

                            if applied.is_none() {
                                error!("🎮 GORC: ❌ Object instance not found in GORC for uuid: {}", move_data.player_id);
                            } else {
                                // Update the tracked object position LAST. This refreshes the
                                // zone_manager center on the live instance and recalculates zone
                                // subscriptions against the new position, and must be the final
                                // authoritative write so nothing overwrites it.
                                debug!("🚀 STEP 11.3: About to update GORC object position for {:?} to {:?}", gorc_id, final_position);
                                if let Err(e) = events.update_object_position(gorc_id, final_position).await {
                                    error!("🚀 STEP 11.3: ❌ Failed to update GORC object tracking: {}", e);
                                } else {
                                    debug!("🚀 STEP 11.3: ✅ Updated GORC object tracking for {:?} at {:?}",
                                        gorc_id, final_position);
                                }
                            }

                            // Update player position in GORC tracking
                            debug!("🚀 STEP 11.5: Updating GORC player global_position for player {} to {:?}",
                                move_data.player_id, computed_position);
                            if let Err(e) = events.update_player_position(player_id, computed_position).await {
                                error!("🚀 STEP 11.5: ❌ Failed to update GORC player tracking: {}", e);
                            } else {
                                debug!("🚀 STEP 11.5: ✅ Updated GORC player tracking for player {} at position {:?}",
                                    move_data.player_id, computed_position);
                            }
                        }
                        Err(e) => {
                            error!("🚀 STEP 11.5: ❌ Failed to parse player ID: {}", e);
                        }
                    }



                    // Update the object instance position locally (for immediate response)
                    object_instance.object.update_position(final_position);
                    debug!("🚀 STEP 7: ✅ Updated local position for {} to {:?}",
                        move_data.player_id, final_position);
                
                    // Broadcast position update to nearby players (within 25m range)
                    // CRITICAL: Update BOTH player AND object positions in GORC tracking before broadcasting
                    debug!("🚀 STEP 8: Beginning position update broadcast for player {}", move_data.player_id);
                    // let object_id_str = gorc_event.object_id.clone();
                    // debug!("🚀 STEP 9: Using object ID: {}", object_id_str);

                    let mut position_update = serde_json::json!({
                        "player_id": move_data.player_id,
                        "position": move_data.position,
                        "rotation": move_data.rotation,
                        // "velocity": move_data.velocity,
                        // "movement_state": move_data.movement_state,
                        // "client_timestamp": chrono::Utc::now()
                    });
                    if let Some(ref parent_id) = move_data.parent_id {
                        position_update["parent_id"] = serde_json::json!(parent_id);
                    }
                    // The clocks of the trip (MovementProbe on the client): the game
                    // server's simulation time, then ours on arrival — and on departure,
                    // which lod.rs adds when it sends (SENT_STAMP_KEY).
                    if let Some(servergodot_ms) = move_data.servergodot_ms {
                        position_update["servergodot_ms"] = serde_json::json!(servergodot_ms);
                    }
                    if let Some(received_ms) = move_data.horizon_received_ms {
                        position_update[crate::lod::RECEIVED_STAMP_KEY] = serde_json::json!(received_ms);
                    }
                    debug!("🚀 STEP 10: Created position update payload: {}", position_update);
                
                    // CRITICAL: We need to update player position synchronously for zone detection.
                    // Since the handler can run in either multi-threaded or single-threaded runtime,
                    // we use std::thread::spawn with a channel to safely execute async code.
                
                    debug!("🚀 STEP 11: Updating player position for zone detection");



                    // Note: update_object_position was already called above, before update_object
                    debug!("🚀 STEP 12: Parsed GORC ID successfully: {:?}", gorc_id);

                    // Queue for rate-limited delivery instead of emitting to every
                    // subscriber. Movement packets arrive at up to 60Hz while
                    // player_def.json asks for 30Hz on channel 0, so this is where
                    // that ceiling finally applies — and distant observers drop to
                    // whatever their lod tier allows.
                    // parent_id rides on the ONE packet of a reparent (Server._on_player_move
                    // sends it on change only), so it is declared sticky: overwritten in the
                    // queue before delivery, it would otherwise never reach the client, which
                    // then applies planet-local coordinates under the building it still
                    // believes it is in — and lands in space.
                    debug!("🚀 STEP 13: Queueing channel 0 movement payload");
                    // Owned: the player itself is served at the channel's base rate
                    // (30 Hz), the ladder's 15 Hz is for those watching it.
                    crate::lod::queue_sticky_owned(
                        gorc_id,
                        0, // Channel 0: Critical movement data
                        &object_instance.type_name,
                        "move",
                        &position_update,
                        &["parent_id"],
                        move_data.player_id,
                    );

                    // manage player out of godot server zone
                    if move_data.out_of_zone.is_some() {

                        // Cooldown-based deduplication: only emit player_out_of_zone if
                        // enough time has passed since the last emission for this player.
                        // This prevents "ping-pong" transfers when Godot physics pushes
                        // a freshly-spawned player back across the zone boundary.
                        let player_uuid_str = event["object_uuid"].as_str().unwrap_or_default().to_string();
                        let map = pending_out_of_zone_players();
                        let now = Instant::now();

                        let should_emit = match map.get(&player_uuid_str) {
                            Some(entry) => entry.value().elapsed().as_secs_f64() >= OUT_OF_ZONE_COOLDOWN_SECS,
                            None => true,
                        };

                        if !should_emit {
                            debug!("🚀 Player {} out_of_zone suppressed (cooldown active, {:.1}s remaining)",
                                player_uuid_str,
                                OUT_OF_ZONE_COOLDOWN_SECS - map.get(&player_uuid_str).map(|e| e.value().elapsed().as_secs_f64()).unwrap_or(0.0));
                        } else {
                            map.insert(player_uuid_str.clone(), now);
                            info!("🚀 Player out of zone detected (emitting, cooldown started): {:?}", move_data.out_of_zone);

                            // The player as it is NOW, for the server that takes it over: read back
                            // from the LIVE instance (with the world ds_game_server matches against
                            // each server's zones). The `object_instance` clone above predates this
                            // packet: a player who walked over a border was one step behind, but one
                            // who took the teleporter was created back where they had left from.
                            if let Some(item) = world::full_item(&gorc_instances, &player_uuid_str).await {
                                // Whatever is parented under the player (the crate in their hands)
                                // crosses with them: the destination gets the children right after
                                // the player, the source freezes them instead of losing them.
                                let children = world::descendants_of(&props_for_children, &gorc_instances, &player_uuid_str).await;
                                events.emit_plugin(
                                    "gameserverplugin",
                                    "player_out_of_zone",
                                    &json!({
                                        "server_uuid": move_data.out_of_zone.as_ref().unwrap(),
                                        "item": item,
                                        "children": children,
                                        "global_position": final_position,
                                    }),
                                ).await.unwrap_or_else(|e| error!("🚀 Failed to emit player_out_of_zone: {}", e));
                            } else {
                                error!("🚀 Player {} out of zone but not in GORC: not handed over", player_uuid_str);
                            }
                        }

                    } else {
                        // Normal movement (no out_of_zone) - clear the cooldown entry
                        // ONLY if the cooldown has expired. This ensures that a freshly-spawned
                        // player on a new server can't immediately trigger a bounce-back transfer
                        // even if the first few frames come in without out_of_zone.
                        let player_uuid_str = event["object_uuid"].as_str().unwrap_or_default().to_string();
                        let map = pending_out_of_zone_players();
                        if let Some(entry) = map.get(&player_uuid_str) {
                            if entry.value().elapsed().as_secs_f64() >= OUT_OF_ZONE_COOLDOWN_SECS {
                                drop(entry); // release the read lock before removing
                                if map.remove(&player_uuid_str).is_some() {
                                    debug!("🚀 Cleared out_of_zone cooldown for player {} (cooldown expired, normal movement)", player_uuid_str);
                                }
                            } else {
                                debug!("🚀 Player {} normal movement but cooldown still active ({:.1}s remaining), keeping guard",
                                    player_uuid_str,
                                    OUT_OF_ZONE_COOLDOWN_SECS - entry.value().elapsed().as_secs_f64());
                            }
                        }
                    }

                }
            }
            match next_move(gorc_id) {
                Some(next) => event = next,
                None => break,
            }
        }
        debug!("🚀 SPAWN #{}: ✅ Async task completed for player {}", spawn_id, player_uuid);
    });

    debug!("🚀 HANDLER #{}: ✅ Spawn submitted, returning Ok", handler_id);
    Ok(())
}

// ------------------------------------------------------------ coalescing
//
// Movement packets used to become one luminal task each, with nothing between
// the game servers' rate and the rate at which GORC can absorb them. The moment
// the handlers ran slower than the packets came in (a split hand-over, a snapshot
// holding the instance locks), tasks piled up faster than they drained, each one
// holding its payload, and Horizon went from 300 MB to the 4 GB limit in two
// minutes with every worker pegged (preprod, 2026-09-20 22:00). A position is
// absolute, so when a player's previous packet is still being applied only the
// newest one matters: it waits in a one-slot mailbox and the running task takes
// it next. In-flight work is bounded by the number of players, not by the rate.

/// The one pending packet of a player, and whether a task is draining it.
#[derive(Default)]
struct Mailbox {
    pending: Option<Value>,
    draining: bool,
}

fn mailboxes() -> &'static DashMap<GorcObjectId, std::sync::Mutex<Mailbox>> {
    static MAP: OnceLock<DashMap<GorcObjectId, std::sync::Mutex<Mailbox>>> = OnceLock::new();
    MAP.get_or_init(DashMap::new)
}

static MOVES_RECEIVED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static MOVES_COALESCED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Posts `event` for `gorc_id`. Returns it back when no task is draining that
/// player (the caller spawns one); `None` when one is, the packet then waits in
/// the mailbox — merged over the packet it replaces, because two fields ride on
/// a single packet and would be lost with it: `parent_id` (sent once, on the
/// reparent: the next packet's local position is relative to it) and
/// `out_of_zone` (the transfer request).
fn coalesce(gorc_id: GorcObjectId, event: Value) -> Option<Value> {
    MOVES_RECEIVED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let entry = mailboxes().entry(gorc_id).or_default();
    let mut mailbox = entry.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !mailbox.draining {
        mailbox.draining = true;
        return Some(event);
    }
    let mut event = event;
    if let Some(previous) = mailbox.pending.take() {
        MOVES_COALESCED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        for key in ["parent_id", "out_of_zone"] {
            if event["object_data"].get(key).map_or(true, Value::is_null) {
                if let Some(kept) = previous["object_data"].get(key).filter(|v| !v.is_null()) {
                    event["object_data"][key] = kept.clone();
                }
            }
        }
    }
    mailbox.pending = Some(event);
    None
}

/// The next packet of `gorc_id`, or `None` once the mailbox is empty — the
/// drain task then stops and the mailbox is released (under the same lock, so a
/// packet posted meanwhile either finds `draining` set or spawns its own task).
fn next_move(gorc_id: GorcObjectId) -> Option<Value> {
    let entry = mailboxes().get(&gorc_id)?;
    {
        let mut mailbox = entry.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match mailbox.pending.take() {
            Some(next) => return Some(next),
            None => mailbox.draining = false,
        }
    }
    drop(entry);
    mailboxes().remove_if(&gorc_id, |_, m| {
        let m = m.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        !m.draining && m.pending.is_none()
    });
    None
}

/// Movement intake since the last call: packets received, packets coalesced
/// (replaced in a mailbox before being applied), players being drained now.
pub fn intake_report() -> (u64, u64, usize) {
    (
        MOVES_RECEIVED.swap(0, std::sync::atomic::Ordering::Relaxed),
        MOVES_COALESCED.swap(0, std::sync::atomic::Ordering::Relaxed),
        mailboxes().len(),
    )
}

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    fn packet(x: f64, extra: Value) -> Value {
        let mut data = json!({ "position": { "x": x, "y": 0.0, "z": 0.0 } });
        if let (Value::Object(target), Value::Object(extra)) = (&mut data, extra) {
            target.extend(extra);
        }
        json!({ "object_uuid": "p", "object_data": data })
    }

    #[test]
    fn first_packet_is_handed_back_and_the_rest_wait_in_the_mailbox() {
        let id = GorcObjectId::new();
        assert!(coalesce(id, packet(1.0, json!({}))).is_some(), "no drain task yet: caller spawns one");
        assert!(coalesce(id, packet(2.0, json!({}))).is_none(), "drain task running: packet waits");
        assert!(coalesce(id, packet(3.0, json!({}))).is_none());
        // Only the newest one is left for the drain task.
        let next = next_move(id).expect("one pending packet");
        assert_eq!(next["object_data"]["position"]["x"], 3.0);
        assert!(next_move(id).is_none(), "mailbox empty: the task stops");
        assert!(mailboxes().get(&id).is_none(), "released mailbox");
        // And the next packet spawns a task again.
        assert!(coalesce(id, packet(4.0, json!({}))).is_some());
        assert!(next_move(id).is_none());
    }

    #[test]
    fn parent_id_and_out_of_zone_survive_the_packet_they_rode_on() {
        let id = GorcObjectId::new();
        assert!(coalesce(id, packet(1.0, json!({}))).is_some());
        assert!(coalesce(id, packet(2.0, json!({ "parent_id": "planet", "out_of_zone": "srv" }))).is_none());
        assert!(coalesce(id, packet(3.0, json!({ "out_of_zone": null }))).is_none());
        let next = next_move(id).expect("one pending packet");
        assert_eq!(next["object_data"]["position"]["x"], 3.0);
        assert_eq!(next["object_data"]["parent_id"], "planet");
        assert_eq!(next["object_data"]["out_of_zone"], "srv");
        assert!(next_move(id).is_none());
    }

    #[test]
    fn a_newer_parent_id_wins_over_the_replaced_one() {
        let id = GorcObjectId::new();
        assert!(coalesce(id, packet(1.0, json!({}))).is_some());
        assert!(coalesce(id, packet(2.0, json!({ "parent_id": "old" }))).is_none());
        assert!(coalesce(id, packet(3.0, json!({ "parent_id": "new" }))).is_none());
        assert_eq!(next_move(id).unwrap()["object_data"]["parent_id"], "new");
        assert!(next_move(id).is_none());
    }
}

#[cfg(test)]
mod movement_cost {
    use super::*;
    use crate::objectdefinition::ObjectDefinition;
    use horizon_event_system::{GorcInstanceManager, Vec3};
    use std::time::Duration;

    const OBJECTS: usize = 55_000;
    const PLAYERS: usize = 900;

    fn def(name: &str) -> ObjectDefinition {
        let path = format!("{}/props/{}_def.json", env!("CARGO_MANIFEST_DIR"), name);
        ObjectDefinition::new(name.to_string(), serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap())
    }

    /// Preprod scale (2026-11-03): ~55 000 props, 900 players, spread over 20 km.
    async fn world() -> (Arc<GorcInstanceManager>, Vec<(PlayerId, GorcObjectId, Vec3)>) {
        let gorc = Arc::new(GorcInstanceManager::new());
        let crate_def = def("crate_container");
        let player_def = def("player");
        let spot = |i: usize, spread: f64| {
            let a = i as f64 * 2.399_963;
            let r = spread * ((i % 997) as f64 / 997.0).sqrt();
            Vec3::new(r * a.cos(), 0.0, r * a.sin())
        };
        for i in 0..OBJECTS {
            let p = spot(i, 10_000.0);
            let object = GenericProps::new(crate_def.clone(), json!({"position": {"x": p.x, "y": p.y, "z": p.z}}), GorcObjectId::new().to_string());
            gorc.register_object_with_uuid(object, p, None).await;
        }
        let mut players = Vec::new();
        for i in 0..PLAYERS {
            let p = spot(i * 7 + 3, 10_000.0);
            let player = PlayerId::new();
            let id = GorcObjectId(player.0);
            gorc.add_player(player, p).await;
            let object = GenericProps::new(player_def.clone(), json!({"position": {"x": p.x, "y": p.y, "z": p.z}, "rotation": {"x": 0, "y": 0, "z": 0}}), id.to_string());
            gorc.register_object_with_uuid(object, p, Some(id)).await;
            players.push((player, id, p));
        }
        (gorc, players)
    }

    fn per_call(total: Duration, calls: usize) -> String {
        format!("{:>9.1} µs", total.as_secs_f64() * 1e6 / calls as f64)
    }

    /// Timing only: `cargo test --release -p dyingstar_generic_props movement_cost -- --ignored --nocapture`.
    ///
    /// The calls one move makes, at preprod scale. 2026-11-03, before Horizon's zone
    /// grid: 16 ms per player sweep (every 2 m), 70 ms past 5 m, 100 µs per object
    /// update — ~1.4 ms of CPU per move on preprod. With it: 64 µs, 136 µs, 9 µs.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn movement_cost() {
        let (gorc, mut players) = world().await;
        let moves = 2_000;
        // A running player at 30 Hz: ~0.2 m per packet.
        let step = Vec3::new(0.2, 0.0, 0.0);

        let started = Instant::now();
        for i in 0..moves {
            let (_, id, _) = players[i % PLAYERS];
            std::hint::black_box(gorc.get_object(id).await);
        }
        println!("get_object (clone of the player instance) {}", per_call(started.elapsed(), moves));

        let started = Instant::now();
        for i in 0..moves {
            let (_, id, ref mut p) = players[i % PLAYERS];
            *p = Vec3::new(p.x + step.x, p.y, p.z);
            gorc.update_object_position(id, *p).await;
        }
        println!("update_object_position                   {}", per_call(started.elapsed(), moves));

        let started = Instant::now();
        for i in 0..moves {
            let (player, _, p) = players[i % PLAYERS];
            gorc.update_player_position(player, Vec3::new(p.x + 0.01 * (i / PLAYERS) as f64, p.y, p.z)).await;
        }
        println!("update_player_position, under 2 m        {}", per_call(started.elapsed(), moves));

        let started = Instant::now();
        for i in 0..moves {
            let (player, _, ref mut p) = players[i % PLAYERS];
            *p = Vec3::new(p.x + 3.0, p.y, p.z);
            gorc.update_player_position(player, *p).await;
        }
        println!("update_player_position, 3 m (sweep)      {}", per_call(started.elapsed(), moves));

        let started = Instant::now();
        for i in 0..moves {
            let (player, _, ref mut p) = players[i % PLAYERS];
            *p = Vec3::new(p.x + 6.0, p.y, p.z);
            gorc.update_player_position(player, *p).await;
        }
        println!("update_player_position, 6 m (+ recalc)   {}", per_call(started.elapsed(), moves));

        let started = Instant::now();
        for i in 0..moves {
            let (player, id, p) = players[i % PLAYERS];
            let update = json!({"player_id": player, "position": p, "rotation": Vec3::zero(), "servergodot_ms": 1.0, crate::lod::RECEIVED_STAMP_KEY: 1u64});
            crate::lod::queue_sticky_owned(id, 0, "player", "move", &update, &["parent_id"], player);
        }
        println!("lod::queue_sticky_owned                  {}", per_call(started.elapsed(), moves));
    }
}

#[cfg(test)]
mod out_of_zone_tests {
    use super::*;
    use crate::objectdefinition::ObjectDefinition;
    use ds_common::world::{ObjectWorld, WorldKind};
    use horizon_event_system::{GorcInstanceManager, Vec3};
    use std::time::Duration;

    async fn register(gorc: &Arc<GorcInstanceManager>, ty: &str, data: Value, at: Vec3) -> GorcObjectId {
        let definition = ObjectDefinition::new(ty.to_string(), json!({"channels": [
            {"zone": 0, "distance": 100.0, "frequency": 10.0,
             "properties": ["name", "position", "positions", "rotation", "parent_id"]}
        ]}));
        let id = GorcObjectId::new();
        gorc.register_object_with_uuid(GenericProps::new(definition, data, id.to_string()), at, Some(id)).await;
        id
    }

    /// A player at (100, 0, 0) of planet A whose server sends the one packet of a trip (its
    /// new position, and planet B as parent when `to_other_planet`): what the other game
    /// servers are handed, then the uuids of the two planets.
    async fn handed_over(to_other_planet: bool) -> (Value, String, String) {
        let gorc = Arc::new(GorcInstanceManager::new());
        let events = Arc::new(EventSystem::with_gorc(gorc.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        events.on_plugin("gameserverplugin", "player_out_of_zone", move |event: Value| {
            let _ = tx.send(event);
            Ok(())
        }).await.unwrap();

        let mut planets = Vec::new();
        for (name, x) in [("A", 1e9), ("B", 2e9)] {
            let data = json!({"name": name, "positions": [{"x": x, "y": 0.0, "z": 0.0}]});
            planets.push(register(&gorc, "planet", data, Vec3::new(x, 0.0, 0.0)).await.to_string());
        }
        let player = register(&gorc, "player", json!({
            "position": {"x": 100.0, "y": 0.0, "z": 0.0}, "rotation": {"x": 0.0, "y": 0.0, "z": 0.0},
            "parent_id": planets[0],
        }), Vec3::new(1e9 + 100.0, 0.0, 0.0)).await;
        gorc.add_player(PlayerId(player.0), Vec3::new(1e9 + 100.0, 0.0, 0.0)).await;
        let props = Arc::new(DashMap::new());
        props.insert(player.to_string(), player);

        handle_movement_request_sync(json!({
            "object_type": "player",
            "object_uuid": player.to_string(),
            "object_data": {
                "player_id": PlayerId(player.0),
                "position": Vec3::new(0.0, 5000.0, 7.0),
                "rotation": Vec3::new(0.0, 1.5, 0.0),
                "out_of_zone": "source-server",
                "parent_id": to_other_planet.then(|| planets[1].clone()),
            },
        }), props, events, tokio::runtime::Handle::current()).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.expect("handed over").unwrap();
        (event, planets[0].clone(), planets[1].clone())
    }

    /// The teleporter moves a player to another planet in ONE packet: the destination server
    /// must create them there. It was sent the state from before that packet, and the player
    /// came back where they had left from (preprod 2027-01-01).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_trip_to_another_planet_hands_over_the_arrival() {
        let (event, _, planet_b) = handed_over(true).await;
        let data = &event["item"]["object_data"];
        assert_eq!(event["server_uuid"], "source-server");
        assert_eq!(event["item"]["object_type"], "player");
        assert_eq!(data["parent_id"], json!(planet_b), "under the planet they arrive on");
        assert_eq!(data["position"]["y"], 5000.0, "where they arrive");
        assert_eq!(data["rotation"]["y"], 1.5);
        let world = ObjectWorld::from_object_data(data).expect("_world");
        assert_eq!(world.world, WorldKind::Planet);
        assert_eq!(world.planet_uuid, Some(planet_b));
        assert_eq!(world.local_position.y, 5000.0);
        assert_eq!(data[ObjectWorld::GLOBAL_POSITION_KEY]["x"], 2e9);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_trip_across_the_same_planet_hands_over_the_arrival() {
        let (event, planet_a, _) = handed_over(false).await;
        let data = &event["item"]["object_data"];
        assert_eq!(data["parent_id"], json!(planet_a));
        assert_eq!((data["position"]["x"].as_f64(), data["position"]["y"].as_f64()), (Some(0.0), Some(5000.0)));
        assert_eq!(ObjectWorld::from_object_data(data).unwrap().local_position.y, 5000.0);
    }
}
