//! Model Context Protocol servers: where one is, and what it is handed.

use kerness::pyfmt::repr_str;
use kerness::{McpAddress, McpServer};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};

use crate::errors::Raise;

/// A server to take tools from.
#[pyclass(name = "McpServer", module = "kerness._core", frozen)]
#[derive(Clone)]
pub struct PyMcpServer {
    pub inner: McpServer,
}

#[pymethods]
impl PyMcpServer {
    /// *address* is the URL of a service, or the command line that starts a
    /// program, as one string or as a list of its words.
    #[new]
    #[pyo3(signature = (name, address, *, env=None, headers=None, tools=None, timeout_sec=None))]
    pub fn new(
        name: String,
        address: &Bound<'_, PyAny>,
        env: Option<&Bound<'_, PyDict>>,
        headers: Option<&Bound<'_, PyDict>>,
        tools: Option<Vec<String>>,
        timeout_sec: Option<u64>,
    ) -> PyResult<Self> {
        let server = match address.extract::<String>() {
            Ok(address) => McpServer::new(name, &address).raise()?,
            Err(_) => McpServer::at(name, McpAddress::Command(address.extract()?)),
        };
        Ok(PyMcpServer {
            inner: McpServer {
                env: pairs(env)?,
                headers: pairs(headers)?,
                tools,
                timeout_sec,
                ..server
            },
        })
    }

    #[getter]
    fn name(&self) -> &str {
        &self.inner.name
    }

    /// The URL, or the words of the command.
    #[getter]
    fn address<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        Ok(match &self.inner.address {
            McpAddress::Url(url) => url.into_pyobject(py)?.into_any(),
            McpAddress::Command(words) => words.into_pyobject(py)?.into_any(),
        })
    }

    #[getter]
    fn env<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        dict(py, &self.inner.env)
    }

    #[getter]
    fn headers<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        dict(py, &self.inner.headers)
    }

    /// The tools to take, or `None` for all of them.
    #[getter]
    fn tools(&self) -> Option<Vec<String>> {
        self.inner.tools.clone()
    }

    #[getter]
    fn timeout_sec(&self) -> Option<u64> {
        self.inner.timeout_sec
    }

    /// What taking tools from it means, for whoever has to say yes.
    fn request(&self) -> String {
        self.inner.request()
    }

    fn __eq__(&self, other: &Bound<'_, PyAny>) -> bool {
        other
            .extract::<PyMcpServer>()
            .is_ok_and(|other| other.inner == self.inner)
    }

    /// Without the variables and headers, which are where the secrets are.
    fn __repr__(&self) -> String {
        let address = match &self.inner.address {
            McpAddress::Url(url) => repr_str(url),
            McpAddress::Command(words) => {
                let words: Vec<String> = words.iter().map(|word| repr_str(word)).collect();
                format!("[{}]", words.join(", "))
            }
        };
        let name = repr_str(&self.inner.name);
        format!("McpServer(name={name}, address={address})")
    }
}

/// *servers* the way Python sees them.
pub fn servers<'py>(py: Python<'py>, servers: &[McpServer]) -> PyResult<Bound<'py, PyTuple>> {
    let servers = servers.iter().cloned().map(|inner| PyMcpServer { inner });
    PyTuple::new(py, servers.collect::<Vec<_>>())
}

fn pairs(dict: Option<&Bound<'_, PyDict>>) -> PyResult<Vec<(String, String)>> {
    let pairs = dict.into_iter().flat_map(|dict| dict.iter());
    pairs
        .map(|(name, value)| Ok((name.extract()?, value.extract()?)))
        .collect()
}

fn dict<'py>(py: Python<'py>, pairs: &[(String, String)]) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (name, value) in pairs {
        dict.set_item(name, value)?;
    }
    Ok(dict)
}
