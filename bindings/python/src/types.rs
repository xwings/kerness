//! The value types every other module passes around.
//!
//! Each one wraps the framework struct it stands for and exposes the same
//! attribute names Python callers use. The dialect enum is the exception: it
//! is a `str`-backed `enum.Enum` written in Python, because callers compare it
//! with `is` and only a real enum member satisfies that.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use kerness::gameplan::GameplanConfig;
use kerness::harness::{
    AccessSpec, AgentsSpec, HarnessSpec, LoopSpec, MemberSpec, OrchestratorSpec, ParticipantSpec,
    Permitted, PhaseSpec, ResultField, ResultType, ALL_AT_ONCE,
};
use kerness::persona::PersonaConfig;
use kerness::provider::{ProviderResponse, ReasoningEffort};
use kerness::pyfmt::repr_str;
use kerness::role::{Position, RoleConfig};
use kerness::skill::loader::SkillConfig;
use kerness::tooling::{Arguments, ToolCall, ToolHandler, ToolSpec};
use kerness::toolkit::ToolResult;
use kerness::toolschema::ToolDialect;
use kerness::{Agent, Memory, Message, Turn};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PyTuple, PyType};
use serde_json::Value;

use crate::convert::{
    chat_message_to_py, map_from_py, map_to_py, optional_map, tool_text, value_from_py, value_to_py,
};
use crate::errors::{to_py, Catch, Raise};
use crate::mcp::{servers, PyMcpServer};
use crate::provider::bind_provider;

// ---------------------------------------------------------------- ToolDialect

static DIALECT: OnceLock<Py<PyAny>> = OnceLock::new();

/// Record the `ToolDialect` enum from an already-imported `kerness._enums`.
pub fn register_dialect(class: &Bound<'_, PyAny>) {
    let _ = DIALECT.set(class.clone().unbind());
}

/// The enum member standing for *dialect*.
pub fn dialect_to_py<'py>(py: Python<'py>, dialect: ToolDialect) -> PyResult<Bound<'py, PyAny>> {
    DIALECT
        .get()
        .expect("kerness._enums has not been registered with kerness._core")
        .bind(py)
        .call1((dialect.as_str(),))
}

/// The dialect an enum member — or its bare value — stands for.
pub fn dialect_from_py(object: &Bound<'_, PyAny>) -> PyResult<ToolDialect> {
    let text = match object.getattr("value") {
        Ok(value) => value.str()?.to_string_lossy().into_owned(),
        Err(_) => object.str()?.to_string_lossy().into_owned(),
    };
    ToolDialect::parse(&text).ok_or_else(|| {
        to_py(kerness::Error::Value(format!(
            "Unknown tool dialect {text}"
        )))
    })
}

// ------------------------------------------------------------------- ToolCall

/// A call the model asked for.
#[pyclass(name = "ToolCall", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyToolCall {
    pub inner: ToolCall,
}

#[pymethods]
impl PyToolCall {
    #[new]
    #[pyo3(signature = (name, arguments=None, id=String::new()))]
    fn new(name: String, arguments: Option<&Bound<'_, PyAny>>, id: String) -> PyResult<Self> {
        Ok(PyToolCall {
            inner: ToolCall {
                name,
                arguments: optional_map(arguments)?,
                id,
            },
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn arguments<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        map_to_py(py, &self.inner.arguments)
    }

    #[getter]
    fn id(&self) -> &str {
        &self.inner.id
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyToolCall>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "ToolCall(name={}, arguments={}, id={})",
            repr_str(&self.inner.name),
            kerness::pyfmt::repr(&Value::Object(self.inner.arguments.clone())),
            repr_str(&self.inner.id),
        )
    }
}

// ------------------------------------------------------------------- ToolSpec

/// A Python callable used as a tool handler.
struct PyHandler {
    callable: Py<PyAny>,
    takes_actor: bool,
}

impl ToolHandler for PyHandler {
    fn call(&self, arguments: &Arguments, actor: &str) -> kerness::Result<String> {
        Python::with_gil(|py| {
            let arguments = map_to_py(py, arguments)?;
            let callable = self.callable.bind(py);
            let value = if self.takes_actor {
                callable.call1((arguments, actor))?
            } else {
                callable.call1((arguments,))?
            };
            tool_text(&value)
        })
        .catch()
    }
}

/// A framework handler, seen from Python as an ordinary callable.
///
/// The built-in tools and the `Skill` tool are Rust closures, but `handler` is
/// a documented attribute of a `ToolSpec` and callers do reach for it. This is
/// what stands in for the function they would otherwise have found.
#[pyclass(name = "ToolHandler", module = "kerness._core", frozen)]
struct PyToolHandler {
    inner: Arc<dyn ToolHandler>,
}

#[pymethods]
impl PyToolHandler {
    #[pyo3(signature = (arguments, actor=""))]
    fn __call__(&self, arguments: &Bound<'_, PyDict>, actor: &str) -> PyResult<String> {
        self.inner.call(&map_from_py(arguments)?, actor).raise()
    }
}

/// A tool an agent may call.
#[pyclass(name = "ToolSpec", module = "kerness._core", frozen)]
pub struct PyToolSpec {
    pub inner: ToolSpec,
    /// Kept so `spec.handler` hands back the object the caller registered.
    handler: Py<PyAny>,
}

impl Clone for PyToolSpec {
    fn clone(&self) -> Self {
        Python::with_gil(|py| PyToolSpec {
            inner: self.inner.clone(),
            handler: self.handler.clone_ref(py),
        })
    }
}

impl PyToolSpec {
    /// Wrap a framework spec whose handler is not a Python object.
    pub fn adopt(py: Python<'_>, inner: ToolSpec) -> Self {
        let handler = Py::new(
            py,
            PyToolHandler {
                inner: Arc::clone(&inner.handler),
            },
        );
        PyToolSpec {
            handler: match handler {
                Ok(callable) => callable.into_any(),
                Err(_) => py.None(),
            },
            inner,
        }
    }
}

#[pymethods]
impl PyToolSpec {
    #[new]
    #[pyo3(signature = (name, description, parameters, handler, takes_actor=false))]
    fn new(
        name: String,
        description: String,
        parameters: &Bound<'_, PyAny>,
        handler: Py<PyAny>,
        takes_actor: bool,
    ) -> PyResult<Self> {
        let py = parameters.py();
        let mut inner = ToolSpec::new(
            name,
            description,
            value_from_py(parameters)?,
            Arc::new(PyHandler {
                callable: handler.clone_ref(py),
                takes_actor,
            }),
        );
        inner.takes_actor = takes_actor;
        Ok(PyToolSpec { inner, handler })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn description(&self) -> &str {
        &self.inner.description
    }

    #[getter]
    fn parameters<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        value_to_py(py, &self.inner.parameters)
    }

    #[getter]
    fn handler(&self, py: Python<'_>) -> Py<PyAny> {
        self.handler.clone_ref(py)
    }

