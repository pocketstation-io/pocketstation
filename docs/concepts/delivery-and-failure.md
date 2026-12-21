# Set delivery behavior for each route

Every destination receives data through its own finite queue. A slow model,
network connection, recorder, or application consumer can affect its route;
it cannot silently create an unbounded backlog or stall unrelated routes.

The normal APIs choose finite settings for their work. Advanced packages use
`RouteSettings` when they need to select the accepted media or change delivery
behavior explicitly.

## Start with the normal APIs

```rust,no_run
use pocketstation::{Session, Source};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let session = Session::new();
let application = session.capture(Source::application("Spotify"))?;

application.send(session.polled_audio()?)?;
application.record("application")?;
# Ok(())
# }
```

Each call creates a separate route. Polled audio may saturate while recording
continues, and recording may fail while another Connector continues. The final
Session outcome reports each failure.

Each multistem recording route requests 1,200 ms of buffer capacity. At the
default 20 ms cadence this holds 60 frames per stem. Shorter cadences are
limited to 63 queued frames because the receiver may still own one frame in
the 64-slot pool. The writer consumes frames as soon as they arrive. A full
queue still drops the newest frame and counts the loss on that route.

Compare the recording destination's `queue_full_drops_total` and
`sequence_discontinuities_total` with the stem's timestamp gaps. A sequence
break can originate before the recorder even when its queue never filled.
Increasing recording capacity cannot recover missing input samples or restart
an interrupted microphone processor.

## Understand the delivery settings

`RouteSettings` contains two decisions:

- `MediaCaps` describes the media accepted by the route.
- `DeliveryPolicy` describes timing, queue pressure, loss, copying, and
  observations.

The complete settings are:

| Setting | Question it answers |
|---|---|
| `MediaCaps` | Which signal class, sample format, rate, channels, or schema can move? |
| `ClockDomain` | Which clock supplies timestamps? |
| latency and jitter budgets | How much queued age may the route accept? |
| `BackpressurePolicy` | What happens when capacity is full? |
| `DeliverySemantics` | Is delivery realtime best effort, ordered, or non-realtime exact delivery? |
| `LossPolicy` | May data be dropped, concealed, or treated as terminal failure? |
| `CopyPolicy` | May a frame be shared, moved, or copied to a branch pool? |
| `RouteObservability` | Which counters and timing observations are retained? |
| maximum payload bytes | What is the largest accepted typed payload? |

`RouteSettings::realtime_audio()` selects nonblocking delivery for callback-fed
PCM. `RouteSettings::bounded_async()` selects a finite queue for off-realtime
signals. Connected ports still negotiate their concrete media format.

Change delivery without rebuilding the media requirements:

```rust
use pocketstation::{BackpressurePolicy, DeliveryPolicy, RouteSettings};

let delivery = DeliveryPolicy::realtime_audio()
    .with_backpressure(BackpressurePolicy::DropOldest);
let settings = RouteSettings::realtime_audio().with_delivery_policy(delivery);
```

## Choose backpressure deliberately

`DropNewest` preserves data already queued and rejects the newest item.
`DropOldest` favors fresh realtime media by evicting the oldest item.
`BoundedQueue` permits a producer to wait only where blocking is allowed.
`BlockForbidden` turns saturation into an explicit upstream error.

Do not put a blocking policy on a capture callback or realtime worker. The
compiler rejects incompatible safety and execution settings before start.

## Keep queued age visible

Capacity alone does not prevent stale media. A finite queue can still contain
audio that is too old for a live conversation. Read route latency observations
and enforce the workflow's latency budget. Report p50, p95, p99, and maximum
with units when making a latency claim.

For generated speech, cancellation removes matching output that remains in
Core's sender queues. A Connector and receiver must separately report what they
discarded. Core cannot recall packets already sent or prove which loudspeaker
sample a person heard.

## Preserve discontinuities

A dropped frame, restarted Source, changed generation, clock reset, or cancelled
output must remain visible. Do not repair sequence numbers by pretending the
missing media existed. Use discontinuity epochs and observations to tell a
consumer when continuity changed.

## Handle route failure

When a destination fails:

1. inspect its route metrics and structured failure;
2. determine whether the Source and other routes remain healthy;
3. stop or cancel according to application policy;
4. require the terminal Session outcome; and
5. retry only after the provider's stated retry condition is met.

Provider retries must have a finite attempt count, per-attempt deadline, total
elapsed deadline, and cancellation. Core does not invent provider credentials,
reconnection tokens, or retry rules.

## Understand async completion and deadlines

An async operator may have a completed response waiting when its executor next
runs. If cancellation, that response and the process timer are ready together,
explicit cancellation wins. Otherwise the ready response is consumed before the
timer, consistent with Tokio's timeout future. A still-pending operation expires
at the configured deadline and follows its declared failure/cleanup policy.
Once a native request is cancelled, its later output remains discarded.

An operator may opt into `AsyncNode::recover_after_timeout`. The default returns
`ProcessRecovery::Unsupported`, preserving the declared failure policy. A
`Resumed` result means the same owned worker has quiesced expired work, discarded
late output and reset its state. This single owned recovery future can remain
pending while Session is active; it accepts no further process request. The
process deadline remains unchanged. The runtime discards the finite queued input
snapshot before accepting fresh input. Explicit cancellation still wins. Built-in AEC
uses this lifecycle with explicit processing generations and discontinuities.

Lifecycle wait expiry does not prove a native worker has stopped. Session retains
pending operator cleanup and its owned runtime, reports failure and unjoined
observations, and preserves that failure even after a later Stop observes an
actual join. Graceful lifecycle expiry cancels the pending recovery before output
bridges join. Native workers explicitly opt into retaining close custody with
`AsyncNode::retain_close_after_timeout`; default async close still times out and
is cancelled. Session Drop can still wait for an opted-in truly blocked native call.

These cooperative deadlines do not guarantee OS scheduling latency or prove that
a response was rendered within its budget. Read processing duration, drops,
interruptions and finalization outcomes separately. Deadline durations and capture
callback scheduling are unchanged by this completion rule.

## Continue developing

- [Send Session audio to an external system](../guides/connectors.md)
- [Troubleshoot capture, delivery, and shutdown](../troubleshooting.md)
- [Read events, metrics, outcomes, and errors](../reference/events-and-errors.md)
