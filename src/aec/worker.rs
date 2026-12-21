use super::{processor::EchoProcessor, AecConfiguration, ObservationState};
use crate::{
    AsyncNode, AsyncNodeFuture, AsyncOperatorPrepareContext, NodeError, OperatorId,
    ProcessRecovery, SignalEnvelope,
};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

type Reply = oneshot::Sender<CommandReply>;

/// Owns native output until the awaiting future actually takes it. A successful
/// oneshot send alone is not delivery: the receiver can be dropped before polling.
struct CommandReply {
    result: Result<Vec<SignalEnvelope>, NodeError>,
    observations: ObservationState,
    consumed: bool,
}

impl CommandReply {
    fn into_result(mut self) -> Result<Vec<SignalEnvelope>, NodeError> {
        self.consumed = true;
        std::mem::replace(&mut self.result, Ok(Vec::new()))
    }
}

/// Drop contract — remains off capture/realtime threads; panic-free and log-free.
/// Retains abandoned-output accounting before releasing owned native responses.
impl Drop for CommandReply {
    fn drop(&mut self) {
        if !self.consumed {
            self.observations
                .discard_outputs(self.result.as_ref().map_or(0, Vec::len));
        }
    }
}

enum Command {
    Recover {
        reply: oneshot::Sender<Result<u64, NodeError>>,
    },
    Process {
        port: String,
        input: Box<SignalEnvelope>,
        reply: Reply,
        submitted_at: Instant,
    },
    Flush {
        reply: Reply,
        submitted_at: Instant,
    },
}

enum CommandOutcome {
    Continue,
    Interrupted,
    Stop,
}

/// A late process result requires an acknowledged reset before further input.
fn execute_command(
    engine: &mut EchoProcessor,
    command: Command,
    observations: &ObservationState,
) -> CommandOutcome {
    let (result, reply, submitted_at, process) = match command {
        Command::Recover { reply } => {
            if reply.is_closed() {
                return CommandOutcome::Stop;
            }
            let result = engine.recover();
            if let Err(error) = &result {
                engine.fail(error);
            }
            let failed = result.is_err();
            return if reply.send(result).is_ok() && !failed {
                CommandOutcome::Continue
            } else {
                CommandOutcome::Stop
            };
        }
        Command::Process {
            port,
            input,
            reply,
            submitted_at,
        } => (engine.accept(&port, *input), reply, submitted_at, true),
        Command::Flush {
            reply,
            submitted_at,
        } => (engine.flush(), reply, submitted_at, false),
    };
    if let Err(error) = &result {
        engine.fail(error);
    }
    let failed = result.is_err();
    engine.complete_request(submitted_at);
    let response = CommandReply {
        result,
        observations: observations.clone(),
        consumed: false,
    };
    match reply.send(response) {
        Ok(()) if !failed => CommandOutcome::Continue,
        Ok(()) => CommandOutcome::Stop,
        Err(response) => {
            drop(response);
            if process && !failed {
                CommandOutcome::Interrupted
            } else {
                CommandOutcome::Stop
            }
        }
    }
}

fn run_commands(
    engine: &mut EchoProcessor,
    receiver: mpsc::Receiver<Command>,
    observations: &ObservationState,
) {
    let mut interrupted = false;
    while let Ok(command) = receiver.recv() {
        if interrupted && !matches!(command, Command::Recover { .. }) {
            break;
        }
        match execute_command(engine, command, observations) {
            CommandOutcome::Continue => interrupted = false,
            CommandOutcome::Interrupted => interrupted = true,
            CommandOutcome::Stop => break,
        }
    }
}

/// Tracks cancellation of a lifecycle future, not the completion of native work.
/// This guard only lives on the asynchronous worker boundary, never a callback.
struct PendingResponse {
    observations: ObservationState,
    completed: bool,
}

impl PendingResponse {
    fn new(observations: ObservationState) -> Self {
        Self {
            observations,
            completed: false,
        }
    }

    fn complete<T>(&mut self, result: &Result<T, NodeError>) {
        if let Err(error) = result {
            self.observations.fail(error.to_string());
        }
        self.completed = true;
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        if !self.completed {
            self.observations.interrupt();
        }
    }
}

/// One blocking worker owns the engine for its lifetime; no per-frame task spawn.
/// Replies yield the Session executor. The queue holds one pending command.
pub(crate) struct AecWorker {
    configuration: AecConfiguration,
    operator_id: OperatorId,
    observations: ObservationState,
    sender: Option<SyncSender<Command>>,
    task: Option<JoinHandle<()>>,
}

impl AecWorker {
    pub(crate) fn new(
        configuration: AecConfiguration,
        operator_id: OperatorId,
        observations: ObservationState,
    ) -> Self {
        Self {
            configuration,
            operator_id,
            observations,
            sender: None,
            task: None,
        }
    }