    #[getter]
    fn takes_actor(&self) -> bool {
        self.inner.takes_actor
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyToolSpec>().is_ok_and(|other| {
            other.inner.name == self.inner.name
                && other.inner.description == self.inner.description
                && other.inner.parameters == self.inner.parameters
                && other.inner.takes_actor == self.inner.takes_actor
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ToolSpec(name={}, takes_actor={})",
            repr_str(&self.inner.name),
            pybool(self.inner.takes_actor),
        )
    }
}

/// How Python spells a boolean, for the `__repr__` implementations.
pub fn pybool(flag: bool) -> &'static str {
    if flag {
        "True"
    } else {
        "False"
    }
}

// ----------------------------------------------------------------- ToolResult

/// What a tool call produced.
#[pyclass(name = "ToolResult", module = "kerness._core", frozen, get_all)]
#[derive(Clone)]
pub struct PyToolResult {
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

impl PyToolResult {
    pub fn adopt(result: ToolResult) -> Self {
        PyToolResult {
            name: result.name,
            content: result.content,
            is_error: result.is_error,
        }
    }

    pub fn snapshot(&self) -> ToolResult {
        ToolResult {
            name: self.name.clone(),
            content: self.content.clone(),
            is_error: self.is_error,
        }
    }
}

#[pymethods]
impl PyToolResult {
    #[new]
    #[pyo3(signature = (name, content, is_error=false))]
    fn new(name: String, content: String, is_error: bool) -> Self {
        PyToolResult {
            name,
            content,
            is_error,
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyToolResult>().is_ok_and(|other| {
            other.name == self.name
                && other.content == self.content
                && other.is_error == self.is_error
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "ToolResult(name={}, content={}, is_error={})",
            repr_str(&self.name),
            repr_str(&self.content),
            pybool(self.is_error),
        )
    }
}

// ----------------------------------------------------------- ProviderResponse

/// One reply from a provider, normalized across backends.
#[pyclass(name = "ProviderResponse", module = "kerness._core")]
pub struct PyProviderResponse {
    pub inner: ProviderResponse,
    /// The decoded payload as the caller's own object, which for a pydantic
    /// model is the validated instance rather than a plain dict.
    pub structured: Option<Py<PyAny>>,
}

impl Clone for PyProviderResponse {
    fn clone(&self) -> Self {
        Python::with_gil(|py| PyProviderResponse {
            inner: self.inner.clone(),
            structured: self.structured.as_ref().map(|object| object.clone_ref(py)),
        })
    }
}

impl PyProviderResponse {
    pub fn adopt(inner: ProviderResponse) -> Self {
        PyProviderResponse {
            inner,
            structured: None,
        }
    }
}

#[pymethods]
impl PyProviderResponse {
    #[new]
    #[pyo3(signature = (
        content,
        model=String::new(),
        usage=None,
        raw=None,
        structured=None,
        tool_calls=None,
        stop_reason=String::new(),
    ))]
    fn new(
        content: String,
        model: String,
        usage: Option<&Bound<'_, PyAny>>,
        raw: Option<&Bound<'_, PyAny>>,
        structured: Option<Bound<'_, PyAny>>,
        tool_calls: Option<Vec<PyToolCall>>,
        stop_reason: String,
    ) -> PyResult<Self> {
        Ok(PyProviderResponse {
            inner: ProviderResponse {
                content,
                model,
                usage: optional_map(usage)?,
                raw: match raw {
                    Some(raw) if !raw.is_none() => value_from_py(raw)?,
                    _ => Value::Object(serde_json::Map::new()),
                },
                structured: None,
                tool_calls: tool_calls
                    .unwrap_or_default()
                    .into_iter()
                    .map(|call| call.inner)
                    .collect(),
                stop_reason,
            },
            structured: structured
                .filter(|object| !object.is_none())
                .map(Bound::unbind),
        })
    }

    #[getter]
    fn content(&self) -> &str {
        &self.inner.content
    }

    #[getter]
    fn model(&self) -> &str {
        &self.inner.model
    }

    #[getter]
    fn usage<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        map_to_py(py, &self.inner.usage)
    }

    #[getter]
    fn raw<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        value_to_py(py, &self.inner.raw)
    }

    #[getter]
    fn structured<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        match (&self.structured, &self.inner.structured) {
            (Some(object), _) => Ok(object.bind(py).clone()),
            (None, Some(value)) => value_to_py(py, value),
            (None, None) => Ok(py.None().into_bound(py)),
        }
    }

    #[setter]
    fn set_structured(&mut self, value: Option<Bound<'_, PyAny>>) {
        self.structured = value.filter(|object| !object.is_none()).map(Bound::unbind);
        self.inner.structured = None;
    }

    #[getter]
    fn tool_calls(&self) -> Vec<PyToolCall> {
        self.inner
            .tool_calls
            .iter()
            .map(|call| PyToolCall {
                inner: call.clone(),
            })
            .collect()
    }

    #[getter]
    fn stop_reason(&self) -> &str {
        &self.inner.stop_reason
    }

    fn __repr__(&self) -> String {
        format!(
            "ProviderResponse(content={}, model={})",
            repr_str(&self.inner.content),
            repr_str(&self.inner.model),
        )
    }
}

// -------------------------------------------------------------- Message, Turn

/// One entry in the public transcript.
#[pyclass(name = "Message", module = "kerness._core")]
#[derive(Clone)]
pub struct PyMessage {
    pub inner: Message,
}

#[pymethods]
impl PyMessage {
    #[new]
    #[pyo3(signature = (sender, content, round_idx=0, msg_type="turn".to_string()))]
    fn new(sender: String, content: String, round_idx: i64, msg_type: String) -> Self {
        PyMessage {
            inner: Message {
                sender,
                content,
                round_idx,
                msg_type,
            },
        }
    }

    #[getter]
    fn sender(&self) -> &str {
        &self.inner.sender
    }

    #[setter]
    fn set_sender(&mut self, value: String) {
        self.inner.sender = value;
    }

    #[getter]
    fn content(&self) -> &str {
        &self.inner.content
    }

    #[setter]
    fn set_content(&mut self, value: String) {
        self.inner.content = value;
    }

    #[getter]
    fn round_idx(&self) -> i64 {
        self.inner.round_idx
    }

    #[setter]
    fn set_round_idx(&mut self, value: i64) {
        self.inner.round_idx = value;
    }

    #[getter]
    fn msg_type(&self) -> &str {
        &self.inner.msg_type
    }

    #[setter]
    fn set_msg_type(&mut self, value: String) {
        self.inner.msg_type = value;
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyMessage>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "Message(sender={}, content={}, round_idx={}, msg_type={})",
            repr_str(&self.inner.sender),
            repr_str(&self.inner.content),
            self.inner.round_idx,
            repr_str(&self.inner.msg_type),
        )
    }
}

/// One entry in what the model is shown.
#[pyclass(name = "Turn", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyTurn {
    pub inner: Turn,
}

