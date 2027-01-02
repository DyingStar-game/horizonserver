use std::sync::Arc;
use horizon_event_system::{EventError, GorcObjectId};
use tracing::{debug, info, error};
use serde_json;

use ds_common::events::GenericPropsRequest;
use crate::streaming::Objects;

pub fn handle_object_delete(
		objects: &Arc<Objects>,
		event: serde_json::Value,
	) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
		// Parse request first
		debug!("🎮 GenericPropsPlugin: Handling object delete event {:?}", event);
		let req_data = serde_json::from_value::<GenericPropsRequest>(event)
		.map_err(|e| {
			error!("🚀 Plugin: ❌ Failed to parse GenericPropsRequest: {}", e);
			EventError::HandlerExecution("Invalid delete request format".to_string())
		})?;
		debug!("🎮 GenericPropsPlugin: Handling object delete req_data {:?}", req_data);
		objects.note_deleted(&req_data.object_uuid);

		// Spawn an async task to perform awaitable operations so this function can remain synchronous
		let tasks = objects.tasks.clone();
		let objects = Arc::clone(objects);
		tasks.spawn(async move {
			let uuid = req_data.object_uuid;
			if objects.remove(&uuid).await {
				// The one created again under this uuid starts its delivery streams over.
				if let Ok(gorc_id) = GorcObjectId::from_str(&uuid) {
					crate::lod::forget_object(gorc_id);
				}
				info!("🎮 GORC: ✅ Deleted object instance from GORC: {}", uuid);
			} else if objects.on_demand() {
				debug!("🎮 GORC: {} deleted while it is not in memory", uuid);
			} else {
				error!("🎮 GORC: ❌ Unknown props uuid in delete request (not in props map and not a valid GORC ID): {}", uuid);
			}
		});
		Ok(())
	}
