//! Records what the code under test logs.

use std::fmt;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

/// The events logged while it is a layer of the subscriber, one line each.
#[derive(Clone, Default)]
pub(crate) struct LoggedEvents(Arc<Mutex<Vec<String>>>);

impl LoggedEvents {
    pub(crate) fn lines(&self) -> Vec<String> {
        self.0.lock().expect("logged events").clone()
    }
}

impl<S: Subscriber> Layer<S> for LoggedEvents {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut line = LoggedLine::default();
        event.record(&mut line);
        let metadata = event.metadata();
        self.0.lock().expect("logged events").push(format!(
            "{} {} {}{}",
            metadata.level(),
            metadata.target(),
            line.message,
            line.fields
        ));
    }
}

#[derive(Default)]
struct LoggedLine {
    message: String,
    fields: String,
}

impl Visit for LoggedLine {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields += &format!(" {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.fields += &format!(" {}={value}", field.name());
    }
}