#[pymethods]
impl PyTurn {
    #[new]
    #[pyo3(signature = (role, speaker, content, round_idx=0, msg_type="turn".to_string()))]
    fn new(
        role: String,
        speaker: String,
        content: String,
        round_idx: i64,
        msg_type: String,
    ) -> Self {
        PyTurn {
            inner: Turn {
                role,
                speaker,
                content,
                round_idx,
                msg_type,
            },
        }
    }

    #[getter]
    fn role(&self) -> &str {
        &self.inner.role
    }

    #[getter]
    fn speaker(&self) -> &str {
        &self.inner.speaker
    }

    #[getter]
    fn content(&self) -> &str {
        &self.inner.content
    }

    #[getter]
    fn round_idx(&self) -> i64 {
        self.inner.round_idx
    }

    #[getter]
    fn msg_type(&self) -> &str {
        &self.inner.msg_type
    }

    /// The chat message *viewer* is shown for this turn.
    #[pyo3(signature = (viewer=""))]
    fn render<'py>(&self, py: Python<'py>, viewer: &str) -> PyResult<Bound<'py, PyDict>> {
        chat_message_to_py(py, &self.inner.render(viewer))
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyTurn>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "Turn(role={}, speaker={}, content={}, round_idx={}, msg_type={})",
            repr_str(&self.inner.role),
            repr_str(&self.inner.speaker),
            repr_str(&self.inner.content),
            self.inner.round_idx,
            repr_str(&self.inner.msg_type),
        )
    }
}

// ---------------------------------------------------------------------- Agent

/// An LLM-backed participant in a session.
#[pyclass(name = "Agent", module = "kerness._core")]
pub struct PyAgent {
    pub inner: Agent,
    /// The provider object the caller supplied, kept so the attribute reads
    /// back as what was set rather than as an opaque wrapper.
    pub provider: Option<Py<PyAny>>,
}

impl PyAgent {
    /// A clone of the framework agent, which is what a session stores.
    pub fn snapshot(&self) -> Agent {
        self.inner.clone()
    }

    /// One of the agents a harness file declares, which bring no provider.
    pub fn declared(member: &MemberSpec) -> Self {
        PyAgent {
            inner: Agent::from(member),
            provider: None,
        }
    }

    /// The same agent as a file would declare it.
    fn member(&self) -> MemberSpec {
        let agent = self.snapshot();
        MemberSpec {
            name: agent.name,
            role: agent.role,
            persona: agent.persona,
            model: agent.model,
            reasoning_effort: agent.reasoning_effort,
            language: agent.language,
            system_prompt: agent.system_prompt,
            skills: agent.skills,
            tools: agent.tools,
            memory: agent.memory,
            workspace: agent.workspace,
        }
    }
}

/// An optional field as Python would write it: the quoted string, or `None`.
fn repr_opt(value: Option<&str>) -> String {
    match value {
        Some(value) => repr_str(value),
        None => "None".to_string(),
    }
}

#[pymethods]
impl PyAgent {
    #[new]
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
    fn new(
        name: String,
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
    ) -> PyResult<Self> {
        let provider = provider.filter(|object| !object.is_none());
        Ok(PyAgent {
            inner: Agent {
                name,
                model,
                reasoning_effort: match reasoning_effort {
                    Some(level) => Some(ReasoningEffort::parse(&level).raise()?),
                    None => None,
                },
                persona,
                role,
                position: Position::Participant,
                language,
                system_prompt,
                provider: match &provider {
                    Some(object) => bind_provider(object)?,
                    None => None,
                },
                skills,
                tools,
                memory,
                workspace,
            },
            provider: provider.map(Bound::unbind),
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[setter]
    fn set_name(&mut self, value: String) {
        self.inner.name = value;
    }

    /// The model to call, or `None` to take the session's.
    #[getter]
    fn model(&self) -> Option<&str> {
        self.inner.model.as_deref()
    }

    #[setter]
    fn set_model(&mut self, value: Option<String>) {
        self.inner.model = value;
    }

    /// How hard this agent's model should think, as the word it was set with,
    /// or `None` to take the session's.
    #[getter]
    fn reasoning_effort(&self) -> Option<&str> {
        self.inner.reasoning_effort.map(|level| level.as_str())
    }

    #[setter]
    fn set_reasoning_effort(&mut self, value: Option<String>) -> PyResult<()> {
        self.inner.reasoning_effort = match value {
            Some(level) => Some(ReasoningEffort::parse(&level).raise()?),
            None => None,
        };
        Ok(())
    }

    #[getter]
    fn persona(&self) -> Option<&str> {
        self.inner.persona.as_deref()
    }

    #[setter]
    fn set_persona(&mut self, value: Option<String>) {
        self.inner.persona = value;
    }

    /// The role as it was written: a built-in name, a `.md` path, or prose.
    /// `None` is a plain participant.
    #[getter]
    fn role(&self) -> Option<&str> {
        self.inner.role.as_deref()
    }

    #[setter]
    fn set_role(&mut self, value: Option<String>) {
        self.inner.role = value;
    }

    /// Where this agent sits in the loop: `"participant"` or
    /// `"orchestrator"`. Read-only, because it is `Session.add_agent` that
    /// reads `role` and decides — an agent that has not been added anywhere is
    /// always a participant.
    #[getter]
    fn position(&self) -> &str {
        self.inner.position.as_str()
    }

    #[getter]
    fn language(&self) -> Option<&str> {
        self.inner.language.as_deref()
    }

    #[setter]
    fn set_language(&mut self, value: Option<String>) {
        self.inner.language = value;
    }

    #[getter]
    fn system_prompt(&self) -> Option<&str> {
        self.inner.system_prompt.as_deref()
    }

    #[setter]
    fn set_system_prompt(&mut self, value: Option<String>) {
        self.inner.system_prompt = value;
    }

    #[getter]
    fn provider(&self, py: Python<'_>) -> Py<PyAny> {
        match &self.provider {
            Some(object) => object.clone_ref(py),
            None => py.None(),
        }
    }

    #[setter]
    fn set_provider(&mut self, value: Option<Bound<'_, PyAny>>) -> PyResult<()> {
        let value = value.filter(|object| !object.is_none());
        self.inner.provider = match &value {
            Some(object) => bind_provider(object)?,
            None => None,
        };
        self.provider = value.map(Bound::unbind);
        Ok(())
    }

    #[getter]
    fn skills(&self) -> Option<Vec<String>> {
        self.inner.skills.clone()
    }

    #[setter]
    fn set_skills(&mut self, value: Option<Vec<String>>) {
        self.inner.skills = value;
    }

    /// Tools this agent may call. `None` takes every tool the session permits;
    /// an empty list takes none. It narrows and never widens — a name the
    /// gameplan withheld is refused by `run()`.
    #[getter]
    fn tools(&self) -> Option<Vec<String>> {
        self.inner.tools.clone()
    }

    #[setter]
    fn set_tools(&mut self, value: Option<Vec<String>>) {
        self.inner.tools = value;
    }

    #[getter]
    fn memory(&self) -> Option<String> {
        self.inner.memory.clone()
    }

    #[setter]
    fn set_memory(&mut self, value: Option<String>) {
        self.inner.memory = value;
    }

    /// A directory this agent alone is confined to, which must sit inside the
    /// session's workspace and narrows rather than replaces it. `None` leaves
    /// the agent held to the session's.
    #[getter]
    fn workspace(&self) -> Option<&str> {
        self.inner.workspace.as_deref()
    }

    #[setter]
    fn set_workspace(&mut self, value: Option<String>) {
        self.inner.workspace = value;
    }

    /// Whether this agent conducts the session.
    #[getter]
    fn is_orchestrator(&self) -> bool {
        self.inner.is_orchestrator()
    }

    /// Whether this agent speaks in the rounds.
    #[getter]
    fn is_participant(&self) -> bool {
        self.inner.is_participant()
    }

    /// Build the full system prompt, falling back to *default_prompt*.
    #[pyo3(signature = (default_prompt="", show_reasoning=None, skills_prompt=""))]
    fn build_system_prompt(
        &self,
        default_prompt: &str,
        show_reasoning: Option<bool>,
        skills_prompt: &str,
    ) -> PyResult<String> {
        self.inner
            .build_system_prompt(default_prompt, show_reasoning, skills_prompt)
            .raise()
    }

    /// One provider call's messages: the system prompt, then *history*.
    #[pyo3(signature = (history, default_prompt="", show_reasoning=None, skills_prompt=""))]
    fn build_messages<'py>(
        &self,
        py: Python<'py>,
        history: &Bound<'py, PyAny>,
        default_prompt: &str,
        show_reasoning: Option<bool>,
        skills_prompt: &str,
    ) -> PyResult<Bound<'py, PyList>> {
        let messages = self
            .inner
            .build_messages(
                &messages_from_py(history)?,
                default_prompt,
                show_reasoning,
                skills_prompt,
            )
            .raise()?;
        messages_to_py(py, &messages)
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        let Ok(other) = other.downcast::<PyAgent>() else {
            return false;
        };
        let other = other.borrow();
        let (left, right) = (&self.inner, &other.inner);
        left.name == right.name
            && left.model == right.model
            && left.reasoning_effort == right.reasoning_effort
            && left.persona == right.persona
            && left.role == right.role
            && left.position == right.position
            && left.language == right.language
            && left.system_prompt == right.system_prompt
            && left.skills == right.skills
            && left.tools == right.tools
            && left.memory == right.memory
            && left.workspace == right.workspace
    }

    fn __repr__(&self) -> String {
        format!(
            "Agent(name={}, model={}, reasoning_effort={}, persona={}, role={}, \
             position={}, language={}, system_prompt={})",
            repr_str(&self.inner.name),
            repr_opt(self.inner.model.as_deref()),
            repr_opt(self.inner.reasoning_effort.map(|level| level.as_str())),
            repr_opt(self.inner.persona.as_deref()),
            repr_opt(self.inner.role.as_deref()),
            repr_str(self.inner.position.as_str()),
            repr_opt(self.inner.language.as_deref()),
            repr_opt(self.inner.system_prompt.as_deref()),
        )
    }
}

// --------------------------------------------------------------------- Memory

/// One Markdown file, read and appended to.
///
/// The file primitive [`FileMemory`](kerness::memory::FileMemory) is built out
/// of, for a caller who wants the file and not the store around it.
#[pyclass(name = "Memory", module = "kerness._core")]
pub struct PyMemory {
    inner: Memory,
}

#[pymethods]
impl PyMemory {
    #[new]
    #[pyo3(signature = (path=PathBuf::from("memory.md")))]
    fn new(path: PathBuf) -> Self {
        PyMemory {
            inner: Memory::new(path),
        }
    }

