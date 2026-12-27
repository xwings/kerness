//! Owned runtime handles and contextual callbacks, translated at the boundary.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kerness::exec::DEFAULT_TIMEOUT;
use kerness::session::{
    ContextToolHandler, EventSink, PreflightAction, RunControl, RunDelta, RunDeltaSink, RunEvent,
    RunInput, SessionRun, ToolContext, ToolIdentity,
};
use kerness::tooling::Arguments;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use serde_json::Value;

use crate::channel::PyChannel;
use crate::convert::{map_to_py, tool_text, value_from_py, value_to_py};
use crate::errors::{to_py, Catch, Raise};
use crate::interrupt::{through, Noticed};
use crate::types::PyAgent;

pub(crate) fn serialized<'py>(
    py: Python<'py>,
    value: serde_json::Result<Value>,
) -> PyResult<Bound<'py, PyAny>> {
    value_to_py(
        py,
        &value.map_err(|error| PyValueError::new_err(error.to_string()))?,
    )
}

pub(crate) fn require_callable(object: &Bound<'_, PyAny>, name: &str) -> PyResult<()> {
    if object.is_callable() {
        Ok(())
    } else {
        Err(PyTypeError::new_err(format!("{name} must be callable.")))
    }
}

/// The callback receives a detached handle to one Rust invocation.
pub(crate) struct PyContextHandler {
    pub handler: Py<PyAny>,
    pub preflight: Option<Py<PyAny>>,
}

impl ContextToolHandler for PyContextHandler {
    fn preflight(
        &self,
        arguments: &Arguments,
        identity: &ToolIdentity,
    ) -> kerness::Result<Option<PreflightAction>> {
        let Some(callable) = &self.preflight else {
            return Ok(None);
        };
        Python::with_gil(|py| {
            let result = callable.bind(py).call1((
                map_to_py(py, arguments)?,
                serialized(py, serde_json::to_value(identity))?,
            ))?;
            if result.is_none() {
                Ok(None)
            } else {
                serde_json::from_value(value_from_py(&result)?)
                    .map(Some)
                    .map_err(|error| PyValueError::new_err(error.to_string()))
            }
        })
        .catch()
    }

    fn call(&self, arguments: &Arguments, context: &ToolContext) -> kerness::Result<String> {
        Python::with_gil(|py| {
            let context = Py::new(
                py,
                PyToolContext {
                    inner: context.clone(),
                },
            )?;
            let value = self
                .handler
                .bind(py)
                .call1((map_to_py(py, arguments)?, context))?;
            tool_text(&value)
        })
        .catch()
    }
}

pub(crate) struct PyEventSink {
    pub callable: Py<PyAny>,
}

impl EventSink for PyEventSink {
    fn emit(&self, event: &RunEvent) -> kerness::Result<()> {
        Python::with_gil(|py| {
            self.callable
                .bind(py)
                .call1((serialized(py, serde_json::to_value(event))?,))
                .map(drop)
        })
        .catch()
    }
}

/// Hears the pieces of a reply for a Python callable, on whichever thread is
/// reading them.
///
/// A preview has no way to stop a run, so what the callable raises waits here
/// for `step` to raise once the reply is in. It is not called again before
/// then: it would only fail the same way for every piece that is left.
pub(crate) struct PyDeltaSink {
    callable: Py<PyAny>,
    parked: Mutex<Option<PyErr>>,
}

impl PyDeltaSink {
    pub fn new(callable: Py<PyAny>) -> Arc<Self> {
        Arc::new(PyDeltaSink {
            callable,
            parked: Mutex::new(None),
        })
    }

    pub fn sink(self: &Arc<Self>) -> RunDeltaSink {
        let listener = Arc::clone(self);
        Arc::new(move |delta| listener.hear(delta))
    }

    fn hear(&self, delta: &RunDelta) {
        Python::with_gil(|py| {
            // Looked at and let go of before anything is called: the callable
            // may give up the GIL, and another agent's thread come by here.
            if self.parked.lock().expect("delta park poisoned").is_some() {
                return;
            }
            let heard = serialized(py, serde_json::to_value(delta))
                .and_then(|delta| self.callable.bind(py).call1((delta,)).map(drop));
            if let Err(error) = heard.noticed() {
                let mut parked = self.parked.lock().expect("delta park poisoned");
                parked.get_or_insert(error);
            }
        });
    }

    fn parked(&self) -> Option<PyErr> {
        self.parked.lock().expect("delta park poisoned").take()
    }
}

/// Trusted invocation identity and capabilities that expire after the callback.
#[pyclass(name = "ToolContext", module = "kerness._core", frozen)]
pub struct PyToolContext {
    inner: ToolContext,
}

#[pymethods]
impl PyToolContext {
    #[getter]
    fn actor(&self) -> &str {
        self.inner.identity().actor()
    }

    #[getter]
    fn run_id(&self) -> &str {
        self.inner.identity().run_id()
    }

    #[getter]
    fn turn_id(&self) -> u64 {
        self.inner.identity().turn_id()
    }

    #[getter]
    fn call_id(&self) -> &str {
        self.inner.identity().call_id()
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }

    fn read_file(&self, path: &Bound<'_, PyAny>) -> PyResult<String> {
        self.inner.read_file(&path.str()?.to_string_lossy()).raise()
    }

