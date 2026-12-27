//! The session, and what a completed run reports.
//!
//! One difference from the Rust API is visible here: `Session::new` takes a
//! [`SessionConfig`] struct, while Python callers pass keyword
//! arguments. The struct is assembled in [`PySession::new`] and nowhere else,
//! so a Rust caller keeps the builder and a Python caller keeps the keywords.
//!
//! The `add_*` methods return the session itself, so that registration chains.
//! In Rust that is `&mut Self`; here it is the same Python object handed back,
//! so `Session(...).add_agent(...)` builds one session rather than
//! dropping it.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use kerness::context::ContextSource;
use kerness::exec::DEFAULT_TIMEOUT;
use kerness::memory::MemoryFilter;
use kerness::provider::ReasoningEffort;
use kerness::pyfmt::repr_str;
use kerness::role::Position;
use kerness::session::{
    ContextToolSpec, RunOptions, Session, SessionConfig, SessionResult, DEFAULT_MAX_CONTEXT_TOKENS,
};
use kerness::tooling::{Arguments, ToolHandler};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::access::policy_from_py;
use crate::channel::{bind_channel, PyChannel};
use crate::convert::{map_from_py, map_to_py, tool_text, value_from_py};
use crate::errors::Raise;
use crate::interrupt::{through, Noticed};
use crate::mcp::PyMcpServer;
use crate::memory::{bind_memory_store, PySessionMemory};
use crate::provider::bind_provider;
use crate::run::{
    require_callable, unparked, PyContextHandler, PyDeltaSink, PyEventSink, PySessionRun,
};
use crate::types::{PyAgent, PyMessage, PyToolSpec};

/// What a completed run reports.
#[pyclass(name = "SessionResult", module = "kerness._core", frozen)]
pub struct PySessionResult {
    inner: SessionResult,
}

#[pymethods]
impl PySessionResult {
    #[new]
    #[pyo3(signature = (
        topic=String::new(),
        turns_completed=0,
        consensus_reached=false,
        history=Vec::new(),
        final_summary=String::new(),
        fields=None,
        rounds_run=0,
        phase_reached=String::new(),
        end_reason=String::new(),
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        topic: String,
        turns_completed: i64,
        consensus_reached: bool,
        history: Vec<PyMessage>,
        final_summary: String,
        fields: Option<&Bound<'_, PyDict>>,
        rounds_run: i64,
        phase_reached: String,
        end_reason: String,
    ) -> PyResult<Self> {
        Ok(PySessionResult {
            inner: SessionResult {
                topic,
                turns_completed,
                consensus_reached,
                history: history.into_iter().map(|message| message.inner).collect(),
                final_summary,
                fields: match fields {
                    Some(dict) => map_from_py(dict)?,
                    None => Default::default(),
                },
                rounds_run,
                phase_reached,
                end_reason,
            },
        })
    }

    #[getter]
    fn topic(&self) -> &str {
        &self.inner.topic
    }

    #[getter]
    fn turns_completed(&self) -> i64 {
        self.inner.turns_completed
    }

    #[getter]
    fn consensus_reached(&self) -> bool {
        self.inner.consensus_reached
    }

    #[getter]
    fn history(&self) -> Vec<PyMessage> {
        self.inner
            .history
            .iter()
            .map(|message| PyMessage {
                inner: message.clone(),
            })
            .collect()
    }

    #[getter]
    fn final_summary(&self) -> &str {
        &self.inner.final_summary
    }

    /// The gameplan's declared `result:` fields, read out of the closing turn.
    #[getter]
    fn fields<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        map_to_py(py, &self.inner.fields)
    }

    #[getter]
    fn rounds_run(&self) -> i64 {
        self.inner.rounds_run
    }

    #[getter]
    fn phase_reached(&self) -> &str {
        &self.inner.phase_reached
    }

    #[getter]
    fn end_reason(&self) -> &str {
        &self.inner.end_reason
    }

    /// The final summary, under its shorter name.
    #[getter]
    fn summary(&self) -> &str {
        self.inner.summary()
    }

    fn __repr__(&self) -> String {
        format!(
            "SessionResult(topic={}, turns_completed={}, end_reason={})",
            repr_str(&self.inner.topic),
            self.inner.turns_completed,
            repr_str(&self.inner.end_reason),
        )
    }
}

