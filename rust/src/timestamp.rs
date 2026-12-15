use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;

fn validate(nanos: u32) -> PyResult<u32> {
    if nanos >= 1_000_000_000 {
        return Err(PyValueError::new_err(
            "nanoseconds must be less than 1000000000",
        ));
    }
    Ok(nanos)
}

pub(super) fn encode(obj: &Bound<'_, PyAny>, data: &mut [u8; 12]) -> PyResult<usize> {
    let seconds: i64 = obj.getattr("seconds")?.extract()?;
    let nanos = validate(obj.getattr("nanoseconds")?.extract()?)?;
    if let Ok(seconds) = u32::try_from(seconds) {
        if nanos == 0 {
            data[..4].copy_from_slice(&seconds.to_be_bytes());
            return Ok(4);
        }
    }
    if (0..1_i64 << 34).contains(&seconds) {
        let packed = (u64::from(nanos) << 34) | seconds as u64;
        data[..8].copy_from_slice(&packed.to_be_bytes());
        return Ok(8);
    }
    data[..4].copy_from_slice(&nanos.to_be_bytes());
    data[4..].copy_from_slice(&seconds.to_be_bytes());
    Ok(12)
}

pub(super) fn decode(body: &[u8]) -> PyResult<(i64, u32)> {
    let (seconds, nanos) = match body {
        [a, b, c, d] => (i64::from(u32::from_be_bytes([*a, *b, *c, *d])), 0),
        [a, b, c, d, e, f, g, h] => {
            let x = u64::from_be_bytes([*a, *b, *c, *d, *e, *f, *g, *h]);
            ((x & ((1 << 34) - 1)) as i64, (x >> 34) as u32)
        }
        [a, b, c, d, e, f, g, h, i, j, k, l] => (
            i64::from_be_bytes([*e, *f, *g, *h, *i, *j, *k, *l]),
            u32::from_be_bytes([*a, *b, *c, *d]),
        ),
        _ => {
            return Err(PyValueError::new_err(
                "Timestamp type can only be created from 32, 64, or 96-bit byte objects",
            ))
        }
    };
    Ok((seconds, validate(nanos)?))
}
