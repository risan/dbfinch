//! Captures SQL Server messages that tiberius logs while polling a user query.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};

use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::span::{Attributes, Id, Record};
use tracing::{Dispatch, Event, Level, Metadata, Subscriber};

use super::{ExecEvent, Sink};

const TOKEN_TARGET: &str = "tiberius::tds::stream::token";
const MAX_MESSAGES: usize = 128;
const MAX_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Messages {
    pending: Vec<String>,
    count: usize,
    bytes: usize,
    limit_reached: bool,
}

pub(super) struct MessageCapture {
    messages: Arc<Mutex<Messages>>,
    dispatch: Dispatch,
}

impl MessageCapture {
    pub(super) fn new() -> Self {
        let messages = Arc::new(Mutex::new(Messages::default()));
        let dispatch = Dispatch::new(TokenSubscriber(messages.clone()));
        Self { messages, dispatch }
    }

    /// The dispatcher is active only while this driver future is polled.
    pub(super) fn observe<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        future.with_subscriber(self.dispatch.clone())
    }

    pub(super) fn forward(&self, sink: &mut Sink<'_>) {
        let pending = std::mem::take(&mut self.messages.lock().unwrap().pending);

        for message in pending {
            sink(ExecEvent::Message(message));
        }
    }
}

struct TokenSubscriber(Arc<Mutex<Messages>>);

impl Subscriber for TokenSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target() == TOKEN_TARGET && *metadata.level() == Level::DEBUG
    }

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }

        let mut messages = self.0.lock().unwrap();
        if messages.limit_reached {
            return;
        }

        let mut message = EventMessage::default();
        event.record(&mut message);
        let Some(text) = message.0 else {
            return;
        };

        if messages.count == MAX_MESSAGES || messages.bytes + text.len() > MAX_BYTES {
            messages.limit_reached = true;
            messages
                .pending
                .push("Additional SQL Server messages were omitted.".into());
            return;
        }

        messages.count += 1;
        messages.bytes += text.len();
        messages.pending.push(text);
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        // This subscriber only enables events.
        Id::from_u64(1)
    }

    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[derive(Default)]
struct EventMessage(Option<String>);

impl Visit for EventMessage {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.0 = Some(value.to_owned());
        }
    }
}
