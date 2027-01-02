use std::fmt::Write;
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Filter, Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Horizon modules whose INFO lines are per player × per object GORC chatter (zone
/// entered/exited, subscribed, object registered): thousands of lines/s under load,
/// enough to rotate the horizon pod log within seconds. Their warnings still show.
const QUIET_TARGETS: &[&str] = &[
    "horizon_event_system::gorc::instance=warn",
    "horizon_event_system::system::emitters=warn",
];

/// GORC warns at each registration of an object seen from further than 1 km (`very large zone radius`):
/// small buildings are (1 501 m), and read on demand they are registered all day long. Nothing to act
/// on, the distances are the definitions'. Its other warnings still show.
struct NoRadiusWarning;

const RADIUS_WARNING: (&str, &str) = ("horizon_event_system::gorc::instance", "very large zone radius");

impl<S: Subscriber + for<'a> LookupSpan<'a>> Filter<S> for NoRadiusWarning {
    fn enabled(&self, _: &tracing::Metadata<'_>, _: &Context<'_, S>) -> bool {
        true
    }

    fn event_enabled(&self, event: &Event<'_>, _: &Context<'_, S>) -> bool {
        event.metadata().target() != RADIUS_WARNING.0 || !message_of(event).contains(RADIUS_WARNING.1)
    }
}

fn message_of(event: &Event<'_>) -> String {
    struct Message(String);
    impl Visit for Message {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                let _ = write!(self.0, "{value:?}");
            }
        }
    }
    let mut message = Message(String::new());
    event.record(&mut message);
    message.0
}

/// Installs the tracing subscriber of the calling plugin. Every plugin .so carries its
/// own copy of the tracing globals, so each one must call this for its logs to show.
///
/// `log_level` (plugins.toml) is a level ("info") or an `EnvFilter` directive list
/// ("info,dyingstar_generic_props::lod=debug"). The GORC chatter of [`QUIET_TARGETS`]
/// is silenced unless the directives mention `horizon_event_system` themselves, e.g.
/// `log_level = "info,horizon_event_system=info"` brings it back.
pub fn init(log_level: &str) {
    let filter = EnvFilter::try_new(directives(log_level)).unwrap_or_else(|e| {
        eprintln!("invalid log_level {log_level:?} ({e}), falling back to info");
        EnvFilter::new("info")
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_filter(NoRadiusWarning))
        .try_init()
        .ok(); // Ignore errors if already initialized
}

fn directives(log_level: &str) -> String {
    let mut directives = log_level.trim().to_string();
    if directives.is_empty() {
        directives.push_str("info");
    }
    if !directives.contains("horizon_event_system") {
        for target in QUIET_TARGETS {
            directives.push(',');
            directives.push_str(target);
        }
    }
    directives
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiets_gorc_by_default() {
        let d = directives("info");
        assert_eq!(d, "info,horizon_event_system::gorc::instance=warn,horizon_event_system::system::emitters=warn");
        assert!(EnvFilter::try_new(&d).is_ok());
        assert!(directives(" ").starts_with("info,"));
    }

    #[test]
    fn only_the_warning_about_radiuses_is_hidden() {
        #[derive(Clone, Default)]
        struct Written(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Written {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let written = Written::default();
        let writer = written.clone();
        let subscriber = tracing_subscriber::registry()
            .with(EnvFilter::new(directives("info")))
            .with(tracing_subscriber::fmt::layer().with_writer(move || writer.clone()).with_filter(NoRadiusWarning));
        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(target: "horizon_event_system::gorc::instance", "⚠️ GORC: Object {} has very large zone radius {:.1} - this significantly increases spatial query cost.", 1, 1501.0);
            tracing::warn!(target: "horizon_event_system::gorc::instance", "another warning of GORC");
            tracing::info!(target: "horizon_event_system::gorc::instance", "its chatter");
            tracing::warn!(target: "a_plugin", "very large zone radius, said a plugin");
        });
        let written = String::from_utf8(written.0.lock().unwrap().clone()).unwrap();
        assert!(!written.contains("1501.0"), "{written}");
        assert!(written.contains("another warning of GORC"), "{written}");
        assert!(!written.contains("its chatter"), "{written}");
        assert!(written.contains("said a plugin"), "{written}");
    }

    #[test]
    fn explicit_horizon_directive_wins() {
        assert_eq!(directives("info,horizon_event_system=debug"), "info,horizon_event_system=debug");
    }
}
