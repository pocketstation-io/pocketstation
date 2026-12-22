use super::*;
use crate::EchoCancellationState;
use crate::{
    AudioBufferPool, AudioFrame, ClockDomainId, SampleFormat, SampleSpec, SessionId, SignalLineage,
    SignalPayload, SignalTiming, SourceId, StreamId,
};
use std::sync::Arc;
use std::time::Duration;

// This fixture delays delivery to the real native worker. It neither replaces
// APM nor changes Session's production manifest, timeout or cancellation policy.
#[derive(Default)]
struct InputGapObservation {
    recovery_acknowledged: std::sync::atomic::AtomicBool,
    post_recovery_microphone: std::sync::atomic::AtomicUsize,
    count: std::sync::atomic::AtomicUsize,
    last_timestamp_ns: std::sync::atomic::AtomicU64,
}

struct DelayedCommandFactory {
    factory: crate::aec::AecOperatorFactory,
    barrier: std::sync::Mutex<Option<CommandBarrier>>,
    joined: Arc<std::sync::atomic::AtomicBool>,
    relay_lifecycle: CommandRelayLifecycle,
    held_microphone_indices: Vec<usize>,
    omitted_microphone_indices: Vec<usize>,
    input_gap: Arc<InputGapObservation>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommandRelayLifecycle {
    EndAfterHeld,
    UntilClosed,
}

struct CommandBarrier {
    entered: SyncSender<()>,
    release: mpsc::Receiver<()>,
}

struct DelayedCommandWorker {
    worker: AecWorker,
    barrier: Option<CommandBarrier>,
    relay: Option<JoinHandle<()>>,
    joined: Arc<std::sync::atomic::AtomicBool>,
    relay_lifecycle: CommandRelayLifecycle,
    held_microphone_indices: Vec<usize>,
    omitted_microphone_indices: Vec<usize>,
    input_gap: Arc<InputGapObservation>,
}

impl crate::AsyncOperatorFactory for DelayedCommandFactory {
    fn manifest(&self) -> &crate::AsyncOperatorManifest {
        self.factory.manifest()
    }

    fn validate_config(
        &self,
        configuration: &crate::OperatorConfiguration,
    ) -> Result<(), crate::ConfigError> {
        self.factory.validate_config(configuration)
    }

    fn create(
        &self,
        configuration: &crate::OperatorConfiguration,
    ) -> Result<Box<dyn AsyncNode>, NodeError> {
        self.validate_config(configuration)
            .map_err(|error| NodeError::Prepare(error.to_string()))?;
        Ok(Box::new(DelayedCommandWorker {
            worker: AecWorker::new(
                self.factory.configuration,
                self.factory.operator_id.clone(),
                self.factory.observations.clone(),
            ),
            barrier: self.barrier.lock().unwrap().take(),
            relay: None,
            joined: self.joined.clone(),
            relay_lifecycle: self.relay_lifecycle,
            held_microphone_indices: self.held_microphone_indices.clone(),
            omitted_microphone_indices: self.omitted_microphone_indices.clone(),
            input_gap: self.input_gap.clone(),
        }))
    }
}

impl DelayedCommandWorker {
    async fn join(&mut self) -> Result<(), NodeError> {
        self.worker.sender.take();
        if let Some(relay) = self.relay.as_mut() {
            relay
                .await
                .map_err(|error| NodeError::Process(error.to_string()))?;
            self.relay.take();
        }
        self.worker.stop().await?;
        self.joined
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

impl AsyncNode for DelayedCommandWorker {
    fn retain_close_after_timeout(&self) -> bool {
        self.worker.retain_close_after_timeout()
    }

    fn recover_after_timeout<'a>(
        &'a mut self,
    ) -> AsyncNodeFuture<'a, Result<ProcessRecovery, NodeError>> {
        match self.relay_lifecycle {
            CommandRelayLifecycle::UntilClosed => {
                let input_gap = self.input_gap.clone();
                Box::pin(async move {
                    let recovered = self.worker.recover_after_timeout().await?;
                    if matches!(recovered, ProcessRecovery::Resumed) {
                        input_gap
                            .recovery_acknowledged
                            .store(true, std::sync::atomic::Ordering::Release);
                    }
                    Ok(recovered)
                })
            }
            CommandRelayLifecycle::EndAfterHeld => {
                Box::pin(async { Ok(ProcessRecovery::Unsupported) })
            }
        }
    }

    fn prepare<'a>(
        &'a mut self,
        cx: &'a AsyncOperatorPrepareContext,
    ) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(async move {
            self.worker.prepare(cx).await?;
            let barrier = self.barrier.take().expect("one prepared fixture");
            let native = self.worker.sender.take().expect("prepared native sender");
            let (sender, receiver) = mpsc::sync_channel(1);
            self.worker.sender = Some(sender);
            let relay_lifecycle = self.relay_lifecycle;
            let held_microphone_indices = self.held_microphone_indices.clone();
            let omitted_microphone_indices = self.omitted_microphone_indices.clone();
            let input_gap = self.input_gap.clone();
            let observations = self.worker.observations.clone();
            self.relay = Some(tokio::task::spawn_blocking(move || {
                let mut microphone_index = 0;
                while let Ok(command) = receiver.recv() {
                    let microphone =
                        matches!(&command, Command::Process { port, .. } if port == "microphone");
                    let held = microphone && held_microphone_indices.contains(&microphone_index);
                    let post_recovery_index = (microphone
                        && input_gap
                            .recovery_acknowledged
                            .load(std::sync::atomic::Ordering::Acquire))
                    .then(|| {
                        input_gap
                            .post_recovery_microphone
                            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
                    });
                    let omitted = post_recovery_index
                        .is_some_and(|index| omitted_microphone_indices.contains(&index));
                    if microphone {
                        microphone_index += 1;
                    }
                    if omitted {
                        // Test transport input gap: preserve every surviving
                        // envelope's real source timestamp/sequence and leave
                        // the independent original recording branch untouched.
                        if let Command::Process { input, reply, .. } = command {
                            input_gap
                                .count
                                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                            input_gap.last_timestamp_ns.store(
                                input.timing().source_timestamp_ns().unwrap(),
                                std::sync::atomic::Ordering::Release,
                            );
                            let _ = reply.send(CommandReply {
                                result: Ok(Vec::new()),
                                observations: observations.clone(),
                                consumed: false,
                            });
                        }
                        continue;
                    }
                    if held {
                        let _ = barrier.entered.try_send(());
                        // A disconnected test guard also releases teardown on panic.
                        let _ = barrier.release.recv_timeout(Duration::from_secs(2));
                    }
                    if native.send(command).is_err()
                        || (held && relay_lifecycle == CommandRelayLifecycle::EndAfterHeld)
                    {
                        break;
                    }
                }
            }));
            Ok(())
        })
    }

    fn process<'a>(
        &'a mut self,
        input: SignalEnvelope,
    ) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        self.worker.process(input)
    }

    fn process_port<'a>(
        &'a mut self,
        port: &'a str,
        input: SignalEnvelope,
    ) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        self.worker.process_port(port, input)
    }

    fn flush<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        self.worker.flush()
    }

    fn cancel<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(self.join())
    }

    fn close<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(self.join())
    }
}

