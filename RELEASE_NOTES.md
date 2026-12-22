# PocketStation release notes

This page covers user-visible changes in the PocketStation 1.x release line.

## Unreleased

## 1.1.22 — 2026-12-22

Optional AEC continues handling the selected playback reference when an
established microphone pauses and its reference queue fills. Microphone
processing can resume on the same source when input returns, instead of failing
with an unmatched-input capacity error after a finite processing delay.

The 80 ms holding limit and 100 ms processing deadline remain unchanged;
20 ms input uses four queue frames. Actual source gaps, discarded frames and
cleanup observations remain visible. This change does not synthesize microphone
audio, substitute raw output or override source permissions and cancellation.
Missing reference and a native call that never returns retain their existing
failure limits.

Public APIs, the C ABI and default features are unchanged. Upgrade with
`cargo add pocketstation@=1.1.22`.

## 1.1.21 — 2026-12-21

Optional AEC processing now recovers after a finite command overrun. The same
native worker discards the expired result, resets interrupted processing and
resumes the processed microphone after the reset acknowledgement. The 100 ms
processing deadline, selected sources and permission fences remain enforced.
Actual missing audio is still reported; a reference-only interruption does not
invent a microphone gap.

Stop and cancellation retain ownership of pending native cleanup. Generic
operators keep their existing failure policy and close timeout. A truly
blocked in-process native call can still make Drop wait; retain the Session
owner when cleanup is uncertain.

Rust recovery hooks are additive; rebuild Rust consumers. The C ABI and default
feature selection are unchanged. Upgrade with `cargo add pocketstation@=1.1.21`.

## 1.1.20 — 2026-12-16

Microphone input on macOS now drains every accepted packet without requiring
another callback. Retained packets no longer signal a false interruption that
resets the reader. Genuine overflow still reports a discontinuity.

Operator polling now consumes an already-ready response before enforcing the
pending-response deadline. Multistem recording keeps up to 60 ordered frames
per source, allowing short writer stalls without immediately dropping audio.

The public Session API, capture permissions, source identity and opt-in AEC
selection are unchanged. A stalled consumer can still lose audio. Inspect the
per-source recording and processing observations when diagnosing interruptions.

## 1.1.19 — 2026-12-15

With the optional `aec` feature, `Session::echo_cancel` can process playback
that arrives before the microphone starts. When the reference-frame queue fills
during microphone startup, the engine analyzes the oldest real playback frame
before accepting another. Peer clock checks and the 80 ms future-reference limit
remain enforced.

Public APIs, default features and capture permissions are unchanged. Upgrade
with `cargo add pocketstation@=1.1.19`.

## 1.1.18 — 2026-12-11

Application-only discovery on macOS no longer enumerates microphone devices.
This applies to `LocalSourceProvider::discover` with
`SourceQuery::ByKind(SourceKind::Application)`, `discover_process_instances`,
and source checks for selected-application capture. Broad `discover_sources`
continues to include microphone inventory. Existing APIs and selected process
identities are preserved; no migration is required.

Upgrade with `cargo add pocketstation@=1.1.18`. This change does not add a new
capture permission or extend the supported macOS capture versions.

## 1.1.17 — 2026-11-07

- Discover Windows application audio across all active render outputs, including non-default routes. Repeated observations of the same process remain one source, with playing state preserved.
- Reject stale Windows process selections after the source application exits, including when another handle retains its process object. Public APIs and capture scope are unchanged.

## 1.1.16

- Fix native macOS source compilation with older Apple SDK headers by declaring the documented process-restoration setter privately when needed. The macOS 26 runtime check and explicit disabling of process restoration remain unchanged.
- Add macOS 15 to the existing native-library CI matrix to cover older SDK compilation alongside current macOS and Windows builds.

## 1.1.15

- Add `discover_process_instances`, `ObservedProcessInstance`, `ApplicationProcessSet`, and `Session::capture_process_set` for an explicitly declared set of observed process incarnations. Stale observations are rejected instead of silently following replacement processes.
- Add C ABI 1.2 discovery, process-set capture, external-source metrics and stop-outcome records while preserving existing record layouts and legacy entry points. Engine and Session handles remain available for diagnostics when native cleanup is unconfirmed.
- Explicit process-set capture requires macOS 26 or later and the existing capture permissions. It captures audio from the declared processes; it does not isolate individual browser tabs.
- Retain partial recording writer failure reports, including frames written before a failure and finalization details.

## 1.1.14 — 2026-10-11

