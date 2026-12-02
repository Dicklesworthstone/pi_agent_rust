//! Session-scoped retained eval namespaces over the registry's live identity.
//!
//! The execution lease serializes activation with cell execution. A registry
//! snapshot is not a new namespace: snapshots share the same EvalTool and scope.
//! Cache only a bounded number of idle namespaces, never arbitrary session IDs.

use super::lifecycle::Kernel;
use super::{EvalTool, PyKernel, js_kernel};
use crate::agent_cx::AgentCx;
use crate::error::{Error, Result};
use crate::jobs::JobSessionScope;
use crate::tools::ToolOutput;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Includes the active namespace. Each namespace may own one of each kernel.
const MAX_RETAINED_SESSIONS: usize = 4;
const MAX_SESSION_ID_BYTES: usize = 1024;

struct StoredKernels {
    session_id: String,
    python: Option<PyKernel>,
    javascript: Option<js_kernel::JsKernel>,
    started: StartedKernels,
}

/// Kernel absence alone cannot distinguish first use from a lost namespace.
/// Keep this history with the bounded session cache, including after a crash
/// or an abandoned cell has already dropped its checked-out kernel.
#[derive(Default)]
struct StartedKernels {
    python: bool,
    javascript: bool,
}

impl StartedKernels {
    const fn any(&self) -> bool {
        self.python || self.javascript
    }

    const fn selected(&mut self, kernel: Kernel) -> &mut bool {
        match kernel {
            Kernel::Python => &mut self.python,
            Kernel::Js => &mut self.javascript,
        }
    }
}

#[derive(Default)]
pub(super) struct RetainedSessions {
    active: Option<String>,
    started: StartedKernels,
    /// Least recently active first. Failed namespaces retain their start
    /// history within the same bound, so returning after a crash is explicit.
    dormant: VecDeque<StoredKernels>,
}

/// A live identity failure is distinct from cancellation and cell timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnershipStop {
    Changed,
    Unavailable,
}

impl OwnershipStop {
    pub(super) const fn code(self) -> &'static str {
        match self {
            Self::Changed => "EVAL_SESSION_CHANGED",
            Self::Unavailable => "EVAL_SESSION_UNAVAILABLE",
        }
    }

    pub(super) const fn kind(self) -> &'static str {
        match self {
            Self::Changed => "sessionChanged",
            Self::Unavailable => "sessionUnavailable",
        }
    }

    pub(super) fn tool_error(self) -> Error {
        Error::tool(
            "eval",
            format!(
                "{}: active cell no longer has its original session owner; EVAL_STATE_RESET: selected kernel discarded",
                self.code()
            ),
        )
    }
}

/// Frozen ownership for one active invocation. A detected mismatch is sticky:
/// switching back cannot turn already-rejected work into a successful result.
/// This detects observed identities, not unobserved A-to-B-to-A transitions.
/// No resolver, guest code, callback or await runs with the stop lock held.
#[derive(Clone)]
pub(super) struct CellSession {
    expected: String,
    scope: JobSessionScope,
    retired: Option<Arc<AtomicBool>>,
    background_host: Option<Arc<dyn crate::tools::ToolInvocationHost>>,
    // Runner, scalar calls and concurrent batch items share one revocation.
    stop: Arc<Mutex<Option<OwnershipStop>>>,
}

impl CellSession {
    pub(super) fn new(scope: JobSessionScope, expected: String) -> Self {
        Self {
            expected,
            scope,
            retired: None,
            background_host: None,
            stop: Arc::new(Mutex::new(None)),
        }
    }

    pub(super) fn with_incarnation(mut self, retired: Arc<AtomicBool>) -> Self {
        self.retired = Some(retired);
        self
    }

    pub(super) fn with_background_host(
        mut self,
        host: Option<Arc<dyn crate::tools::ToolInvocationHost>>,
    ) -> Self {
        self.background_host = host;
        self
    }

    fn incarnation_retired(&self) -> bool {
        self.retired
            .as_ref()
            .is_some_and(|retired| retired.load(Ordering::Acquire))
    }