    #[getter]
    fn path(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        path_to_py(py, self.inner.path().to_string_lossy().as_ref())
    }

    /// Whole days since the file was last written, or ``None`` when there is
    /// no file to date.
    #[getter]
    fn age(&self) -> Option<u64> {
        self.inner.age()
    }

    /// Read the file into memory, treating an absent file as empty.
    fn load(&mut self) -> PyResult<()> {
        self.inner.load().raise()
    }

    /// The loaded text.
    fn read(&self) -> String {
        self.inner.read().to_string()
    }

    /// Append *text* verbatim.
    fn append(&mut self, text: &str) -> PyResult<()> {
        self.inner.append(text).raise()
    }

    /// Append *text* as its own block.
    fn append_entry(&mut self, text: &str) -> PyResult<()> {
        self.inner.append_entry(text).raise()
    }

    /// Replace the file's contents.
    fn write(&mut self, content: &str) -> PyResult<()> {
        self.inner.write(content).raise()
    }
}

// -------------------------------------------------------------- PersonaConfig

/// A persona file's four sections.
#[pyclass(name = "PersonaConfig", module = "kerness._core", get_all, set_all)]
#[derive(Clone)]
pub struct PyPersonaConfig {
    pub name: String,
    pub persona: String,
    pub background: String,
    pub communication_style: String,
}

impl PyPersonaConfig {
    pub fn adopt(config: PersonaConfig) -> Self {
        PyPersonaConfig {
            name: config.name,
            persona: config.persona,
            background: config.background,
            communication_style: config.communication_style,
        }
    }

    pub fn snapshot(&self) -> PersonaConfig {
        PersonaConfig {
            name: self.name.clone(),
            persona: self.persona.clone(),
            background: self.background.clone(),
            communication_style: self.communication_style.clone(),
        }
    }
}

#[pymethods]
impl PyPersonaConfig {
    #[new]
    #[pyo3(signature = (
        name=String::new(),
        persona=String::new(),
        background=String::new(),
        communication_style=String::new(),
    ))]
    fn new(name: String, persona: String, background: String, communication_style: String) -> Self {
        PyPersonaConfig {
            name,
            persona,
            background,
            communication_style,
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyPersonaConfig>().is_ok_and(|other| {
            other.name == self.name
                && other.persona == self.persona
                && other.background == self.background
                && other.communication_style == self.communication_style
        })
    }

    fn __repr__(&self) -> String {
        format!("PersonaConfig(name={})", repr_str(&self.name))
    }
}

// ----------------------------------------------------------------- RoleConfig

/// A role file: its frontmatter, and the prompt its body is.
#[pyclass(name = "RoleConfig", module = "kerness._core", get_all, set_all)]
#[derive(Clone)]
pub struct PyRoleConfig {
    pub name: String,
    /// `"participant"` or `"orchestrator"`, as written in the frontmatter.
    pub position: String,
    pub description: String,
    pub content: String,
}

impl PyRoleConfig {
    pub fn adopt(config: RoleConfig) -> Self {
        PyRoleConfig {
            name: config.name,
            position: config.position.as_str().to_string(),
            description: config.description,
            content: config.content,
        }
    }
}