/// A Python callable registered as a tool handler.
struct PyHandler {
    callable: Py<PyAny>,
}

impl ToolHandler for PyHandler {
    fn call(&self, arguments: &Arguments, _actor: &str) -> kerness::Result<String> {
        use crate::errors::Catch;
        Python::with_gil(|py| {
            let arguments = map_to_py(py, arguments)?;
            tool_text(&self.callable.bind(py).call1((arguments,))?)
        })
        .catch()
    }
}

/// A Python callable behind the `MemoryFilter` trait.
///
/// Called with the note and the agent that wrote it, and expected to return the
/// text to store or `None` to drop the note.
struct PyFilter {
    callable: Py<PyAny>,
}

impl MemoryFilter for PyFilter {
    /// A filter that raises drops the note and says so.
    ///
    /// The trait has no error path, and it is a gate: the safe reading of a
    /// filter that could not decide is that the note does not go in the file.
    /// Silence would make that indistinguishable from a filter that returned
    /// `None` on purpose, so the failure is logged.
    fn filter(&self, note: &str, actor: &str) -> Option<String> {
        Python::with_gil(
            |py| match self.callable.bind(py).call1((note, actor)).noticed() {
                Ok(value) if value.is_none() => None,
                Ok(value) => Some(value.str().ok()?.to_string_lossy().into_owned()),
                Err(error) => {
                    kerness::logging::warning(&format!(
                        "memory_filter raised on a note from {actor}; the note was \
                     dropped: {error}"
                    ));
                    None
                }
            },
        )
    }
}

/// Wrap a caller's filter, treating `None` as "store notes as written".
///
/// A filter that is not callable is refused here rather than at the first note
/// an agent writes, mid-run and with the session's work already spent.
fn bind_memory_filter(filter: Option<Py<PyAny>>) -> PyResult<Option<Arc<dyn MemoryFilter>>> {
    let Some(callable) = filter else {
        return Ok(None);
    };
    let verdict = Python::with_gil(|py| -> PyResult<bool> {
        let bound = callable.bind(py);
        if bound.is_none() {
            return Ok(false);
        }
        if bound.is_callable() {
            return Ok(true);
        }
        Err(PyTypeError::new_err(format!(
            "memory_filter must be callable as filter(note, actor) and return \
             the text to store or None; got {}.",
            bound.get_type().name()?
        )))
    })?;
    Ok(verdict.then(|| Arc::new(PyFilter { callable }) as Arc<dyn MemoryFilter>))
}

/// A Python callable behind the `ContextSource` trait.
///
/// Called with the agent's name and expected to return text, so a caller writes
/// `lambda agent: ...` where the trait asks for an implementation — the same
/// bargain `add_tool` makes with a handler.
struct PySource {
    callable: Py<PyAny>,
}

impl ContextSource for PySource {
    fn render(&self, agent: &str) -> kerness::Result<String> {
        use crate::errors::Catch;
        Python::with_gil(|py| {
            let value = self.callable.bind(py).call1((agent,))?;
            Ok(value.str()?.to_string_lossy().into_owned())
        })
        .catch()
    }
}

/// A harness, and what a run of it needs: a task, models, tools and limits.
///
/// *gameplan* is the name of a built-in harness, the path of a file, or the
/// text itself. What it leaves open is filled in by the other arguments, and
/// what is said is printed as it comes unless *channel* takes it elsewhere.
#[pyclass(name = "Session", module = "kerness._core")]
pub struct PySession {
    inner: Option<Session>,
    /// The channel the run writes to, when the caller wrote it in Python, kept
    /// so that an exception it raised can be re-raised from [`PySession::run`]
    /// rather than reported as the framework error it had to be reduced to on
    /// the way through. `None` for a bundled channel, which is Rust and reports
    /// through `Result` like the rest of the crate.
    channel: Option<Arc<PyChannel>>,
}

impl PySession {
    fn prepared(&self) -> PyResult<&Session> {
        self.inner
            .as_ref()
            .ok_or_else(|| {
                kerness::Error::session("Session already started; use its SessionRun handle.")
            })
            .raise()
    }

    fn prepared_mut(&mut self) -> PyResult<&mut Session> {
        self.inner
            .as_mut()
            .ok_or_else(|| {
                kerness::Error::session("Session already started; use its SessionRun handle.")
            })
            .raise()
    }

