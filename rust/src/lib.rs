//! Experimental MessagePack wire codec for the existing Python API.
mod decoder;
mod packer;
mod timestamp;

const MAX_DEPTH: usize = 1024;

use pyo3::exceptions::{PyOverflowError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};

#[derive(Clone, Copy)]
enum Header {
    Nil,
    Bool(bool),
    Unsigned(u64),
    Signed(i64),
    Float(f64),
    Array(u32),
    Map(u32),
    Str(u32),
    Bin(u32),
    Ext(u32, i8),
}

enum ReadError {
    Need(usize),
    Reserved,
}

fn take<const N: usize>(src: &[u8], offset: usize) -> Result<[u8; N], ReadError> {
    let mut result = [0; N];
    result.copy_from_slice(
        src.get(offset..offset + N)
            .ok_or(ReadError::Need(offset + N))?,
    );
    Ok(result)
}

fn parse(src: &[u8]) -> Result<(usize, Header), ReadError> {
    use Header::*;
    let [tag] = take(src, 0)?;
    macro_rules! number {
        ($t:ty) => {
            <$t>::from_be_bytes(take(src, 1)?)
        };
    }
    Ok(match tag {
        0x00..=0x7f => (1, Unsigned(tag.into())),
        0x80..=0x8f => (1, Map((tag & 15).into())),
        0x90..=0x9f => (1, Array((tag & 15).into())),
        0xa0..=0xbf => (1, Str((tag & 31).into())),
        0xc0 => (1, Nil),
        0xc1 => return Err(ReadError::Reserved),
        0xc2..=0xc3 => (1, Bool(tag == 0xc3)),
        0xc4 => (2, Bin(number!(u8).into())),
        0xc5 => (3, Bin(number!(u16).into())),
        0xc6 => (5, Bin(number!(u32))),
        0xc7 => {
            let [n, code] = take(src, 1)?;
            (3, Ext(n.into(), code as i8))
        }
        0xc8 => {
            let [a, b, code] = take(src, 1)?;
            (4, Ext(u16::from_be_bytes([a, b]).into(), code as i8))
        }
        0xc9 => {
            let [a, b, c, d, code] = take(src, 1)?;
            (6, Ext(u32::from_be_bytes([a, b, c, d]), code as i8))
        }
        0xca => (5, Float(number!(f32).into())),
        0xcb => (9, Float(number!(f64))),
        0xcc => (2, Unsigned(number!(u8).into())),
        0xcd => (3, Unsigned(number!(u16).into())),
        0xce => (5, Unsigned(number!(u32).into())),
        0xcf => (9, Unsigned(number!(u64))),
        0xd0 => (2, Signed(number!(i8).into())),
        0xd1 => (3, Signed(number!(i16).into())),
        0xd2 => (5, Signed(number!(i32).into())),
        0xd3 => (9, Signed(number!(i64))),
        0xd4..=0xd8 => (2, Ext(1 << (tag - 0xd4), number!(i8))),
        0xd9 => (2, Str(number!(u8).into())),
        0xda => (3, Str(number!(u16).into())),
        0xdb => (5, Str(number!(u32))),
        0xdc => (3, Array(number!(u16).into())),
        0xdd => (5, Array(number!(u32))),
        0xde => (3, Map(number!(u16).into())),
        0xdf => (5, Map(number!(u32))),
        0xe0..=0xff => (1, Signed((tag as i8).into())),
    })
}

fn write_number(out: &mut Vec<u8>, tag: u8, bytes: &[u8]) {
    out.push(tag);
    out.extend_from_slice(bytes);
}

fn unsigned(out: &mut Vec<u8>, n: u64) {
    match n {
        0..=0x7f => out.push(n as u8),
        0x80..=0xff => write_number(out, 0xcc, &(n as u8).to_be_bytes()),
        0x100..=0xffff => write_number(out, 0xcd, &(n as u16).to_be_bytes()),
        0x1_0000..=0xffff_ffff => write_number(out, 0xce, &(n as u32).to_be_bytes()),
        _ => write_number(out, 0xcf, &n.to_be_bytes()),
    }
}

fn signed(out: &mut Vec<u8>, n: i64) {
    match n {
        0.. => unsigned(out, n as u64),
        -32..=-1 => out.push(n as u8),
        -128..=-33 => write_number(out, 0xd0, &(n as i8).to_be_bytes()),
        -32768..=-129 => write_number(out, 0xd1, &(n as i16).to_be_bytes()),
        -2147483648..=-32769 => write_number(out, 0xd2, &(n as i32).to_be_bytes()),
        _ => write_number(out, 0xd3, &n.to_be_bytes()),
    }
}

