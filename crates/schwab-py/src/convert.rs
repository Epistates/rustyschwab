//! Python objects to SDK request types and back.
//!
//! Requests arrive as plain Python data in Schwab's JSON shape. They are first
//! read into a `serde_json::Value`, which is where Python-only types get their
//! JSON spelling, then deserialized into the SDK type, so the SDK's own serde
//! rules and `validate()` decide what is acceptable. Responses go the other
//! way through `pythonize`, so a Schwab object is a `dict`, a list a `list`.

use crate::errors::Failure;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{
    PyBool, PyByteArray, PyBytes, PyDict, PyFloat, PyInt, PyList, PyMemoryView, PyString, PyTuple,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Number, Value};

/// A response value that reaches Python as `dict`, `list`, `str`, ... by way
/// of its `Serialize` implementation.
#[derive(Debug)]
pub struct Json<T>(pub T);

impl<'py, T: Serialize> IntoPyObject<'py> for Json<T> {
    type Target = PyAny;
    type Output = Bound<'py, PyAny>;
    type Error = PyErr;

    fn into_pyobject(self, py: Python<'py>) -> PyResult<Self::Output> {
        Ok(pythonize::pythonize(py, &self.0)?)
    }
}

/// A Python class looked up once: `decimal.Decimal`, `datetime.datetime`, ...
fn class<'py>(
    cell: &'static PyOnceLock<Py<PyAny>>,
    py: Python<'py>,
    module: &str,
    name: &str,
) -> PyResult<&'py Bound<'py, PyAny>> {
    cell.get_or_try_init(py, || Ok(py.import(module)?.getattr(name)?.unbind()))
        .map(|class| class.bind(py))
}

pub(crate) fn is_instance(
    cell: &'static PyOnceLock<Py<PyAny>>,
    obj: &Bound<'_, PyAny>,
    module: &str,
    name: &str,
) -> PyResult<bool> {
    obj.is_instance(class(cell, obj.py(), module, name)?)
}

/// What `obj` is, for an error message.
fn type_name(obj: &Bound<'_, PyAny>) -> String {
    obj.get_type()
        .name()
        .map(|name| name.to_string())
        .unwrap_or_else(|_| "object".into())
}

fn at(path: &str) -> String {
    if path.is_empty() {
        "argument".into()
    } else {
        path.into()
    }
}

const MAX_DEPTH: usize = 64;
const MAX_ABS_EXP: u64 = 100;

/// `obj` as the JSON value Schwab's API would carry.
///
/// Beyond `None`, `bool`, `int`, `float`, `str`, `list`/`tuple` and `dict`:
/// `decimal.Decimal` becomes its exact decimal string, a timezone-aware
/// `datetime.datetime` its RFC 3339 string, a `datetime.date` its ISO date,
/// an `enum.Enum` its value and an `os.PathLike` its path. A naive datetime
/// is refused rather than guessed to be UTC.
pub fn to_json(obj: &Bound<'_, PyAny>) -> Result<Value, Failure> {
    json_at(obj, "", 0)
}

fn mapping_to_json<'py>(
    iter: impl Iterator<Item = Result<(Bound<'py, PyAny>, Bound<'py, PyAny>), Failure>>,
    path: &str,
    depth: usize,
) -> Result<Value, Failure> {
    let fail = |message: String| Failure::field(path, message);
    let mut map = Map::new();
    for pair in iter {
        let (key, value) = pair?;
        let key: String = key.extract().map_err(|_| {
            fail(format!(
                "{} has a {} key; keys must be strings",
                at(path),
                type_name(&key)
            ))
        })?;
        let child = if path.is_empty() {
            key.clone()
        } else {
            format!("{path}.{key}")
        };
        map.insert(key, json_at(&value, &child, depth + 1)?);
    }
    Ok(Value::Object(map))
}

