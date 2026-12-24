//! Records the store's diagnostics on this thread.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use parking_lot::Mutex;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::subscriber::{DefaultGuard, NoSubscriber};
use tracing::{Dispatch, Event, Metadata, Subscriber};

/// The fields of one event by name; its text is `message`.
type Fields = BTreeMap<String, String>;

#[derive(Clone, Default)]
pub struct Events(Arc<Mutex<Vec<Fields>>>);

/// Keeps the events coming until it is dropped.
pub struct Recording {
    _default: DefaultGuard,
    _second: Dispatch,
}

impl Events {
    #[must_use]
    pub fn record(&self) -> Recording {
        Recording {
            _default: tracing::subscriber::set_default(self.clone()),
            // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
            _second: Dispatch::new(NoSubscriber::default()),
        }
    }

    fn matching(&self, message: &str) -> Vec<Fields> {
        let events = self.0.lock();
        let says = |event: &&Fields| event.get("message").is_some_and(|m| m.contains(message));
        events.iter().filter(says).cloned().collect()
    }

    pub fn count(&self, message: &str) -> usize {
        self.matching(message).len()
    }

    pub fn only(&self, message: &str) -> Fields {
        let mut events = self.matching(message);
        assert_eq!(events.len(), 1, "{message}: {events:?}");
        events.remove(0)
    }
}

struct Reader<'a>(&'a mut Fields);

impl Visit for Reader<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
}

impl Subscriber for Events {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("akort_client")
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        let mut fields = Fields::new();
        event.record(&mut Reader(&mut fields));
        self.0.lock().push(fields);
    }

    fn enter(&self, _: &Id) {}

    fn exit(&self, _: &Id) {}
}
