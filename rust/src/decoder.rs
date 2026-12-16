//! All positions are relative to the current object. Partial frames own their
//! Python values and never retain a slice of the input.
use super::{parse, Header, ReadError, MAX_DEPTH};
use pyo3::exceptions::{PyMemoryError, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PyMemoryView, PyString, PyTuple, PyType};
use pyo3::{PyTraverseError, PyVisit};

const DEFAULT_BUFFER: usize = 100 * 1024 * 1024;

fn error(py: Python<'_>, name: &str) -> PyErr {
    match py
        .import("msgpack.exceptions")
        .and_then(|m| m.getattr(name))
        .and_then(|cls| cls.call0())
    {
        Ok(value) => PyErr::from_value(value),
        Err(err) => err,
    }
}

fn hook(value: Bound<'_, PyAny>, name: &str, allow_none: bool) -> PyResult<Option<Py<PyAny>>> {
    if allow_none && value.is_none() {
        return Ok(None);
    }
    if !value.is_callable() {
        return Err(PyTypeError::new_err(format!("{name} must be callable")));
    }
    Ok(Some(value.unbind()))
}

struct Config {
    raw: bool,
    use_list: bool,
    strict_map_key: bool,
    timestamp: u8,
    errors: String,
    list_hook: Option<Py<PyAny>>,
    object_hook: Option<Py<PyAny>>,
    pairs_hook: Option<Py<PyAny>>,
    ext_hook: Option<Py<PyAny>>,
    limits: [isize; 5],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            raw: false,
            use_list: true,
            strict_map_key: true,
            timestamp: 0,
            errors: "strict".into(),
            list_hook: None,
            object_hook: None,
            pairs_hook: None,
            ext_hook: None,
            limits: [-1; 5],
        }
    }
}

impl Config {
    fn defer_callbacks(&self) -> bool {
        self.object_hook.is_some()
            || self.pairs_hook.is_some()
            || self.list_hook.is_some()
            || self.ext_hook.is_some()
            || self.errors != "strict"
    }

    fn visit(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.list_hook)?;
        visit.call(&self.object_hook)?;
        visit.call(&self.pairs_hook)?;
        visit.call(&self.ext_hook)
    }

    fn length(&self, marker: Header) -> PyResult<usize> {
        let (n, i, name, body) = match marker {
            Header::Str(n) => (n, 0, "max_str_len", true),
            Header::Bin(n) => (n, 1, "max_bin_len", true),
            Header::Array(n) => (n, 2, "max_array_len", false),
            Header::Map(n) => (n, 3, "max_map_len", false),
            Header::Ext(n, _) => (n, 4, "max_ext_len", true),
            _ => return Ok(0),
        };
        let limit = self.limits[i];
        if limit < 0 || u64::from(n) > limit as u64 {
            return Err(PyValueError::new_err(format!(
                "{n} exceeds {name}({limit})"
            )));
        }
        Ok(if body { n as usize } else { 0 })
    }

    fn ext(&self, py: Python<'_>, code: i8, body: &[u8]) -> PyResult<Py<PyAny>> {
        let value = if code == -1 {
            let (seconds, nanos) = super::timestamp::decode(body)?;
            match self.timestamp {
                1 => (seconds as f64 + f64::from(nanos) / 1e9)
                    .into_pyobject(py)?
                    .into_any(),
                2 => (i128::from(seconds) * 1_000_000_000 + i128::from(nanos))
                    .into_pyobject(py)?
                    .into_any(),
                mode => {
                    let ts = py
                        .import("msgpack.ext")?
                        .getattr("Timestamp")?
                        .call1((seconds, nanos))?;
                    if mode == 3 {
                        ts.call_method0("to_datetime")?
                    } else {
                        ts
                    }
                }
            }
        } else {
            let body = PyBytes::new(py, body);
            if let Some(callback) = &self.ext_hook {
                callback.bind(py).call1((code, body))?
            } else {
                py.import("msgpack.ext")?
                    .getattr("ExtType")?
                    .call1((code, body))?
            }
        };
        Ok(value.unbind())
    }
}

enum Contents {
    Array(Py<PyList>),
    Map(Py<PyDict>, Option<Py<PyAny>>),
    Pairs(Py<PyList>, Option<Py<PyAny>>),
    Scan,
}