    fn send(&self, command: Command) -> Result<(), NodeError> {
        self.sender
            .as_ref()
            .ok_or_else(|| NodeError::Process("AEC worker is stopped".into()))?
            .try_send(command)
            .map_err(|e| NodeError::Process(format!("AEC command was not accepted: {e}")))
    }

    async fn stop(&mut self) -> Result<(), NodeError> {
        // Closing the queue also works after failure or a cancelled response.
        // No stop message can be stranded behind a full command queue.
        self.sender.take();
        if let Some(task) = self.task.as_mut() {
            if let Err(error) = task.await {
                self.task.take();
                let message = format!("AEC native worker failed: {error}");
                self.observations.fail(message.clone());
                return Err(NodeError::Process(message));
            }
            self.task.take();
        }
        Ok(())
    }
}

impl AsyncNode for AecWorker {
    fn retain_close_after_timeout(&self) -> bool {
        true
    }

    fn prepare<'a>(
        &'a mut self,
        cx: &'a AsyncOperatorPrepareContext,
    ) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(async move {
            if cx.inputs().len() != 2 || self.task.is_some() {
                return Err(NodeError::Prepare(
                    "AEC requires two inputs and one worker lifecycle".into(),
                ));
            }
            let (sender, receiver) = mpsc::sync_channel(1);
            let (ready, response) = oneshot::channel();
            let configuration = self.configuration;
            let operator_id = self.operator_id.clone();
            let observations = self.observations.clone();
            // The runtime retains ownership if preparation or close is cancelled.
            // Dropping this object's sender closes the queue; the worker then exits.
            let task = tokio::task::spawn_blocking(move || {
                let mut engine =
                    EchoProcessor::new(configuration, operator_id, observations.clone());
                if let Err(error) = engine.prepare() {
                    engine.fail(&error);
                    let _ = ready.send(Err(error));
                    return;
                }
                if ready.send(Ok(())).is_err() {
                    engine.stop();
                    return;
                }
                run_commands(&mut engine, receiver, &observations);
                engine.stop();
            });
            self.sender = Some(sender);
            self.task = Some(task);
            let mut pending = PendingResponse::new(self.observations.clone());
            let result = response
                .await
                .map_err(|_| NodeError::Prepare("AEC worker initialization failed".into()))
                .and_then(|result| result);
            pending.complete(&result);
            result
        })
    }

    fn process<'a>(
        &'a mut self,
        _input: SignalEnvelope,
    ) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        Box::pin(async { Err(NodeError::Process("AEC requires named inputs".into())) })
    }

    fn process_port<'a>(
        &'a mut self,
        port: &'a str,
        input: SignalEnvelope,
    ) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        Box::pin(async move {
            let (reply, response) = oneshot::channel();
            let mut pending = PendingResponse::new(self.observations.clone());
            let submitted = self.send(Command::Process {
                port: port.to_owned(),
                input: Box::new(input),
                reply,
                submitted_at: Instant::now(),
            });
            if let Err(error) = submitted {
                let result = Err(error);
                pending.complete(&result);
                return result;
            }
            let result = response
                .await
                .map_err(|_| NodeError::Process("AEC processing response lost".into()))
                .and_then(CommandReply::into_result);
            pending.complete(&result);
            result
        })
    }

    fn flush<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<Vec<SignalEnvelope>, NodeError>> {
        Box::pin(async move {
            let (reply, response) = oneshot::channel();
            let mut pending = PendingResponse::new(self.observations.clone());
            if let Err(error) = self.send(Command::Flush {
                reply,
                submitted_at: Instant::now(),
            }) {
                let result = Err(error);
                pending.complete(&result);
                return result;
            }
            let result = response
                .await
                .map_err(|_| NodeError::Process("AEC flush response lost".into()))
                .and_then(CommandReply::into_result);
            pending.complete(&result);
            result
        })
    }

    fn recover_after_timeout<'a>(
        &'a mut self,
    ) -> AsyncNodeFuture<'a, Result<ProcessRecovery, NodeError>> {
        Box::pin(async move {
            let (reply, response) = oneshot::channel();
            let mut command = Command::Recover { reply };
            loop {
                let sender = self
                    .sender
                    .as_ref()
                    .ok_or_else(|| NodeError::Process("AEC worker is stopped".into()))?;
                match sender.try_send(command) {
                    Ok(()) => break,
                    Err(mpsc::TrySendError::Full(pending)) => command = pending,
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        return Err(NodeError::Process("AEC recovery worker is stopped".into()));
                    }
                }
                // The expired command may still occupy the one queue slot if
                // its native owner has not been scheduled. Keep only this same
                // control command; yield without blocking or spawning a sender.
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            let generation = response
                .await
                .map_err(|_| NodeError::Process("AEC recovery response lost".into()))??;
            self.observations.acknowledge_recovery(generation)?;
            Ok(ProcessRecovery::Resumed)
        })
    }

    fn cancel<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(async move { self.stop().await })
    }
    fn close<'a>(&'a mut self) -> AsyncNodeFuture<'a, Result<(), NodeError>> {
        Box::pin(async move { self.stop().await })
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
