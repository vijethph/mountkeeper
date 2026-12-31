//! Python bindings: thin convert-types/call-core/map-errors layer over
//! mountkeeper-core. Blocking I/O runs with `Python::detach`.

use std::path::PathBuf;
use std::sync::Arc;

use pyo3::create_exception;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::PyModule;

use mountkeeper_core::actions::{LinkPlan, MovePlan};
use mountkeeper_core::error::Error as CoreError;
use mountkeeper_core::mounts::{LinuxMountProvider, MountProvider};
use mountkeeper_core::scan::{RealDirLister, ScanConfig, ScanNode, ScanReport};
use mountkeeper_core::{MountId, Session};

create_exception!(mountkeeper, MountkeeperError, PyException);
create_exception!(mountkeeper, RefusedError, MountkeeperError);
create_exception!(mountkeeper, StalledError, MountkeeperError);
create_exception!(mountkeeper, PartialError, MountkeeperError);

fn to_pyerr(py: Python<'_>, err: &CoreError) -> PyErr {
    let code = err.code();
    let e = match err {
        CoreError::Refused(_)
        | CoreError::RootRefused
        | CoreError::ReadOnly
        | CoreError::AlreadyExists(_) => PyErr::new::<RefusedError, _>(err.to_string()),
        CoreError::Stalled(_) => PyErr::new::<StalledError, _>(err.to_string()),
        CoreError::Partial(_) => PyErr::new::<PartialError, _>(err.to_string()),
        _ => PyErr::new::<MountkeeperError, _>(err.to_string()),
    };
    let _ = e.value(py).setattr("code", code);
    e
}

fn err_with_code(py: Python<'_>, code: &str, msg: String) -> PyErr {
    let e = match code {
        "refused" | "already_exists" => PyErr::new::<RefusedError, _>(msg),
        "stalled" => PyErr::new::<StalledError, _>(msg),
        "partial" => PyErr::new::<PartialError, _>(msg),
        _ => PyErr::new::<MountkeeperError, _>(msg),
    };
    let _ = e.value(py).setattr("code", code.to_string());
    e
}

type PyCoreResult<T> = Result<T, PyErr>;

#[pyclass(name = "Mount", frozen)]
struct PyMount {
    inner: mountkeeper_core::Mount,
}
#[pymethods]
impl PyMount {
    #[getter]
    fn server(&self) -> String {
        self.inner.server.clone()
    }
    #[getter]
    fn export(&self) -> PathBuf {
        self.inner.export.clone()
    }
    #[getter]
    fn mount_point(&self) -> PathBuf {
        self.inner.mount_point.clone()
    }
    #[getter]
    fn fs_type(&self) -> String {
        self.inner.fs_type.clone()
    }
    #[getter]
    fn version(&self) -> Option<String> {
        self.inner.version.clone()
    }
    #[getter]
    fn hard(&self) -> bool {
        self.inner.hard
    }
    #[getter]
    fn read_only(&self) -> bool {
        self.inner.read_only
    }
    fn source(&self) -> String {
        self.inner.source()
    }
}

#[pyclass(name = "ScanEntry", frozen)]
struct PyEntry {
    inner: ScanNode,
}
#[pymethods]
impl PyEntry {
    #[getter]
    fn name(&self) -> String {
        self.inner.name.clone()
    }
    #[getter]
    fn path(&self) -> PathBuf {
        self.inner.path.clone()
    }
    #[getter]
    fn kind(&self) -> String {
        match self.inner.kind {
            mountkeeper_core::scan::EntryKind::File => "file",
            mountkeeper_core::scan::EntryKind::Dir => "dir",
            mountkeeper_core::scan::EntryKind::Symlink => "symlink",
            mountkeeper_core::scan::EntryKind::Other => "other",
        }
        .to_string()
    }
    #[getter]
    fn total_alloc(&self) -> u64 {
        self.inner.total_alloc
    }
    #[getter]
    fn total_apparent(&self) -> u64 {
        self.inner.total_apparent
    }
    #[getter]
    fn complete(&self) -> bool {
        self.inner.complete
    }
    #[getter]
    fn children(&self) -> Vec<PyEntry> {
        self.inner
            .children
            .iter()
            .cloned()
            .map(|c| PyEntry { inner: c })
            .collect()
    }
}

#[pyclass(name = "ScanReport", frozen)]
struct PyReport {
    inner: ScanReport,
}
#[pymethods]
impl PyReport {
    #[getter]
    fn mount_point(&self) -> PathBuf {
        self.inner.mount_point.clone()
    }
    #[getter]
    fn status(&self) -> String {
        self.inner.status.as_str().to_string()
    }
    #[getter]
    fn total_alloc(&self) -> u64 {
        self.inner.total_alloc()
    }
    #[getter]
    fn entries(&self) -> u64 {
        self.inner.entries
    }
    #[getter]
    fn duration_ms(&self) -> u64 {
        self.inner.duration_ms
    }
    #[getter]
    fn root(&self) -> PyEntry {
        PyEntry {
            inner: self.inner.root.clone(),
        }
    }
    #[getter]
    fn errors(&self) -> Vec<String> {
        self.inner
            .errors
            .iter()
            .map(|e| format!("{}: {}", e.path.display(), e.kind))
            .collect()
    }
}

