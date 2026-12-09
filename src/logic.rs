use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::panic::{self, AssertUnwindSafe};

use ascent_interpreter::eval::{Engine, EvalError, OrderedFloat, Value};
use ascent_interpreter::ir::{IrType, Program};
use ascent_interpreter::syntax::AscentProgram;
use serde::Deserialize;
use serde_json::Number;

pub(super) const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub(super) const MAX_ITERATIONS: usize = 10_000;

#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    #[error("input is not JSON-serializable")]
    Unserializable,
    #[error("serialized input exceeds {MAX_INPUT_BYTES} bytes")]
    InputTooLarge,
    #[error("invalid input: {0}")]
    Request(String),
    #[error("invalid program: {0}")]
    Program(String),
    #[error("unknown relation {0:?}")]
    UnknownRelation(String),
    #[error("relation {relation:?} column {column} has unsupported type {ty}")]
    UnsupportedType {
        relation: String,
        column: usize,
        ty: String,
    },
    #[error("fact {row} of {relation:?} has {got} values, expected {expected}")]
    Arity {
        relation: String,
        row: usize,
        expected: usize,
        got: usize,
    },
    #[error("fact {row} of {relation:?} column {column}: expected {expected}, got {value}")]
    TypeMismatch {
        relation: String,
        row: usize,
        column: usize,
        expected: &'static str,
        value: serde_json::Value,
    },
    #[error("relation {relation:?} contains {value}, which is not representable as JSON")]
    Unrepresentable { relation: String, value: String },
    #[error("evaluation failed: {0}")]
    Eval(#[from] EvalError),
    #[error("serialized result exceeds {} bytes", crate::js::MAX_RESULT_BYTES)]
    ResultTooLarge,
    #[error("interpreter panicked: {0}")]
    Panic(String),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    program: String,
    #[serde(default)]
    facts: BTreeMap<String, Vec<Vec<serde_json::Value>>>,
    query: Vec<String>,
}

pub(super) type Relations = BTreeMap<String, Vec<Vec<serde_json::Value>>>;

#[derive(Clone, Copy)]
enum Column {
    String,
    Bool,
    I32,
    F64,
}

impl Column {
    fn name(self) -> &'static str {
        match self {
            Self::String => "String",
            Self::Bool => "bool",
            Self::I32 => "i32",
            Self::F64 => "f64",
        }
    }

    fn to_value(self, json: &serde_json::Value) -> Option<Value> {
        match (self, json) {
            (Self::String, serde_json::Value::String(s)) => Some(Value::string(s)),
            (Self::Bool, serde_json::Value::Bool(b)) => Some(Value::Bool(*b)),
            (Self::I32, serde_json::Value::Number(n)) => n
                .as_i64()
                .and_then(|n| i32::try_from(n).ok())
                .map(Value::I32),
            (Self::F64, serde_json::Value::Number(n)) => {
                n.as_f64().map(|n| Value::F64(OrderedFloat(n)))
            }
            _ => None,
        }
    }

    fn to_json(self, value: &Value) -> Option<serde_json::Value> {
        match (self, value) {
            (Self::String, value) => value.as_str().map(Into::into),
            (Self::Bool, Value::Bool(b)) => Some((*b).into()),
            (Self::I32, Value::I32(n)) => Some((*n).into()),
            (Self::F64, Value::F64(OrderedFloat(n))) => {
                Number::from_f64(*n).map(serde_json::Value::Number)
            }
            _ => None,
        }
    }
}

impl Request {
    pub(super) fn parse(json: &str) -> Result<Self, Error> {
        serde_json::from_str(json).map_err(|error| Error::Request(error.to_string()))
    }
}

/// Evaluates the program in a fresh engine. Runs natively to completion: it is
/// bounded by `MAX_ITERATIONS` but not by `QuickJS` memory or interrupt limits.
pub(super) fn evaluate(request: &Request) -> Result<Relations, Error> {
    panic::catch_unwind(AssertUnwindSafe(|| run(request))).unwrap_or_else(|payload| {
        let message = payload
            .downcast_ref::<&str>()
            .map(ToString::to_string)
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(Error::Panic(message))
    })
}