### Observe native startup and retain uncertain cleanup

`SessionStartCancellation::observed()` opts into native startup observations.
Cloned tokens expose up to 64 independent current opens and the first 128
completed calls, with explicit busy, omission and truncation counters. Static
operation tags distinguish discovery, property access, acquisition, registration,
start and rollback. Records contain ordinals, monotonic times and optional
native statuses; they do not contain audio, source identifiers or callback logs.
Default tokens retain their existing behavior and allocate no observation state.

Cancellation is checked between synchronous native operations, including after
late registration returns. It prevents later acquisition, start, reader creation
and stem preparation once observed. It does not preempt a pending operating-system
call or promise a startup deadline. Current macOS diagnosis has observed blocked
registration and unregister calls; useful audio and latency qualification remain
separate.

The public `SessionStartError::rollback_failures_total()` preserves reported
cleanup failures alongside the primary error and cancellation classification.
An uncertain native cleanup retains callback context and its ownership lease,
without a second cleanup attempt from `Drop`. A process-wide 64-owner budget
preserves concurrent captures; uncertainty blocks future native tap admissions.
No automatic process or operating-system restart is implemented. A zero reported
rollback count alone does not establish physical device release.

Release publication and recovery now check out and validate the exact selected
tag in every job. The main workflow controller remains separately bound for
manual recovery. Registry visibility queries have fixed time and byte limits,
reject redirects and unexpected statuses, and never republish a visible version.
An existing version's visibility is separate from archive checksum verification.

## 1.1.13 — 2026-10-06

### Retain and extract source-aware audio context

`Session::audio_history` retains only explicitly routed stems through the
existing Endpoint runtime. Defaults are 30 seconds, 16 MiB of PCM and
4,096 buffers shared across stems; the first reached limit evicts older audio.
`retain_audio` declares the route. `AudioHistory::read_clip` returns original
channel samples, exact sample bounds and source/session/stem/clock provenance.
Pending post-context, expired pre-context, gaps and worker failures have typed
errors. Stop preserves audio within those limits; cancellation purges it. No detector,
implicit microphone capture or source mixing is introduced.

`RecordedAudio::read_clip` extracts the same source-aware context from finalized
Session recordings, verifies the selected WAV and includes intersecting
discontinuities. External detector intervals use `RecordingClipWindow`; Core
owns time/sample mapping and audio extraction. Python and Node project these
APIs without a second retention or slicing implementation.

### Optional echo processing

Echo cancellation is available through `Session::echo_cancel` when the `aec`
Cargo feature is enabled. Default builds omit the WebRTC processing engine.
The microphone and playback reference are selected explicitly; application-only
capture continues to work without a microphone. Session reports processing
availability and rejects known already-processed microphone ancestry or a
second cancellation stage. Unknown input processing is reported as unknown.

`Session::native_aec` can request an exact playback output device without the
portable engine. Unsupported routes fail before microphone delivery. The current
Windows implementation validates an active AEC effect on the opened WASAPI
capture client; this is not a claim of measured acoustic quality. macOS and
Linux native routes remain unsupported. Physical double-talk and route-change
qualification remain in progress.

## 1.1.12 — 2026-09-26

macOS microphone frames now preserve a continuous sample timeline when native
packet sizes differ from the selected 10 ms or 20 ms Session frame size. This
fixes a regression in 1.1.11 that could report periodic timestamp discontinuities
without losing audio frames.

The first timestamp remains anchored to capture time. Subsequent timestamps
advance by represented samples; explicit capture gaps still reset partial
framing and remain observable. Conversion and framing stay on the reader worker,
and the realtime callback is unchanged. Public APIs and queue capacities are unchanged.

## 1.1.11 — 2026-09-24

### Observe whether a microphone is usable

Starting a Session and opening a device no longer have to stand in for media
readiness. Each built-in Source now exposes three separate facts through
`RunningSession::metrics_snapshot`:

- `source_native_format` reports the sample rate, channel count, and PCM
  representation actually opened by the native backend;
- `source_activity` reports first-frame and latest-frame delivery; and
- `source_signal` reports exact-zero, nonzero, non-finite, peak, and RMS
  measurements for the latest canonical PCM frame.

`SessionSourceActivityPolicy` distinguishes a Source awaiting its first frame,
an active Source, a first-frame timeout, and a later stall. A caller-supplied
`SessionSourceSignalPolicy` separately distinguishes no samples, pending or
sustained exact digital zero, signal below the caller's numeric thresholds,
signal meeting those thresholds, and non-finite samples. PocketStation does
not supply universal time or signal thresholds and does not treat numeric
signal as proof of speech or audibility.

