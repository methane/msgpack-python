use super::{checked_len, header, signed, unsigned, write_number, Options, MAX_DEPTH};
use pyo3::exceptions::{PyMemoryError, PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyIterator, PyList, PyMemoryView,
    PyString, PyTuple, PyType,
};
use pyo3::{PyTraverseError, PyVisit};

#[pyclass(module = "msgpack._rmsgpack", subclass)]
pub(super) struct Packer {
    out: Vec<u8>,
    default: Option<Py<PyAny>>,
    modern: bool,
    single: bool,
    autoreset: bool,
    strict: bool,
    datetime: bool,
    errors: String,
}

enum Task<'py> {
    Value(Bound<'py, PyAny>, usize),
    Sequence(Bound<'py, PyIterator>, usize, usize),
    Mapping(Bound<'py, PyIterator>, usize, usize),
}

fn truth(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    value.is_truthy()
}

#[pymethods]
impl Packer {
    #[new]
    #[pyo3(signature=(*, default=None, use_single_float=false, autoreset=true, use_bin_type=true, strict_types=false, datetime=false, unicode_errors=None, buf_size=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        default: Option<Bound<'_, PyAny>>,
        #[pyo3(from_py_with = truth)] use_single_float: bool,
        #[pyo3(from_py_with = truth)] autoreset: bool,
        #[pyo3(from_py_with = truth)] use_bin_type: bool,
        #[pyo3(from_py_with = truth)] strict_types: bool,
        #[pyo3(from_py_with = truth)] datetime: bool,
        unicode_errors: Option<String>,
        buf_size: Option<usize>,
    ) -> PyResult<Self> {
        if default.as_ref().is_some_and(|obj| !obj.is_callable()) {
            return Err(PyTypeError::new_err("default must be callable"));
        }
        let mut out = Vec::new();
        if let Some(n) = buf_size {
            out.try_reserve_exact(n)
                .map_err(|_| PyMemoryError::new_err(()))?;
        }
        Ok(Self {
            out,
            default: default.map(Bound::unbind),
            modern: use_bin_type,
            single: use_single_float,
            autoreset,
            strict: strict_types,
            datetime,
            errors: unicode_errors
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "strict".into()),
        })
    }

    #[pyo3(signature=(*, default=None, use_single_float=false, autoreset=true, use_bin_type=true, strict_types=false, datetime=false, unicode_errors=None, buf_size=None))]
    #[allow(clippy::too_many_arguments)]
    fn __init__(
        &mut self,
        default: Option<Bound<'_, PyAny>>,
        #[pyo3(from_py_with = truth)] use_single_float: bool,
        #[pyo3(from_py_with = truth)] autoreset: bool,
        #[pyo3(from_py_with = truth)] use_bin_type: bool,
        #[pyo3(from_py_with = truth)] strict_types: bool,
        #[pyo3(from_py_with = truth)] datetime: bool,
        unicode_errors: Option<String>,
        buf_size: Option<usize>,
    ) -> PyResult<()> {
        let mut configured = Self::new(
            default,
            use_single_float,
            autoreset,
            use_bin_type,
            strict_types,
            datetime,
            unicode_errors,
            buf_size,
        )?;
        if buf_size.is_none() {
            std::mem::swap(&mut configured.out, &mut self.out);
            configured.out.clear();
        }
        *self = configured;
        Ok(())
    }

    fn pack<'py>(
        &mut self,
        py: Python<'py>,
        value: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let result = self.encode(value);
        if let Err(err) = result {
            self.out.clear();
            return Err(err);
        }
        Ok(self.finish(py))
    }

    fn pack_array_header<'py>(
        &mut self,
        py: Python<'py>,
        n: i64,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        self.pack_container_header(py, 1, n)
    }

    fn pack_map_header<'py>(
        &mut self,
        py: Python<'py>,
        n: i64,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        self.pack_container_header(py, 2, n)
    }

    fn pack_map_pairs<'py>(
        &mut self,
        py: Python<'py>,
        pairs: &Bound<'py, PyAny>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        let start = self.out.len();
        let result = (|| {
            let count = pairs.len()?;
            let iter = pairs.try_iter()?;
            header(&mut self.out, 2, checked_len(count)?, self.modern, 0);
            self.run(vec![Task::Mapping(iter, count, 1)])
        })();
        if let Err(err) = result {
            self.out.truncate(start);
            return Err(err);
        }
        Ok(self.finish(py))
    }

    fn pack_ext_type<'py>(
        &mut self,
        py: Python<'py>,
        typecode: i64,
        data: &Bound<'py, PyBytes>,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        if !(0..=127).contains(&typecode) {
            return Err(PyValueError::new_err("typecode should be 0-127"));
        }
        self.write_body(5, typecode as i8, data.as_bytes())?;
        Ok(self.finish(py))
    }

    fn reset(&mut self) {
        self.out.clear();
    }

    fn bytes<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.out)
    }

    fn __bytes__<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        self.bytes(py)
    }

    fn getbuffer<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyMemoryView>> {
        // The exported view owns an immutable snapshot, never our mutable Vec.
        PyMemoryView::from(self.bytes(py).as_any())
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.default)
    }

    fn __clear__(&mut self) {
        self.default = None;
    }
}

