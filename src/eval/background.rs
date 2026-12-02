//! Whole cells owned by the ordinary native jobs registry.
//!
//! Kernels, admission and result formatting remain the foreground paths. Only
//! the native executor and an explicitly retained host cross the launch call;
//! no borrowed approval callback, privacy closure or frontend update survives.

use super::{EvalTool, isolation::KernelMode};
use crate::agent_cx::AgentCx;
use crate::error::{Error, Result};
use crate::model::{ContentBlock, TextContent, ToolCall};
use crate::text_completion::{AuxiliaryPrivacySnapshot, RequestStop};
use crate::tools::{ToolInvocationHost, ToolOutput, ToolUpdate};
use futures::channel::oneshot;
use serde_json::{Value, json};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const ACK_SCHEMA: &str = "pi.eval.background.v1";
const MAX_REQUEST_BYTES: usize = 256 * 1024;

pub(super) fn requested(input: &Value) -> Result<bool> {
    match input.get("background") {
        None => Ok(false),
        Some(Value::Bool(background)) => Ok(*background),
        Some(_) => Err(Error::tool(
            "eval",
            "EVAL_INPUT: background must be a boolean",
        )),
    }
}

/// Count serialized bytes before retaining another copy of a request. The
/// boundary includes ignored extension fields as well as executable source.
struct RequestSize(usize);

impl Write for RequestSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.len() > MAX_REQUEST_BYTES.saturating_sub(self.0) {
            return Err(std::io::Error::other("EVAL_BACKGROUND_INPUT_LIMIT"));
        }
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn checkpoint(owner: &AgentCx, deadline: Instant) -> Result<()> {
    owner
        .checkpoint()
        .map_err(|_| Error::tool("eval", "EVAL_BACKGROUND_CANCELLED: launch cancelled"))?;
    if Instant::now() >= deadline {
        return Err(Error::tool(
            "eval",
            "EVAL_BACKGROUND_TIMEOUT: original job deadline expired during admission",
        ));
    }
    Ok(())
}

fn stopped(reason: RequestStop) -> Error {
    Error::tool(
        "eval",
        match reason {
            RequestStop::Cancelled => "EVAL_BACKGROUND_CANCELLED: launch cancelled",
            RequestStop::TimedOut => {
                "EVAL_BACKGROUND_TIMEOUT: original job deadline expired during admission"
            }
            RequestStop::TimeUnavailable => {
                "EVAL_BACKGROUND_CAPABILITY: launch requires timer authority"
            }
        },
    )
}

struct Progress {
    session: String,
    job: String,
    privacy: AuxiliaryPrivacySnapshot,
    host: Arc<dyn ToolInvocationHost>,
    // Only a projection accepted by the native result-size/privacy fence.
    // This is not a second raw console capture.
    last: Mutex<Option<Value>>,
}

impl Progress {
    fn publish(&self, update: ToolUpdate) {
        let output = ToolOutput {
            content: update.content,
            details: update.details,
            is_error: false,
        };
        // Updates are bounded descriptive previews. Screen before offering
        // them to the jobs registry's independent exact-projection fence.
        let screened = self
            .host
            .background_privacy(&self.session)
            .and_then(|live| {
                let privacy = self.privacy.clone().and(live);
                let value = serde_json::to_value(output)?;
                let projected = privacy.project_json(&value)?;
                let output = serde_json::from_value(projected.clone())?;
                Ok((output, privacy, projected))
            });
        match screened {
            Ok((output, privacy, projected)) => {
                if crate::jobs::publish_owned_task_progress(
                    &self.session,
                    &self.job,
                    output,
                    &privacy,
                )
                .is_ok()
                {
                    *self
                        .last
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(projected);
                }
            }
            Err(_) => {
                // A refused new preview must not leave an older preview
                // appearing current if the task subsequently stops.
                let _ = crate::jobs::clear_owned_task_progress(&self.session, &self.job);
                *self
                    .last
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
        }
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        let Some(last) = self
            .last
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        else {
            return;
        };
        // Cancellation and timeout discard the cell future before its final
        // result fence. Withdraw a preview that a newly discovered secret or
        // revoked host makes unsafe before native interruption retention runs.
        let current = self
            .host
            .background_privacy(&self.session)
            .and_then(|live| self.privacy.clone().and(live).project_json(&last));
        if current.as_ref().ok() != Some(&last) {
            let _ = crate::jobs::clear_owned_task_progress(&self.session, &self.job);
        }
    }
}

impl EvalTool {
    /// Retain exactly this storage incarnation and original cost account.
    /// Cloning this private executor never creates another language namespace.
    fn background_executor(&self) -> Self {
        let cost_scope = crate::cost::CostScope::default();
        cost_scope.set(self.cost_scope.current());
        Self {
            cwd: self.cwd.clone(),
            python_path: self.python_path.clone(),
            python_environment: self.python_environment.clone(),
            kernel: Arc::clone(&self.kernel),
            js: Arc::clone(&self.js),
            session_scope: self.session_scope.clone(),
            hub_session_bound: self.hub_session_bound,
            cost_scope,
            retained_sessions: Arc::clone(&self.retained_sessions),
            retired: Arc::clone(&self.retired),
            execution: Arc::clone(&self.execution),
            judge: self.judge.clone(),
            completion_artifacts: self.completion_artifacts.clone(),
            background_host: None,
            background_session: None,
        }
    }