#[pymethods]
impl PyRoleConfig {
    #[new]
    #[pyo3(signature = (
        name=String::new(),
        position="participant".to_string(),
        description=String::new(),
        content=String::new(),
    ))]
    fn new(name: String, position: String, description: String, content: String) -> PyResult<Self> {
        // Parsed and discarded: constructing a `RoleConfig` with a position no
        // session could seat would be a value that fails only much later.
        Position::parse(&position).raise()?;
        Ok(PyRoleConfig {
            name,
            position,
            description,
            content,
        })
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyRoleConfig>().is_ok_and(|other| {
            other.name == self.name
                && other.position == self.position
                && other.description == self.description
                && other.content == self.content
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "RoleConfig(name={}, position={})",
            repr_str(&self.name),
            repr_str(&self.position)
        )
    }
}

// ---------------------------------------------------------------- SkillConfig

/// One `SKILL.md` file.
#[pyclass(name = "SkillConfig", module = "kerness._core")]
#[derive(Clone)]
pub struct PySkillConfig {
    pub inner: SkillConfig,
}

#[pymethods]
impl PySkillConfig {
    #[new]
    #[pyo3(signature = (
        name,
        description=String::new(),
        content=String::new(),
        allowed_tools=None,
        requires_tools=Vec::new(),
        base_dir=None,
        builtin=false,
        trusted=false,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        description: String,
        content: String,
        allowed_tools: Option<Vec<String>>,
        requires_tools: Vec<String>,
        base_dir: Option<PathBuf>,
        builtin: bool,
        trusted: bool,
    ) -> Self {
        PySkillConfig {
            inner: SkillConfig {
                name,
                description,
                content,
                allowed_tools,
                requires_tools,
                base_dir,
                builtin,
                trusted,
            },
        }
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[setter]
    fn set_name(&mut self, value: String) {
        self.inner.name = value;
    }

    #[getter]
    fn description(&self) -> &str {
        &self.inner.description
    }

    #[setter]
    fn set_description(&mut self, value: String) {
        self.inner.description = value;
    }

    #[getter]
    fn content(&self) -> &str {
        &self.inner.content
    }

    #[setter]
    fn set_content(&mut self, value: String) {
        self.inner.content = value;
    }

    /// The tools this skill narrows a turn to, as a tuple: an absent list and
    /// an empty one mean opposite things, so the value has to stay distinct
    /// from the declaration that never named any.
    #[getter]
    fn allowed_tools<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        match &self.inner.allowed_tools {
            None => Ok(None),
            Some(names) => Ok(Some(PyTuple::new(py, names)?)),
        }
    }

    #[setter]
    fn set_allowed_tools(&mut self, value: Option<Vec<String>>) {
        self.inner.allowed_tools = value;
    }

    /// The tools this skill cannot work without, as a tuple. A plain tuple
    /// rather than an optional one: absent and empty both mean "requires
    /// nothing", so there is no second state to keep apart.
    #[getter]
    fn requires_tools<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.requires_tools)
    }

    #[setter]
    fn set_requires_tools(&mut self, value: Vec<String>) {
        self.inner.requires_tools = value;
    }

    #[getter]
    fn base_dir(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match &self.inner.base_dir {
            None => Ok(py.None()),
            Some(path) => path_to_py(py, path.to_string_lossy().as_ref()),
        }
    }

    #[setter]
    fn set_base_dir(&mut self, value: Option<PathBuf>) {
        self.inner.base_dir = value;
    }

    #[getter]
    fn builtin(&self) -> bool {
        self.inner.builtin
    }

    #[setter]
    fn set_builtin(&mut self, value: bool) {
        self.inner.builtin = value;
    }

    /// Whether activating it opens its bundled files as if it were built in,
    /// because a harness file the caller trusts named it.
    #[getter]
    fn trusted(&self) -> bool {
        self.inner.trusted
    }

    #[setter]
    fn set_trusted(&mut self, value: bool) {
        self.inner.trusted = value;
    }

    /// The bundled directories this skill grants read access to.
    fn bundle_paths(&self, py: Python<'_>) -> PyResult<Vec<Py<PyAny>>> {
        self.inner
            .bundle_paths()
            .iter()
            .map(|path| path_to_py(py, path.to_string_lossy().as_ref()))
            .collect()
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PySkillConfig>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "SkillConfig(name={}, builtin={})",
            repr_str(&self.inner.name),
            pybool(self.inner.builtin),
        )
    }
}

/// A filesystem path as `pathlib.Path`, which is what callers compare against.
pub fn path_to_py(py: Python<'_>, path: &str) -> PyResult<Py<PyAny>> {
    Ok(py
        .import("pathlib")?
        .getattr("Path")?
        .call1((path,))?
        .unbind())
}

// -------------------------------------------------------------- harness specs

/// What a harness file asks to be allowed. It asks; `Session(trust_harness=True)`
/// or an `AccessPolicy` grants.
#[pyclass(name = "AccessSpec", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyAccessSpec {
    pub inner: AccessSpec,
}

#[pymethods]
impl PyAccessSpec {
    #[new]
    #[pyo3(signature = (read=Vec::new(), write=Vec::new(), commands=Vec::new(), hosts=Vec::new()))]
    fn new(
        read: Vec<String>,
        write: Vec<String>,
        commands: Vec<String>,
        hosts: Vec<String>,
    ) -> Self {
        PyAccessSpec {
            inner: AccessSpec {
                read,
                write,
                commands,
                hosts,
            },
        }
    }

    /// Files and directories to read outside the workspace.
    #[getter]
    fn read<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.read)
    }

    /// Files and directories to create and change.
    #[getter]
    fn write<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.write)
    }

    /// Commands to run, as globs over the whole line.
    #[getter]
    fn commands<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.commands)
    }

    /// The only hosts a command may name. This one takes away, so it holds
    /// whether or not the rest is granted.
    #[getter]
    fn hosts<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.hosts)
    }

    /// Whether it asks for anything a session does not come with.
    fn asks(&self) -> bool {
        self.inner.asks()
    }

    /// What it asks for, one line each, for whoever has to say yes.
    fn lines(&self) -> Vec<String> {
        self.inner.lines()
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyAccessSpec>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "AccessSpec(read={:?}, write={:?}, commands={:?}, hosts={:?})",
            self.inner.read, self.inner.write, self.inner.commands, self.inner.hosts
        )
    }
}

/// Whether the harness demands an orchestrator, and what to tell it.
#[pyclass(name = "OrchestratorSpec", module = "kerness._core", frozen, get_all)]
#[derive(Clone)]
pub struct PyOrchestratorSpec {
    pub required: bool,
    pub instruction: String,
}