    fn stopped(&self) -> Option<OwnershipStop> {
        *self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Remains usable while the asynchronous identity resolver is pending.
    /// The retained host's synchronous privacy capability also checks its
    /// original owner lease, so resolver contention cannot hide revocation.
    pub(super) fn check_immediate(&self) -> std::result::Result<(), OwnershipStop> {
        if let Some(stop) = self.stopped() {
            return Err(stop);
        }
        let revoked = self.incarnation_retired()
            || self
                .background_host
                .as_ref()
                .is_some_and(|host| host.background_privacy(&self.expected).is_err());
        let mut stop = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if revoked {
            let _ = stop.get_or_insert(OwnershipStop::Unavailable);
        }
        stop.map_or(Ok(()), Err)
    }

    pub(super) async fn check(&self) -> std::result::Result<(), OwnershipStop> {
        self.check_immediate()?;
        let mut failure = if self.incarnation_retired() {
            Some(OwnershipStop::Unavailable)
        } else {
            match self.scope.session_id().await {
                Ok(id) if id.len() > MAX_SESSION_ID_BYTES => Some(OwnershipStop::Unavailable),
                Ok(id) if id != self.expected => Some(OwnershipStop::Changed),
                Ok(_) if !self.incarnation_retired() => None,
                Ok(_) | Err(_) => Some(OwnershipStop::Unavailable),
            }
        };
        if failure.is_none()
            && let Some(host) = &self.background_host
            && host.check_background_session(&self.expected).await.is_err()
        {
            failure = Some(OwnershipStop::Unavailable);
        }
        if self.incarnation_retired() {
            failure = Some(OwnershipStop::Unavailable);
        }
        let mut stop = self
            .stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(failure) = failure {
            let _ = stop.get_or_insert(failure);
        }
        stop.map_or(Ok(()), Err)
    }

    pub(super) async fn check_tool(&self) -> Result<()> {
        self.check().await.map_err(OwnershipStop::tool_error)
    }
}

pub(super) struct Activation {
    changed: bool,
    restored: bool,
    evicted: bool,
}

impl Activation {
    pub(super) fn annotate(&self, output: &mut ToolOutput) {
        if let Some(Value::Object(details)) = output.details.as_mut() {
            // Do not disclose another session's ID or kernel contents.
            details.insert(
                "kernelSession".into(),
                json!({
                    "scope": "session",
                    "changed": self.changed,
                    "namespaceRestored": self.restored,
                    "idleNamespaceEvicted": self.evicted,
                    "capacity": MAX_RETAINED_SESSIONS,
                }),
            );
        }
    }
}

impl EvalTool {
    /// Called only after a kernel was successfully spawned under execution
    /// admission. Returning true means this session lost an earlier namespace.
    pub(super) fn record_kernel_start(&self, kernel: Kernel) -> bool {
        let mut retained = self
            .retained_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::replace(retained.started.selected(kernel), true)
    }

    /// An operator-requested reset has its own diagnostic; it is not an
    /// unexpected replacement and must not report another session's history.
    pub(super) fn clear_kernel_history(&self, kernel: Kernel) {
        let mut retained = self
            .retained_sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *retained.started.selected(kernel) = false;
    }

    /// The existing registry hook is also the live session-identity source for
    /// bash/jobs/hub. Reuse it rather than maintaining a second frontend binding.
    /// Moving a tool into another registry retires its old storage incarnation;
    /// ordinary session switches rebind the shared resolver, not this hook.
    pub(super) fn bind_eval_session_scope(&mut self, scope: JobSessionScope) {
        self.retired.store(true, Ordering::Release);
        self.session_scope = scope;
        self.hub_session_bound = true;
        // A retained background executor may still own the old slots. Detach
        // them rather than clearing a new owner's namespace through an alias.
        let retained = std::mem::replace(
            &mut self.retained_sessions,
            Arc::new(Mutex::new(RetainedSessions::default())),
        );
        let python = std::mem::replace(&mut self.kernel, Arc::new(Mutex::new(None)));
        let javascript = std::mem::replace(&mut self.js, Arc::new(Mutex::new(None)));
        self.execution = Arc::new(futures::lock::Mutex::new(()));
        self.retired = Arc::new(AtomicBool::new(false));
        self.background_host = None;
        self.background_session = None;
        drop(python);
        drop(javascript);
        drop(retained);
    }

    /// Capture an exact identity before queueing. An unavailable live session
    /// must not fall back to the preceding session or a process-global kernel.
    pub(super) async fn eval_session_id(&self) -> Result<String> {
        Self::checked_session_id(self.session_scope.session_id().await)
    }