    fn list_dir(&self, path: &Bound<'_, PyAny>) -> PyResult<Vec<String>> {
        self.inner.list_dir(&path.str()?.to_string_lossy()).raise()
    }

    fn read_memory(&self) -> PyResult<String> {
        self.inner.read_memory().raise()
    }

    fn write_memory(&self, note: &str) -> PyResult<bool> {
        self.inner.write_memory(note).raise()
    }

    #[pyo3(signature = (command, *, cwd=None, timeout_sec=DEFAULT_TIMEOUT.as_secs_f64()))]
    fn run_command(
        &self,
        py: Python<'_>,
        command: &str,
        cwd: Option<PathBuf>,
        timeout_sec: Option<f64>,
    ) -> PyResult<String> {
        let timeout = timeout_sec
            .map(|seconds| {
                Duration::try_from_secs_f64(seconds.max(0.0))
                    .map_err(|error| PyValueError::new_err(error.to_string()))
            })
            .transpose()?;
        through(py, || {
            self.inner.run_command(command, cwd.as_deref(), timeout)
        })?
        .raise()
    }
}

/// Cancellation independent of a borrowed SessionRun.
#[pyclass(name = "RunControl", module = "kerness._core", frozen)]
pub struct PyRunControl {
    inner: RunControl,
}

#[pymethods]
impl PyRunControl {
    fn cancel(&self) {
        self.inner.cancel();
    }

    fn is_cancelled(&self) -> bool {
        self.inner.is_cancelled()
    }
}

/// An owned Rust run. Inputs and outcomes use the engine's JSON schemas.
#[pyclass(name = "SessionRun", module = "kerness._core")]
pub struct PySessionRun {
    pub(crate) inner: SessionRun,
    pub(crate) channel: Option<Arc<PyChannel>>,
    pub(crate) deltas: Option<Arc<PyDeltaSink>>,
}

/// What came of a call into a session, unless Python has something to raise first:
/// what interrupted it, and then what a channel or a listener raised meanwhile.
pub(crate) fn unparked<T>(
    result: PyResult<kerness::Result<T>>,
    channel: Option<&Arc<PyChannel>>,
    deltas: Option<&Arc<PyDeltaSink>>,
) -> PyResult<T> {
    let raised = channel.and_then(|channel| channel.parked());
    let raised = raised.or(deltas.and_then(|deltas| deltas.parked()));
    let result = result?;
    match raised {
        Some(raised) => Err(raised),
        None => result.raise(),
    }
}

#[pymethods]
impl PySessionRun {
    /// Advance one engine-selected operation or report a waiting/terminal state.
    #[pyo3(signature = (input=None))]
    fn step<'py>(
        &mut self,
        py: Python<'py>,
        input: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let input = match input.filter(|value| !value.is_none()) {
            Some(value) => serde_json::from_value(value_from_py(value)?)
                .map_err(|error| PyValueError::new_err(error.to_string()))?,
            None => RunInput::Continue,
        };
        let result = through(py, || self.inner.step(input));
        let outcome = unparked(result, self.channel.as_ref(), self.deltas.as_ref())?;
        serialized(py, serde_json::to_value(outcome))
    }

    /// Go on until the run is over, and return its outcome. A run that needs an
    /// answer is for `step`, which takes one.
    fn run<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let result = through(py, || self.inner.run());
        let outcome = unparked(result, self.channel.as_ref(), self.deltas.as_ref())?;
        serialized(py, serde_json::to_value(outcome))
    }

    fn control(&self) -> PyRunControl {
        PyRunControl {
            inner: self.inner.control(),
        }
    }

    fn checkpoint(&self) -> PyResult<()> {
        self.inner.checkpoint().raise()
    }

    /// Go on with a run that stopped short: one that was cancelled, that failed,
    /// or that ran out of budget. A run that is still going is left alone.
    fn reopen(&mut self) -> PyResult<()> {
        self.inner.reopen().raise()
    }

    /// Say something more: to a complete run, which goes round again, or to
    /// whoever is in the middle of a turn.
    fn follow_up(&mut self, text: &str) -> PyResult<()> {
        self.inner.follow_up(text).raise()
    }

    /// Give the run other limits. They count from its beginning.
    fn set_budget(&mut self, budget: &Bound<'_, PyAny>) -> PyResult<()> {
        let budget = serde_json::from_value(value_from_py(budget)?)
            .map_err(|error| PyValueError::new_err(error.to_string()))?;
        self.inner.set_budget(budget).raise()
    }

    /// Who is in the run, with every default filled in.
    #[getter]
    fn agents(&self) -> Vec<PyAgent> {
        let agents = self.inner.agents().iter();
        agents
            .map(|agent| PyAgent {
                inner: agent.clone(),
                provider: None,
            })
            .collect()
    }

    fn drain_events<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        serialized(py, serde_json::to_value(self.inner.drain_events()))
    }

    fn outcome<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        serialized(py, serde_json::to_value(self.inner.outcome()))
    }

    /// Why the run failed, as the exception that `Session.run` would have
    /// raised. `None` for one that did not fail, or is not over.
    #[getter]
    fn error(&self, py: Python<'_>) -> Option<Py<PyAny>> {
        let error = self.inner.outcome()?.error.clone()?;
        Some(to_py(error).into_value(py).into_any())
    }

    fn usage<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        serialized(py, serde_json::to_value(self.inner.usage()))
    }
}
