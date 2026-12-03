use elysian_go_compat::json::{Json, parse, quote};
use num_bigint::BigInt;
use std::{cmp::Ordering, collections::HashMap};

pub(super) const MAX_JSON: usize = 256 * 1024;

#[derive(Debug)]
pub(super) enum Error {
    Invalid,
    Missing,
}

pub(super) struct Data {
    input: Json,
    output: HashMap<String, String>,
}

impl Data {
    pub(super) fn new(input: &str, output: HashMap<String, String>) -> Result<Self, Error> {
        Ok(Self {
            input: value(input)?,
            output,
        })
    }

    pub(super) fn binding(&self, raw: &str) -> Result<String, Error> {
        let binding = parse(raw.as_bytes()).map_err(|_| Error::Invalid)?;
        binding_shape(&binding, 0, &mut 0)?;
        Evaluator::new(self)
            .binding(&binding)
            .map(|value| value.encode())
    }

    pub(super) fn condition(&self, raw: &str) -> Result<bool, Error> {
        let condition = parse(raw.as_bytes()).map_err(|_| Error::Invalid)?;
        condition_shape(&condition, 0, &mut 0, &mut 0)?;
        Evaluator::new(self).condition(&condition)
    }
}

fn value(raw: &str) -> Result<Json, Error> {
    if raw.len() > MAX_JSON {
        return Err(Error::Invalid);
    }
    parse(raw.as_bytes()).map_err(|_| Error::Invalid)
}

fn binding_shape(binding: &Json, depth: usize, count: &mut usize) -> Result<(), Error> {
    *count += 1;
    if depth > 32 || *count > 4096 {
        return Err(Error::Invalid);
    }
    let (name, argument) = source(binding)?;
    match (name, argument) {
        ("literalJson", Json::String(raw)) => {
            value(raw)?;
        }
        ("input", Json::String(pointer)) => {
            pointer_tokens(pointer)?;
        }
        ("step", Json::Object(reference)) => {
            let (id, pointer) = step_reference(reference)?;
            let mut bytes = id.bytes();
            if id.len() > 64
                || !bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                || !bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(Error::Invalid);
            }
            pointer_tokens(pointer)?;
        }
        ("object", Json::Object(fields)) => {
            for (key, child) in fields {
                if key.len() > 4096 {
                    return Err(Error::Invalid);
                }
                binding_shape(child, depth + 1, count)?;
            }
        }
        ("array", Json::Array(items)) => {
            for child in items {
                binding_shape(child, depth + 1, count)?;
            }
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}

type Condition<'a> = (&'a str, Option<&'a Json>, Option<&'a Json>, &'a [Json]);

fn parts(condition: &Json) -> Result<Condition<'_>, Error> {
    let Json::Object(fields) = condition else {
        return Err(Error::Invalid);
    };
    let Some(Json::String(op)) = field(fields, "op") else {
        return Err(Error::Invalid);
    };
    let left = field(fields, "left").filter(|value| !value.is_null());
    let right = field(fields, "right").filter(|value| !value.is_null());
    let children = match field(fields, "children") {
        None | Some(Json::Null) => &[][..],
        Some(Json::Array(items)) => items.as_slice(),
        _ => return Err(Error::Invalid),
    };
    Ok((op, left, right, children))
}

fn condition_shape(
    condition: &Json,
    depth: usize,
    count: &mut usize,
    bindings: &mut usize,
) -> Result<(), Error> {
    *count += 1;
    if depth > 32 || *count > 1024 {
        return Err(Error::Invalid);
    }
    let (op, left, right, children) = parts(condition)?;
    match (op, left, right, children) {
        ("and" | "or", None, None, [_, ..]) | ("not", None, None, [_]) => {
            for child in children {
                condition_shape(child, depth + 1, count, bindings)?;
            }
        }
        ("exists", Some(left), None, []) => binding_shape(left, 0, bindings)?,
        ("eq" | "ne" | "lt" | "lte" | "gt" | "gte", Some(left), Some(right), []) => {
            binding_shape(left, 0, bindings)?;
            binding_shape(right, 0, bindings)?;
        }
        _ => return Err(Error::Invalid),
    }
    Ok(())
}