fn header(out: &mut Vec<u8>, kind: u8, n: u32, modern: bool, code: i8) {
    match kind {
        1 | 2 => {
            let (fix, wide) = if kind == 1 {
                (0x90, 0xdc)
            } else {
                (0x80, 0xde)
            };
            if n < 16 {
                out.push(fix | n as u8);
            } else if let Ok(v) = u16::try_from(n) {
                write_number(out, wide, &v.to_be_bytes());
            } else {
                write_number(out, wide + 1, &n.to_be_bytes());
            }
        }
        3 | 4 => {
            let bin = kind == 4 && modern;
            let tag = if bin { 0xc4 } else { 0xd9 };
            if !bin && n < 32 {
                out.push(0xa0 | n as u8);
            } else if modern && n <= 255 {
                write_number(out, tag, &[n as u8]);
            } else if let Ok(v) = u16::try_from(n) {
                write_number(out, tag + 1, &v.to_be_bytes());
            } else {
                write_number(out, tag + 2, &n.to_be_bytes());
            }
        }
        5 => {
            match n {
                1 | 2 | 4 | 8 | 16 => out.push(0xd4 + n.trailing_zeros() as u8),
                0..=255 => write_number(out, 0xc7, &[n as u8]),
                256..=65535 => write_number(out, 0xc8, &(n as u16).to_be_bytes()),
                _ => write_number(out, 0xc9, &n.to_be_bytes()),
            };
            out.push(code as u8);
        }
        _ => unreachable!("validated header kind"),
    }
}

#[derive(Clone, Copy)]
struct Options {
    modern: bool,
    single: bool,
    strict: bool,
    strict_unicode: bool,
}

impl Options {
    // Exact builtins only. Returning false passes control back to Python
    // before running a hook or making any observable changes to the packer.
    fn encode(self, out: &mut Vec<u8>, obj: &Bound<'_, PyAny>, depth: u16) -> PyResult<bool> {
        if depth >= 128 {
            return Ok(false);
        }
        if obj.is_none() {
            out.push(0xc0);
        } else if let Ok(v) = obj.cast_exact::<PyBool>() {
            out.push(if v.is_true() { 0xc3 } else { 0xc2 });
        } else if let Ok(v) = obj.cast_exact::<PyInt>() {
            if let Ok(n) = v.extract::<i64>() {
                signed(out, n);
            } else if let Ok(n) = v.extract::<u64>() {
                unsigned(out, n);
            } else {
                return Ok(false);
            }
        } else if let Ok(v) = obj.cast_exact::<PyFloat>() {
            let v = v.value();
            if self.single {
                let single = v as f32;
                if v.is_finite() && single.is_infinite() {
                    return Err(PyOverflowError::new_err(
                        "float too large to pack with f format",
                    ));
                }
                write_number(out, 0xca, &single.to_be_bytes());
            } else {
                write_number(out, 0xcb, &v.to_be_bytes());
            }
        } else if let Ok(v) = obj.cast_exact::<PyBytes>() {
            let data = v.as_bytes();
            header(out, 4, checked_len(data.len())?, self.modern, 0);
            out.extend_from_slice(data);
        } else if let Ok(v) = obj.cast_exact::<PyString>() {
            if !self.strict_unicode {
                return Ok(false);
            }
            let data = v.to_str()?.as_bytes();
            header(out, 3, checked_len(data.len())?, self.modern, 0);
            out.extend_from_slice(data);
        } else if let Ok(v) = obj.cast_exact::<PyList>() {
            header(out, 1, checked_len(v.len())?, self.modern, 0);
            for item in v.iter() {
                if !self.encode(out, &item, depth + 1)? {
                    return Ok(false);
                }
            }
        } else if let Ok(v) = obj.cast_exact::<PyDict>() {
            header(out, 2, checked_len(v.len())?, self.modern, 0);
            for (key, value) in v.iter() {
                if !self.encode(out, &key, depth + 1)? || !self.encode(out, &value, depth + 1)? {
                    return Ok(false);
                }
            }
        } else if let Ok(v) = obj.cast_exact::<PyTuple>() {
            if self.strict {
                return Ok(false);
            }
            header(out, 1, checked_len(v.len())?, self.modern, 0);
            for item in v.iter() {
                if !self.encode(out, &item, depth + 1)? {
                    return Ok(false);
                }
            }
        } else {
            return Ok(false);
        }
        Ok(true)
    }
}

fn checked_len(n: usize) -> PyResult<u32> {
    n.try_into()
        .map_err(|_| PyValueError::new_err("MessagePack item is too large"))
}

#[pymodule(gil_used = true)]
fn _rmsgpack(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<packer::Packer>()?;
    m.add_class::<decoder::Unpacker>()?;
    m.add_function(wrap_pyfunction!(decoder::unpackb, m)?)?;
    Ok(())
}
