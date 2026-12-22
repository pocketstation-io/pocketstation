# Echo cancellation

The package exposes `Session::echo_cancel` with an opt-in `aec`
feature. Default builds omit the WebRTC engine. `aec_available()` reports build
availability; requesting processing without it returns an explicit error before
adding an Operator. The compatibility feature `echo-cancellation` enables `aec`. No
example-package dependency or factory registration is required. This API is
available in 1.1.13; physical acoustic qualification is incomplete.


This feature does not discover or enable OS-provided AEC automatically. Build
availability is separate from device support and acoustic qualification. A device
may already supply processed input; enabling another processor is an explicit
application choice, not an automatic fallback.

## Check input processing

`Session::echo_input_processing(input)` is available without the AEC engine.
It reports `echo_processed: Some(true)` with `evidence: "session"` when the
declared stream has a built-in cancellation stage in its ancestry. Cloning,
passing through another Operator or reentering that stream does not erase this
fact. It describes processing ancestry, not measured cancellation quality.
`None` with `evidence: "unknown"` means Core has no processing evidence; it
does not mean the microphone is raw.

A caller can declare externally processed input with
`input.with_echo_processing(true)`, or explicitly declare unprocessed input
with `false`. Such observations use `evidence: "caller"`; they are application
assertions, not native-device discovery. A caller cannot override known Session
cancellation ancestry by declaring it unprocessed.

`echo_cancel` rejects a known processed microphone before changing its graph.
Starting the Session also checks connections added after declaring the stage.
The guard conservatively follows all upstream Operator inputs: a custom Operator
cannot erase ancestry simply by returning a new stream. Route the existing
processed audio to another consumer instead of adding cancellation again.
Unknown inputs remain supported by this explicit portable-engine API; this is
not an automatic native-selection policy.

## Observe opened input processing

`running.metrics_snapshot()?.source_processing(index)` reports processing for
one opened capture, with its physical source ID, source generation and
discontinuity epoch. Entries follow source declaration order. The three separate
facts are `native_aec_supported`, `echo_processed` and `raw_audio_available`.
Each is optional: unknown is never treated as false. Support does not mean an
effect is active; active processing does not establish reference suitability or
acoustic quality. Raw availability does not mean the delivered input is raw.

Backends can provide a `CaptureProcessingObservationHandle` from the existing
`ActiveCaptureBackend` interface. Its paired reporter publishes complete facts
for that specific open. The Windows WASAPI backend queries effects on the same
opened microphone stream that supplies PCM and subscribes to effect and device
changes. If those APIs or notifications are unavailable, its processing facts
remain unknown. macOS and Linux still report unknown. No operating system,
source name or successful device open is substituted for those facts.

When a backend reports already processed input, portable AEC startup rejects it
before media delivery and rolls back opened resources. A caller declaration
cannot override those opened-stream facts. During execution, Session checks
reported changes before and after AEC work. An observed activation or invalidated
processing state terminates that stage; changing the report back to unprocessed
does not erase the transition. Cancellation and closure still release resources.
These checks do not change the independently captured application or microphone.

A processed replacement microphone is rejected before attachment to a portable
AEC input. Replacement observations use the new open only; an old reporter cannot
change the new source's facts. Source failure or explicit detach clears its active
processing observations. Reopen first detaches the old input, so failed
reacquisition leaves it detached. Restart after choosing a supported input.

These are reported-state checks, not a sample-level native guarantee. A backend
must order effect changes with affected media and invalidate delivery when its
processing observations become obsolete. Current tests simulate backend reports
and exercise the actual Session runtime; they do not qualify physical devices,
native cancellation or automatic selection of a suitable native route.

## Request a native route

`Session::native_aec` records a request for one microphone and one exact output
device. It does not add a portable Operator or enable the WebRTC engine. The
request is available in the lean build, but a capture backend without a native
AEC implementation rejects startup before delivering microphone audio. The
Windows WASAPI backend attempts to bind an exact active microphone and render
endpoint, selects the communications audio category, requests that render
endpoint through Windows' AEC control, and requires an active AEC effect on the
same opened capture client. It rejects unsupported endpoints. macOS and Linux
do not yet implement a native route.