    /// Build an agent from `add_agent`'s arguments: a name or an `Agent`, and
    /// the keywords, each of which replaces what the `Agent` had.
    #[allow(clippy::too_many_arguments)]
    fn agent(
        base: &Bound<'_, PyAny>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        persona: Option<String>,
        role: Option<String>,
        language: Option<String>,
        system_prompt: Option<String>,
        provider: Option<Bound<'_, PyAny>>,
        skills: Option<Vec<String>>,
        tools: Option<Vec<String>>,
        memory: Option<String>,
        workspace: Option<String>,
    ) -> PyResult<kerness::Agent> {
        let base = match base.downcast::<PyAgent>() {
            Ok(agent) => agent.borrow().snapshot(),
            Err(_) => kerness::Agent::new(base.extract::<String>()?),
        };
        let effort = reasoning_effort
            .map(|level| ReasoningEffort::parse(&level))
            .transpose()
            .raise()?;
        let provider = match provider.filter(|object| !object.is_none()) {
            Some(object) => bind_provider(&object)?,
            None => None,
        };
        Ok(kerness::Agent {
            name: base.name,
            model: model.or(base.model),
            reasoning_effort: effort.or(base.reasoning_effort),
            persona: persona.or(base.persona),
            role: role.or(base.role),
            position: Position::Participant,
            language: language.or(base.language),
            system_prompt: system_prompt.or(base.system_prompt),
            provider: provider.or(base.provider),
            skills: skills.or(base.skills),
            tools: tools.or(base.tools),
            memory: memory.or(base.memory),
            workspace: workspace.or(base.workspace),
        })
    }
}

