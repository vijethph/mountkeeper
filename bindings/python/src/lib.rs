use pyo3::prelude::*;
#[pyfunction]
fn _stub() {}
#[pymodule]
fn mountkeeper(m: &Bound<'_, PyModule>) -> PyResult<()> {
    let _ = _stub;
    Ok(())
}