#[test]
fn given_delayed_native_command_when_session_deadline_expires_then_application_continues_and_late_output_is_discarded(
) {
    use crate::{AsyncOperatorFactory, AudioInputConfig, PlaybackReference, Session};
    use std::sync::atomic::{AtomicBool, Ordering};

    let session = Session::new();
    let input_configuration = AudioInputConfig::new(
        SampleSpec::new(48_000, 1, SampleFormat::F32Interleaved),
        8,
        960,
    )
    .unwrap();
    let mut microphone = session.audio_input(input_configuration).unwrap();
    let mut reference = session.audio_input(input_configuration).unwrap();
    let mut application = session.audio_input(input_configuration).unwrap();
    let processed = session
        .echo_cancel(
            microphone.output(),
            PlaybackReference::rendered_audio(reference.output()),
        )
        .unwrap();
    let endpoint = session.polled_audio().unwrap();
    processed.audio().send(endpoint).unwrap();
    application.output().send(endpoint).unwrap();
    let observations = ObservationState::new(4);
    let joined = Arc::new(AtomicBool::new(false));
    let (entered, pending) = mpsc::sync_channel(1);
    let (release, barrier_release) = mpsc::sync_channel(1);
    {
        // Replace only the test instance's command transport after normal Session
        // composition. All execution settings come from the production factory.
        let mut factories = session.operator_registrations.lock().unwrap();
        assert_eq!(factories.len(), 1);
        let operator_id = factories[0].manifest().operator_id.clone();
        let factory = crate::aec::AecOperatorFactory::new(
            AecConfiguration::new(20, crate::aec::Channels::Mono),
            operator_id,
            observations.clone(),
        )
        .unwrap();
        assert_eq!(factory.manifest().deadline.process_timeout_ms, 100);
        factories[0] = Arc::new(DelayedCommandFactory {
            factory,
            barrier: std::sync::Mutex::new(Some(CommandBarrier {
                entered,
                release: barrier_release,
            })),
            joined: joined.clone(),
            relay_lifecycle: CommandRelayLifecycle::EndAfterHeld,
            held_microphone_indices: vec![0],
            omitted_microphone_indices: Vec::new(),
            input_gap: Arc::new(InputGapObservation::default()),
        });
    }
    let mut running = session.start().unwrap();
    // Declared after RunningSession so unwinding disconnects the barrier first.
    let release = release;
    reference.try_write(&[0.1; 960]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while observations.snapshot().reference_queue_depth_frames != 1 {
        assert!(
            Instant::now() < deadline,
            "reference did not reach native APM"
        );
        std::thread::yield_now();
    }
    microphone.try_write(&[0.2; 960]).unwrap();
    pending.recv_timeout(Duration::from_secs(2)).unwrap();
    application.try_write(&[0.25; 960]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut application_delivered = false;
    loop {
        if let Ok(batch) = running.try_poll_audio() {
            for index in 0..batch.len() {
                let frame = batch.frame(index).unwrap();
                assert_eq!(
                    frame.lineage().source_id(),
                    application.source().source_id()
                );
                assert_eq!(frame.samples(), &[0.25; 960]);
                application_delivered = true;
            }
        }
        let metrics = running.metrics_snapshot().unwrap();
        if application_delivered
            && observations.snapshot().interrupted_requests_total == 1
            && metrics.operator(0).unwrap().worker.timeout_total == 1
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Session failed to isolate the native wait"
        );
        std::thread::yield_now();
    }
    assert_eq!(observations.snapshot().processed_microphone_frames_total, 0);
    assert!(!joined.load(Ordering::Acquire));
    release.try_send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !joined.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "relay and native worker were not joined"
        );
        std::thread::yield_now();
    }
    let late = observations.snapshot();
    assert_eq!(late.state, EchoCancellationState::Interrupted);
    assert_eq!(late.processed_microphone_frames_total, 1);
    assert_eq!(late.analyzed_reference_frames_total, 1);
    assert_eq!(late.output_frames_total, 1);
    assert_eq!(late.discarded_output_frames_total, 1);
    assert!(late.latest_processing_duration_ns >= 100_000_000);
    application.try_write(&[0.375; 960]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(batch) = running.try_poll_audio() {
            assert_eq!(batch.len(), 1, "late native audio escaped into delivery");
            let frame = batch.frame(0).unwrap();
            assert_eq!(
                frame.lineage().source_id(),
                application.source().source_id()
            );
            assert_eq!(frame.samples(), &[0.375; 960]);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "application stopped after AEC failed"
        );
        std::thread::yield_now();
    }
    assert!(
        running.try_poll_audio().is_err(),
        "late audio reached a consumer"
    );
    microphone.close();
    reference.close();
    application.close();
    assert!(!running.stop().is_success());
    let metrics = running.metrics_snapshot().unwrap();
    assert_eq!(metrics.operator(0).unwrap().worker.timeout_total, 1);
    assert!(metrics.operator(0).unwrap().worker.joined);
    let stopped = observations.snapshot();
    assert_eq!(stopped.state, late.state);
    assert_eq!(stopped.interrupted_requests_total, 1);
    assert_eq!(stopped.discarded_output_frames_total, 1);
    assert_eq!(stopped.output_frames_total, 1);
}

#[test]
fn given_finite_native_overrun_when_recovery_finishes_then_microphone_resumes_before_stop_and_originals_continue(
) {
    assert_finite_native_recovery(&[4], Duration::from_millis(186));
}

#[test]
fn given_repeated_finite_native_overruns_when_recovered_then_one_worker_resumes_each_generation() {
    assert_finite_native_recovery(&[4, 12], Duration::from_millis(186));
}

#[test]
fn given_350ms_finite_native_overrun_when_session_stays_active_then_microphone_resumes_on_same_worker(
) {
    assert_finite_native_recovery(&[4], Duration::from_millis(350));
}

#[test]
fn given_native_overrun_and_microphone_input_gap_when_reference_continues_then_session_resumes() {
    // After the recovery acknowledgement and two fresh microphone commands,
    // omit ten actual20ms deliveries: a200ms gap at the native input, not a
    // sleep on AudioInput's sample-driven source clock.
    // APM and public Session routing remain real; only transport is controlled.
    assert_finite_native_recovery_with_gap(
        &[4],
        Duration::from_millis(350),
        &(2..12).collect::<Vec<_>>(),
    );
}

fn assert_finite_native_recovery(held_indices: &[usize], delay: Duration) {
    assert_finite_native_recovery_with_gap(held_indices, delay, &[]);
}