### Open native microphone formats on macOS

The macOS microphone backend now accepts the device's advertised PCM format,
including common 8, 16, 24, 32, 44.1, 48, and 96 kHz rates and supported
integer or floating-point representations. Conversion, channel reduction, and
rate conversion to PocketStation's canonical mono 48 kHz `f32` signal happen
on the reader worker, not the Core Audio callback. Source timestamps and
streaming rate-conversion phase are preserved across native packets.

This expands valid acquisition formats. It does not claim that an operating
system or Bluetooth profile already delivering zero-valued samples has been
repaired.

### Recover one microphone without stopping healthy stems

`RunningSession::replace_microphone_source` opens an exact host-selected
device before detaching the current microphone. If preparation or open fails,
the current microphone remains attached.

`RunningSession::reopen_microphone_source` is the explicit teardown-first operation
for routes that must close before the same device can be acquired again. If
reopening fails after detach, that microphone stem remains detached while
unrelated application or system-audio stems continue.

Both operations retain the logical stem and routes while advancing source
generation and discontinuity. Replacement metrics report attempts, completed
operations, pre-attach failures, response timeouts, current physical source,
and continuity. Success means the device was opened and attached; callers must
still apply their own first-frame and signal windows. PocketStation never
chooses a fallback device or retries automatically.

## 1.1.10 — 2026-09-04

Windows applications can now use PocketStation's default features in debug
builds. The Opus dependency uses the current libopus bindings, which link the
same Microsoft C runtime as the Rust application.

Applications that already own part of the host audio stack can select only the
PocketStation driver they need:

```toml
pocketstation = {
  version = "1.1.10",
  default-features = false,
  features = ["pipewire-capture"]
}
```

The available driver features are `coreaudio-capture`, `wasapi-capture`,
`pipewire-capture`, and `alsa-fallback`. The normal `native-capture` feature
still enables all drivers for the current platform.

## 1.1.9 — 2026-09-04

Capture the complete desktop output mix through the same Session API used for
selected applications and microphones:

```rust
use pocketstation::{Session, Source};

let session = Session::new();
let system_audio = session.capture(Source::system_audio())?;
system_audio.send(session.polled_audio()?)?;
let mut running = session.start()?;
```

Use `Source::application` when only one application should enter the Session.
Use `Source::system_audio` when the workflow intentionally needs every sound
playing through the computer. Both retain their own source and stem identity
when routed, recorded, or sent to a Connector.

## 1.1.8 — 2026-09-04

Applications that only use desktop capture can now leave Opus out of their
build. This keeps the capture-only dependency set smaller and avoids linking an
unused native codec library.

The default features are unchanged and continue to include desktop capture and
Opus. To build a PCM capture application without Opus:

```toml
pocketstation = { version = "1.1.8", default-features = false, features = ["native-capture"] }
```

PocketStation now checks this feature combination on Linux, macOS, and Windows
before publishing a release.

## 1.1.7 — 2026-09-03

Route metrics no longer report a queue depth above the route's configured
capacity when producer and consumer counters are sampled concurrently. Audio
delivery and queue storage are unchanged.

```console
cargo update -p pocketstation --precise 1.1.7
```

## 1.1.6 — 2026-09-03

Configure route delivery with one consistent set of names.

### Added

Advanced integrations can now configure `RouteSettings` as accepted media plus
a separate `DeliveryPolicy`. `ExecutionSafety`, `RouteObservability`, and
`RouteLatencyMeasurement` name the corresponding runtime decisions directly.

Session operator metrics expose aggregate input delivery through
`input_delivery`, with per-port details available in `input_ports`.

### Changed

Connector, Endpoint, Operator, subscription, and observation APIs now use the
same route-settings vocabulary.

```console
cargo update -p pocketstation --precise 1.1.6
```

## 1.1.5 — 2026-09-01

Send Session audio to an external system with one function or one focused Rust
type.

### Create a Connector

Use `Connector::from_audio_fn` when a destination needs only one send
operation:

```rust
let destination = session.destination(Connector::from_audio_fn(|frame| {
    publish(frame.samples())?;
    Ok(())
})?)?;

application.send(destination)?;
```

Implement `AudioConnector` when the provider opens and closes a connection.
One Connector value can receive several source-aware stems through one
lifecycle. Separate values remain independent destinations with their own
queues, failures, and shutdown outcomes.