fn json_at(obj: &Bound<'_, PyAny>, path: &str, depth: usize) -> Result<Value, Failure> {
    static MAPPING: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    static SEQUENCE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    let fail = |message: String| Failure::field(path, message);
    let python = |error: PyErr| Failure::field(path, error.to_string());
    if depth > MAX_DEPTH {
        return Err(fail(format!(
            "{} exceeds maximum nesting depth ({MAX_DEPTH})",
            at(path)
        )));
    }
    if obj.is_none() {
        return Ok(Value::Null);
    }
    if obj.is_instance_of::<PyBool>() {
        return Ok(Value::Bool(obj.extract().map_err(python)?));
    }
    if obj.is_instance_of::<PyInt>() {
        return if let Ok(n) = obj.extract::<i64>() {
            Ok(Value::from(n))
        } else if let Ok(n) = obj.extract::<u64>() {
            Ok(Value::from(n))
        } else {
            Err(fail(format!("{} is out of range", at(path))))
        };
    }
    if obj.is_instance_of::<PyFloat>() {
        let n: f64 = obj.extract().map_err(python)?;
        return Number::from_f64(n)
            .map(Value::Number)
            .ok_or_else(|| fail(format!("{} must be a finite number", at(path))));
    }
    if obj.is_instance_of::<PyString>() {
        return Ok(Value::String(obj.extract().map_err(python)?));
    }
    if let Ok(dict) = obj.cast::<PyDict>() {
        return mapping_to_json(dict.iter().map(Ok), path, depth);
    }
    if obj.is_instance_of::<PyList>() || obj.is_instance_of::<PyTuple>() {
        let items = obj
            .try_iter()
            .map_err(python)?
            .enumerate()
            .map(|(index, item)| {
                json_at(
                    &item.map_err(python)?,
                    &format!("{path}[{index}]"),
                    depth + 1,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Value::Array(items));
    }
    if is_instance(&MAPPING, obj, "collections.abc", "Mapping").map_err(python)? {
        let items = obj.call_method0("items").map_err(python)?;
        let iter = items.try_iter().map_err(python)?.map(|entry| {
            let entry = entry.map_err(python)?;
            let mut pair = entry.try_iter().map_err(python)?;
            let key = pair
                .next()
                .ok_or_else(|| fail(format!("{} mapping item missing key", at(path))))?
                .map_err(python)?;
            let value = pair
                .next()
                .ok_or_else(|| fail(format!("{} mapping item missing value", at(path))))?
                .map_err(python)?;
            Ok((key, value))
        });
        return mapping_to_json(iter, path, depth);
    }
    if !(obj.is_instance_of::<PyBytes>()
        || obj.is_instance_of::<PyByteArray>()
        || obj.is_instance_of::<PyMemoryView>())
        && is_instance(&SEQUENCE, obj, "collections.abc", "Sequence").map_err(python)?
    {
        let items = obj
            .try_iter()
            .map_err(python)?
            .enumerate()
            .map(|(index, item)| {
                json_at(
                    &item.map_err(python)?,
                    &format!("{path}[{index}]"),
                    depth + 1,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Value::Array(items));
    }
    scalar_object(obj, path, depth)
}

/// The standard-library scalar types that have a JSON spelling.
fn scalar_object(obj: &Bound<'_, PyAny>, path: &str, depth: usize) -> Result<Value, Failure> {
    static DECIMAL: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    static DATETIME: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    static DATE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    static ENUM: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    static PATHLIKE: PyOnceLock<Py<PyAny>> = PyOnceLock::new();
    let python = |error: PyErr| Failure::field(path, error.to_string());

    if is_instance(&DECIMAL, obj, "decimal", "Decimal").map_err(python)? {
        let finite: bool = obj
            .call_method0("is_finite")
            .and_then(|v| v.extract())
            .map_err(python)?;
        if !finite {
            return Err(Failure::field(
                path,
                format!("{} must be a finite Decimal", at(path)),
            ));
        }
        let exp_ok = obj
            .call_method0("as_tuple")
            .and_then(|t| t.getattr("exponent"))
            .map_err(python)?
            .extract::<i64>()
            .is_ok_and(|e| e.unsigned_abs() <= MAX_ABS_EXP);
        let adj_ok = obj
            .call_method0("adjusted")
            .map_err(python)?
            .extract::<i64>()
            .is_ok_and(|a| a.unsigned_abs() <= MAX_ABS_EXP);
        if !exp_ok || !adj_ok {
            return Err(Failure::field(
                path,
                format!("{} Decimal exponent is out of range", at(path)),
            ));
        }
        // Fixed-point, not `str()`: `str(Decimal("100").normalize())` is
        // `1E+2` and `str(Decimal("1E-7"))` is `1E-7`, neither a plain number.
        let text: String = obj
            .call_method1("__format__", ("f",))
            .and_then(|s| s.extract())
            .map_err(python)?;
        return Ok(Value::String(text));
    }
    if is_instance(&DATETIME, obj, "datetime", "datetime").map_err(python)? {
        if obj.call_method0("utcoffset").map_err(python)?.is_none() {
            return Err(Failure::field(
                path,
                format!("{} is a naive datetime; attach a timezone", at(path)),
            ));
        }
        let text: String = obj
            .call_method0("isoformat")
            .and_then(|s| s.extract())
            .map_err(python)?;
        return Ok(Value::String(text));
    }
    if is_instance(&DATE, obj, "datetime", "date").map_err(python)? {
        let text: String = obj
            .call_method0("isoformat")
            .and_then(|s| s.extract())
            .map_err(python)?;
        return Ok(Value::String(text));
    }
    if is_instance(&ENUM, obj, "enum", "Enum").map_err(python)? {
        return json_at(&obj.getattr("value").map_err(python)?, path, depth + 1);
    }
    if is_instance(&PATHLIKE, obj, "os", "PathLike").map_err(python)? {
        let text: String = obj
            .py()
            .import("os")
            .and_then(|os| os.call_method1("fspath", (obj,)))
            .and_then(|s| s.extract())
            .map_err(python)?;
        return Ok(Value::String(text));
    }
    if obj.is_instance_of::<PyBytes>() {
        return Err(Failure::field(
            path,
            format!("{} is bytes; pass a str", at(path)),
        ));
    }
    Err(Failure::field(
        path,
        format!("{} has unsupported type {}", at(path), type_name(obj)),
    ))
}

/// Read `obj` as the SDK request type `T`; `what` names it in the message.
pub fn from_py<T: DeserializeOwned>(obj: &Bound<'_, PyAny>, what: &str) -> Result<T, Failure> {
    from_value(to_json(obj)?, what)
}

/// Deserialize `value` as `T`, reporting what the SDK's serde rules refused.
pub fn from_value<T: DeserializeOwned>(value: Value, what: &str) -> Result<T, Failure> {
    serde_json::from_value(value)
        .map_err(|error| Failure::input(format!("invalid {what}: {error}")))
}

/// The enum `T` spelled `name` on the wire, for arguments that are one of a
/// few strings (a quote field, a movers index).
pub fn name_of<T: DeserializeOwned>(name: &str, what: &str) -> Result<T, Failure> {
    from_value(Value::String(name.to_owned()), what)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::types::PyDict;
    use rustyschwab::types::trading::OrderRequest;
    use serde_json::json;

    fn run<R>(check: impl FnOnce(Python<'_>) -> PyResult<R>) -> R {
        Python::attach(|py| check(py).expect("python check"))
    }

    #[test]
    fn plain_data_keeps_its_json_shape() {
        run(|py| {
            let obj = py.eval(
                c"{'a': [1, 2.5, None, True, 'x'], 'b': {'c': (1, 2)}}",
                None,
                None,
            )?;
            assert_eq!(
                to_json(&obj).unwrap(),
                json!({"a": [1, 2.5, null, true, "x"], "b": {"c": [1, 2]}})
            );
            Ok(())
        });
    }

    #[test]
    fn python_scalars_get_a_json_spelling() {
        run(|py| {
            let scope = PyDict::new(py);
            py.run(
                c"import decimal, datetime, enum, pathlib\n\
                  class Side(enum.Enum):\n    BUY = 'BUY'\n\
                  value = {'d': decimal.Decimal('150.25'),\n\
                           'when': datetime.datetime(2026, 1, 2, 3, 4, 5, tzinfo=datetime.timezone.utc),\n\
                           'day': datetime.date(2026, 1, 2), 'side': Side.BUY,\n\
                           'p': pathlib.PurePosixPath('/tmp/t.json')}",
                Some(&scope),
                Some(&scope),
            )?;
            let value = scope.get_item("value")?.expect("value");
            assert_eq!(
                to_json(&value).unwrap(),
                json!({"d": "150.25", "when": "2026-01-02T03:04:05+00:00", "day": "2026-01-02",
                       "side": "BUY", "p": "/tmp/t.json"})
            );
            Ok(())
        });
    }

    /// `str()` of a Decimal can be `1E+2` or `1E-7`; the wire wants a plain
    /// number, and the same value must not be refused for how it was made.
    #[test]
    fn decimals_are_spelled_fixed_point_whatever_their_exponent() {
        run(|py| {
            let value = py.eval(
                c"[__import__('decimal').Decimal(s) for s in ('100', '1E+2', '1E-7', '-0.50', '12.340')]\
                  + [__import__('decimal').Decimal('100').normalize()]",
                None,
                None,
            )?;
            assert_eq!(
                to_json(&value).unwrap(),
                json!(["100", "100", "0.0000001", "-0.50", "12.340", "100"])
            );
            Ok(())
        });
    }

    #[test]
    fn naive_datetimes_and_odd_types_are_refused_with_their_path() {
        run(|py| {
            let naive = py.eval(
                c"{'when': __import__('datetime').datetime(2026, 1, 1)}",
                None,
                None,
            )?;
            let Failure::Input { field, message } = to_json(&naive).unwrap_err() else {
                panic!("expected an input failure");
            };
            assert_eq!(field.as_deref(), Some("when"));
            assert!(message.contains("naive datetime"));

            let odd = py.eval(c"{'legs': [{'q': object()}]}", None, None)?;
            let Failure::Input { field, .. } = to_json(&odd).unwrap_err() else {
                panic!("expected an input failure");
            };
            assert_eq!(field.as_deref(), Some("legs[0].q"));

            let nan = py.eval(c"float('nan')", None, None)?;
            assert!(to_json(&nan).is_err());
            Ok(())
        });
    }

    #[test]
    fn orders_deserialize_through_the_sdk_rules() {
        run(|py| {
            let order = py.eval(
                c"{'orderType': 'LIMIT', 'session': 'NORMAL', 'duration': 'DAY', 'price': 150.25,\n\
                   'orderStrategyType': 'SINGLE',\n\
                   'orderLegCollection': [{'instruction': 'BUY', 'quantity': 3,\n\
                   'instrument': {'symbol': 'AAPL', 'assetType': 'EQUITY'}}]}",
                None,
                None,
            )?;
            let request: OrderRequest = from_py(&order, "order").unwrap();
            assert_eq!(
                request.price.map(|p| p.to_string()).as_deref(),
                Some("150.25")
            );

            let typo = py.eval(c"{'ordertype': 'LIMIT'}", None, None)?;
            let Failure::Input { message, .. } =
                from_py::<OrderRequest>(&typo, "order").unwrap_err()
            else {
                panic!("expected an input failure");
            };
            assert!(message.starts_with("invalid order:"), "{message}");
            Ok(())
        });
    }

    #[test]
    fn responses_become_python_containers() {
        run(|py| {
            let out =
                Json(json!({"symbol": "AAPL", "bid": 1.5, "tags": [1, null]})).into_pyobject(py)?;
            let dict = out.cast::<PyDict>()?;
            assert_eq!(dict.len(), 3);
            assert_eq!(out.get_item("symbol")?.extract::<String>()?, "AAPL");
            Ok(())
        });
    }

    #[test]
    fn deep_nesting_and_bad_decimals_and_naive_tzinfo_are_rejected() {
        run(|py| {
            let scope = PyDict::new(py);
            py.run(
                cr#"
import datetime, decimal
class NullTZ(datetime.tzinfo):
    def utcoffset(self, dt): return None
    def dst(self, dt): return None
    def tzname(self, dt): return None
deep = []
cur = deep
for _ in range(70):
    nxt = []
    cur.append(nxt)
    cur = nxt
cycle = {}
cycle['self'] = cycle
null_tz = datetime.datetime(2026, 1, 1, tzinfo=NullTZ())
dec_nan = decimal.Decimal('NaN')
dec_inf = decimal.Decimal('Infinity')
dec_huge = decimal.Decimal('1E100000000')
"#,
                Some(&scope),
                Some(&scope),
            )?;
            for name in ["deep", "cycle", "null_tz", "dec_nan", "dec_inf", "dec_huge"] {
                let obj = scope.get_item(name)?.expect(name);
                assert!(to_json(&obj).is_err(), "{name} should be rejected");
            }
            Ok(())
        });
    }

    #[test]
    fn generic_mappings_and_sequences_are_accepted_while_byte_types_are_rejected() {
        run(|py| {
            let scope = PyDict::new(py);
            py.run(
                cr#"
import collections, collections.abc, types

class CustomSeq(collections.abc.Sequence):
    def __init__(self, data): self._data = data
    def __getitem__(self, i): return self._data[i]
    def __len__(self): return len(self._data)

value = {
    'proxy': types.MappingProxyType({'a': 1}),
    'user': collections.UserDict({'b': CustomSeq([2, 3])}),
}
bad_bytes = b'abc'
bad_bytearray = bytearray(b'abc')
bad_memoryview = memoryview(b'abc')
"#,
                Some(&scope),
                Some(&scope),
            )?;
            let value = scope.get_item("value")?.expect("value");
            assert_eq!(
                to_json(&value).unwrap(),
                json!({"proxy": {"a": 1}, "user": {"b": [2, 3]}})
            );
            for name in ["bad_bytes", "bad_bytearray", "bad_memoryview"] {
                let obj = scope.get_item(name)?.expect(name);
                assert!(to_json(&obj).is_err(), "{name} should be rejected");
            }
            Ok(())
        });
    }
}