fn source(binding: &Json) -> Result<(&str, &Json), Error> {
    let Json::Object(fields) = binding else {
        return Err(Error::Invalid);
    };
    let [(name, argument)] = fields.as_slice() else {
        return Err(Error::Invalid);
    };
    Ok((name, argument))
}

fn step_reference(reference: &[(String, Json)]) -> Result<(&str, &str), Error> {
    match (field(reference, "stepId"), field(reference, "pointer")) {
        (Some(Json::String(id)), Some(Json::String(pointer))) => Ok((id, pointer)),
        (Some(Json::String(id)), None | Some(Json::Null)) => Ok((id, "")),
        _ => Err(Error::Invalid),
    }
}

// WorkflowBinding marshals maps in key order, but its step reference is a Go struct.
pub(super) fn go_binding(binding: &Json) -> Result<String, Error> {
    binding_shape(binding, 0, &mut 0)?;
    encode_binding(binding)
}

fn encode_binding(binding: &Json) -> Result<String, Error> {
    let (name, argument) = source(binding)?;
    let encoded = match (name, argument) {
        ("step", Json::Object(reference)) => {
            let (id, pointer) = step_reference(reference)?;
            format!(r#"{{"stepId":{},"pointer":{}}}"#, quote(id), quote(pointer))
        }
        ("object", Json::Object(fields)) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            let items = fields
                .into_iter()
                .map(|(key, value)| Ok(format!("{}:{}", quote(key), encode_binding(value)?)))
                .collect::<Result<Vec<_>, Error>>()?;
            format!("{{{}}}", items.join(","))
        }
        ("array", Json::Array(items)) => {
            let items = items
                .iter()
                .map(encode_binding)
                .collect::<Result<Vec<_>, _>>()?;
            format!("[{}]", items.join(","))
        }
        _ => argument.encode(),
    };
    Ok(format!("{{{}:{encoded}}}", quote(name)))
}

struct Evaluator<'a> {
    data: &'a Data,
    parsed: HashMap<String, Json>,
    remaining: usize,
}

impl<'a> Evaluator<'a> {
    fn new(data: &'a Data) -> Self {
        Self {
            data,
            parsed: HashMap::new(),
            remaining: MAX_JSON,
        }
    }

    fn charge(&mut self, length: usize) -> Result<(), Error> {
        self.remaining = self.remaining.checked_sub(length).ok_or(Error::Invalid)?;
        Ok(())
    }

    fn binding(&mut self, binding: &Json) -> Result<Json, Error> {
        let (name, argument) = source(binding)?;
        let leaf = match (name, argument) {
            ("literalJson", Json::String(raw)) => value(raw)?,
            ("input", Json::String(pointer)) => select(&self.data.input, pointer)?.clone(),
            ("step", Json::Object(reference)) => {
                let (id, pointer) = step_reference(reference)?;
                if !self.parsed.contains_key(id) {
                    let raw = self.data.output.get(id).ok_or(Error::Invalid)?;
                    self.parsed.insert(id.to_owned(), value(raw)?);
                }
                select(&self.parsed[id], pointer)?.clone()
            }
            ("object", Json::Object(object)) => {
                self.charge(2 + object.len().saturating_sub(1))?;
                let mut result = Vec::with_capacity(object.len());
                for (key, child) in object {
                    self.charge(quote(key).len() + 1)?;
                    result.push((key.clone(), self.binding(child)?));
                }
                return Ok(Json::Object(result));
            }
            ("array", Json::Array(array)) => {
                self.charge(2 + array.len().saturating_sub(1))?;
                return Ok(Json::Array(
                    array
                        .iter()
                        .map(|child| self.binding(child))
                        .collect::<Result<_, _>>()?,
                ));
            }
            _ => return Err(Error::Invalid),
        };
        self.charge(leaf.encode().len())?;
        Ok(leaf)
    }

