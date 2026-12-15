//! Resumable decoder for ordinary MessagePack objects.
//!
//! The caller supplies the next immutable window at `offset`. Nothing in
//! the state borrows input. In scan mode we only keep container counts;
//! Python decodes the completed object once for non-default options/hooks.
use super::{parse, Header, ReadError};
use pyo3::exceptions::{PyMemoryError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyString};

pyo3::create_exception!(_rmsgpack, StreamStackError, PyValueError);
pyo3::create_exception!(_rmsgpack, StreamFormatError, PyValueError);

const MAX_DEPTH: usize = 1024;

enum Contents {
    List(Py<PyList>),
    Map(Py<PyDict>, Option<Py<PyAny>>),
    Scan,
}

struct Frame {
    remaining: u64,
    contents: Contents,
}

#[pyclass(module = "msgpack._rmsgpack")]
pub(super) struct StreamState {
    #[pyo3(get)]
    offset: usize,
    #[pyo3(get)]
    started: bool,
    #[pyo3(get)]
    error_offset: usize,
    frames: Vec<Frame>,
    scan: bool,
    initial_scan: bool,
    // String, binary, array, map, ext, respectively.
    limits: [isize; 5],
}

// A completed value is wrapped in Some even when it is Python None.
// A completed scan has no value; the caller decodes its retained input.
type Progress = (usize, usize, bool, Option<Py<PyAny>>);

#[pymethods]
impl StreamState {
    #[new]
    fn new(scan: bool, limits: [isize; 5]) -> Self {
        Self {
            offset: 0,
            started: false,
            error_offset: 0,
            frames: Vec::new(),
            scan,
            initial_scan: scan,
            limits,
        }
    }

    fn reset(&mut self) {
        self.offset = 0;
        self.started = false;
        self.error_offset = 0;
        self.frames.clear();
        self.scan = self.initial_scan;
    }

    // (object length or 0, bytes required at offset, constructed?, value)
    fn advance(&mut self, py: Python<'_>, input: &Bound<'_, PyBytes>) -> PyResult<Progress> {
        let result = self.advance_inner(py, input.as_bytes());
        if result.is_err() {
            let consumed = self.offset;
            self.reset();
            self.error_offset = consumed;
        } else if matches!(&result, Ok((n, _, _, _)) if *n != 0) {
            self.reset();
        }
        result
    }
}