fn run(request: &Request) -> Result<Relations, Error> {
    let ast: AscentProgram =
        syn::parse_str(&request.program).map_err(|error| Error::Program(error.to_string()))?;
    let program = Program::from_ast(ast).map_err(Error::Program)?;
    let columns = |name: &str| -> Result<Vec<Column>, Error> {
        let relation = program
            .relations
            .get(name)
            .ok_or_else(|| Error::UnknownRelation(name.to_owned()))?;
        relation
            .column_types
            .iter()
            .enumerate()
            .map(|(column, ty)| match ty {
                IrType::Named(ty) if ty == "String" => Ok(Column::String),
                IrType::Named(ty) if ty == "bool" => Ok(Column::Bool),
                IrType::Named(ty) if ty == "i32" => Ok(Column::I32),
                IrType::Named(ty) if ty == "f64" => Ok(Column::F64),
                IrType::Named(ty) | IrType::Complex(ty) => Err(Error::UnsupportedType {
                    relation: name.to_owned(),
                    column,
                    ty: ty.clone(),
                }),
            })
            .collect()
    };

    let mut facts = Vec::new();
    for (relation, rows) in &request.facts {
        let columns = columns(relation)?;
        for (row, values) in rows.iter().enumerate() {
            if values.len() != columns.len() {
                return Err(Error::Arity {
                    relation: relation.clone(),
                    row,
                    expected: columns.len(),
                    got: values.len(),
                });
            }
            let tuple = columns
                .iter()
                .zip(values)
                .enumerate()
                .map(|(column, (ty, json))| {
                    ty.to_value(json).ok_or_else(|| Error::TypeMismatch {
                        relation: relation.clone(),
                        row,
                        column,
                        expected: ty.name(),
                        value: json.clone(),
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            facts.push((relation.as_str(), tuple));
        }
    }
    let queries = request
        .query
        .iter()
        .map(|name| Ok((name.as_str(), columns(name)?)))
        .collect::<Result<Vec<_>, Error>>()?;

    let mut engine = Engine::new(program);
    engine.set_max_iterations(MAX_ITERATIONS);
    for (relation, tuple) in facts {
        engine.insert(relation, tuple)?;
    }
    engine.run()?;
    engine.materialize();

    let mut relations = Relations::new();
    for (name, columns) in queries {
        let relation = engine
            .relation(name)
            .ok_or_else(|| Error::UnknownRelation(name.to_owned()))?;
        let mut tuples = relation
            .iter()
            .enumerate()
            .map(|(row, tuple)| {
                if tuple.len() != columns.len() {
                    return Err(Error::Arity {
                        relation: name.to_owned(),
                        row,
                        expected: columns.len(),
                        got: tuple.len(),
                    });
                }
                columns
                    .iter()
                    .zip(tuple)
                    .map(|(ty, value)| {
                        ty.to_json(value).ok_or_else(|| Error::Unrepresentable {
                            relation: name.to_owned(),
                            value: value.to_string(),
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .collect::<Result<Vec<_>, _>>()?;
        tuples.sort_by(|a, b| compare(a, b));
        relations.insert(name.to_owned(), tuples);
    }
    Ok(relations)
}

fn compare(a: &[serde_json::Value], b: &[serde_json::Value]) -> Ordering {
    use serde_json::Value::{Bool, Number, String};
    a.iter()
        .zip(b)
        .map(|pair| match pair {
            (String(a), String(b)) => a.cmp(b),
            (Bool(a), Bool(b)) => a.cmp(b),
            (Number(a), Number(b)) => match (a.as_i64(), b.as_i64()) {
                (Some(a), Some(b)) => a.cmp(&b),
                _ => a
                    .as_f64()
                    .unwrap_or_default()
                    .total_cmp(&b.as_f64().unwrap_or_default()),
            },
            _ => Ordering::Equal,
        })
        .find(|ordering| ordering.is_ne())
        .unwrap_or(Ordering::Equal)
}