```rust,ignore
let microphone = session.capture(Source::microphone(
    DeviceSelector::id(DeviceId::new("microphone-device-id")),
))?;
session.native_aec(
    &microphone,
    NativePlaybackReference::output(DeviceId::new("output-device-id")),
)?;
microphone.send(session.polled_audio()?)?;
let running = session.start()?;
```

The actual IDs must come from device discovery. The backend must report the
opened microphone identity, exact playback device, enabled/non-bypassed effect
and confirmed reference. Session checks all of them before admitting audio.
It rejects a different input or output device rather than falling back to raw
audio or the portable engine. Native and portable AEC cannot be requested on
the same microphone ancestry; the original microphone remains the output stem
for a native route, with no duplicate processing stage.

If an accepted route is invalidated, Session discards pending microphone frames,
detaches that capture and emits a source failure. Unrelated application stems
continue. A replacement must pass the same checks. Backend reports are
configuration evidence, not a measurement of acoustic echo removal. Session
tests cover route admission and invalidation with controlled backend reports.
A Windows 11 ARM64 VM probe exercised an actual WASAPI microphone open and
classified its virtual endpoint as unsupported for native AEC. It did not
produce an acoustically qualified native route. Notification timing and
physical route changes require further qualification before claiming that no
affected sample can pass during a device transition.

## Run application capture with optional AEC

Build this source example from this checkout. macOS application capture requires
system audio permission; microphone capture requires microphone permission.
The AEC build additionally needs the tools listed below.

```sh
# Application-only capture: no microphone and no AEC build dependency.
cargo run --release --example quickstart -- --application Safari --duration 10

# Select both inputs explicitly; retain application, raw mic and processed mic.
cargo run --release --features aec --example quickstart -- \
  --application Safari --aec --record ./recordings --duration 10
```

Use a running application name, bundle identifier or process ID. Omit
`--application` for the interactive application list. `--microphone` adds a raw
microphone without AEC. `--aec` also selects the microphone and uses only the
selected application's reference. `--system-audio --aec` instead explicitly
selects the full output mix; do not choose it when other applications must be
excluded. No additional reference is opened automatically.

The example prints per-stem frame counts and final AEC observations, then stops
and finalizes recordings after the requested duration. A missing source,
unavailable engine, processing failure or incomplete recording returns a
nonzero exit. Playback may be silent, but missing media is not reported as a
successful recording. Remove only your chosen recording directory when done.

The reference must match the sound reaching the speakers. Other applications,
independent hardware clocks and device changes may violate the supported input
requirements below. This example reports failures; it does not implement or qualify
automatic recovery. Restart it after selecting a supported route. Use headphones
or raw capture when the desired acoustic route has not been qualified.

## Select the two inputs

```rust,no_run
use pocketstation::{AudioInputConfig, PlaybackReference, SampleFormat, SampleSpec, Session};

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let session = Session::new();
let format = SampleSpec::new(48_000, 1, SampleFormat::F32Interleaved);
let reference = session.audio_input(AudioInputConfig::new(format, 8, 960)?)?;
let microphone = session.audio_input(AudioInputConfig::new(format, 8, 960)?)?;
let processed = session.echo_cancel(
    microphone.output(),
    PlaybackReference::rendered_audio(reference.output()),
)?;
processed.audio().send(session.polled_audio()?)?;
let mut running = session.start()?;
// Supply microphone and actual playback PCM through the AudioInput writers.
let observation = processed.observations();
let _ = running.stop();
# Ok(())
# }
```

`PlaybackReference::selected_application` declares that only the selected
application's audio is available. `output_mix` declares a separately authorized
and captured playback mix. `rendered_audio` declares caller-owned playback PCM.
These selections never open additional capture devices or applications. They do
not verify that the selected audio is the complete speaker signal.

The original microphone and application remain independently routable. App-only
capture does not require declaring echo cancellation or opening a microphone.
The processed stem identifies a new derived stream; `microphone_origin` and
`reference_origin` retain its declared input relationships. Observations retain
the actual microphone and reference source IDs after processing starts.

## Current input requirements

- Both inputs use 48 kHz interleaved float PCM and the Session's 10 ms or 20 ms
  cadence. Their channel counts are negotiated independently: a mono microphone
  can use a stereo application reference, and the output retains the microphone
  layout. Each input must declare a concrete mono or stereo format.