fn assert_finite_native_recovery_with_gap(
    held_indices: &[usize],
    delay: Duration,
    omitted_microphone_indices: &[usize],
) {
    use crate::{AudioInputConfig, PlaybackReference, Session};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    let directory = tempfile::tempdir().unwrap();
    let spec = SampleSpec::new(48_000, 1, SampleFormat::F32Interleaved);
    let session = Session::builder()
        .sample_spec(spec)
        .recording_root(directory.path())
        .build();
    let history = session
        .audio_history(crate::AudioHistoryConfig::default())
        .unwrap();
    let configuration = AudioInputConfig::new(spec, 16, 960).unwrap();
    let mut microphone = session.audio_input(configuration).unwrap();
    let mut application = session.audio_input(configuration).unwrap();
    let microphone_id = microphone.source().source_id();
    let application_id = application.source().source_id();
    microphone.output().record("microphone-original").unwrap();
    application.output().record("application").unwrap();
    let processed = session
        .echo_cancel(
            microphone.output(),
            PlaybackReference::rendered_audio(application.output()),
        )
        .unwrap();
    processed.audio().record("microphone").unwrap();
    processed.audio().retain_audio().unwrap();
    let endpoint = session.polled_audio().unwrap();
    microphone.output().send(endpoint).unwrap();
    application.output().send(endpoint).unwrap();
    processed.audio().send(endpoint).unwrap();
    let observations = ObservationState::new(4);
    let joined = Arc::new(AtomicBool::new(false));
    let input_gap = Arc::new(InputGapObservation::default());
    let (entered, pending) = mpsc::sync_channel(1);
    let (release, barrier_release) = mpsc::sync_channel(1);
    {
        let mut factories = session.operator_registrations.lock().unwrap();
        let operator_id = factories[0].manifest().operator_id.clone();
        let factory = crate::aec::AecOperatorFactory::new(
            AecConfiguration::new(20, crate::aec::Channels::Mono),
            operator_id,
            observations.clone(),
        )
        .unwrap();
        factories[0] = Arc::new(DelayedCommandFactory {
            factory,
            barrier: std::sync::Mutex::new(Some(CommandBarrier {
                entered,
                release: barrier_release,
            })),
            joined: joined.clone(),
            relay_lifecycle: CommandRelayLifecycle::UntilClosed,
            held_microphone_indices: held_indices.to_vec(),
            omitted_microphone_indices: omitted_microphone_indices.to_vec(),
            input_gap: input_gap.clone(),
        });
    }
    let mut running = session.start().unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut raw_frames_total = 0;
    let mut application_frames_total = 0;
    let mut processed_frames = Vec::new();
    let mut derived_identity = None;
    let mut resumed_while_active = false;
    let mut latest_processed_input_ns = 0;
    std::thread::scope(|scope| {
        let delayed = scope.spawn(move || {
            for _ in held_indices {
                pending.recv_timeout(Duration::from_secs(2)).unwrap();
                // Wall time held before native command delivery, not DSP CPU time.
                std::thread::sleep(delay);
                let _ = release.try_send(());
            }
        });
        let mic = scope.spawn(move || {
            for _ in 0..40 {
                microphone.try_write(&[0.2; 960]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            microphone.close();
        });
        let app = scope.spawn(move || {
            for _ in 0..40 {
                application.try_write(&[0.1; 960]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
            }
            application.close();
        });
        while raw_frames_total < 40 || application_frames_total < 40 {
            if let Ok(batch) = running.try_poll_audio() {
                for index in 0..batch.len() {
                    let frame = batch.frame(index).unwrap();
                    if frame.lineage().source_id() == microphone_id {
                        assert_eq!(frame.samples(), &[0.2; 960]);
                        raw_frames_total += 1;
                    } else if frame.lineage().source_id() == application_id {
                        assert_eq!(frame.samples(), &[0.1; 960]);
                        application_frames_total += 1;
                    } else {
                        assert_eq!(frame.lineage().stem_id(), processed.audio().id());
                        let processing = frame.processing().unwrap();
                        latest_processed_input_ns =
                            latest_processed_input_ns.max(processing.input_timestamp_ns);
                        resumed_while_active |= processing.generation > 1
                            && observations.snapshot().state == EchoCancellationState::Processing;
                        assert_eq!(processing.input_source_id, microphone_id);
                        let lineage = frame.lineage();
                        let identity = (
                            lineage.source_id(),
                            lineage.source_generation,
                            lineage.permission_epoch,
                        );
                        assert_eq!(*derived_identity.get_or_insert(identity), identity);
                        processed_frames.push((
                            frame.lineage().sequence_num,
                            frame.lineage().discontinuity_epoch,
                            processing.generation,
                        ));
                    }
                }
            }
            assert!(Instant::now() < deadline, "independent originals stopped");
            std::thread::sleep(Duration::from_millis(1));
        }
        mic.join().unwrap();
        app.join().unwrap();
        delayed.join().unwrap();
    });
    assert!(
        processed_frames
            .iter()
            .any(|(_, _, generation)| *generation > 1),
        "microphone must resume through a new processing generation before Stop: {:?}",
        observations.snapshot()
    );
    assert!(processed_frames
        .windows(2)
        .all(|pair| pair[0].0 < pair[1].0));
    assert!(processed_frames.iter().any(|(_, epoch, _)| *epoch > 0));
    let before_stop = observations.snapshot();
    assert_eq!(
        before_stop.interrupted_requests_total,
        held_indices.len() as u64
    );
    assert_eq!(
        before_stop.discarded_output_frames_total,
        held_indices.len() as u64
    );
    assert!(
        before_stop.last_error.is_none(),
        "native input gap became terminal: {:?}",
        before_stop
    );
    if !omitted_microphone_indices.is_empty() {
        assert_eq!(
            input_gap.count.load(Ordering::Acquire),
            omitted_microphone_indices.len(),
            "declared input gap must actually occur"
        );
        assert!(
            latest_processed_input_ns > input_gap.last_timestamp_ns.load(Ordering::Acquire),
            "processed microphone did not resume after input gap: {:?}",
            before_stop
        );
        assert!(before_stop.maximum_cadence_error_ns > 80_000_000);
        assert!(before_stop.processing_generation > 1 + held_indices.len() as u64);
    } else {
        assert_eq!(
            before_stop.processing_generation,
            1 + held_indices.len() as u64
        );
    }
    assert!(resumed_while_active);
    assert!(before_stop.last_error.is_none());
    let history_deadline = Instant::now() + Duration::from_secs(1);
    while history.observations().unwrap().received_buffers_total < processed_frames.len() as u64 {
        assert!(
            Instant::now() < history_deadline,
            "processed history did not receive actual output"
        );
        std::thread::yield_now();
    }
    let retained = history
        .stems()
        .unwrap()
        .into_iter()
        .find(|stem| stem.stem_id == processed.audio().id())
        .unwrap();
    let identity = derived_identity.unwrap();
    assert_eq!(
        (
            retained.source_id,
            retained.source_generation,
            retained.permission_epoch
        ),
        identity
    );
    assert_eq!(history.observations().unwrap().source_resets_total, 0);
    assert!(history.observations().unwrap().discontinuities_total > 0);
    let clip = history
        .read_clip(
            retained.stem_id,
            crate::RecordingClipWindow::new(
                retained.final_timestamp_ns - 10_000_000,
                retained.final_timestamp_ns,
            )
            .unwrap(),
        )
        .unwrap();
    assert_eq!(
        (
            clip.stem.source_id,
            clip.stem.source_generation,
            clip.stem.permission_epoch
        ),
        identity
    );
    assert_eq!(clip.sample_frames, 480);
    assert!(matches!(
        history.read_clip(
            retained.stem_id,
            crate::RecordingClipWindow::new(
                retained.first_timestamp_ns,
                retained.final_timestamp_ns
            )
            .unwrap()
        ),
        Err(crate::AudioHistoryError::MissingContext)
    ));
    eprintln!("controlled delay_ms={} interruptions={} generation={} raw_frames={} app_frames={} maximum_command_ns={}",
        delay.as_millis(), before_stop.interrupted_requests_total, before_stop.processing_generation,
        raw_frames_total, application_frames_total, before_stop.maximum_processing_duration_ns);
    assert!(!joined.load(Ordering::Acquire));
    let _ = running.stop();
    assert!(joined.load(Ordering::Acquire));
    let recording = running.recording_outcome().unwrap();
    for (label, sample) in [("microphone-original", 0.2), ("application", 0.1)] {
        let path = recording
            .session_dir
            .join("stems")
            .join(format!("{label}.wav"));
        let wav = hound::WavReader::open(path).unwrap();
        assert_eq!(wav.duration(), 40 * 960);
        assert!(wav
            .into_samples::<f32>()
            .all(|value| value.unwrap() == sample));
    }
    let manifest: serde_json::Value = serde_json::from_reader(
        std::fs::File::open(recording.session_dir.join("manifest.json")).unwrap(),
    )
    .unwrap();
    let microphone = manifest["stems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|stem| stem["label"] == "microphone")
        .unwrap();
    assert!(microphone["gap_ranges"]
        .as_array()
        .is_some_and(|gaps| !gaps.is_empty()));
}

#[test]
fn given_unquiesced_native_command_when_stop_wait_expires_then_owner_is_retained_until_actual_join()
{
    assert_held_cleanup(false);
}

#[test]
fn given_user_cancel_during_recovery_when_late_command_finishes_then_no_output_or_recovery_escapes()
{
    assert_held_cleanup(true);
}

fn assert_held_cleanup(cancel: bool) {
    use crate::{AudioInputConfig, PlaybackReference, Session};
    use std::sync::atomic::{AtomicBool, Ordering};
    let session = Session::new();
    let configuration = AudioInputConfig::new(
        SampleSpec::new(48_000, 1, SampleFormat::F32Interleaved),
        8,
        960,
    )
    .unwrap();
    let mut microphone = session.audio_input(configuration).unwrap();
    let mut application = session.audio_input(configuration).unwrap();
    let processed = session
        .echo_cancel(
            microphone.output(),
            PlaybackReference::rendered_audio(application.output()),
        )
        .unwrap();
    let endpoint = session.polled_audio().unwrap();
    processed.audio().send(endpoint).unwrap();
    application.output().send(endpoint).unwrap();
    let observations = ObservationState::new(4);
    let joined = Arc::new(AtomicBool::new(false));
    let (entered, pending) = mpsc::sync_channel(1);
    let (release, barrier_release) = mpsc::sync_channel(1);
    {
        let mut factories = session.operator_registrations.lock().unwrap();
        let operator_id = factories[0].manifest().operator_id.clone();
        let factory = crate::aec::AecOperatorFactory::new(
            AecConfiguration::new(20, crate::aec::Channels::Mono),
            operator_id,
            observations.clone(),
        )
        .unwrap();
        factories[0] = Arc::new(DelayedCommandFactory {
            factory,
            barrier: std::sync::Mutex::new(Some(CommandBarrier {
                entered,
                release: barrier_release,
            })),
            joined: joined.clone(),
            relay_lifecycle: CommandRelayLifecycle::UntilClosed,
            held_microphone_indices: vec![0],
            omitted_microphone_indices: Vec::new(),
            input_gap: Arc::new(InputGapObservation::default()),
        });
    }
    let mut running = session.start().unwrap();
    // Disconnect on unwind before RunningSession Drop waits for its native owner.
    let release = release;
    application.try_write(&[0.1; 960]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while observations.snapshot().reference_queue_depth_frames != 1 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    microphone.try_write(&[0.2; 960]).unwrap();
    pending.recv_timeout(Duration::from_secs(2)).unwrap();
    while observations.snapshot().interrupted_requests_total != 1 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    if !cancel {
        // Recovery stays pending beyond another request interval on the same
        // owner. This is not a test of forcibly terminating native DSP.
        std::thread::sleep(Duration::from_millis(120));
    }
    application.try_write(&[0.25; 960]).unwrap();
    let mut continued = false;
    while !continued {
        if let Ok(batch) = running.try_poll_audio() {
            for index in 0..batch.len() {
                let frame = batch.frame(index).unwrap();
                assert_eq!(
                    frame.lineage().source_id(),
                    application.source().source_id()
                );
                continued |= frame.samples() == [0.25; 960];
            }
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    microphone.close();
    application.close();
    let stop_started = Instant::now();
    let first = if cancel {
        running.cancel().outcome()
    } else {
        running.stop().outcome()
    };
    assert!(!first.is_success());
    assert!(stop_started.elapsed() < Duration::from_millis(800));
    assert!(!joined.load(Ordering::Acquire));
    assert!(
        !running
            .metrics_snapshot()
            .unwrap()
            .operator(0)
            .unwrap()
            .worker
            .joined
    );
    release.try_send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while !joined.load(Ordering::Acquire) {
        assert!(
            Instant::now() < deadline,
            "retained owner did not actually join"
        );
        std::thread::yield_now();
    }
    loop {
        let repeated = running.stop().outcome();
        assert_eq!(
            first, repeated,
            "cleanup must not rewrite the failed Stop receipt"
        );
        if running
            .metrics_snapshot()
            .unwrap()
            .operator(0)
            .unwrap()
            .worker
            .joined
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "async cleanup did not actually join"
        );
        std::thread::yield_now();
    }
    assert!(running.try_poll_audio().is_err());
    let final_observations = observations.snapshot();
    assert_eq!(final_observations.processing_generation, 1);
    assert_eq!(final_observations.discarded_output_frames_total, 1);
    assert_eq!(final_observations.interrupted_requests_total, 1);
    assert_eq!(
        running
            .metrics_snapshot()
            .unwrap()
            .operator(0)
            .unwrap()
            .worker
            .cancellation_total,
        1
    );
}

#[test]
fn given_late_generation_change_when_interrupted_then_only_consumed_recovery_acknowledgement_clears_state(
) {
    let state = ObservationState::new(4);
    state.interrupt();
    let mut late = state.snapshot();
    late.processing_generation = 2;
    late.state = EchoCancellationState::Processing;
    state.update(late);
    assert_eq!(state.snapshot().state, EchoCancellationState::Interrupted);
    assert!(state.acknowledge_recovery(1).is_err());
    state.acknowledge_recovery(2).unwrap();
    assert_eq!(state.snapshot().state, EchoCancellationState::Reset);
    let mut output = state.snapshot();
    output.state = EchoCancellationState::Processing;
    state.update(output);
    assert_eq!(state.snapshot().state, EchoCancellationState::Processing);
    assert_eq!(state.snapshot().interrupted_requests_total, 1);
    state.fail("terminal fixture".into());
    assert!(state.acknowledge_recovery(2).is_err());
    assert_eq!(
        state.snapshot().last_error.as_deref(),
        Some("terminal fixture")
    );
}

#[test]
fn given_reference_only_interruption_when_microphone_sequences_remain_contiguous_then_reset_does_not_invent_pcm_loss(
) {
    let (mut processor, state, configuration, pool) = prepared_processor(20, false);
    let first = initial_stamp();
    processor
        .accept(
            "reference",
            pcm_input(configuration, &pool, 20, first, false),
        )
        .unwrap();
    let output = processor
        .accept(
            "microphone",
            pcm_input(configuration, &pool, 10, first, false),
        )
        .unwrap();
    let previous = output[0].lineage().unwrap();
    drop(output);
    state.interrupt();
    let generation = processor.recover().unwrap();
    assert_eq!(state.snapshot().state, EchoCancellationState::Interrupted);
    state.acknowledge_recovery(generation).unwrap();
    let next = InputStamp {
        sequence: first.sequence + 1,
        timestamp_ns: first.timestamp_ns + 200_000_000,
        ..first
    };
    processor
        .accept(
            "reference",
            pcm_input(configuration, &pool, 20, next, false),
        )
        .unwrap();
    let output = processor
        .accept(
            "microphone",
            pcm_input(configuration, &pool, 10, next, false),
        )
        .unwrap();
    let resumed = output[0].lineage().unwrap();
    assert_eq!(resumed.sequence_number(), previous.sequence_number() + 1);
    assert_eq!(resumed.source_generation(), previous.source_generation());
    assert_eq!(resumed.discontinuity_epoch(), first.epoch + 1);
    assert_eq!(state.snapshot().discarded_output_frames_total, 0);
    assert_eq!(state.snapshot().state, EchoCancellationState::Processing);
}

#[tokio::test(flavor = "current_thread")]
async fn given_full_native_queue_when_recovery_waits_for_finite_dequeue_then_same_owner_resets() {
    let configuration = AecConfiguration::new(20, crate::aec::Channels::Mono);
    let state = ObservationState::new(4);
    let operator_id = OperatorId::new("io.pocketstation.test.full-recovery-queue.v1");
    let mut worker = AecWorker::new(configuration, operator_id.clone(), state.clone());
    let (sender, receiver) = mpsc::sync_channel(1);
    let (release, held) = mpsc::sync_channel(1);
    let (ready, prepared) = oneshot::channel();
    let native_state = state.clone();
    worker.sender = Some(sender);
    worker.task = Some(tokio::task::spawn_blocking(move || {
        let mut engine = EchoProcessor::new(configuration, operator_id, native_state.clone());
        engine.prepare().unwrap();
        ready.send(()).unwrap();
        // Hold before dequeue, so the original command occupies the only slot.
        let _ = held.recv_timeout(Duration::from_secs(2));
        run_commands(&mut engine, receiver, &native_state);
        engine.stop();
    }));
    prepared.await.unwrap();
    let pool = AudioBufferPool::new(2, configuration.frame_samples());
    let expired = tokio::time::timeout(
        Duration::from_millis(100),
        worker.process_port(
            "reference",
            pcm_input(configuration, &pool, 20, initial_stamp(), false),
        ),
    )
    .await;
    assert!(expired.is_err());
    assert_eq!(state.snapshot().interrupted_requests_total, 1);
    let (reply, _response) = oneshot::channel();
    assert!(matches!(
        worker
            .sender
            .as_ref()
            .unwrap()
            .try_send(Command::Recover { reply }),
        Err(mpsc::TrySendError::Full(_))
    ));
    let (recovered, ()) = tokio::join!(worker.recover_after_timeout(), async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        release.try_send(()).unwrap();
    });
    assert_eq!(recovered.unwrap(), ProcessRecovery::Resumed);
    assert_eq!(state.snapshot().processing_generation, 2);
    assert_eq!(state.snapshot().state, EchoCancellationState::Reset);
    assert_eq!(state.snapshot().discarded_output_frames_total, 0);
    assert_eq!(state.snapshot().discarded_reference_frames_total, 1);
    eprintln!(
        "full native queue recovered: generation={} maximum_command_ns={}",
        state.snapshot().processing_generation,
        state.snapshot().maximum_processing_duration_ns
    );
    worker.stop().await.unwrap();
    assert!(worker.task.is_none());
}

#[tokio::test]
async fn given_waiting_native_reply_when_future_is_cancelled_then_interruption_is_observable() {
    let state = ObservationState::new(4);
    let result = tokio::time::timeout(Duration::from_millis(1), async {
        let _response = PendingResponse::new(state.clone());
        std::future::pending::<()>().await;
    })
    .await;
    assert!(result.is_err());
    let observed = state.snapshot();
    assert_eq!(observed.state, EchoCancellationState::Interrupted);
    assert!(observed.last_error.is_none());
    assert_eq!(observed.interrupted_requests_total, 1);
}

#[test]
fn given_completed_reply_when_await_guard_drops_then_it_does_not_report_cancellation() {
    let state = ObservationState::new(4);
    let mut response = PendingResponse::new(state.clone());
    response.complete(&Ok(()));
    drop(response);
    assert_eq!(
        state.snapshot().state,
        EchoCancellationState::WaitingForReference
    );
    assert!(state.snapshot().last_error.is_none());
}

#[test]
fn given_abandoned_reply_when_native_command_finishes_then_outputs_are_counted_and_processing_cannot_continue(
) {
    for flush in [false, true] {
        let (mut processor, state, configuration, pool) = prepared_processor(20, false);
        let stamp = initial_stamp();
        processor
            .accept(
                "reference",
                pcm_input(configuration, &pool, 20, stamp, false),
            )
            .unwrap();
        if flush {
            let output = processor
                .accept(
                    "microphone",
                    pcm_input(configuration, &pool, 10, stamp, true),
                )
                .unwrap();
            assert_eq!(output.len(), 1);
        }
        let (reply, response) = oneshot::channel();
        let pending = PendingResponse::new(state.clone());
        drop(response);
        drop(pending);
        let submitted_at = Instant::now()
            .checked_sub(Duration::from_millis(20))
            .unwrap();
        let command = if flush {
            Command::Flush {
                reply,
                submitted_at,
            }
        } else {
            Command::Process {
                port: "microphone".into(),
                input: Box::new(pcm_input(configuration, &pool, 10, stamp, true)),
                reply,
                submitted_at,
            }
        };
        let outcome = execute_command(&mut processor, command, &state);
        assert!(matches!(
            (flush, outcome),
            (true, CommandOutcome::Stop) | (false, CommandOutcome::Interrupted)
        ));
        processor.stop();
        let observed = state.snapshot();
        assert_eq!(observed.state, EchoCancellationState::Interrupted);
        assert_eq!(observed.interrupted_requests_total, 1);
        assert!(observed.last_error.is_none());
        assert_eq!(observed.processed_microphone_frames_total, 1);
        assert_eq!(observed.discarded_microphone_frames_total, 0);
        assert_eq!(
            observed.discarded_output_frames_total,
            if flush { 2 } else { 1 }
        );
        assert_eq!(observed.output_frames_total, if flush { 3 } else { 1 });
        assert!(observed.latest_processing_duration_ns >= 20_000_000);
        assert!(observed.maximum_processing_duration_ns >= observed.latest_processing_duration_ns);
    }
}

#[test]
fn given_delivered_native_reply_when_command_finishes_then_output_is_not_discarded() {
    let (mut processor, state, configuration, pool) = prepared_processor(20, false);
    let stamp = initial_stamp();
    processor
        .accept(
            "reference",
            pcm_input(configuration, &pool, 20, stamp, false),
        )
        .unwrap();
    let (reply, mut response) = oneshot::channel();
    assert!(matches!(
        execute_command(
            &mut processor,
            Command::Process {
                port: "microphone".into(),
                input: Box::new(pcm_input(configuration, &pool, 10, stamp, false)),
                reply,
                submitted_at: Instant::now(),
            },
            &state,
        ),
        CommandOutcome::Continue
    ));
    assert_eq!(response.try_recv().unwrap().into_result().unwrap().len(), 1);
    processor.stop();
    let observed = state.snapshot();
    assert_eq!(observed.state, EchoCancellationState::Stopped);
    assert_eq!(observed.discarded_output_frames_total, 0);
    assert_eq!(observed.interrupted_requests_total, 0);
    assert!(observed.maximum_processing_duration_ns > 0);
}

#[test]
fn given_enqueued_reply_when_receiver_drops_before_poll_then_late_stop_retains_discarded_output() {
    let (mut processor, state, configuration, pool) = prepared_processor(20, false);
    let stamp = initial_stamp();
    processor
        .accept(
            "reference",
            pcm_input(configuration, &pool, 20, stamp, false),
        )
        .unwrap();
    let (reply, response) = oneshot::channel();
    let pending = PendingResponse::new(state.clone());
    assert!(matches!(
        execute_command(
            &mut processor,
            Command::Process {
                port: "microphone".into(),
                input: Box::new(pcm_input(configuration, &pool, 10, stamp, true)),
                reply,
                submitted_at: Instant::now(),
            },
            &state
        ),
        CommandOutcome::Continue
    ));
    assert_eq!(state.snapshot().discarded_output_frames_total, 0);
    drop(response);
    drop(pending);
    processor.stop();
    let observed = state.snapshot();
    assert_eq!(observed.state, EchoCancellationState::Interrupted);
    assert_eq!(observed.output_frames_total, 1);
    assert_eq!(observed.discarded_output_frames_total, 1);
    assert_eq!(observed.interrupted_requests_total, 1);
    assert!(observed.last_error.is_none());
}

#[test]
fn given_warm_microphone_input_gap_when_reference_exceeds_pending_bound_then_real_processor_resumes(
) {
    let (mut processor, state, configuration, _) = prepared_processor(20, false);
    let pool = AudioBufferPool::new(16, configuration.frame_samples());
    let first = initial_stamp();
    let mut delivered_frames = 0;
    for index in 0..16 {
        let stamp = InputStamp {
            sequence: first.sequence + index,
            timestamp_ns: first.timestamp_ns + index * 20_000_000,
            ..first
        };
        let reference = processor.accept(
            "reference",
            pcm_input(configuration, &pool, 20, stamp, false),
        );
        let reference = reference.unwrap_or_else(|error| {
            panic!(
                "real reference input {index} became terminal: {error:?}; observed={:?}",
                state.snapshot()
            )
        });
        delivered_frames += reference.len();
        if !(4..10).contains(&index) {
            let output = processor
                .accept(
                    "microphone",
                    pcm_input(configuration, &pool, 10, stamp, false),
                )
                .unwrap();
            // The first resumed output may emerge on the next reference call.
            // Count actual returned frames across both ports, not a DSP counter.
            delivered_frames += output.len();
        }
    }
    let observed = state.snapshot();
    assert_eq!(observed.processed_microphone_frames_total, 10);
    assert_eq!(observed.output_frames_total, 10);
    assert_eq!(delivered_frames, 10);
    assert_eq!(
        observed.analyzed_reference_frames_total + observed.discarded_reference_frames_total,
        16
    );
    assert!(observed.discarded_reference_frames_total > 0);
    assert!(observed.maximum_cadence_error_ns > 80_000_000);
    assert!(observed.processing_generation > 1);
    assert!(observed.last_error.is_none());
    processor.stop();
}

#[derive(Clone, Copy)]
struct InputStamp {
    sequence: u64,
    timestamp_ns: u64,
    generation: u32,
    epoch: u64,
}

fn prepared_processor(
    frame_ms: u32,
    stereo: bool,
) -> (
    EchoProcessor,
    ObservationState,
    AecConfiguration,
    Arc<AudioBufferPool>,
) {
    let channels = if stereo {
        crate::aec::Channels::Stereo
    } else {
        crate::aec::Channels::Mono
    };
    let configuration = AecConfiguration::new(frame_ms, channels);
    let state = ObservationState::new(configuration.capacity_frames());
    let mut processor = EchoProcessor::new(
        configuration,
        OperatorId::new("io.pocketstation.test.aec-lifecycle.v1"),
        state.clone(),
    );
    processor.prepare().expect("real APM preparation");
    let pool = AudioBufferPool::new(
        4,
        configuration.frame_samples() * usize::from(channels.count()),
    );
    (processor, state, configuration, pool)
}

fn pcm_input(
    configuration: AecConfiguration,
    pool: &Arc<AudioBufferPool>,
    source: u64,
    stamp: InputStamp,
    final_impulse: bool,
) -> SignalEnvelope {
    let mut buffer = pool.acquire().expect("bounded input slot");
    buffer.as_mut_slice().fill(0.0);
    if final_impulse {
        let offset = (configuration.frame_samples() - 1)
            * usize::from(configuration.reference_channels.count());
        buffer.as_mut_slice()[offset] = 0.35;
    }
    let frame = AudioFrame::try_new(
        StreamId::new(source + 100),
        SourceId::new(source),
        stamp.sequence,
        stamp.timestamp_ns,
        SampleSpec::new(
            48_000,
            configuration.reference_channels.count(),
            SampleFormat::F32Interleaved,
        ),
        buffer,
    )
    .unwrap();
    let lineage = SignalLineage::try_new(
        SessionId::new(31),
        frame.stream_id(),
        frame.source_id(),
        ClockDomainId::new(4),
        stamp.sequence,
        stamp.generation,
        stamp.epoch,
        5,
    )
    .unwrap();
    let timing = SignalTiming::try_new(
        Some(stamp.timestamp_ns),
        stamp.timestamp_ns,
        Some(stamp.timestamp_ns),
        Some(u64::from(configuration.frame_duration_ms) * 1_000_000),
    )
    .unwrap();
    SignalEnvelope::from_audio(frame, None).with_lineage(lineage, timing)
}

fn initial_stamp() -> InputStamp {
    InputStamp {
        sequence: 71,
        timestamp_ns: 1_000_000_000,
        generation: 3,
        epoch: 7,
    }
}

fn audio(envelope: &SignalEnvelope) -> &AudioFrame {
    let SignalPayload::Audio(frame) = envelope.payload() else {
        panic!("AEC emitted a non-audio payload");
    };
    frame
}

#[test]
fn given_empty_processor_when_flushed_then_no_input_or_tail_is_invented() {
    let (mut processor, state, configuration, pool) = prepared_processor(20, false);
    assert!(processor.flush().unwrap().is_empty());
    assert!(processor.flush().unwrap().is_empty());
    assert!(processor
        .accept(
            "reference",
            pcm_input(configuration, &pool, 20, initial_stamp(), false)
        )
        .is_err());
    processor.stop();
    let observed = state.snapshot();
    assert_eq!(observed.processed_microphone_frames_total, 0);
    assert_eq!(observed.analyzed_reference_frames_total, 0);
    assert_eq!(observed.output_frames_total, 0);
    assert_eq!(observed.tail_frames_total, 0);
    assert_eq!(observed.tail_padding_samples_total, 0);
    assert_eq!(observed.discarded_tail_generations_total, 0);
}

#[test]
fn given_exhausted_output_pool_when_tail_flush_fails_then_loss_is_counted_and_retry_stays_failed() {
    // Exercise failure before any padding and after one native tail frame.
    for available_slots in [0, 1] {
        let (mut processor, state, configuration, pool) = prepared_processor(20, false);
        let actual_frames = super::super::config::OUTPUT_POOL_FRAMES - available_slots;
        let mut held_outputs = Vec::with_capacity(actual_frames);
        let first = initial_stamp();
        for index in 0..actual_frames {
            let stamp = InputStamp {
                sequence: first.sequence + index as u64,
                timestamp_ns: first.timestamp_ns + index as u64 * 20_000_000,
                ..first
            };
            processor
                .accept(
                    "reference",
                    pcm_input(configuration, &pool, 20, stamp, false),
                )
                .unwrap();
            held_outputs.extend(
                processor
                    .accept(
                        "microphone",
                        pcm_input(configuration, &pool, 10, stamp, true),
                    )
                    .unwrap(),
            );
        }

        let error = processor
            .flush()
            .expect_err("retained outputs exhaust the bounded pool");
        assert!(error.to_string().contains("output pool exhausted"));
        let failed = state.snapshot();
        assert_eq!(failed.state, EchoCancellationState::Failed);
        assert_eq!(failed.discarded_tail_generations_total, 1);
        assert_eq!(
            failed.processed_microphone_frames_total,
            actual_frames as u64
        );
        assert_eq!(failed.analyzed_reference_frames_total, actual_frames as u64);
        assert_eq!(failed.tail_frames_total, available_slots as u64);

        drop(held_outputs);
        assert!(
            processor.flush().is_err(),
            "freeing slots cannot replay advanced DSP history"
        );
        assert_eq!(
            state.snapshot().output_frames_total,
            failed.output_frames_total
        );
        processor.stop();
        processor.stop();
        let stopped = state.snapshot();
        assert_eq!(stopped.state, EchoCancellationState::Failed);
        assert_eq!(stopped.discarded_tail_generations_total, 1);
        assert_eq!(stopped.last_error, failed.last_error);
    }
}

#[test]
fn given_real_input_when_flushed_once_then_only_bounded_tail_uses_last_actual_input() {
    for frame_ms in [10, 20] {
        for stereo in [false, true] {
            let (mut processor, state, configuration, pool) = prepared_processor(frame_ms, stereo);
            let first = initial_stamp();
            for index in 0..2 {
                let stamp = InputStamp {
                    sequence: first.sequence + index,
                    timestamp_ns: first.timestamp_ns + index * u64::from(frame_ms) * 1_000_000,
                    ..first
                };
                assert!(processor
                    .accept(
                        "reference",
                        pcm_input(configuration, &pool, 20, stamp, false)
                    )
                    .unwrap()
                    .is_empty());
                let outputs = processor
                    .accept(
                        "microphone",
                        pcm_input(configuration, &pool, 10, stamp, true),
                    )
                    .unwrap();
                assert_eq!(outputs.len(), 1);
                let frame = audio(&outputs[0]);
                assert_eq!(frame.sequence_number(), index);
                let processing = frame.processing().unwrap();
                assert_eq!(processing.input_sequence_number, stamp.sequence);
                assert_eq!(processing.generation, 1);
                assert!(!processing.is_tail());
            }
            let last = InputStamp {
                sequence: first.sequence + 1,
                timestamp_ns: first.timestamp_ns + u64::from(frame_ms) * 1_000_000,
                ..first
            };
            let tail = processor.flush().unwrap();
            assert_eq!(tail.len(), (40 / frame_ms) as usize);
            let mut tail_energy = 0.0_f64;
            for (index, envelope) in tail.iter().enumerate() {
                let frame = audio(envelope);
                let processing = frame.processing().unwrap();
                assert_eq!(frame.sequence_number(), 2 + index as u64);
                assert_eq!(
                    frame.timestamp_ns(),
                    last.timestamp_ns + (index as u64 + 1) * u64::from(frame_ms) * 1_000_000
                );
                assert_eq!(
                    frame.samples().len(),
                    configuration.frame_samples()
                        * usize::from(configuration.reference_channels.count())
                );
                assert!(frame.samples().iter().all(|sample| sample.is_finite()));
                tail_energy += frame
                    .samples()
                    .iter()
                    .map(|sample| f64::from(*sample).powi(2))
                    .sum::<f64>();
                assert_eq!(processing.input_source_id, SourceId::new(10));
                assert_eq!(processing.input_stream_id, StreamId::new(110));
                assert_eq!(processing.input_sequence_number, last.sequence);
                assert_eq!(processing.input_timestamp_ns, last.timestamp_ns);
                assert_eq!(
                    processing.input_duration_ns,
                    u64::from(frame_ms) * 1_000_000
                );
                assert_eq!(processing.input_source_generation, last.generation);
                assert_eq!(processing.input_discontinuity_epoch, last.epoch);
                assert_eq!(processing.generation, 1);
                assert_eq!(processing.nominal_delay_samples, 432);
                assert_eq!(
                    processing.padding_samples,
                    configuration.frame_samples() as u32
                );
                assert_eq!(
                    processing.tail_offset_samples,
                    index as u32 * configuration.frame_samples() as u32
                );
                assert!(processing.is_tail());
                let derivation = envelope.derivation().unwrap();
                assert_eq!(
                    derivation.upstream_lineage().sequence_number(),
                    last.sequence
                );
                assert_eq!(
                    derivation.upstream_timing().source_timestamp_ns(),
                    Some(last.timestamp_ns)
                );
            }
            assert!(
                tail_energy > 0.001,
                "actual final impulse must emerge in the tail"
            );
            assert!(processor.flush().unwrap().is_empty());
            assert!(processor
                .accept(
                    "microphone",
                    pcm_input(configuration, &pool, 10, last, false)
                )
                .is_err());
            processor.stop();
            let observed = state.snapshot();
            assert_eq!(observed.processed_microphone_frames_total, 2);
            assert_eq!(observed.analyzed_reference_frames_total, 2);
            assert_eq!(observed.output_frames_total, 2 + u64::from(40 / frame_ms));
            assert_eq!(observed.tail_frames_total, u64::from(40 / frame_ms));
            assert_eq!(observed.tail_padding_samples_total, 1_920);
            assert_eq!(observed.discarded_tail_generations_total, 0);
            assert_eq!(observed.discarded_microphone_frames_total, 0);
            assert_eq!(observed.discarded_reference_frames_total, 0);
        }
    }
}

#[test]
fn given_processed_history_when_stopped_or_interrupted_then_no_tail_is_emitted_and_loss_is_counted()
{
    for interrupted in [false, true] {
        let (mut processor, state, configuration, pool) = prepared_processor(20, false);
        let stamp = initial_stamp();
        processor
            .accept(
                "reference",
                pcm_input(configuration, &pool, 20, stamp, false),
            )
            .unwrap();
        assert_eq!(
            processor
                .accept(
                    "microphone",
                    pcm_input(configuration, &pool, 10, stamp, true)
                )
                .unwrap()
                .len(),
            1
        );
        let queued = InputStamp {
            sequence: stamp.sequence + 1,
            timestamp_ns: stamp.timestamp_ns + 20_000_000,
            ..stamp
        };
        assert!(processor
            .accept(
                "reference",
                pcm_input(configuration, &pool, 20, queued, false)
            )
            .unwrap()
            .is_empty());
        if interrupted {
            state.interrupt();
        }
        processor.stop();
        processor.stop();
        assert!(processor.flush().unwrap().is_empty());
        let observed = state.snapshot();
        assert_eq!(
            observed.state,
            if interrupted {
                EchoCancellationState::Interrupted
            } else {
                EchoCancellationState::Stopped
            }
        );
        assert_eq!(observed.processed_microphone_frames_total, 1);
        assert_eq!(observed.analyzed_reference_frames_total, 1);
        assert_eq!(observed.output_frames_total, 1);
        assert_eq!(observed.tail_frames_total, 0);
        assert_eq!(observed.tail_padding_samples_total, 0);
        assert_eq!(observed.discarded_tail_generations_total, 1);
        assert_eq!(observed.discarded_reference_frames_total, 1);
        assert_eq!(observed.interrupted_requests_total, u64::from(interrupted));
    }
}

#[test]
fn given_old_impulse_when_cadence_or_epoch_resets_then_new_generation_contains_no_old_tail() {
    for cadence_jump in [false, true] {
        let (mut processor, state, configuration, pool) = prepared_processor(20, false);
        let first = initial_stamp();
        processor
            .accept(
                "reference",
                pcm_input(configuration, &pool, 20, first, false),
            )
            .unwrap();
        assert_eq!(
            processor
                .accept(
                    "microphone",
                    pcm_input(configuration, &pool, 10, first, true)
                )
                .unwrap()
                .len(),
            1
        );
        let next = InputStamp {
            sequence: first.sequence + 1,
            timestamp_ns: first.timestamp_ns + if cadence_jump { 25_000_000 } else { 20_000_000 },
            epoch: first.epoch + u64::from(!cadence_jump),
            ..first
        };
        // Microphone owns the reset boundary. Its new frame waits for new render.
        assert!(processor
            .accept(
                "microphone",
                pcm_input(configuration, &pool, 10, next, false)
            )
            .unwrap()
            .is_empty());
        let mut outputs = processor
            .accept(
                "reference",
                pcm_input(configuration, &pool, 20, next, false),
            )
            .unwrap();
        assert_eq!(outputs.len(), 1);
        outputs.extend(processor.flush().unwrap());
        assert_eq!(outputs.len(), 3);
        for (index, envelope) in outputs.iter().enumerate() {
            let frame = audio(envelope);
            let processing = frame.processing().unwrap();
            assert_eq!(frame.sequence_number(), index as u64 + 1);
            assert_eq!(processing.generation, 2);
            assert_eq!(processing.input_sequence_number, next.sequence);
            assert_eq!(processing.input_discontinuity_epoch, next.epoch);
            assert_eq!(processing.is_tail(), index != 0);
            assert!(
                frame.samples().iter().all(|value| value.abs() <= 1e-8),
                "reset leaked prior buffered impulse"
            );
        }
        processor.stop();
        let observed = state.snapshot();
        assert_eq!(observed.resets_total, 1);
        assert_eq!(observed.processing_generation, 2);
        assert_eq!(observed.discarded_tail_generations_total, 1);
        assert_eq!(observed.processed_microphone_frames_total, 2);
        assert_eq!(observed.analyzed_reference_frames_total, 2);
        assert_eq!(observed.output_frames_total, 4);
        assert_eq!(observed.tail_frames_total, 2);
        assert_eq!(observed.tail_padding_samples_total, 1_920);
    }
}