impl Packer {
    fn finish<'py>(&mut self, py: Python<'py>) -> Option<Bound<'py, PyBytes>> {
        if self.autoreset {
            let data = self.bytes(py);
            self.out.clear();
            Some(data)
        } else {
            None
        }
    }

    fn pack_container_header<'py>(
        &mut self,
        py: Python<'py>,
        kind: u8,
        n: i64,
    ) -> PyResult<Option<Bound<'py, PyBytes>>> {
        if n < 0 {
            let name = if kind == 1 { "array" } else { "map" };
            return Err(PyValueError::new_err(format!(
                "{name} size must be non-negative"
            )));
        }
        let n = u32::try_from(n)
            .map_err(|_| PyValueError::new_err("container size is out of range"))?;
        header(&mut self.out, kind, n, self.modern, 0);
        Ok(self.finish(py))
    }

    fn write_body(&mut self, kind: u8, code: i8, data: &[u8]) -> PyResult<()> {
        let n = checked_len(data.len())?;
        self.out
            .try_reserve(data.len().saturating_add(6))
            .map_err(|_| PyMemoryError::new_err(()))?;
        header(&mut self.out, kind, n, self.modern, code);
        self.out.extend_from_slice(data);
        Ok(())
    }

    fn write_timestamp(&mut self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        let mut data = [0; 12];
        let size = super::timestamp::encode(value, &mut data)?;
        self.write_body(5, -1, &data[..size])
    }

    fn encode(&mut self, obj: &Bound<'_, PyAny>) -> PyResult<()> {
        let options = Options {
            modern: self.modern,
            single: self.single,
            strict: self.strict,
            strict_unicode: self.errors == "strict",
        };
        let start = self.out.len();
        if options.encode(&mut self.out, obj, 0)? {
            return Ok(());
        }
        self.out.truncate(start);
        self.run(vec![Task::Value(obj.clone(), 0)])
    }

    fn accepts<T: pyo3::PyTypeCheck + pyo3::PyTypeInfo>(&self, obj: &Bound<'_, PyAny>) -> bool {
        if self.strict {
            obj.is_exact_instance_of::<T>()
        } else {
            obj.is_instance_of::<T>()
        }
    }

    fn run<'py>(&mut self, mut tasks: Vec<Task<'py>>) -> PyResult<()> {
        while let Some(task) = tasks.pop() {
            match task {
                Task::Value(value, depth) => self.encode_value(value, depth, &mut tasks)?,
                Task::Sequence(mut iter, left, depth) => {
                    if left > 0 {
                        let value = iter.next().transpose()?.ok_or_else(|| {
                            PyValueError::new_err("sequence shortened while packing")
                        })?;
                        tasks.push(Task::Sequence(iter, left - 1, depth));
                        tasks.push(Task::Value(value, depth));
                    } else if iter.next().transpose()?.is_some() {
                        return Err(PyValueError::new_err("sequence grew while packing"));
                    }
                }
                Task::Mapping(mut iter, left, depth) => {
                    if left > 0 {
                        let pair = iter.next().transpose()?.ok_or_else(|| {
                            PyValueError::new_err("mapping shortened while packing")
                        })?;
                        let (key, value) = mapping_pair(pair)?;
                        tasks.push(Task::Mapping(iter, left - 1, depth));
                        tasks.push(Task::Value(value, depth));
                        tasks.push(Task::Value(key, depth));
                    } else if iter.next().transpose()?.is_some() {
                        return Err(PyValueError::new_err("mapping grew while packing"));
                    }
                }
            }
        }
        Ok(())
    }

    fn encode_value<'py>(
        &mut self,
        mut obj: Bound<'py, PyAny>,
        depth: usize,
        tasks: &mut Vec<Task<'py>>,
    ) -> PyResult<()> {
        if depth > MAX_DEPTH {
            return Err(PyValueError::new_err("recursion limit exceeded"));
        }
        let py = obj.py();
        let mut default_used = false;
        loop {
            let mut overflow = false;
            let mut naive_datetime = false;
            if obj.is_none() {
                self.out.push(0xc0);
                return Ok(());
            } else if self.accepts::<PyBool>(&obj) {
                self.out.push(if obj.is_truthy()? { 0xc3 } else { 0xc2 });
                return Ok(());
            } else if self.accepts::<PyInt>(&obj) {
                if let Ok(x) = obj.extract::<i64>() {
                    signed(&mut self.out, x);
                    return Ok(());
                }
                if let Ok(x) = obj.extract::<u64>() {
                    unsigned(&mut self.out, x);
                    return Ok(());
                }
                overflow = true;
            } else if self.accepts::<PyFloat>(&obj) {
                let x = obj.cast::<PyFloat>()?.value();
                if self.single {
                    let y = x as f32;
                    if x.is_finite() && y.is_infinite() {
                        return Err(PyOverflowError::new_err(
                            "float too large to pack with f format",
                        ));
                    }
                    write_number(&mut self.out, 0xca, &y.to_be_bytes());
                } else {
                    write_number(&mut self.out, 0xcb, &x.to_be_bytes());
                }
                return Ok(());
            } else if self.accepts::<PyString>(&obj) {
                let encoded = obj.call_method1("encode", ("utf-8", self.errors.as_str()))?;
                return self.write_body(3, 0, encoded.cast::<PyBytes>()?.as_bytes());
            } else if self.accepts::<PyBytes>(&obj) {
                return self.write_body(4, 0, obj.cast::<PyBytes>()?.as_bytes());
            } else if self.accepts::<PyByteArray>(&obj) || self.accepts::<PyMemoryView>(&obj) {
                let view = PyMemoryView::from(&obj)?;
                if !view.getattr("c_contiguous")?.is_truthy()? {
                    return Err(pyo3::exceptions::PyBufferError::new_err(
                        "packing requires a C-contiguous buffer",
                    ));
                }
                let data = view.call_method0("tobytes")?;
                return self.write_body(4, 0, data.cast::<PyBytes>()?.as_bytes());
            } else {
                let ext = py.import("msgpack.ext")?;
                let timestamp = ext.getattr("Timestamp")?;
                let ext_type = ext.getattr("ExtType")?;
                let matches_type = |cls: &Bound<'py, PyAny>| -> PyResult<bool> {
                    if self.strict {
                        Ok(obj.get_type().is(cls.cast::<PyType>()?))
                    } else {
                        obj.is_instance(cls)
                    }
                };
                if matches_type(&timestamp)? {
                    return self.write_timestamp(&obj);
                } else if matches_type(&ext_type)? {
                    let code = obj.getattr("code")?.extract::<i8>()?;
                    if !(0..=127).contains(&code) {
                        return Err(PyValueError::new_err("typecode should be 0-127"));
                    }
                    let data = obj.getattr("data")?;
                    return self.write_body(5, code, data.cast::<PyBytes>()?.as_bytes());
                } else if self.accepts::<PyList>(&obj)
                    || (!self.strict && obj.is_instance_of::<PyTuple>())
                {
                    let n = obj.len()?;
                    let iter = obj.try_iter()?;
                    header(&mut self.out, 1, checked_len(n)?, self.modern, 0);
                    tasks.push(Task::Sequence(iter, n, depth + 1));
                    return Ok(());
                } else if self.accepts::<PyDict>(&obj)
                    || py
                        .import("builtins")?
                        .getattr("frozendict")
                        .ok()
                        .is_some_and(|cls| matches_type(&cls).unwrap_or(false))
                {
                    let n = obj.len()?;
                    let items = obj.call_method0("items")?;
                    let iter = items.try_iter()?;
                    header(&mut self.out, 2, checked_len(n)?, self.modern, 0);
                    tasks.push(Task::Mapping(iter, n, depth + 1));
                    return Ok(());
                } else if self.datetime
                    && matches_type(&py.import("datetime")?.getattr("datetime")?)?
                {
                    if obj.getattr("tzinfo")?.is_none() {
                        naive_datetime = true;
                    } else {
                        let ts = timestamp.call_method1("from_datetime", (&obj,))?;
                        return self.write_timestamp(&ts);
                    }
                }
            }
            if !default_used {
                if let Some(default) = &self.default {
                    obj = default.bind(py).call1((&obj,))?;
                    default_used = true;
                    continue;
                }
            }
            if overflow {
                return Err(PyOverflowError::new_err("Integer value out of range"));
            }
            if naive_datetime {
                return Err(PyValueError::new_err(
                    "Cannot serialize datetime where tzinfo=None",
                ));
            }
            return Err(PyTypeError::new_err(format!(
                "Cannot serialize {}",
                obj.get_type().name()?
            )));
        }
    }
}

fn mapping_pair(pair: Bound<'_, PyAny>) -> PyResult<(Bound<'_, PyAny>, Bound<'_, PyAny>)> {
    if let Ok(pair) = pair.cast_exact::<PyTuple>() {
        if pair.len() == 2 {
            return Ok((pair.get_item(0)?, pair.get_item(1)?));
        }
        return Err(PyValueError::new_err(
            "map pair must contain exactly two items",
        ));
    }
    let mut iter = pair.try_iter()?;
    let key = iter
        .next()
        .transpose()?
        .ok_or_else(|| PyValueError::new_err("map pair must contain exactly two items"))?;
    let value = iter
        .next()
        .transpose()?
        .ok_or_else(|| PyValueError::new_err("map pair must contain exactly two items"))?;
    if iter.next().transpose()?.is_some() {
        return Err(PyValueError::new_err(
            "map pair must contain exactly two items",
        ));
    }
    Ok((key, value))
}