#[pymethods]
impl PyOrchestratorSpec {
    #[new]
    #[pyo3(signature = (required=false, instruction=String::new()))]
    fn new(required: bool, instruction: String) -> Self {
        PyOrchestratorSpec {
            required,
            instruction,
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyOrchestratorSpec>().is_ok_and(|other| {
            other.required == self.required && other.instruction == self.instruction
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "OrchestratorSpec(required={}, instruction={})",
            pybool(self.required),
            repr_str(&self.instruction),
        )
    }
}

/// How many participants the harness accepts.
#[pyclass(name = "ParticipantSpec", module = "kerness._core", frozen, get_all)]
#[derive(Clone)]
pub struct PyParticipantSpec {
    pub min: i64,
    pub max: Option<i64>,
}

#[pymethods]
impl PyParticipantSpec {
    #[new]
    #[pyo3(signature = (min=1, max=None))]
    fn new(min: i64, max: Option<i64>) -> Self {
        PyParticipantSpec { min, max }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyParticipantSpec>()
            .is_ok_and(|other| other.min == self.min && other.max == self.max)
    }

    fn __repr__(&self) -> String {
        match self.max {
            Some(max) => format!("ParticipantSpec(min={}, max={max})", self.min),
            None => format!("ParticipantSpec(min={}, max=None)", self.min),
        }
    }
}

/// The cast the harness expects.
#[pyclass(name = "AgentsSpec", module = "kerness._core", frozen, get_all)]
#[derive(Clone)]
pub struct PyAgentsSpec {
    pub orchestrator: PyOrchestratorSpec,
    pub participants: PyParticipantSpec,
}

#[pymethods]
impl PyAgentsSpec {
    #[new]
    #[pyo3(signature = (orchestrator=None, participants=None))]
    fn new(
        orchestrator: Option<PyOrchestratorSpec>,
        participants: Option<PyParticipantSpec>,
    ) -> Self {
        PyAgentsSpec {
            orchestrator: orchestrator.unwrap_or(PyOrchestratorSpec {
                required: false,
                instruction: String::new(),
            }),
            participants: participants.unwrap_or(PyParticipantSpec { min: 1, max: None }),
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other.extract::<PyAgentsSpec>().is_ok_and(|other| {
            other.orchestrator.required == self.orchestrator.required
                && other.orchestrator.instruction == self.orchestrator.instruction
                && other.participants.min == self.participants.min
                && other.participants.max == self.participants.max
        })
    }

    fn __repr__(&self) -> String {
        format!(
            "AgentsSpec(orchestrator={}, participants={})",
            self.orchestrator.__repr__(),
            self.participants.__repr__(),
        )
    }
}

/// One named stage of the run.
#[pyclass(name = "PhaseSpec", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyPhaseSpec {
    pub inner: PhaseSpec,
}

/// How many agents a phase runs at the same time, as Python spells it: ``True``
/// for all of them, ``False`` for one after another, or a number.
#[derive(FromPyObject)]
enum Width {
    // Tried first: a Python bool would pass for a number.
    Flag(bool),
    AtMost(usize),
}

#[pymethods]
impl PyPhaseSpec {
    #[new]
    #[pyo3(signature = (
        name=String::new(),
        instruction=String::new(),
        rounds=1,
        rethink=false,
        agents=Vec::new(),
        parallel=Width::Flag(false),
        advance_on=None,
    ))]
    fn new(
        name: String,
        instruction: String,
        rounds: i64,
        rethink: bool,
        agents: Vec<String>,
        parallel: Width,
        advance_on: Option<String>,
    ) -> PyResult<Self> {
        let parallel = match parallel {
            Width::Flag(false) => None,
            Width::Flag(true) => Some(ALL_AT_ONCE),
            Width::AtMost(0) => {
                return Err(to_py(kerness::Error::Value(
                    "parallel must be True, False, or at least 1".to_string(),
                )))
            }
            Width::AtMost(width) => Some(width),
        };
        Ok(PyPhaseSpec {
            inner: PhaseSpec {
                name,
                instruction,
                rounds,
                rethink,
                agents,
                parallel,
                advance_on,
            },
        })
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyPhaseSpec>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "PhaseSpec(name={}, instruction={}, rounds={}, rethink={}, agents={}, parallel={})",
            repr_str(&self.inner.name),
            repr_str(&self.inner.instruction),
            self.inner.rounds,
            pybool(self.inner.rethink),
            self.inner.agents.len(),
            match self.inner.parallel {
                None => pybool(false).to_string(),
                Some(ALL_AT_ONCE) => pybool(true).to_string(),
                Some(width) => width.to_string(),
            },
        )
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn instruction(&self) -> &str {
        &self.inner.instruction
    }

    #[getter]
    fn rounds(&self) -> i64 {
        self.inner.rounds
    }

    #[getter]
    fn rethink(&self) -> bool {
        self.inner.rethink
    }

    /// Who works in the phase, in speaking order; empty for everyone.
    #[getter]
    fn agents<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.agents)
    }

    /// ``False`` for one after another, ``True`` for everyone at once, or how
    /// many may work at the same time.
    #[getter]
    fn parallel(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        Ok(match self.inner.parallel {
            None => PyBool::new(py, false).to_owned().into_any().unbind(),
            Some(ALL_AT_ONCE) => PyBool::new(py, true).to_owned().into_any().unbind(),
            Some(width) => width.into_pyobject(py)?.into_any().unbind(),
        })
    }

    /// The keyword that ends this phase early, or ``None`` for the loop's.
    #[getter]
    fn advance_on(&self) -> Option<&str> {
        self.inner.advance_on.as_deref()
    }
}

/// The loop's limits, phases, and termination tokens.
#[pyclass(name = "LoopSpec", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyLoopSpec {
    pub inner: LoopSpec,
}