- Source timestamps must be in the same declared clock domain. Core admits
  render and microphone frames independently; it neither splices reference
  samples nor requires an extra reference frame at EOF. The engine estimates
  how playback appears in the microphone from those streams. Separate hardware
  clocks are not automatically mapped or resampled.
- Per-source timestamp residuals up to 1 ms do not reset adaptation. They are
  reported as `maximum_cadence_error_ns`. A larger timestamp jump, changed source
  identity, sequence gap or discontinuity epoch resets the engine and discards
  queued frames with counters. This tolerance is not hardware-drift qualification.
- Stereo reference channels remain separate from the first frame. The pinned
  AEC3 engine uses its standard tuning with temporary stereo-content detection
  disabled, since Session already knows the layout. Session regressions exercise
  opposite-polarity playback, independent stereo paths and simultaneous signals.
- Missing reference is held for at most 80 ms of unmatched microphone samples.
  Exhausting that frame limit fails the processor; it does not return raw samples
  labelled as cancelled audio. This is a retained-audio limit, not a wall-clock
  timeout when inputs stop arriving.
- Playback can start before the microphone. At startup, a full 80 ms render
  queue feeds its oldest actual playback frame to the engine before admitting
  another. This preserves render pre-roll while the microphone opens, with the
  same queue capacity. No microphone samples or replacement reference are
  generated. The same-clock, reference-age and reference-lead checks still apply
  when microphone audio arrives.
- A reference start more than 80 ms ahead of a pending microphone frame fails
  explicitly. Once processing starts, a reference older than 80 ms holds pending
  microphone audio within the same 80 ms queue; exhaustion fails visibly.
  Missing reference samples are never replaced with invented silence.

These requirements currently limit the API to prepared PCM inputs. They are not
a qualification of arbitrary application and microphone device pairs. Reference
acquisition, clock adaptation and acoustic recovery are continuing Core work.

## Observe processing and shutdown

`observations()` reports queue depths, discarded frames, resets, processing
durations, processing generation, reference age/lead and the last error.
`analyzed_reference_frames_total` counts real frames admitted to the engine.
`Processing` means the engine ran; it does not assert convergence or measured
echo removal. Processing errors remain observable after shutdown; late native
replies cannot erase a terminal error. An interrupted request increments
`interrupted_requests_total`. A computed
reply abandoned by its awaiting request increments
`discarded_output_frames_total`. These are output
frames already processed, distinct from input frames discarded before processing.
An interruption can result from stop or a deadline; it does not by itself prove
an engine failure, so it does not manufacture a native `last_error`. Session's
terminal outcome separately reports an unrecovered process deadline failure. Processing
durations measure complete native command wall time from enqueue to completion,
including queue wait, reset, reference analysis and capture processing. They are
neither just DSP CPU time nor acoustic signal delay. An independent application
branch keeps delivering audio when echo processing fails.

The process deadline remains 100 ms. After a pending process expires, one
recovery future remains pending on this same native worker while Session is
active, allowing it to finish the expired command, discard its output and reset.
It accepts no new processing command during that wait. A consumed reset acknowledgement advances
`Interrupted` to `Reset`; only subsequent processing advances it to `Processing`.
Interruption, timeout and discarded-frame counters remain cumulative. Recovery
does not erase a terminal error. Other operators keep their declared failure
behavior unless they explicitly implement `AsyncNode::recover_after_timeout`.

Recovery clears old microphone/reference pairing and tail state, discards the
finite input backlog, and advances the processing generation and derived
discontinuity epoch. Original source identity and source generation remain
unchanged. Expired output and missing microphone input sequences remain explicit
gaps; a reference-only interruption with contiguous microphone input does not
invent missing PCM. Cancellation, source replacement during recovery and revoked
input processing admission prevent resumption. Core never opens another source,
substitutes raw microphone output or starts a replacement native worker.

An established microphone may pause while its authorized render reference
continues. When no microphone block is waiting, a full reference queue feeds its
oldest actual render block to the same engine before retaining the next one.
The 80 ms holding limit (four frames for 20 ms input) is unchanged; this
consumes real reference, not synthetic microphone output. A resumed microphone's
actual sequence or cadence interruption still resets pairing/tail context,
advances processing continuity and retains discarded-frame and source-gap facts.
A source, clock or permission change is not authorized by this behavior. Missing
reference still fails once the microphone holding limit is reached; this does
not promise recovery from every input interruption or from a native call that
never returns.