impl Contents {
    fn finish(self, py: Python<'_>, conf: &Config) -> PyResult<Option<Py<PyAny>>> {
        Ok(Some(match self {
            Self::Scan => return Ok(None),
            Self::Array(list) => {
                if let Some(hook) = &conf.list_hook {
                    let value = hook.bind(py).call1((list,))?;
                    if conf.use_list {
                        value.unbind()
                    } else {
                        py.get_type::<PyTuple>()
                            .call1((value,))?
                            .into_any()
                            .unbind()
                    }
                } else if conf.use_list {
                    list.into_any()
                } else {
                    list.bind(py).to_tuple().into_any().unbind()
                }
            }
            Self::Map(dict, _) => {
                if let Some(hook) = &conf.object_hook {
                    hook.bind(py).call1((dict,))?.unbind()
                } else {
                    dict.into_any()
                }
            }
            Self::Pairs(pairs, _) => conf
                .pairs_hook
                .as_ref()
                .ok_or_else(|| PyRuntimeError::new_err("missing pairs hook"))?
                .bind(py)
                .call1((pairs,))?
                .unbind(),
        }))
    }

    fn visit(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        match self {
            Self::Array(x) => visit.call(x),
            Self::Map(x, key) => {
                visit.call(x)?;
                visit.call(key)
            }
            Self::Pairs(x, key) => {
                visit.call(x)?;
                visit.call(key)
            }
            Self::Scan => Ok(()),
        }
    }
}

struct Frame {
    remaining: u64,
    contents: Contents,
}

enum Progress {
    More(usize),
    Done(usize, Option<Py<PyAny>>),
}

#[derive(Default)]
struct Decoder {
    offset: usize,
    frames: Vec<Frame>,
}

fn check_key(py: Python<'_>, conf: &Config, value: &Py<PyAny>) -> PyResult<()> {
    let value = value.bind(py);
    if conf.strict_map_key
        && !value.is_exact_instance_of::<PyString>()
        && !value.is_exact_instance_of::<PyBytes>()
    {
        return Err(PyValueError::new_err(format!(
            "{} is not allowed for map key",
            value.get_type().repr()?
        )));
    }
    Ok(())
}

impl Decoder {
    fn reset(&mut self) {
        self.offset = 0;
        self.frames.clear();
    }