#[pymethods]
impl PyLoopSpec {
    #[new]
    #[pyo3(signature = (
        max_turns=50,
        max_rounds=None,
        terminate_on=None,
        phases=None,
        advance_on="NEXT_PHASE".to_string(),
        orchestrator_retries=2,
        verdict_rethink=true,
        max_concurrent_agents=1,
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        max_turns: i64,
        max_rounds: Option<i64>,
        terminate_on: Option<Vec<String>>,
        phases: Option<Vec<PyPhaseSpec>>,
        advance_on: String,
        orchestrator_retries: i64,
        verdict_rethink: bool,
        max_concurrent_agents: usize,
    ) -> PyResult<Self> {
        if max_concurrent_agents == 0 {
            return Err(to_py(kerness::Error::Value(
                "max_concurrent_agents must be at least 1".to_string(),
            )));
        }
        Ok(PyLoopSpec {
            inner: LoopSpec {
                max_turns,
                max_rounds,
                max_concurrent_agents,
                terminate_on: terminate_on.unwrap_or_else(|| vec!["END_SESSION".to_string()]),
                phases: phases
                    .unwrap_or_default()
                    .into_iter()
                    .map(|phase| phase.inner)
                    .collect(),
                advance_on,
                orchestrator_retries,
                verdict_rethink,
            },
        })
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyLoopSpec>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "LoopSpec(max_turns={}, max_rounds={}, phases={}, max_concurrent_agents={})",
            self.inner.max_turns,
            self.inner
                .max_rounds
                .map_or("None".to_string(), |rounds| rounds.to_string()),
            self.inner.phases.len(),
            self.inner.max_concurrent_agents,
        )
    }

    #[getter]
    fn max_turns(&self) -> i64 {
        self.inner.max_turns
    }

    /// What the gameplan declared, or ``None`` when it left it open.
    #[getter]
    fn max_rounds(&self) -> Option<i64> {
        self.inner.max_rounds
    }

    #[getter]
    fn max_concurrent_agents(&self) -> usize {
        self.inner.max_concurrent_agents
    }

    #[getter]
    fn terminate_on<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.terminate_on)
    }

    #[getter]
    fn phases<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.inner.phases.iter().map(phase_spec))
    }

    #[getter]
    fn advance_on(&self) -> &str {
        &self.inner.advance_on
    }

    #[getter]
    fn orchestrator_retries(&self) -> i64 {
        self.inner.orchestrator_retries
    }

    #[getter]
    fn verdict_rethink(&self) -> bool {
        self.inner.verdict_rethink
    }

    /// The termination token that means the cast agreed, if any.
    #[getter]
    fn consensus_keyword(&self) -> Option<&str> {
        self.inner.consensus_keyword()
    }
}

fn phase_spec(spec: &PhaseSpec) -> PyPhaseSpec {
    PyPhaseSpec {
        inner: spec.clone(),
    }
}

/// One field of the declared result shape.
#[pyclass(name = "ResultField", module = "kerness._core", frozen, get_all)]
#[derive(Clone)]
pub struct PyResultField {
    pub name: String,
    pub type_name: String,
    pub description: String,
}

impl PyResultField {
    pub fn snapshot(&self) -> ResultField {
        ResultField {
            name: self.name.clone(),
            type_name: self.type_name.clone(),
            description: self.description.clone(),
        }
    }
}

#[pymethods]
impl PyResultField {
    #[new]
    #[pyo3(signature = (name, type_name="str".to_string(), description=String::new()))]
    fn new(name: String, type_name: String, description: String) -> Self {
        PyResultField {
            name,
            type_name,
            description,
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyResultField>()
            .is_ok_and(|other| other.snapshot() == self.snapshot())
    }

    fn __repr__(&self) -> String {
        format!(
            "ResultField(name={}, type_name={}, description={})",
            repr_str(&self.name),
            repr_str(&self.type_name),
            repr_str(&self.description),
        )
    }

    /// The Python type this field's declared name stands for.
    #[getter]
    fn py_type<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyType>> {
        let name = match self.snapshot().result_type() {
            ResultType::Str => "str",
            ResultType::Int => "int",
            ResultType::Float => "float",
            ResultType::Bool => "bool",
            ResultType::List => "list",
            ResultType::Dict => "dict",
        };
        Ok(py.import("builtins")?.getattr(name)?.downcast_into()?)
    }
}

/// The machine-readable contract a gameplan declares.
#[pyclass(name = "HarnessSpec", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyHarnessSpec {
    pub inner: HarnessSpec,
}

#[pymethods]
impl PyHarnessSpec {
    // `loop` is a Python keyword-free name but a Rust keyword, so the argument
    // is spelled raw and reaches Python as `loop`.
    #[new]
    #[pyo3(signature = (
        name=String::new(),
        description=String::new(),
        agents=None,
        r#loop=None,
        tools=None,
        skills=None,
        context=None,
        result=None,
        model=None,
        reasoning_effort=None,
        persona=None,
        language=None,
        team=Vec::new(),
        access=None,
        metadata=None,
        topic=None,
        mcp=Vec::new(),
    ))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        name: String,
        description: String,
        agents: Option<PyAgentsSpec>,
        r#loop: Option<PyLoopSpec>,
        tools: Option<Vec<String>>,
        skills: Option<Vec<String>>,
        context: Option<Vec<String>>,
        result: Option<Vec<PyResultField>>,
        model: Option<String>,
        reasoning_effort: Option<String>,
        persona: Option<String>,
        language: Option<String>,
        team: Vec<PyRef<'_, PyAgent>>,
        access: Option<PyAccessSpec>,
        metadata: Option<&Bound<'_, PyAny>>,
        topic: Option<String>,
        mcp: Vec<PyMcpServer>,
    ) -> PyResult<Self> {
        let agents = agents.unwrap_or_else(|| PyAgentsSpec::new(None, None));
        Ok(PyHarnessSpec {
            inner: HarnessSpec {
                name,
                description,
                topic,
                model,
                reasoning_effort: match reasoning_effort {
                    Some(level) => Some(ReasoningEffort::parse(&level).raise()?),
                    None => None,
                },
                persona,
                language,
                team: team.iter().map(|agent| agent.member()).collect(),
                access: access.map(|spec| spec.inner).unwrap_or_default(),
                metadata: optional_map(metadata)?,
                agents: AgentsSpec {
                    orchestrator: OrchestratorSpec {
                        required: agents.orchestrator.required,
                        instruction: agents.orchestrator.instruction,
                    },
                    participants: ParticipantSpec {
                        min: agents.participants.min,
                        max: agents.participants.max,
                    },
                },
                loop_spec: r#loop.map(|spec| spec.inner).unwrap_or_default(),
                tools,
                mcp: mcp.into_iter().map(|server| server.inner).collect(),
                skills,
                context,
                result: result
                    .unwrap_or_default()
                    .iter()
                    .map(PyResultField::snapshot)
                    .collect(),
            },
        })
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyHarnessSpec>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!("HarnessSpec(name={})", repr_str(&self.inner.name))
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn description(&self) -> &str {
        &self.inner.description
    }

    /// What the session works on when the caller gives it nothing.
    #[getter]
    fn topic(&self) -> Option<&str> {
        self.inner.topic.as_deref()
    }

    /// The model of every agent that names none, where the session sets none.
    #[getter]
    fn model(&self) -> Option<&str> {
        self.inner.model.as_deref()
    }

    /// How hard those agents think, as its name, or `None`.
    #[getter]
    fn reasoning_effort(&self) -> Option<&str> {
        self.inner.reasoning_effort.map(ReasoningEffort::as_str)
    }

    #[getter]
    fn persona(&self) -> Option<&str> {
        self.inner.persona.as_deref()
    }

    #[getter]
    fn language(&self) -> Option<&str> {
        self.inner.language.as_deref()
    }

    /// Who works in the session when the caller seats nobody.
    #[getter]
    fn team<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, self.inner.team.iter().map(PyAgent::declared))
    }

    /// Everything the file asks for that a session does not come with, one line
    /// each, for whoever has to say yes. Empty when there is nothing to decide.
    fn requests(&self) -> Vec<String> {
        self.inner.requests()
    }

    /// What the harness asks to be allowed.
    #[getter]
    fn access(&self) -> PyAccessSpec {
        PyAccessSpec {
            inner: self.inner.access.clone(),
        }
    }

    /// The author's own data, which the runtime reads none of.
    #[getter]
    fn metadata<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        map_to_py(py, &self.inner.metadata)
    }

    #[getter]
    fn agents(&self) -> PyAgentsSpec {
        agents_spec(&self.inner.agents)
    }

    // `loop` is a Rust keyword, so the Python name is spelled out separately.
    #[getter]
    #[pyo3(name = "loop")]
    fn loop_spec(&self) -> PyLoopSpec {
        PyLoopSpec {
            inner: self.inner.loop_spec.clone(),
        }
    }

    #[getter]
    fn tools<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        optional_names(py, self.inner.tools.as_deref())
    }

    /// The Model Context Protocol servers it asks for.
    #[getter]
    fn mcp<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        servers(py, &self.inner.mcp)
    }

    #[getter]
    fn skills<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        optional_names(py, self.inner.skills.as_deref())
    }

    #[getter]
    fn context<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        optional_names(py, self.inner.context.as_deref())
    }

    #[getter]
    fn result<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(
            py,
            self.inner.result.iter().map(|field| PyResultField {
                name: field.name.clone(),
                type_name: field.type_name.clone(),
                description: field.description.clone(),
            }),
        )
    }

    /// Narrow *registered* to the names this harness permits.
    fn resolve_tools(&self, registered: Vec<String>) -> PyResult<Vec<String>> {
        self.inner.resolve_tools(&registered).raise()
    }

    /// Narrow *registered* to the context source names this harness permits.
    fn resolve_context(&self, registered: Vec<String>) -> PyResult<Vec<String>> {
        self.inner.resolve_context(&registered).raise()
    }

    /// Narrow *session_skills* to the names this harness permits.
    fn resolve_skills(&self, session_skills: Vec<String>) -> Vec<String> {
        self.inner.resolve_skills(&session_skills)
    }
}