#[pymethods]
impl PySession {
    #[new]
    #[pyo3(signature = (
        gameplan="debate".to_string(),
        topic=String::new(),
        provider=None,
        model=None,
        reasoning_effort=None,
        persona=None,
        language=None,
        channel=None,
        memory=Some("memory.md".to_string()),
        memory_write=false,
        memory_store=None,
        session_file=None,
        max_context_tokens=DEFAULT_MAX_CONTEXT_TOKENS,
        access_policy=None,
        max_rounds=None,
        max_turns=None,
        max_tool_iterations=None,
        turn_delay_sec=0.0,
        show_reasoning=None,
        system_prompt=None,
        orchestrator_retries=None,
        tool_results_in_history=false,
        memory_filter=None,
        trust_harness=false,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        gameplan: String,
        topic: String,
        provider: Option<Bound<'_, PyAny>>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        persona: Option<String>,
        language: Option<String>,
        channel: Option<Bound<'_, PyAny>>,
        memory: Option<String>,
        memory_write: bool,
        memory_store: Option<Bound<'_, PyAny>>,
        session_file: Option<String>,
        max_context_tokens: usize,
        access_policy: Option<Bound<'_, PyAny>>,
        max_rounds: Option<i64>,
        max_turns: Option<i64>,
        max_tool_iterations: Option<u32>,
        turn_delay_sec: f64,
        show_reasoning: Option<bool>,
        system_prompt: Option<String>,
        orchestrator_retries: Option<i64>,
        tool_results_in_history: bool,
        memory_filter: Option<Py<PyAny>>,
        trust_harness: bool,
    ) -> PyResult<Self> {
        let bound_channel = match channel {
            Some(object) => bind_channel(&object)?,
            None => None,
        };
        let config = SessionConfig {
            gameplan,
            topic,
            provider: match provider.filter(|object| !object.is_none()) {
                Some(object) => bind_provider(&object)?,
                None => None,
            },
            model,
            reasoning_effort: reasoning_effort
                .map(|level| ReasoningEffort::parse(&level))
                .transpose()
                .raise()?,
            persona,
            language,
            channel: bound_channel.as_ref().map(|bound| bound.channel.clone()),
            memory: memory.unwrap_or_default(),
            memory_store: match memory_store {
                Some(object) => bind_memory_store(&object)?,
                None => None,
            },
            memory_write,
            session_file,
            max_context_tokens,
            access_policy: match access_policy.filter(|object| !object.is_none()) {
                Some(object) => Some(policy_from_py(&object)?),
                None => None,
            },
            trust_harness,
            max_rounds,
            max_turns,
            max_tool_iterations,
            turn_delay: Duration::from_secs_f64(turn_delay_sec.max(0.0)),
            show_reasoning,
            system_prompt,
            orchestrator_retries,
            tool_results_in_history,
            memory_filter: bind_memory_filter(memory_filter)?,
        };
        Ok(PySession {
            inner: Some(Session::new(config).raise()?),
            channel: bound_channel.and_then(|bound| bound.python),
        })
    }

    /// The agents registered so far.
    #[getter]
    fn _agents(&self) -> PyResult<Vec<PyAgent>> {
        Ok(self
            .prepared()?
            .agents()
            .iter()
            .map(|agent| PyAgent {
                inner: agent.clone(),
                provider: None,
            })
            .collect())
    }

    /// The agents the harness file declares, under `team:`.
    ///
    /// They are seated at `run()` when nobody has been added. To change one of
    /// them, add them yourself: `session.add_agent(agent, model=...)`. Adding
    /// anyone leaves the rest of the cast to you.
    #[getter]
    fn team(&self) -> PyResult<Vec<PyAgent>> {
        Ok(self
            .prepared()?
            .team()
            .into_iter()
            .map(|inner| PyAgent {
                inner,
                provider: None,
            })
            .collect())
    }

    /// The session-level memory, live: reading it after `run()` reads what
    /// the run wrote.
    #[getter]
    fn memory(&self) -> PyResult<PySessionMemory> {
        Ok(PySessionMemory::of_session(self.prepared()?.memories()))
    }

    /// The rounds limit in force, after the gameplan's default is applied.
    #[getter]
    fn _max_rounds(&self) -> PyResult<i64> {
        Ok(self.prepared()?.max_rounds())
    }

    /// The allowed command regex patterns.
    #[getter]
    fn exec(&self) -> PyResult<Vec<String>> {
        Ok(self.prepared()?.exec())
    }

    #[setter]
    fn set_exec(&mut self, patterns: Vec<String>) -> PyResult<()> {
        self.prepared_mut()?.set_exec(patterns);
        Ok(())
    }

    /// Add an agent to the session: by name, or as an `Agent` such as those in
    /// `team`. A keyword replaces what the `Agent` had.
    ///
    /// Every keyword defaults to `None`, meaning *unset*: the session's value
    /// fills it at `run()`. An empty string is a value, not an absence.
    ///
    /// `role` is the exception — it has no session-level default, because a
    /// session-wide role would make every agent the orchestrator at once.
    /// Unset seats a participant. A built-in name or a path to a `.md` role
    /// file is read here and now, so a typo raises at this call; anything else
    /// is that agent's job written out as prose, and prose always seats a
    /// participant.
    #[pyo3(signature = (
        name,
        model=None,
        reasoning_effort=None,
        persona=None,
        role=None,
        language=None,
        system_prompt=None,
        provider=None,
        skills=None,
        tools=None,
        memory=None,
        workspace=None,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn add_agent<'py>(
        mut slf: PyRefMut<'py, Self>,
        name: &Bound<'_, PyAny>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        persona: Option<String>,
        role: Option<String>,
        language: Option<String>,
        system_prompt: Option<String>,
        provider: Option<Bound<'_, PyAny>>,
        skills: Option<Vec<String>>,
        tools: Option<Vec<String>>,
        memory: Option<String>,
        workspace: Option<String>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let agent = PySession::agent(
            name,
            model,
            reasoning_effort,
            persona,
            role,
            language,
            system_prompt,
            provider,
            skills,
            tools,
            memory,
            workspace,
        )?;
        slf.prepared_mut()?.add_agent(agent).raise()?;
        Ok(slf)
    }

    /// Attach a skill to the session.
    fn add_skill<'py>(mut slf: PyRefMut<'py, Self>, name: &str) -> PyResult<PyRefMut<'py, Self>> {
        slf.prepared_mut()?.add_skill(name).raise()?;
        Ok(slf)
    }

    /// Make a function a tool, as a decorator or called with one.
    ///
    ///     @session.tool
    ///     def ticket(number: int) -> str:
    ///         """Read one ticket of the tracker."""
    ///
    /// Its name, its docstring and its type hints tell a model all it needs; an
    /// `Args:` section, or `Annotated[int, "..."]`, says what a parameter is
    /// for. It is called with values of the types it names. A parameter of the
    /// type `ToolContext` is given that instead of being shown to a model. The
    /// function itself is returned as it was.
    #[pyo3(signature = (function=None, *, name=None, description=None, preflight=None))]
    fn tool<'py>(
        slf: Bound<'py, Self>,
        function: Option<Bound<'py, PyAny>>,
        name: Option<String>,
        description: Option<String>,
        preflight: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let py = slf.py();
        let options = PyDict::new(py);
        options.set_item("name", name)?;
        options.set_item("description", description)?;
        options.set_item("preflight", preflight)?;
        let functions = py.import("kerness._functions")?;
        functions.call_method("register", (slf, function), Some(&options))
    }

    /// Register a callable tool for agents to invoke.
    fn add_tool<'py>(
        mut slf: PyRefMut<'py, Self>,
        name: &str,
        description: &str,
        parameters: &Bound<'_, PyAny>,
        handler: Py<PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let parameters = value_from_py(parameters)?;
        slf.prepared_mut()?
            .add_tool(
                name,
                description,
                parameters,
                Arc::new(PyHandler { callable: handler }),
            )
            .raise()?;
        Ok(slf)
    }

    /// Register a complete ToolSpec, preserving its actor-aware handler.
    fn add_tool_spec<'py>(
        mut slf: PyRefMut<'py, Self>,
        spec: &PyToolSpec,
    ) -> PyResult<PyRefMut<'py, Self>> {
        slf.prepared_mut()?
            .add_tool_spec(spec.inner.clone())
            .raise()?;
        Ok(slf)
    }

    /// Register handler(arguments, context) and optional preflight(arguments, identity).
    #[pyo3(signature = (name, description, parameters, handler, *, preflight=None))]
    fn add_contextual_tool<'py>(
        mut slf: PyRefMut<'py, Self>,
        name: String,
        description: String,
        parameters: &Bound<'_, PyAny>,
        handler: Py<PyAny>,
        preflight: Option<Py<PyAny>>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        require_callable(handler.bind(slf.py()), "handler")?;
        if let Some(callable) = &preflight {
            require_callable(callable.bind(slf.py()), "preflight")?;
        }
        let spec = ContextToolSpec {
            name,
            description,
            parameters: value_from_py(parameters)?,
            handler: Arc::new(PyContextHandler { handler, preflight }),
        };
        slf.prepared_mut()?.add_contextual_tool(spec).raise()?;
        Ok(slf)
    }

    /// Take the tools of a Model Context Protocol server when a run starts.
    ///
    /// *name* is what they are called after, and *address* the URL of a service
    /// or the command that starts a program. A complete McpServer goes in place
    /// of both.
    #[pyo3(signature = (name, address=None, *, env=None, headers=None, tools=None, timeout_sec=None))]
    fn add_mcp_server<'py>(
        mut slf: PyRefMut<'py, Self>,
        name: &Bound<'_, PyAny>,
        address: Option<&Bound<'_, PyAny>>,
        env: Option<&Bound<'_, PyDict>>,
        headers: Option<&Bound<'_, PyDict>>,
        tools: Option<Vec<String>>,
        timeout_sec: Option<u64>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        let server = match (name.extract::<PyMcpServer>(), address) {
            (Ok(server), None) => {
                if env.is_some() || headers.is_some() || tools.is_some() || timeout_sec.is_some() {
                    return Err(PyTypeError::new_err(
                        "An McpServer is complete. Give its options to McpServer(...).",
                    ));
                }
                server
            }
            (Err(_), Some(address)) => {
                PyMcpServer::new(name.extract()?, address, env, headers, tools, timeout_sec)?
            }
            _ => {
                return Err(PyTypeError::new_err(
                    "add_mcp_server takes a name and an address, or one McpServer.",
                ))
            }
        };
        slf.prepared_mut()?.add_mcp_server(server.inner).raise()?;
        Ok(slf)
    }

    /// Register standing background text for agents to read.
    ///
    /// *source* is called with one argument, the agent's name, once per agent
    /// at the top of :meth:`run`.
    fn add_context<'py>(
        mut slf: PyRefMut<'py, Self>,
        name: &str,
        source: Py<PyAny>,
    ) -> PyResult<PyRefMut<'py, Self>> {
        slf.prepared_mut()?
            .add_context(name, Arc::new(PySource { callable: source }))
            .raise()?;
        Ok(slf)
    }

    /// Run an external command with access control.
    #[pyo3(signature = (command, *, cwd=None, timeout_sec=DEFAULT_TIMEOUT.as_secs_f64(), actor=""))]
    fn run_command(
        &self,
        py: Python<'_>,
        command: &str,
        cwd: Option<PathBuf>,
        timeout_sec: Option<f64>,
        actor: &str,
    ) -> PyResult<String> {
        let session = self.prepared()?;
        let timeout = timeout_sec.map(|secs| Duration::from_secs_f64(secs.max(0.0)));
        through(py, || {
            session.run_command(command, cwd.as_deref(), timeout, actor)
        })?
        .raise()
    }

    /// Read a file with access control.
    #[pyo3(signature = (path, *, actor=""))]
    fn read_file(&self, path: &Bound<'_, PyAny>, actor: &str) -> PyResult<String> {
        let path = path.str()?.to_string_lossy().into_owned();
        self.prepared()?.read_file(&path, actor).raise()
    }

    /// List a directory with access control.
    #[pyo3(signature = (path, *, actor=""))]
    fn list_dir(&self, path: &Bound<'_, PyAny>, actor: &str) -> PyResult<Vec<String>> {
        let path = path.str()?.to_string_lossy().into_owned();
        self.prepared()?.list_dir(&path, actor).raise()
    }

    /// Transfer this configuration into an owned run controlled through step().
    /// This Session is consumed even when Rust preparation fails.
    ///
    /// A saved run goes on only under the setup it had. With *adapt* it goes on
    /// under this one, and turns that were open start over.
    #[pyo3(signature = (
        *, mode="automatic", approvals="external", budget=None, pricing=None,
        event_sink=None, delta_sink=None, result_validation="strict",
        binding_version=String::new(), adapt=false,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        py: Python<'_>,
        mode: &str,
        approvals: &str,
        budget: Option<&Bound<'_, PyAny>>,
        pricing: Option<&Bound<'_, PyAny>>,
        event_sink: Option<Py<PyAny>>,
        delta_sink: Option<Py<PyAny>>,
        result_validation: &str,
        binding_version: String,
        adapt: bool,
    ) -> PyResult<PySessionRun> {
        let mut options = RunOptions {
            mode: serde_json::from_value(mode.into())
                .map_err(|error| PyValueError::new_err(error.to_string()))?,
            approvals: serde_json::from_value(approvals.into())
                .map_err(|error| PyValueError::new_err(error.to_string()))?,
            result_validation: serde_json::from_value(result_validation.into())
                .map_err(|error| PyValueError::new_err(error.to_string()))?,
            binding_version,
            adapt,
            ..RunOptions::default()
        };
        if let Some(budget) = budget.filter(|object| !object.is_none()) {
            options.budget = serde_json::from_value(value_from_py(budget)?)
                .map_err(|error| PyValueError::new_err(error.to_string()))?;
        }
        if let Some(pricing) = pricing.filter(|object| !object.is_none()) {
            options.pricing = serde_json::from_value(value_from_py(pricing)?)
                .map_err(|error| PyValueError::new_err(error.to_string()))?;
        }
        if let Some(callable) = event_sink {
            require_callable(callable.bind(py), "event_sink")?;
            options.event_sink = Some(Arc::new(PyEventSink { callable }));
        }
        let mut deltas = None;
        if let Some(callable) = delta_sink {
            require_callable(callable.bind(py), "delta_sink")?;
            let listener = PyDeltaSink::new(callable);
            options.delta_sink = Some(listener.sink());
            deltas = Some(listener);
        }
        self.prepared()?;
        let session = self.inner.take().expect("prepared above");
        // Getting ready can take a while, where MCP servers have to be started.
        let started = through(py, || session.start(options));
        Ok(PySessionRun {
            inner: unparked(started, self.channel.as_ref(), None)?,
            channel: self.channel.clone(),
            deltas,
        })
    }

    /// Execute the session, blocking until the loop terminates.
    fn run(&mut self, py: Python<'_>) -> PyResult<PySessionResult> {
        let prepared = self.prepared_mut()?;
        let finished = through(py, || prepared.run());
        Ok(PySessionResult {
            inner: unparked(finished, self.channel.as_ref(), None)?,
        })
    }
}
