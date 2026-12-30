//! Attributes of files in vector stores, and filters for them.

use serde_json::Value;

/// Filters inside of filters inside of filters.
const MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Comparison {
    Equal,
    Different,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    In,
    NotIn,
}

/// Which files a search may go through.
#[derive(Debug, Clone, PartialEq)]
pub enum Filter {
    Compare(Compare),
    All(Vec<Self>),
    Any(Vec<Self>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compare {
    key: String,
    how: Comparison,
    value: Value,
}

impl Filter {
    /// Reads a filter, if there is one.
    ///
    /// # Errors
    ///
    /// What is wrong with it.
    pub fn read(filter: &Value) -> Result<Option<Self>, String> {
        if filter.is_null() {
            return Ok(None);
        }
        Self::at_depth(filter, 0).map(Some)
    }

    fn at_depth(filter: &Value, depth: usize) -> Result<Self, String> {
        if depth > MAX_DEPTH {
            return Err("`filters` are nested too deeply".to_owned());
        }
        let how = match filter["type"].as_str() {
            Some(kind @ ("and" | "or")) => {
                let Some(filters) = filter["filters"].as_array() else {
                    return Err(format!("a filter {kind:?} needs an array `filters`"));
                };
                let filters = filters.iter().map(|f| Self::at_depth(f, depth + 1));
                let filters = filters.collect::<Result<_, _>>()?;
                return Ok(if kind == "and" {
                    Self::All(filters)
                } else {
                    Self::Any(filters)
                });
            }
            Some("eq") => Comparison::Equal,
            Some("ne") => Comparison::Different,
            Some("gt") => Comparison::Greater,
            Some("gte") => Comparison::GreaterOrEqual,
            Some("lt") => Comparison::Less,
            Some("lte") => Comparison::LessOrEqual,
            Some("in") => Comparison::In,
            Some("nin") => Comparison::NotIn,
            _ => return Err(format!("there is no filter of type {}", filter["type"])),
        };
        let key = filter["key"].as_str();
        let key = key.ok_or("a filter needs the name of an attribute as `key`")?;
        let value = &filter["value"];
        let is_right = match how {
            Comparison::In | Comparison::NotIn => value
                .as_array()
                .is_some_and(|values| values.iter().all(is_value)),
            Comparison::Equal | Comparison::Different => is_value(value),
            _ => value.is_number(),
        };
        if !is_right {
            return Err(format!("the `value` of the filter for {key:?} is wrong"));
        }
        Ok(Self::Compare(Compare {
            key: key.to_owned(),
            how,
            value: value.clone(),
        }))
    }

    pub fn allows(&self, attributes: &Value) -> bool {
        match self {
            Self::All(filters) => filters.iter().all(|f| f.allows(attributes)),
            Self::Any(filters) => filters.iter().any(|f| f.allows(attributes)),
            Self::Compare(compare) => compare.allows(&attributes[&compare.key]),
        }
    }
}

impl Compare {
    /// An attribute that is not there is null, which is different from all values.
    fn allows(&self, found: &Value) -> bool {
        let is_in = || {
            let mut values = self.value.as_array().into_iter().flatten();
            values.any(|value| is_same(found, value))
        };
        let number = |test: fn(f64, f64) -> bool| match (found.as_f64(), self.value.as_f64()) {
            (Some(found), Some(value)) => test(found, value),
            _ => false,
        };
        match self.how {
            Comparison::Equal => is_same(found, &self.value),
            Comparison::Different => !is_same(found, &self.value),
            Comparison::Greater => number(|a, b| a > b),
            Comparison::GreaterOrEqual => number(|a, b| a >= b),
            Comparison::Less => number(|a, b| a < b),
            Comparison::LessOrEqual => number(|a, b| a <= b),
            Comparison::In => is_in(),
            Comparison::NotIn => !is_in(),
        }
    }
}

/// What an attribute can be.
pub const fn is_value(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Bool(_))
}

/// 1 and 1.0 are the same number.
#[allow(clippy::float_cmp)]
fn is_same(a: &Value, b: &Value) -> bool {
    match (a.as_f64(), b.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn filters_compare_attributes() {
        let attributes = json!({"year": 2026, "team": "Košice", "is_final": true});
        let one =
            |kind: &str, key: &str, value: Value| json!({"type": kind, "key": key, "value": value});
        for (filter, is_allowed) in [
            (one("eq", "year", json!(2026.0)), true),
            (one("ne", "year", json!(2026)), false),
            (one("ne", "missing", json!("x")), true),
            (one("eq", "is_final", json!(true)), true),
            (one("gt", "year", json!(2025)), true),
            (one("gt", "team", json!(1)), false),
            (one("gte", "year", json!(2026)), true),
            (one("lt", "year", json!(2026)), false),
            (one("lte", "missing", json!(1)), false),
            (one("in", "team", json!(["Praha", "Košice"])), true),
            (one("nin", "team", json!(["Praha", "Košice"])), false),
            (one("nin", "missing", json!(["x"])), true),
            (
                json!({"type": "and", "filters": [
                    one("eq", "team", json!("Košice")),
                    {"type": "or", "filters": [
                        one("lt", "year", json!(2000)), one("gt", "year", json!(2020)),
                    ]},
                ]}),
                true,
            ),
            (json!({"type": "or", "filters": []}), false),
        ] {
            let read = Filter::read(&filter).unwrap().unwrap();
            assert_eq!(read.allows(&attributes), is_allowed, "{filter}");
        }
    }

    #[test]
    fn wrong_filters_are_refused() {
        assert_eq!(Filter::read(&Value::Null), Ok(None));
        let mut nested = json!({"type": "eq", "key": "a", "value": 1});
        for _ in 0..9 {
            nested = json!({"type": "and", "filters": [nested]});
        }
        for wrong in [
            json!("x"),
            json!({"type": "like", "key": "a", "value": "b"}),
            json!({"type": "eq", "value": "b"}),
            json!({"type": "eq", "key": "a", "value": ["b"]}),
            json!({"type": "in", "key": "a", "value": "b"}),
            json!({"type": "gt", "key": "a", "value": "b"}),
            json!({"type": "and"}),
            nested,
        ] {
            assert!(Filter::read(&wrong).is_err(), "{wrong}");
        }
    }
}
