use axum::{
    Router,
    body::{Body, to_bytes},
    extract::Request,
    http::Method,
    middleware::Next,
};
use dagaz_protocol::{AckPhase, PlaybackAck};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub(super) struct HandoffTiming(Arc<Mutex<Vec<PlaybackAck>>>);

impl HandoffTiming {
    pub(super) fn wrap(&self, app: Router) -> Router {
        let timing = self.clone();
        app.layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let timing = timing.clone();
                async move {
                    if request.method() != Method::POST
                        || request.uri().path() != "/api/v1/playback/acks"
                    {
                        return next.run(request).await;
                    }
                    let (parts, body) = request.into_parts();
                    let body = to_bytes(body, 4096).await.unwrap();
                    let ack: PlaybackAck = serde_json::from_slice(&body).unwrap();
                    if matches!(ack.phase, AckPhase::Stopped | AckPhase::Started) {
                        timing.0.lock().unwrap().push(ack);
                    }
                    next.run(Request::from_parts(parts, Body::from(body))).await
                }
            },
        ))
    }

    pub(super) fn assert_positions(&self) {
        let events = self.0.lock().unwrap();
        let stops = events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event.phase, AckPhase::Stopped))
            .collect::<Vec<_>>();
        assert_eq!(stops.len(), 2, "Expected one source stop in each direction");
        for ((stop_index, stop), direction) in stops
            .into_iter()
            .zip(["Android -> Windows", "Windows -> Android"])
        {
            let (start_index, start) = events
                .iter()
                .enumerate()
                .find(|(_, event)| {
                    event.operation_id == stop.operation_id
                        && matches!(event.phase, AckPhase::Started)
                })
                .expect("Target start acknowledgement");
            assert!(
                stop_index < start_index,
                "Source must stop before target starts"
            );
            assert_eq!(start.epoch, stop.epoch + 1);
            let stopped = stop.position_ms.expect("Source stop position");
            let started = start.position_ms.expect("Target start position");
            let difference = stopped.abs_diff(started);
            println!(
                "{direction}: stopped={stopped} ms, started={started} ms, difference={difference} ms"
            );
            assert!(
                difference <= 500,
                "Position drift exceeded 500 ms for {direction}"
            );
        }
    }
}