PocketStation keeps Connector work off realtime, bounds each route, preserves
frame lineage, and joins the provider during drain, abort, startup rollback, or
failure. The existing manifest and driver APIs remain available for
distributable integrations that need typed configuration, secrets, named
inputs, readiness, and provider observations.

### Operate capture safely

The guides now show how to inspect permission without prompting, store a
discovered source only for its reported persistence scope, rediscover after a
process or device disappears, reject ambiguous application matches, and make
fallback and provider retry policy explicit.

### Fixed

Repeated microphone permission checks now retain valid WinRT thread state for
the lifetime of the calling thread. This prevents a second non-prompting query
from terminating Python and other embedded hosts on Windows.

PocketStation still returns `NotObservable` when Windows cannot provide a safe
authorization result. Permission checks never display a system prompt.

```console
cargo update -p pocketstation --precise 1.1.5
```

## 1.1.4 — 2026-08-31

Select applications consistently across desktop platforms.

### Added

Application capture now accepts the identifier developers already have. Pass
an exact display name or application identifier for the common case, or use a
stable source identity, process ID, or process instance when the application
needs tighter control. PocketStation resolves the selector before capture and
fails clearly when a name is ambiguous.

```rust
let source = Source::application("Spotify");
let application = session.capture(source)?;
application.send(session.polled_audio()?)?;
```

For interactive voice workloads, a Session can opt into 10 ms capture frames:

```rust
let session = Session::builder()
    .audio_frame_duration(AudioFrameDuration::Ms10)
    .build();
```

### Changed

The 20 ms profile remains the default. Native backends normalize the packet
sizes delivered by Core Audio, PipeWire, ALSA, and WASAPI into the selected
frame duration, so application code receives the same frame size on every
supported desktop platform.

### Fixed

- Multistem recording starts each stem when that stem first produces media, so
  a silent generated-audio stem cannot delay application or microphone
  recording.
- PipeWire capture timestamps retain the source presentation timeline instead
  of using callback arrival time.
- Existing recording error-code discriminants and the C/PKSS ABI remain
  compatible with 1.1.3.

### Compatibility and upgrade

This is a compatible 1.x update. It requires no configuration or data
migration.

```console
cargo update -p pocketstation --precise 1.1.4
```

## 1.1.3 — 2026-08-28

Interrupt generated audio without stopping capture.

Voice applications often need to stop an outdated response as soon as a person
starts speaking again. Stopping the whole Session also stops the microphone,
recording, and every unrelated route.

PocketStation 1.1.3 adds replaceable output to application-owned audio inputs.
An application can begin an output generation, write generated PCM to it, and
cancel only that output. PocketStation rejects later writes for the cancelled
generation and discards its pending frames from Core delivery queues.
Application capture, microphone capture, recording, and unrelated output keep
running.

The relevant Rust methods are:

- `AudioInput::begin_output_generation`
- `AudioInput::try_write_for_output`
- `OutputGeneration::cancel`

Cancellation cannot recall audio that an external service or playback device
has already accepted. A Connector must provide its own playout-clear operation
when that destination supports one.

### Select a macOS application by name

Application capture on macOS now accepts either the exact application name
shown to the user, such as `Brave Browser`, or its bundle identifier. When an
application uses multiple processes, PocketStation captures the processes that
share the same discovered application identity.

If the name matches different applications, selection fails before capture and
asks for the bundle identifier. PocketStation never guesses between ambiguous
matches.

### Reliability

- Multistem recording now preserves the requested `Drain` or `Abort` behavior
  through finalization.
- The default native-capture library builds on Windows with the supported
  observation API.

### Upgrade

This is a compatible 1.x update. It requires no configuration or data migration.

```console
cargo update -p pocketstation --precise 1.1.3
```

## 1.1.2 — 2026-08-23

Use application-owned audio in a Session.

PocketStation 1.1.2 made PCM produced by an application a normal source in the
same Session as desktop application and microphone capture. That audio can use
the same routing, lineage, recording, and delivery behavior as captured
audio.

This release also:

- made lifecycle, timing, discontinuity, delivery, and recording observations
  available to SDK bindings;
- allowed SDK-authored Operators to return generated PCM through the existing
  audio reentry API;
- preserved source identity when multiple stems connect to the same Operator;
  and
- added recording metadata without changing the existing
  `RecordingOutcome` layout.

This was a compatible 1.x update and required no configuration migration.