/// What a session may use once the harness has narrowed what it registered.
#[pyclass(name = "Permitted", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyPermitted {
    pub inner: Permitted,
}

#[pymethods]
impl PyPermitted {
    #[new]
    #[pyo3(signature = (tools=Vec::new(), context=Vec::new()))]
    fn new(tools: Vec<String>, context: Vec<String>) -> Self {
        PyPermitted {
            inner: Permitted { tools, context },
        }
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyPermitted>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    fn __repr__(&self) -> String {
        format!(
            "Permitted(tools={:?}, context={:?})",
            self.inner.tools, self.inner.context
        )
    }

    /// Tool names, in registration order.
    #[getter]
    fn tools<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.tools)
    }

    /// Context source names, in registration order.
    #[getter]
    fn context<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        PyTuple::new(py, &self.inner.context)
    }
}

/// A name list as a tuple, keeping "not declared" distinct from "declared
/// empty" — the two mean opposite things to `resolve_tools`.
fn optional_names<'py>(py: Python<'py>, names: Option<&[String]>) -> PyResult<Bound<'py, PyAny>> {
    match names {
        None => Ok(py.None().into_bound(py)),
        Some(names) => Ok(PyTuple::new(py, names)?.into_any()),
    }
}

fn agents_spec(spec: &AgentsSpec) -> PyAgentsSpec {
    let AgentsSpec {
        orchestrator: OrchestratorSpec {
            required,
            instruction,
        },
        participants: ParticipantSpec { min, max },
    } = spec;
    PyAgentsSpec {
        orchestrator: PyOrchestratorSpec {
            required: *required,
            instruction: instruction.clone(),
        },
        participants: PyParticipantSpec {
            min: *min,
            max: *max,
        },
    }
}

// ------------------------------------------------------------- GameplanConfig

/// One gameplan file: its contract, its prose, and where it came from.
#[pyclass(name = "GameplanConfig", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyGameplanConfig {
    pub inner: GameplanConfig,
}

#[pymethods]
impl PyGameplanConfig {
    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    #[getter]
    fn harness(&self) -> PyHarnessSpec {
        PyHarnessSpec {
            inner: self.inner.harness.clone(),
        }
    }

    #[getter]
    fn body(&self) -> &str {
        &self.inner.body
    }

    #[getter]
    fn raw_text(&self) -> &str {
        &self.inner.raw_text
    }

    #[getter]
    fn path(&self) -> &str {
        &self.inner.path
    }

    /// The directory the file lives in, or `None` for a gameplan with no path.
    #[getter]
    fn directory(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        match self.inner.directory() {
            None => Ok(py.None()),
            Some(path) => path_to_py(py, path.to_string_lossy().as_ref()),
        }
    }

    /// Whether the contract demands an orchestrator.
    #[getter]
    fn requires_orchestrator(&self) -> bool {
        self.inner.requires_orchestrator()
    }

    /// The round limit the contract declares.
    #[getter]
    fn max_rounds(&self) -> i64 {
        self.inner.max_rounds()
    }

    fn __repr__(&self) -> String {
        format!("GameplanConfig(name={})", repr_str(&self.inner.name))
    }
}

// ---------------------------------------------------------------- collections

/// Read a list of tool specs out of a Python sequence.
pub fn tool_specs(object: Option<&Bound<'_, PyAny>>) -> PyResult<Option<Vec<ToolSpec>>> {
    let Some(object) = object.filter(|object| !object.is_none()) else {
        return Ok(None);
    };
    let mut specs = Vec::new();
    for item in object.try_iter()? {
        specs.push(item?.extract::<PyToolSpec>()?.inner);
    }
    Ok(Some(specs))
}

/// Render tool specs as the list a Python `chat` is handed.
pub fn tool_specs_to_py<'py>(py: Python<'py>, specs: &[ToolSpec]) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for spec in specs {
        list.append(PyToolSpec::adopt(py, spec.clone()))?;
    }
    Ok(list)
}

/// Read a list of chat messages out of a Python sequence of dicts.
pub fn messages_from_py(object: &Bound<'_, PyAny>) -> PyResult<Vec<Value>> {
    let mut values = Vec::new();
    for item in object.try_iter()? {
        values.push(value_from_py(&item?)?);
    }
    Ok(values)
}

/// Render chat messages as a list of dicts.
pub fn messages_to_py<'py>(py: Python<'py>, values: &[Value]) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for value in values {
        list.append(value_to_py(py, value)?)?;
    }
    Ok(list)
}

/// Read an optional `dict[str, str]` argument as an ordered header list.
pub fn optional_headers(object: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<(String, String)>> {
    let Some(object) = object.filter(|object| !object.is_none()) else {
        return Ok(Vec::new());
    };
    Ok(map_from_py(object.downcast::<PyDict>()?)?
        .into_iter()
        .map(|(key, value)| {
            let text = match value {
                Value::String(text) => text,
                other => other.to_string(),
            };
            (key, text)
        })
        .collect())
}