#[pyclass(name = "Plan")]
struct PyPlan {
    link: Option<LinkPlan>,
    mv: Option<MovePlan>,
}
#[pymethods]
impl PyPlan {
    #[getter]
    fn warnings(&self) -> Vec<String> {
        match (&self.link, &self.mv) {
            (Some(p), _) => p.warnings.clone(),
            (_, Some(p)) => p.warnings.clone(),
            _ => Vec::new(),
        }
    }
    #[getter]
    fn operations(&self) -> Vec<(PathBuf, PathBuf)> {
        match (&self.link, &self.mv) {
            (Some(p), _) => p
                .items
                .iter()
                .map(|i| (i.src.clone(), i.dst.clone()))
                .collect(),
            (_, Some(p)) => p
                .items
                .iter()
                .map(|i| (i.src.clone(), i.dst.clone()))
                .collect(),
            _ => Vec::new(),
        }
    }
    #[getter]
    fn large(&self) -> bool {
        self.mv.as_ref().map(|p| p.large).unwrap_or(false)
    }
    #[getter]
    fn total_bytes(&self) -> u64 {
        self.mv.as_ref().map(|p| p.total_bytes).unwrap_or(0)
    }
    #[pyo3(signature = (link_back = false))]
    fn apply(&self, py: Python<'_>, link_back: bool) -> PyCoreResult<Vec<String>> {
        let session = Session::writable_session();
        let permit = session.permit().map_err(|e| to_pyerr(py, &e))?;
        if let Some(plan) = &self.link {
            let plan = plan.clone();
            Python::detach(py, move || -> Result<Vec<String>, (String, String)> {
                let journal = mountkeeper_bin::cli::open_journal()
                    .map_err(|e| (e.code().to_string(), e.to_string()))?;
                mountkeeper_core::actions::apply_link(&plan, &permit, journal.as_ref())
                    .map_err(|e| (e.code().to_string(), e.to_string()))
            })
            .map_err(|(code, msg)| err_with_code(py, &code, msg))
        } else if let Some(plan) = &self.mv {
            let plan = plan.clone();
            Python::detach(py, move || -> Result<Vec<String>, (String, String)> {
                let journal = mountkeeper_bin::cli::open_journal()
                    .map_err(|e| (e.code().to_string(), e.to_string()))?;
                mountkeeper_core::actions::apply_move_plan(
                    &plan,
                    &permit,
                    journal.as_ref(),
                    link_back,
                    &mut |_| {},
                )
                .map_err(|e| (e.code().to_string(), e.to_string()))
            })
            .map_err(|(code, msg)| err_with_code(py, &code, msg))
        } else {
            Err(PyErr::new::<MountkeeperError, _>("empty plan"))
        }
    }
}

#[pyfunction]
fn discover(py: Python<'_>) -> PyCoreResult<Vec<PyMount>> {
    let mounts = Python::detach(py, || LinuxMountProvider::new().discover())
        .map_err(|e| to_pyerr(py, &e))?;
    Ok(mounts.into_iter().map(|m| PyMount { inner: m }).collect())
}

#[pyfunction]
#[pyo3(signature = (path, timeout=30.0))]
fn scan(py: Python<'_>, path: PathBuf, timeout: f64) -> PyCoreResult<PyReport> {
    let root = path.clone();
    let id = MountId(path.to_string_lossy().into_owned());
    let report = Python::detach(py, move || {
        let boundaries = mountkeeper_core::mounts::load_all_mounts()
            .map(|all| mountkeeper_core::mounts::boundary_points(&root, &all))
            .unwrap_or_default();
        let cfg = ScanConfig {
            timeout: std::time::Duration::from_secs_f64(timeout.max(0.0)),
            boundaries,
            ..Default::default()
        };
        mountkeeper_core::scan::scan(id, &root, cfg, Arc::new(RealDirLister), None)
    });
    Ok(PyReport { inner: report })
}

#[pyfunction(name = "plan_link")]
fn plan_link_py(py: Python<'_>, sources: Vec<PathBuf>, workspace: PathBuf) -> PyCoreResult<PyPlan> {
    let mounts = Python::detach(py, || {
        LinuxMountProvider::new().discover().unwrap_or_default()
    });
    let plan = mountkeeper_core::actions::plan_link(&sources, &workspace, &mounts)
        .map_err(|e| to_pyerr(py, &e))?;
    Ok(PyPlan {
        link: Some(plan),
        mv: None,
    })
}

#[pyfunction(name = "plan_move")]
fn plan_move_py(py: Python<'_>, sources: Vec<PathBuf>, workspace: PathBuf) -> PyCoreResult<PyPlan> {
    let (mounts, all) = Python::detach(py, || {
        (
            LinuxMountProvider::new().discover().unwrap_or_default(),
            mountkeeper_core::mounts::load_all_mounts().unwrap_or_default(),
        )
    });
    let plan = mountkeeper_core::actions::plan_move(&sources, &workspace, &mounts, &all)
        .map_err(|e| to_pyerr(py, &e))?;
    Ok(PyPlan {
        link: None,
        mv: Some(plan),
    })
}

#[pyfunction]
fn run(py: Python<'_>, argv: Vec<String>) -> i32 {
    Python::detach(py, move || mountkeeper_bin::run(argv))
}

#[pymodule]
fn mountkeeper(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyMount>()?;
    m.add_class::<PyEntry>()?;
    m.add_class::<PyReport>()?;
    m.add_class::<PyPlan>()?;
    m.add_function(wrap_pyfunction!(discover, m)?)?;
    m.add_function(wrap_pyfunction!(scan, m)?)?;
    m.add_function(wrap_pyfunction!(plan_link_py, m)?)?;
    m.add_function(wrap_pyfunction!(plan_move_py, m)?)?;
    m.add_function(wrap_pyfunction!(run, m)?)?;
    m.add("MountkeeperError", m.py().get_type::<MountkeeperError>())?;
    m.add("RefusedError", m.py().get_type::<RefusedError>())?;
    m.add("StalledError", m.py().get_type::<StalledError>())?;
    m.add("PartialError", m.py().get_type::<PartialError>())?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}