    #[allow(clippy::too_many_lines)] // one admission transaction ending at publish
    pub(super) async fn start_background(
        &self,
        input: Value,
        protect: Option<&crate::judgment::Protect<'_>>,
        host: Option<&dyn ToolInvocationHost>,
        snapshot_privacy: Option<&super::judgment::SnapshotPrivacy<'_>>,
    ) -> Result<ToolOutput> {
        let mode = KernelMode::parse(&input)?;
        serde_json::to_writer(&mut RequestSize(0), &input).map_err(|_| {
            Error::tool(
                "eval",
                "EVAL_BACKGROUND_INPUT_LIMIT: encoded request exceeds 256 KiB; load large sources from a workspace file",
            )
        })?;
        // All ordinary input validation precedes host retention, jobs
        // admission and any reset. Prepared references do not leave this call.
        let prepared = self.prepare_cell(input.clone(), protect, host, snapshot_privacy)?;
        let kernel = prepared.kernel().name();
        let timeout = prepared.timeout();
        drop(prepared);
        let host = host.ok_or_else(|| {
            Error::tool(
                "eval",
                "EVAL_BACKGROUND_HOST: background cells require an explicitly retaining Agent host",
            )
        })?;
        let snapshot = snapshot_privacy.ok_or_else(|| {
            Error::tool(
                "eval",
                "EVAL_BACKGROUND_PRIVACY: background cells require owned privacy admission",
            )
        })?;
        let mut privacy = snapshot();
        privacy.capture_json(&input)?;
        let mut executor = self.background_executor();
        let owner = AgentCx::for_current_or_request();
        let deadline = Instant::now() + timeout;
        checkpoint(&owner, deadline)?;
        let label = format!("eval {kernel} cell");
        let admission = async {
            let session = self.eval_invocation_session_id().await?;
            let hub = self.invocation_hub().await?;
            crate::agent_hub::with_registry(hub, async {
                let task = crate::jobs::admit_owned_task(&session)?.with_deadline(deadline);
                // Controls must be available under the same live policy as
                // ordinary tool calls. No unmanageable job is admitted.
                let controls = host
                    .call_tool(
                        ToolCall {
                            id: format!("eval-background-admit-{}", uuid::Uuid::new_v4().simple()),
                            name: "jobs".into(),
                            arguments: json!({"action":"list"}),
                            thought_signature: None,
                        },
                        &session,
                    )
                    .await?;
                if controls.is_error {
                    return Err(Error::tool(
                        "eval",
                        "EVAL_BACKGROUND_HOST: jobs controls were refused by the current policy",
                    ));
                }
                checkpoint(&owner, deadline)?;
                self.require_eval_session(&session).await?;
                let retained_host = host.background_host(&session).await?;
                retained_host.check_background_session(&session).await?;
                executor.background_host = Some(Arc::clone(&retained_host));
                executor.background_session = Some(session.clone());
                let execution_host = Arc::clone(&retained_host);
                let result_privacy = privacy.clone();
                let artifact_root = executor.completion_artifacts.clone();
                let (start_tx, start_rx) = oneshot::channel::<Progress>();
                let launch = crate::jobs::spawn_owned_task_async(
                    task,
                    &label,
                    owner.clone(),
                    deadline.saturating_duration_since(Instant::now()),
                    Some(&artifact_root),
                    privacy.clone(),
                    async move {
                        let progress = Arc::new(start_rx.await.map_err(|_| {
                            Error::tool("eval", "EVAL_BACKGROUND_CANCELLED: launch abandoned")
                        })?);
                        // Guard against a queued job ever selecting a later
                        // conversation before the ordinary lifecycle binds.
                        let session = progress.session.clone();
                        executor.require_eval_session(&session).await.map_err(|_| {
                            Error::tool(
                                "eval",
                                "EVAL_BACKGROUND_OWNER: original session owner is unavailable",
                            )
                        })?;
                        let protect = |parts: &[&str]| {
                            let live = execution_host.background_privacy(&session)?;
                            result_privacy.clone().and(live).project_inputs(parts)
                        };
                        let snapshot = || {
                            execution_host.background_privacy(&session).map_or_else(
                                |_| AuxiliaryPrivacySnapshot::unavailable(),
                                |live| result_privacy.clone().and(live),
                            )
                        };
                        let update_progress = Arc::clone(&progress);
                        let outcome = executor
                            .execute_foreground(
                                input,
                                Some(Box::new(move |update| update_progress.publish(update))),
                                Some(&protect),
                                Some(execution_host.as_ref()),
                                Some(&snapshot),
                            )
                            .await;
                        // Protect failures too: Python errors can contain
                        // captured console output. The complete cell result
                        // is exact under both the admission floor and live
                        // discoveries, or it is withheld as a whole.
                        let original = match &outcome {
                            Ok(output) => serde_json::to_value(output)?,
                            Err(error) => Value::String(error.to_string()),
                        };
                        let projected = execution_host
                            .background_privacy(&session)
                            .and_then(|live| result_privacy.clone().and(live).project_json(&original));
                        if projected.as_ref().ok() != Some(&original) {
                            return Err(Error::tool(
                                "eval",
                                "EVAL_BACKGROUND_RESULT_WITHHELD: result failed current privacy projection; no raw output was retained",
                            ));
                        }
                        outcome
                    },
                )
                .await?;
                let job = launch.snapshot()?;
                let acknowledgment = json!({
                    "schema":ACK_SCHEMA,
                    "jobId":job.id,
                    "kernel":kernel,
                    "kernelMode":if mode == KernelMode::Session { "session" } else { "per_call" },
                    "timeoutSeconds":timeout.as_secs(),
                });
                let acknowledgment_privacy = privacy
                    .clone()
                    .and(retained_host.background_privacy(&session)?);
                if acknowledgment_privacy.project_json(&acknowledgment)? != acknowledgment {
                    return Err(Error::tool(
                        "eval",
                        "EVAL_BACKGROUND_PRIVACY: privacy projection changed the job acknowledgment",
                    ));
                }
                let output = ToolOutput {
                    content: vec![ContentBlock::Text(TextContent::new(
                        serde_json::to_string(&acknowledgment)?,
                    ))],
                    details: Some(acknowledgment),
                    is_error: false,
                };
                self.require_eval_session(&session).await?;
                retained_host.check_background_session(&session).await?;
                checkpoint(&owner, deadline)?;
                Ok((
                    launch,
                    output,
                    start_tx,
                    Progress {
                        session,
                        job: job.id,
                        privacy: privacy.clone(),
                        host: retained_host,
                        last: Mutex::new(None),
                    },
                ))
            })
            .await
        };
        // Keep the unpublished guard inside the timeout boundary. A deadline
        // racing a Ready preflight drops it before any cell code can run.
        let (launch, output, start, progress) = owner
            .with_current(crate::text_completion::with_timeout(timeout, admission))
            .await
            .map_err(stopped)??;
        checkpoint(&owner, deadline)?;
        start
            .send(progress)
            .map_err(|_| Error::tool("eval", "EVAL_BACKGROUND_CANCELLED: launch worker stopped"))?;
        // No await follows publication: caller abandonment during preflight
        // cannot leak an inaccessible running cell or replay its side effects.
        launch.publish()?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests;
