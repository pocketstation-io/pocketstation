//! Session composition for the multistem recording endpoint.
//!
//! Recording owns persistence, timeline, policy, and finalization. Session
//! owns only declaration and registration through the generic Endpoint API.

use std::path::PathBuf;
use std::sync::Arc;

use crate::endpoint::{EndpointDriverFactory, EndpointGroupId};
use crate::graph::NodeTypeId;
use crate::recording::{
    MultistemRecordingReceipt, RecordingOutcome, SessionMultistemEndpointCoordinator,
    MULTISTEM_GROUP_CONFIGURATION_KEY, MULTISTEM_NAME_CONFIGURATION_KEY,
};
use crate::session::{
    EndpointConfiguration, EndpointDescriptor, EndpointExtensionRegistrationError, EndpointHandle,
    OperatorId, Session, SessionEngineBuilder, SessionError, SourceOutputHandle, StemHandle,
};

pub const RECORDER_NODE_TYPE_ID: &str = "endpoint.recording.multistem";
pub const RECORDER_OPERATOR_ID: &str = "io.pocketstation.recording.wav-stems.v1";
#[cfg(any(test, feature = "internal-testing"))]
pub const RECORDING_GROUP_CONFIGURATION_KEY: &str = MULTISTEM_GROUP_CONFIGURATION_KEY;
pub const DEFAULT_MULTISTEM_RECORDING_GROUP_ID: &str = "session.multistem.default.v1";
pub const SESSION_RECORDING_MANIFEST_FILE_NAME: &str =
    crate::recording::RECORDING_MANIFEST_FILE_NAME;
pub const SESSION_RECORDING_MANIFEST_SCHEMA_VERSION: u32 =
    crate::recording::RECORDING_MANIFEST_SCHEMA_VERSION;

#[derive(Clone)]
pub struct SessionRecordingReceipt {
    inner: MultistemRecordingReceipt,
}

impl SessionRecordingReceipt {
    pub fn outcome(&self) -> Option<&RecordingOutcome> {
        self.inner.result()
    }

    /// Read source-aware audio after recording finalization, on a blocking
    /// control worker. This never opens a device or changes the Session graph.
    pub fn read_clip(
        &self,
        session_id: crate::frame::SessionId,
        stem_id: crate::frame::StemId,
        window: crate::RecordingClipWindow,
    ) -> Result<crate::RecordingClip, crate::RecordingClipError> {
        let outcome = self
            .outcome()
            .ok_or(crate::RecordingClipError::InvalidRecording)?;
        if outcome.state != crate::recording::RecordingState::Complete {
            return Err(crate::RecordingClipError::InvalidRecording);
        }
        crate::RecordedAudio::open(&outcome.session_dir, session_id)?.read_clip(stem_id, window)
    }
}

impl SessionEngineBuilder {
    pub fn register_multistem_recording(
        &mut self,
        output_root: impl Into<PathBuf>,
    ) -> Result<SessionRecordingReceipt, EndpointExtensionRegistrationError> {
        let coordinator = Arc::new(SessionMultistemEndpointCoordinator::new(
            output_root,
            EndpointGroupId::new(DEFAULT_MULTISTEM_RECORDING_GROUP_ID),
        ));
        let receipt = SessionRecordingReceipt {
            inner: coordinator.receipt(),
        };
        let factory: Arc<dyn EndpointDriverFactory> = coordinator;
        self.register_audio_endpoint_driver(
            OperatorId::new(RECORDER_OPERATOR_ID),
            NodeTypeId::from(RECORDER_NODE_TYPE_ID),
            factory,
        )?;
        Ok(receipt)
    }
}

impl StemHandle {
    pub fn record(&self, stem_name: impl Into<String>) -> Result<EndpointHandle, SessionError> {
        let descriptor = EndpointDescriptor::new(
            NodeTypeId::from(RECORDER_NODE_TYPE_ID),
            OperatorId::new(RECORDER_OPERATOR_ID),
        )
        .with_route_settings(multistem_recording_route_settings())
        .with_configuration(
            EndpointConfiguration::new()
                .with(MULTISTEM_NAME_CONFIGURATION_KEY, stem_name)
                .with(
                    MULTISTEM_GROUP_CONFIGURATION_KEY,
                    DEFAULT_MULTISTEM_RECORDING_GROUP_ID,
                ),
        );
        self.declare_endpoint_and_send(descriptor)
    }
}

impl SourceOutputHandle {
    pub fn record(&self, stem_name: impl Into<String>) -> Result<EndpointHandle, SessionError> {
        let descriptor = EndpointDescriptor::new(
            NodeTypeId::from(RECORDER_NODE_TYPE_ID),
            OperatorId::new(RECORDER_OPERATOR_ID),
        )
        .with_route_settings(multistem_recording_route_settings())
        .with_configuration(
            EndpointConfiguration::new()
                .with(MULTISTEM_NAME_CONFIGURATION_KEY, stem_name)
                .with(
                    MULTISTEM_GROUP_CONFIGURATION_KEY,
                    DEFAULT_MULTISTEM_RECORDING_GROUP_ID,
                ),
        );
        self.declare_endpoint_and_send(descriptor)
    }
}

impl Session {
    pub fn declares_multistem_recording(&self) -> Result<bool, SessionError> {
        self.declares_endpoint_operator(&OperatorId::new(RECORDER_OPERATOR_ID))
    }
}

fn multistem_recording_route_settings() -> crate::graph::RouteSettings {
    crate::graph::RouteSettings {
        // At 20 ms, allow 60 queued frames per stem. Observed writer stalls
        // spanned 51 frames. This reserves storage, never a playout delay.
        // The planner still caps shorter cadences at the branch pool limit.
        jitter_budget_ms: Some(1_200),
        backpressure: crate::graph::BackpressurePolicy::DropNewest,
        loss: crate::graph::LossPolicy::DropAllowed,
        copy_policy: crate::graph::CopyPolicy::CopyToBranchPool,
        observability: crate::graph::RouteObservability::Full,
        ..crate::graph::RouteSettings::realtime_audio()
    }
}

pub use crate::recording::{
    recording_outcome_error_code as session_recording_outcome_error_code,
    RecordingErrorCode as SessionRecordingErrorCode,
    RecordingObservations as SessionRecordingObservations,
    RecordingOutcome as SessionRecordingOutcome, RecordingState as SessionRecordingState,
    RecordingStemOutcome as SessionRecordingStemOutcome,
};