    pub(super) async fn eval_invocation_session_id(&self) -> Result<String> {
        if self.hub_session_bound {
            Self::checked_session_id(self.session_scope.invocation_session_id().await)
        } else {
            self.eval_session_id().await
        }
    }

    fn checked_session_id(id: Result<String>) -> Result<String> {
        let id = id.map_err(|_| {
            Error::tool(
                "eval",
                "EVAL_SESSION_UNAVAILABLE: current session identity is unavailable",
            )
        })?;
        if id.len() > MAX_SESSION_ID_BYTES {
            return Err(Error::tool(
                "eval",
                "EVAL_SESSION_UNAVAILABLE: session identity exceeds 1024 bytes",
            ));
        }
        Ok(id)
    }

    pub(super) async fn require_eval_session(&self, expected: &str) -> Result<()> {
        self.wait_eval_owner(async {
            if self.retired.load(Ordering::Acquire) {
                return Err(Error::tool(
                    "eval",
                    "EVAL_SESSION_UNAVAILABLE: eval storage incarnation was retired",
                ));
            }
            if self.eval_session_id().await? != expected {
                return Err(Error::tool(
                    "eval",
                    "EVAL_SESSION_CHANGED: session changed before execution; code and reset were not applied",
                ));
            }
            if self.retired.load(Ordering::Acquire) {
                return Err(Error::tool(
                    "eval",
                    "EVAL_SESSION_UNAVAILABLE: eval storage incarnation was retired",
                ));
            }
            if let Some(host) = &self.background_host {
                host.check_background_session(expected).await?;
            }
            Ok(())
        })
        .await?
    }

    /// Activate only after input/source/archive preflight and while owning the
    /// same execution lease the runners hold until their kernel is returned.
    /// No await, callback, or process cleanup occurs with a slot/cache lock held.
    pub(super) fn activate_eval_session(
        &self,
        session_id: &str,
        _execution: &futures::lock::MutexGuard<'_, ()>,
        owner: &AgentCx,
    ) -> Activation {
        let (activation, evicted) = {
            let mut retained = self
                .retained_sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if retained.active.as_deref() == Some(session_id) {
                return Activation {
                    changed: false,
                    restored: false,
                    evicted: false,
                };
            }
            let changed = retained.active.is_some();
            let index = retained
                .dormant
                .iter()
                .position(|entry| entry.session_id == session_id);
            let mut incoming = index.and_then(|index| retained.dormant.remove(index));
            let restored = incoming.is_some();
            let mut python = self
                .kernel
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut javascript = self
                .js
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let previous_python = std::mem::replace(
                &mut *python,
                incoming.as_mut().and_then(|entry| entry.python.take()),
            );
            drop(python);
            let previous_javascript = std::mem::replace(
                &mut *javascript,
                incoming.as_mut().and_then(|entry| entry.javascript.take()),
            );
            drop(javascript);
            let previous_started = std::mem::replace(
                &mut retained.started,
                incoming
                    .as_mut()
                    .map(|entry| std::mem::take(&mut entry.started))
                    .unwrap_or_default(),
            );
            let previous = retained.active.replace(session_id.to_string());
            // All production runners activate before spawning. Keep an orphan
            // pair separate so even an unowned slot is cleaned up outside locks.
            let previous = StoredKernels {
                session_id: previous.unwrap_or_default(),
                python: previous_python,
                javascript: previous_javascript,
                started: previous_started,
            };
            let evicted = if previous.session_id.is_empty() {
                Some(previous)
            } else {
                if previous.python.is_some()
                    || previous.javascript.is_some()
                    || previous.started.any()
                {
                    retained.dormant.push_back(previous);
                }
                if retained.dormant.len() >= MAX_RETAINED_SESSIONS {
                    retained.dormant.pop_front()
                } else {
                    None
                }
            };
            let did_evict = evicted
                .as_ref()
                .is_some_and(|entry| entry.python.is_some() || entry.javascript.is_some());
            (
                Activation {
                    changed,
                    restored,
                    evicted: did_evict,
                },
                evicted,
            )
        };
        // PyKernel's ProcessGuard reaps its owned process tree. JsKernel Drop
        // revokes its worker. Never run either cleanup under a cache/slot lock.
        let _owner = owner.cx().clone().set_current_restricted();
        drop(evicted);
        activation
    }
}

#[cfg(test)]
mod tests;
