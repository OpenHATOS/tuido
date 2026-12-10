//! The service's OpenTelemetry instruments. No-ops unless `[otel]` installed
//! a global meter provider.
//!
//! Attributes are request types, outcomes (error codes), actions and
//! statuses only: never todo text.

use opentelemetry::KeyValue;
use opentelemetry::metrics::{Counter, Histogram, Meter, UpDownCounter};
use tuido_core::model::Status;

pub struct Metrics {
    requests: Counter<u64>,
    duration_ms: Histogram<f64>,
    todos_changed: Counter<u64>,
    connections: UpDownCounter<i64>,
    subscribers: UpDownCounter<i64>,
}

impl Metrics {
    pub fn new(meter: &Meter) -> Metrics {
        Metrics {
            requests: meter
                .u64_counter("tuido.requests")
                .with_description("Requests handled, by type and outcome")
                .build(),
            duration_ms: meter
                .f64_histogram("tuido.request.duration")
                .with_unit("ms")
                .with_description("Time to handle one request")
                .build(),
            todos_changed: meter
                .u64_counter("tuido.todos.changed")
                .with_description("Todo changes, by action and resulting status")
                .build(),
            connections: meter
                .i64_up_down_counter("tuido.connections")
                .with_description("Open client connections")
                .build(),
            subscribers: meter
                .i64_up_down_counter("tuido.subscribers")
                .with_description("Open event subscriptions")
                .build(),
        }
    }

    /// One handled request. `outcome` is `"ok"` or an error code.
    pub fn request(&self, kind: &'static str, outcome: &'static str, duration_ms: f64) {
        let attrs = [
            KeyValue::new("request.type", kind),
            KeyValue::new("outcome", outcome),
        ];
        self.requests.add(1, &attrs);
        self.duration_ms.record(duration_ms, &attrs);
    }

    /// One successful change. `status` is the todo's effective status
    /// afterwards; `None` for deletions.
    pub fn todo_changed(&self, action: &'static str, status: Option<Status>) {
        let mut attrs = vec![KeyValue::new("action", action)];
        if let Some(s) = status {
            attrs.push(KeyValue::new("status", status_str(s)));
        }
        self.todos_changed.add(1, &attrs);
    }

    /// Count an open connection until the returned value drops.
    pub fn connection(&self) -> Live {
        Live::new(self.connections.clone())
    }

    /// Count an open subscription until the returned value drops.
    pub fn subscriber(&self) -> Live {
        Live::new(self.subscribers.clone())
    }
}

/// Decrements its counter on drop (connection or subscription ended).
pub struct Live(UpDownCounter<i64>);

impl Live {
    fn new(counter: UpDownCounter<i64>) -> Live {
        counter.add(1, &[]);
        Live(counter)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.add(-1, &[]);
    }
}

/// The wire (serde snake_case) name.
fn status_str(s: Status) -> &'static str {
    match s {
        Status::Pending => "pending",
        Status::InProgress => "in_progress",
        Status::Done => "done",
        Status::Blocked => "blocked",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_names_match_the_wire() {
        for s in [
            Status::Pending,
            Status::InProgress,
            Status::Done,
            Status::Blocked,
        ] {
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::Value::from(status_str(s))
            );
        }
    }
}