    fn condition(&mut self, condition: &Json) -> Result<bool, Error> {
        let (op, left, right, children) = parts(condition)?;
        if matches!(op, "and" | "or" | "not") {
            for child in children {
                let result = self.condition(child)?;
                match op {
                    "not" => return Ok(!result),
                    "and" if !result => return Ok(false),
                    "or" if result => return Ok(true),
                    _ => (),
                }
            }
            return Ok(op == "and");
        }
        self.remaining = MAX_JSON;
        let left = self.binding(left.ok_or(Error::Invalid)?);
        if op == "exists" && right.is_none() {
            return match left {
                Ok(_) => Ok(true),
                Err(Error::Missing) => Ok(false),
                Err(error) => Err(error),
            };
        }
        let left = left?;
        self.remaining = MAX_JSON;
        let right = self.binding(right.ok_or(Error::Invalid)?)?;
        match op {
            "eq" => Ok(equal(&left, &right)),
            "ne" => Ok(!equal(&left, &right)),
            op => {
                let (Json::Scalar(l), Json::Scalar(r)) = (&left, &right) else {
                    return Err(Error::Invalid);
                };
                let order = compare(l, r).ok_or(Error::Invalid)?;
                match op {
                    "lt" => Ok(order.is_lt()),
                    "lte" => Ok(order.is_le()),
                    "gt" => Ok(order.is_gt()),
                    "gte" => Ok(order.is_ge()),
                    _ => Err(Error::Invalid),
                }
            }
        }
    }
}

fn field<'a>(object: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    object
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn pointer_tokens(pointer: &str) -> Result<Vec<String>, Error> {
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    if pointer.len() > 4096 {
        return Err(Error::Invalid);
    }
    let tokens = pointer.strip_prefix('/').ok_or(Error::Invalid)?.split('/');
    let mut result = Vec::new();
    for raw in tokens {
        let mut token = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            token.push(match c {
                '~' => match chars.next() {
                    Some('0') => '~',
                    Some('1') => '/',
                    _ => return Err(Error::Invalid),
                },
                other => other,
            });
        }
        result.push(token);
    }
    Ok(result)
}

fn select<'a>(mut value: &'a Json, pointer: &str) -> Result<&'a Json, Error> {
    for token in pointer_tokens(pointer)? {
        value = match value {
            Json::Object(object) => field(object, &token),
            Json::Array(array) => token
                .parse::<i32>()
                .ok()
                .filter(|n| n.to_string() == token)
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|i| array.get(i)),
            _ => None,
        }
        .ok_or(Error::Missing)?;
    }
    Ok(value)
}

fn equal(left: &Json, right: &Json) -> bool {
    match (left, right) {
        (Json::Null, Json::Null) => true,
        (Json::String(l), Json::String(r)) => l == r,
        (Json::Scalar(l), Json::Scalar(r)) => l == r || compare(l, r) == Some(Ordering::Equal),
        (Json::Array(l), Json::Array(r)) => {
            l.len() == r.len() && l.iter().zip(r).all(|(l, r)| equal(l, r))
        }
        (Json::Object(l), Json::Object(r)) => {
            l.len() == r.len()
                && l.iter()
                    .all(|(key, v)| field(r, key).is_some_and(|other| equal(v, other)))
        }
        _ => false,
    }
}

fn compare(left: &str, right: &str) -> Option<Ordering> {
    let (left_sign, left_digits, left_order) = decimal(left)?;
    let (right_sign, right_digits, right_order) = decimal(right)?;
    let order = left_sign.cmp(&right_sign);
    if !order.is_eq() || left_sign == 0 {
        return Some(order);
    }
    let magnitude = left_order
        .cmp(&right_order)
        .then_with(|| left_digits.cmp(&right_digits));
    Some(if left_sign < 0 {
        magnitude.reverse()
    } else {
        magnitude
    })
}

fn decimal(number: &str) -> Option<(i8, String, BigInt)> {
    let (sign, number) = number.strip_prefix('-').map_or((1, number), |n| (-1, n));
    if !number.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    let (digits, exponent) = number.split_once(['e', 'E']).unwrap_or((number, "0"));
    let (integer, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let digits = format!("{integer}{fraction}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return Some((0, String::new(), BigInt::from(0)));
    }
    let order = exponent.parse::<BigInt>().ok()? + significant.len() as i64 - fraction.len() as i64;
    Some((sign, significant.trim_end_matches('0').into(), order))
}