Preparation establishes the native capture and render formats, then clears its
initialization audio before accepting actual input. Initialization samples never
enter source counts or output audio. `Session.stop()` closes AudioInput admission,
drains accepted source and operator input, and calls flush; `cancel()` discards
queued work. An optional `SourceDriver::drain` supplies already accepted work
after `next` is interrupted. Core applies a shared one-second drain budget,
checked between calls; it cannot interrupt a blocking custom driver. Drain and
close failures appear in both the stop result and the terminal Session event.
Closing individual source writers does not finish Session-owned routing queues.

Native work runs on one dedicated thread per instance. The Session executor
awaits results; capture callbacks do not run the engine. Commands and retained
audio have fixed queue limits. A native call cannot be forcibly interrupted;
executor timeout is not a promise to terminate hung native code. Normal shutdown
closes the command queue and joins its worker outside the Session executor.
If the native worker cannot quiesce within Session's lifecycle wait, Stop returns
a failed outcome with unjoined worker observations and retains the existing
runtime and cleanup owner. Expiry of a graceful lifecycle wait requests
cancellation before joining output bridges. Calling Stop again can observe actual completion and
join that runtime; the original failed outcome is preserved. Dropping a Session
still waits for actual owned cleanup and can therefore wait indefinitely for a
truly blocked in-process native call. This provides no hard-stop or maximum Drop duration.
The limited Stop wait requires retaining the RunningSession. A consumer that
immediately consumes or drops it also waits for its actual cleanup. Ordinary
async operators keep their close deadline unless they explicitly opt into
`AsyncNode::retain_close_after_timeout` for non-preemptible worker custody.

Normal output timestamps retain the microphone input interval and identify a
new derived audio source. `frame.processing()` retains the actual input source,
stream, sequence, time, discontinuity epoch and processing generation through
fan-out, typed reentry, endpoints and recording. This describes the latest input
consumed; it does not claim each output sample depends on only that input frame.
The reference relationship remains available on the Session's processed handle.

`nominal_delay_samples` is 432 samples per channel (9 ms at 48 kHz) for the pinned
configuration. This combines block buffering and nominal filter delay. It is
frequency-dependent, not a pure sample shift or a measurement of acoustic delay.
CPU duration remains separate. `qualified_algorithmic_delay_samples` remains
`None`: a device/route-qualified alignment guarantee is not established. Raw
samples and the start of the native output are never cropped to force alignment.

Graceful finish emits 40 ms of native tail using internal zero capture padding,
without inventing reference frames. Its whole 10/20 ms output frames retain the
last actual input's provenance; `padding_samples` and `tail_offset_samples`
identify them as processor output rather than more microphone capture. Output
sequence advances independently. Separate output/tail counters never inflate
`processed_microphone_frames_total` or `analyzed_reference_frames_total`.
The fixed cap is a termination policy: AEC3 can keep generating comfort noise,
so it is not a promise of complete mathematical convergence or zero residual.
Reset and cancellation discard old history with explicit generation accounting.
A failed drain is terminal and is not retried against partially advanced state.

The Session keeps audio routing alive while operators finish. Polled consumers
can drain accepted audio after `stop()` through the existing polled-audio queues
(32 frames per endpoint by default). No background worker or additional queue
is retained. `cancel()` discards queued
audio. Recordings store frame provenance in `events/processing-<stem>.jsonl`;
raw stems do not create that ledger. Simultaneous human speech, physical speaker
echo, device changes and additional operating systems still require qualification.

## Build requirements

The opt-in native dependency requires a C/C++ toolchain, Meson, Ninja,
pkg-config, libclang and Rust's `llvm-tools` component. Its build can download
checksum-pinned Abseil source. A configured dependency cache supports offline
builds. Default builds omit the engine and its build tools while retaining capability
discovery and an explicit unavailable error. This does not disable ordinary
native capture or Opus.

The Core implementation is in `src/aec`; `tests/session_aec.rs` exercises the
normal Session API with deterministic PCM and the actual native engine. Those
tests establish software integration, not physical acoustic quality.