    fn advance(
        &mut self,
        py: Python<'_>,
        src: &[u8],
        conf: &Config,
        scan: bool,
    ) -> PyResult<Progress> {
        loop {
            let (width, marker) = match parse(&src[self.offset..]) {
                Ok(value) => value,
                Err(ReadError::Reserved) => return Err(error(py, "FormatError")),
                Err(ReadError::Need(size)) => {
                    return Ok(Progress::More(self.offset.saturating_add(size)))
                }
            };
            let len = conf.length(marker)?;
            let start = self.offset + width;
            let end = start
                .checked_add(len)
                .ok_or_else(|| PyValueError::new_err("MessagePack item is too large"))?;
            let Some(body) = src.get(start..end) else {
                return Ok(Progress::More(end));
            };
            self.offset = end;
            let mut value = match marker {
                Header::Array(n) | Header::Map(n) => {
                    if self.frames.len() >= MAX_DEPTH {
                        return Err(error(py, "StackError"));
                    }
                    let map = matches!(marker, Header::Map(_));
                    let contents = if scan {
                        Contents::Scan
                    } else if !map {
                        Contents::Array(PyList::empty(py).unbind())
                    } else if conf.pairs_hook.is_some() {
                        Contents::Pairs(PyList::empty(py).unbind(), None)
                    } else {
                        Contents::Map(PyDict::new(py).unbind(), None)
                    };
                    if n != 0 {
                        self.frames
                            .try_reserve(1)
                            .map_err(|_| PyMemoryError::new_err(()))?;
                        self.frames.push(Frame {
                            remaining: u64::from(n) * if map { 2 } else { 1 },
                            contents,
                        });
                        continue;
                    }
                    contents.finish(py, conf)?
                }
                _ if scan => None,
                Header::Nil => Some(py.None()),
                Header::Bool(v) => Some(v.into_pyobject(py)?.to_owned().into_any().unbind()),
                Header::Unsigned(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Signed(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Float(v) => Some(v.into_pyobject(py)?.into_any().unbind()),
                Header::Bin(_) => Some(PyBytes::new(py, body).into_any().unbind()),
                Header::Str(_) if conf.raw => Some(PyBytes::new(py, body).into_any().unbind()),
                Header::Str(_) => {
                    let key = matches!(
                        self.frames.last().map(|f| &f.contents),
                        Some(Contents::Map(_, None))
                    );
                    let decoded = if key && conf.errors == "strict" {
                        if let Ok(s) = std::str::from_utf8(body) {
                            PyString::intern(py, s).into_any()
                        } else {
                            PyBytes::new(py, body).call_method1("decode", ("utf-8", "strict"))?
                        }
                    } else if conf.errors == "strict" {
                        // CPython checks UTF-8 as it constructs the Python str.
                        PyString::from_bytes(py, body)?.into_any()
                    } else {
                        let s = PyBytes::new(py, body)
                            .call_method1("decode", ("utf-8", conf.errors.as_str()))?;
                        if key {
                            py.import("sys")?.call_method1("intern", (s,))?
                        } else {
                            s
                        }
                    };
                    Some(decoded.unbind())
                }
                Header::Ext(_, code) => Some(conf.ext(py, code, body)?),
            };
            loop {
                let Some(frame) = self.frames.last_mut() else {
                    return Ok(Progress::Done(self.offset, value));
                };
                match (&mut frame.contents, value.take()) {
                    (Contents::Scan, None) => {}
                    (Contents::Array(list), Some(value)) => list.bind(py).append(value)?,
                    (Contents::Map(dict, pending), Some(value)) => {
                        if let Some(key) = pending.take() {
                            dict.bind(py).set_item(key, value)?;
                        } else {
                            check_key(py, conf, &value)?;
                            *pending = Some(value);
                        }
                    }
                    (Contents::Pairs(list, pending), Some(value)) => {
                        if let Some(key) = pending.take() {
                            list.bind(py).append((key, value))?;
                        } else {
                            check_key(py, conf, &value)?;
                            *pending = Some(value);
                        }
                    }
                    _ => return Err(PyRuntimeError::new_err("inconsistent decoder state")),
                }
                frame.remaining -= 1;
                if frame.remaining != 0 {
                    break;
                }
                if let Some(frame) = self.frames.pop() {
                    value = frame.contents.finish(py, conf)?;
                }
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Operation {
    Unpack,
    Skip,
}

#[pyclass(module = "msgpack._rmsgpack", subclass)]
pub(super) struct Unpacker {
    buf: Vec<u8>,
    start: usize,
    total: u64,
    file: Option<Py<PyAny>>,
    cap: usize,
    read_size: usize,
    config: Config,
    decoder: Decoder,
    active: Option<Operation>,
}

#[pymethods]
impl Unpacker {
    #[new]
    #[pyo3(signature=(file_like=None, **kwargs))]
    fn new(
        file_like: Option<Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        Self::configure(file_like, kwargs, None)
    }

    #[pyo3(signature=(file_like=None, **kwargs))]
    fn __init__(
        &mut self,
        file_like: Option<Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        let configured = Self::configure(file_like, kwargs, None)?;
        *self = configured;
        Ok(())
    }

    fn feed(&mut self, input: &Bound<'_, PyAny>) -> PyResult<()> {
        if self.file.is_some() {
            return Err(pyo3::exceptions::PyAssertionError::new_err(
                "cannot feed a file-backed Unpacker",
            ));
        }
        if let Ok(data) = input.cast_exact::<PyBytes>() {
            return self.append(input.py(), data.as_bytes());
        }
        let view = checked_view(input)?;
        self.check_capacity(input.py(), view.getattr("nbytes")?.extract()?)?;
        let bytes = view.call_method0("tobytes")?;
        self.append(input.py(), bytes.cast::<PyBytes>()?.as_bytes())
    }

    fn unpack(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.process(py, Operation::Unpack)?
            .ok_or_else(|| error(py, "OutOfData"))
    }

    fn skip(&mut self, py: Python<'_>) -> PyResult<()> {
        self.process(py, Operation::Skip)?;
        Ok(())
    }

    fn read_array_header(&mut self, py: Python<'_>) -> PyResult<u32> {
        self.read_header(py, false)
    }

    fn read_map_header(&mut self, py: Python<'_>) -> PyResult<u32> {
        self.read_header(py, true)
    }

    fn read_bytes<'py>(&mut self, py: Python<'py>, n: isize) -> PyResult<Bound<'py, PyBytes>> {
        self.idle()?;
        if n < 0 {
            return Err(PyValueError::new_err("n must be non-negative"));
        }
        let mut remain = n as usize;
        let mut out = Vec::new();
        while remain > 0 {
            if self.available() == 0 && !self.refill(py, remain.min(self.cap))? {
                break;
            }
            let count = remain.min(self.available());
            out.try_reserve(count)
                .map_err(|_| PyMemoryError::new_err(()))?;
            out.extend_from_slice(&self.buf[self.start..self.start + count]);
            self.consume(count);
            remain -= count;
        }
        Ok(PyBytes::new(py, &out))
    }

    fn tell(&self) -> u64 {
        self.total
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&mut self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        self.process(py, Operation::Unpack)
    }

    fn next(&mut self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.__next__(py)?
            .ok_or_else(|| pyo3::exceptions::PyStopIteration::new_err(()))
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.file)?;
        self.config.visit(&visit)?;
        for frame in &self.decoder.frames {
            frame.contents.visit(&visit)?;
        }
        Ok(())
    }

    fn __clear__(&mut self) {
        self.file = None;
        self.config.list_hook = None;
        self.config.object_hook = None;
        self.config.pairs_hook = None;
        self.config.ext_hook = None;
        self.decoder.reset();
        self.active = None;
    }
}

fn checked_view<'py>(input: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyMemoryView>> {
    let view = PyMemoryView::from(input)?;
    if view.getattr("itemsize")?.extract::<usize>()? != 1 {
        return Err(pyo3::exceptions::PyBufferError::new_err(
            "cannot unpack from multi-byte object",
        ));
    }
    if view.getattr("f_contiguous")?.is_truthy()? && !view.getattr("c_contiguous")?.is_truthy()? {
        return Err(PyTypeError::new_err(
            "cannot unpack a Fortran-contiguous buffer that is not C-contiguous",
        ));
    }
    Ok(view)
}

impl Unpacker {
    fn configure(
        file_like: Option<Bound<'_, PyAny>>,
        kwargs: Option<&Bound<'_, PyDict>>,
        single_size: Option<usize>,
    ) -> PyResult<Self> {
        if let Some(file) = file_like.as_ref() {
            if !file.getattr("read").is_ok_and(|x| x.is_callable()) {
                return Err(PyTypeError::new_err("file_like.read must be callable"));
            }
        }
        let mut config = Config::default();
        let mut cap = single_size.unwrap_or(DEFAULT_BUFFER).max(1);
        let mut read_size = 0;
        if let Some(kwargs) = kwargs {
            for (key, value) in kwargs.iter() {
                match key.cast::<PyString>()?.to_str()? {
                    "raw" => config.raw = value.is_truthy()?,
                    "use_list" => config.use_list = value.is_truthy()?,
                    "strict_map_key" => config.strict_map_key = value.is_truthy()?,
                    "timestamp" => {
                        let v: i32 = value.extract()?;
                        if !(0..=3).contains(&v) {
                            return Err(PyValueError::new_err("timestamp must be 0..3"));
                        }
                        config.timestamp = v as u8;
                    }
                    "unicode_errors" => {
                        if !value.is_none() {
                            config.errors = value.extract()?;
                        }
                    }
                    "list_hook" => config.list_hook = hook(value, "list_hook", true)?,
                    "object_hook" => config.object_hook = hook(value, "object_hook", true)?,
                    "object_pairs_hook" => {
                        config.pairs_hook = hook(value, "object_pairs_hook", true)?
                    }
                    "ext_hook" => config.ext_hook = hook(value, "ext_hook", false)?,
                    "max_str_len" => config.limits[0] = value.extract()?,
                    "max_bin_len" => config.limits[1] = value.extract()?,
                    "max_array_len" => config.limits[2] = value.extract()?,
                    "max_map_len" => config.limits[3] = value.extract()?,
                    "max_ext_len" => config.limits[4] = value.extract()?,
                    "max_buffer_size" if single_size.is_none() => {
                        cap = value.extract()?;
                        if cap == 0 {
                            cap = i32::MAX as usize;
                        }
                    }
                    "read_size" => read_size = value.extract()?,
                    name => {
                        return Err(PyTypeError::new_err(format!(
                            "unexpected keyword argument '{name}'"
                        )))
                    }
                }
            }
        }
        if config.object_hook.is_some() && config.pairs_hook.is_some() {
            return Err(PyTypeError::new_err(
                "object_hook and object_pairs_hook are mutually exclusive",
            ));
        }
        if read_size > cap {
            return Err(PyValueError::new_err(
                "read_size must be smaller than max_buffer_size",
            ));
        }
        if read_size == 0 {
            read_size = cap.min(16 * 1024);
        }
        let limit = cap.min(isize::MAX as usize) as isize;
        for (i, value) in config.limits.iter_mut().enumerate() {
            if *value == -1 {
                *value = if i == 3 { limit / 2 } else { limit };
            }
        }
        Ok(Self {
            config,
            buf: Vec::new(),
            start: 0,
            total: 0,
            file: file_like.map(Bound::unbind),
            cap,
            read_size,
            decoder: Decoder::default(),
            active: None,
        })
    }

    fn idle(&self) -> PyResult<()> {
        if self.active.is_some() {
            return Err(PyValueError::new_err(
                "Cannot switch unpacking methods while an object is incomplete",
            ));
        }
        Ok(())
    }

    fn available(&self) -> usize {
        self.buf.len() - self.start
    }

    fn check_capacity(&self, py: Python<'_>, extra: usize) -> PyResult<()> {
        if extra > self.cap.saturating_sub(self.available()) {
            return Err(error(py, "BufferFull"));
        }
        Ok(())
    }

    fn compact(&mut self) {
        let kept = self.available();
        self.buf.copy_within(self.start.., 0);
        self.buf.truncate(kept);
        self.start = 0;
    }

    fn append(&mut self, py: Python<'_>, data: &[u8]) -> PyResult<()> {
        self.check_capacity(py, data.len())?;
        if self.start != 0
            && (self.start == self.buf.len()
                || self.start >= 8192
                || data.len() > self.cap.saturating_sub(self.buf.len()))
        {
            self.compact();
        }
        self.buf
            .try_reserve(data.len())
            .map_err(|_| PyMemoryError::new_err(()))?;
        self.buf.extend_from_slice(data);
        Ok(())
    }

    fn consume(&mut self, n: usize) {
        self.start += n;
        self.total = self.total.saturating_add(n as u64);
        if self.start == self.buf.len() {
            self.buf.clear();
            self.start = 0;
        }
    }

    fn refill(&mut self, py: Python<'_>, need: usize) -> PyResult<bool> {
        let Some(file) = self.file.as_ref() else {
            return Ok(false);
        };
        if need > self.cap {
            return Err(error(py, "BufferFull"));
        }
        let room = self.cap - self.available();
        if room == 0 {
            return Err(error(py, "BufferFull"));
        }
        let size = self
            .read_size
            .max(need.saturating_sub(self.available()))
            .min(room);
        let data = file.bind(py).call_method1("read", (size,))?;
        let data = data
            .cast::<PyBytes>()
            .map_err(|_| PyTypeError::new_err("file_like.read() must return bytes"))?;
        if data.as_bytes().is_empty() {
            return Ok(false);
        }
        self.append(py, data.as_bytes())?;
        Ok(true)
    }

    fn process(&mut self, py: Python<'_>, op: Operation) -> PyResult<Option<Py<PyAny>>> {
        if self.active.is_some_and(|x| x != op) {
            self.idle()?;
        }
        let scan = op == Operation::Skip || self.config.defer_callbacks();
        loop {
            let available = self.available();
            if available != 0 {
                self.active = Some(op);
            }
            match self
                .decoder
                .advance(py, &self.buf[self.start..], &self.config, scan)
            {
                Ok(Progress::More(need)) => {
                    if !self.refill(py, need)? {
                        // A successful skip also has no value, so report an
                        // incomplete skip as an error without resetting state.
                        return if op == Operation::Skip {
                            Err(error(py, "OutOfData"))
                        } else {
                            Ok(None)
                        };
                    }
                }
                Ok(Progress::Done(n, item)) => {
                    self.decoder.reset();
                    self.active = None;
                    let result = if scan && op == Operation::Unpack {
                        decode_one(py, &self.buf[self.start..self.start + n], &self.config)
                            .map(|(_, value)| Some(value))
                    } else {
                        Ok(item)
                    };
                    // A complete object is consumed even if a callback raises.
                    self.consume(n);
                    return result;
                }
                Err(err) => {
                    let n = self.decoder.offset;
                    self.decoder.reset();
                    self.active = None;
                    self.consume(n);
                    return Err(err);
                }
            }
        }
    }

    fn read_header(&mut self, py: Python<'_>, map: bool) -> PyResult<u32> {
        self.idle()?;
        loop {
            match parse(&self.buf[self.start..]) {
                Ok((width, marker)) => {
                    let n = match marker {
                        Header::Array(n) if !map => n,
                        Header::Map(n) if map => n,
                        _ => {
                            return Err(PyValueError::new_err(if map {
                                "Expected map"
                            } else {
                                "Expected array"
                            }))
                        }
                    };
                    self.config.length(marker)?;
                    self.consume(width);
                    return Ok(n);
                }
                Err(ReadError::Reserved) => return Err(error(py, "FormatError")),
                Err(ReadError::Need(need)) => {
                    if !self.refill(py, need)? {
                        return Err(error(py, "OutOfData"));
                    }
                }
            }
        }
    }
}

fn decode_one(py: Python<'_>, data: &[u8], conf: &Config) -> PyResult<(usize, Py<PyAny>)> {
    match Decoder::default().advance(py, data, conf, false)? {
        Progress::Done(n, Some(value)) => Ok((n, value)),
        _ => Err(PyValueError::new_err("Unpack failed: incomplete input")),
    }
}

// The bounded recursive path avoids allocating traversal frames for the
// common one-shot builtin case. The iterative Rust decoder handles options,
// extension values, errors and nesting beyond this fast path's depth.
fn decode_builtin<'py>(
    py: Python<'py>,
    src: &mut &'_ [u8],
    depth: u8,
    key: bool,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    use Header::*;
    if depth >= 128 {
        return Ok(None);
    }
    let Ok((width, marker)) = parse(src) else {
        return Ok(None);
    };
    *src = &src[width..];
    if key && !matches!(marker, Str(_) | Bin(_)) {
        return Ok(None);
    }
    let value = match marker {
        Nil => py.None().into_bound(py),
        Bool(v) => v.into_pyobject(py)?.to_owned().into_any(),
        Unsigned(v) => v.into_pyobject(py)?.into_any(),
        Signed(v) => v.into_pyobject(py)?.into_any(),
        Float(v) => v.into_pyobject(py)?.into_any(),
        Str(n) | Bin(n) => {
            let Some((data, rest)) = src.split_at_checked(n as usize) else {
                return Ok(None);
            };
            *src = rest;
            if matches!(marker, Bin(_)) {
                PyBytes::new(py, data).into_any()
            } else {
                if key {
                    let Ok(text) = std::str::from_utf8(data) else {
                        return Ok(None);
                    };
                    PyString::intern(py, text).into_any()
                } else {
                    PyString::from_bytes(py, data)?.into_any()
                }
            }
        }
        Array(n) => {
            if n as usize > src.len() {
                return Ok(None);
            }
            let list = PyList::empty(py);
            for _ in 0..n {
                let Some(item) = decode_builtin(py, src, depth + 1, false)? else {
                    return Ok(None);
                };
                list.append(item)?;
            }
            list.into_any()
        }
        Map(n) => {
            if n as usize > src.len() / 2 {
                return Ok(None);
            }
            let dict = PyDict::new(py);
            for _ in 0..n {
                let Some(key) = decode_builtin(py, src, depth + 1, true)? else {
                    return Ok(None);
                };
                let Some(value) = decode_builtin(py, src, depth + 1, false)? else {
                    return Ok(None);
                };
                dict.set_item(key, value)?;
            }
            dict.into_any()
        }
        Ext(..) => return Ok(None),
    };
    Ok(Some(value))
}

#[pyfunction]
#[pyo3(signature=(packed, **kwargs))]
pub(super) fn unpackb(
    py: Python<'_>,
    packed: &Bound<'_, PyAny>,
    kwargs: Option<&Bound<'_, PyDict>>,
) -> PyResult<Py<PyAny>> {
    let owned;
    let data = if let Ok(bytes) = packed.cast_exact::<PyBytes>() {
        bytes.as_bytes()
    } else {
        let view = checked_view(packed)?;
        owned = view.call_method0("tobytes")?;
        owned.cast::<PyBytes>()?.as_bytes()
    };
    if kwargs.is_none_or(|kw| kw.is_empty()) {
        let mut rest = data;
        if let Some(value) = decode_builtin(py, &mut rest, 0, false)? {
            if rest.is_empty() {
                return Ok(value.unbind());
            }
        }
    }
    let parser = Unpacker::configure(None, kwargs, Some(data.len()))?;
    let (n, value) = decode_one(py, data, &parser.config)?;
    if n == data.len() {
        return Ok(value);
    }
    let cls = py.import("msgpack.exceptions")?.getattr("ExtraData")?;
    Err(PyErr::from_value(
        cls.cast::<PyType>()?
            .call1((value, PyBytes::new(py, &data[n..])))?,
    ))
}