impl StreamState {
    fn advance_inner(&mut self, py: Python<'_>, mut src: &[u8]) -> PyResult<Progress> {
        self.started |= !src.is_empty();
        loop {
            let (width, tag) = match parse(src) {
                Ok(token) => token,
                Err(ReadError::Need(n)) => return Ok((0, n, false, None)),
                Err(ReadError::Reserved) => {
                    return Err(StreamFormatError::new_err("Unknown header: 0xc1"));
                }
            };
            let length = match tag {
                Header::Str(n) => self.check_length(n, 0, "max_str_len")?,
                Header::Bin(n) => self.check_length(n, 1, "max_bin_len")?,
                Header::Ext(n, _) => self.check_length(n, 4, "max_ext_len")?,
                Header::Array(n) => {
                    self.check_length(n, 2, "max_array_len")?;
                    0
                }
                Header::Map(n) => {
                    self.check_length(n, 3, "max_map_len")?;
                    0
                }
                _ => 0,
            };
            let end = width
                .checked_add(length)
                .ok_or_else(|| PyValueError::new_err("MessagePack item is too large"))?;
            let Some((item, rest)) = src.split_at_checked(end) else {
                return Ok((0, end, false, None));
            };
            src = rest;
            self.offset = self
                .offset
                .checked_add(end)
                .ok_or_else(|| PyValueError::new_err("MessagePack item is too large"))?;

            let key = matches!(
                self.frames.last().map(|frame| &frame.contents),
                Some(Contents::Map(_, None))
            );
            if key && !matches!(tag, Header::Str(_) | Header::Bin(_)) {
                let name = match tag {
                    Header::Nil => "NoneType",
                    Header::Bool(_) => "bool",
                    Header::Unsigned(_) | Header::Signed(_) => "int",
                    Header::Float(_) => "float",
                    Header::Array(_) => "list",
                    Header::Map(_) => "dict",
                    Header::Ext(_, -1) => "msgpack.ext.Timestamp",
                    Header::Ext(..) => "msgpack.ext.ExtType",
                    _ => unreachable!("byte and string keys were accepted"),
                };
                return Err(PyValueError::new_err(format!(
                    "<class '{name}'> is not allowed for map key"
                )));
            }
            let item = match tag {
                Header::Array(n) | Header::Map(n) => {
                    if self.frames.len() >= MAX_DEPTH {
                        return Err(StreamStackError::new_err("MessagePack object is too deeply nested"));
                    }
                    let map = matches!(tag, Header::Map(_));
                    let contents = if self.scan {
                        Contents::Scan
                    } else if map {
                        Contents::Map(PyDict::new(py).unbind(), None)
                    } else {
                        Contents::List(PyList::empty(py).unbind())
                    };
                    if n != 0 {
                        self.frames.try_reserve(1).map_err(|_| PyMemoryError::new_err(()))?;
                        self.frames.push(Frame {
                            remaining: u64::from(n) * if map { 2 } else { 1 },
                            contents,
                        });
                        continue;
                    }
                    contents.finish()
                }
                Header::Ext(..) => {
                    // Run ExtType/Timestamp handling in Python once the whole
                    // object is present. No callback is run during scanning.
                    self.scan_only();
                    None
                }
                _ if self.scan => None,
                Header::Nil => Some(py.None()),
                Header::Bool(v) => Some(v.into_pyobject(py)?.to_owned().into_any().unbind()),
                Header::Unsigned(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Signed(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Float(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Bin(_) => Some(PyBytes::new(py, &item[width..]).into_any().unbind()),
                Header::Str(_) => {
                    match std::str::from_utf8(&item[width..]) {
                        Ok(text) if key => Some(PyString::intern(py, text).into_any().unbind()),
                        Ok(text) => Some(PyString::new(py, text).into_any().unbind()),
                        Err(_) => Some(
                            PyBytes::new(py, &item[width..])
                                .call_method1("decode", ("utf-8", "strict"))?
                                .unbind(),
                        ),
                    }
                }
            };
            if let Some(done) = self.accept(py, item)? {
                return Ok((self.offset, 0, !self.scan, done));
            }
        }
    }

    fn check_length(&self, n: u32, idx: usize, name: &str) -> PyResult<usize> {
        let limit = self.limits[idx];
        if limit < 0 || u64::from(n) > limit as u64 {
            return Err(PyValueError::new_err(format!("{n} exceeds {name}({limit})")));
        }
        Ok(n as usize)
    }

    fn scan_only(&mut self) {
        if !self.scan {
            self.scan = true;
            for frame in &mut self.frames {
                frame.contents = Contents::Scan;
            }
        }
    }

    // Outer None means more items are needed; inner None is scan mode.
    fn accept(
        &mut self,
        py: Python<'_>,
        mut value: Option<Py<PyAny>>,
    ) -> PyResult<Option<Option<Py<PyAny>>>> {
        while let Some(frame) = self.frames.last_mut() {
            match (&mut frame.contents, value.take()) {
                (Contents::List(list), Some(value)) => list.bind(py).append(value)?,
                (Contents::Map(map, key), Some(value)) => {
                    if let Some(key) = key.take() {
                        map.bind(py).set_item(key, value)?;
                    } else {
                        *key = Some(value);
                    }
                }
                (Contents::Scan, None) => {}
                _ => return Err(PyValueError::new_err("inconsistent decoder state")),
            }
            frame.remaining -= 1;
            if frame.remaining != 0 {
                return Ok(None);
            }
            if let Some(frame) = self.frames.pop() {
                value = frame.contents.finish();
            }
        }
        Ok(Some(value))
    }
}

impl Contents {
    fn finish(self) -> Option<Py<PyAny>> {
        match self {
            Contents::List(v) => Some(v.into_any()),
            Contents::Map(v, _) => Some(v.into_any()),
            Contents::Scan => None,
        }
    }
}
