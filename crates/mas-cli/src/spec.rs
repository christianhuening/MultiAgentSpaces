//! Tuples and templates as command-line arguments: `KIND name=value …`.

use std::io::Read;

use mas_core::{Constraint, MetaKey, Template, Tuple, Value};
use serde::de::DeserializeOwned;

use crate::{Error, Result};

/// Reads a value: `true`, `false` and integers are what they look like, text in double
/// quotes is a JSON string, everything else is a string as it stands.
pub fn value(text: &str) -> Result<Value> {
    if text.starts_with('"') {
        let string: String = serde_json::from_str(text)
            .map_err(|e| Error::new(format!("{text} is no JSON string: {e}")))?;
        return Ok(string.into());
    }
    Ok(match text {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        // Only the usual spelling, so that a digest of digits or `007` remains a string.
        _ => match text.parse::<i64>() {
            Ok(n) if n.to_string() == text => Value::Int(n),
            _ => text.into(),
        },
    })
}

/// Reads a constraint: an object such as `{"in":["a","b"]}` or `{"prefix":"x"}`, or a value
/// it must be equal to.
fn constraint(text: &str) -> Result<Constraint> {
    if text.starts_with('{') {
        return serde_json::from_str(text)
            .map_err(|e| Error::new(format!("{text} is no constraint: {e}")));
    }
    Ok(Constraint::Eq(value(text)?))
}

fn split(arg: &str) -> Result<(&str, &str)> {
    match arg.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name, value)),
        _ => Err(Error::new(format!("{arg:?} is not of the form name=value"))),
    }
}

/// A template from `KIND` and `name=value` arguments. A name with `@` in front is an
/// attribute of the envelope: `@id`, `@author`, `@owner`, `@role`, `@provider`, `@model`,
/// `@attempt`, `@leased` or `@dead`.
pub fn template(space: &str, kind: &str, args: &[String]) -> Result<Template> {
    let mut template = Template::new(space, kind);
    for arg in args {
        let (name, text) = split(arg)?;
        let constraint = constraint(text)?;
        let twice = match name.strip_prefix('@') {
            Some(name) => {
                let key: MetaKey = serde_json::from_value(name.into())
                    .map_err(|_| Error::new(format!("there is no envelope attribute @{name}")))?;
                template.meta.insert(key, constraint).is_some()
            }
            None => template
                .fields
                .insert(name.to_owned(), constraint)
                .is_some(),
        };
        if twice {
            return Err(Error::new(format!("{name} is given twice")));
        }
    }
    Ok(template)
}

/// A tuple from `KIND` and `name=value` arguments.
pub fn tuple(space: &str, kind: &str, args: &[String]) -> Result<Tuple> {
    let mut tuple = Tuple::new(space, kind);
    for arg in args {
        let (name, text) = split(arg)?;
        if tuple.fields.insert(name.to_owned(), value(text)?).is_some() {
            return Err(Error::new(format!("{name} is given twice")));
        }
    }
    Ok(tuple)
}

/// Reads all of a file, or of standard input for `-`.
pub fn read_input(source: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let read = if source == "-" {
        std::io::stdin().lock().read_to_end(&mut bytes)
    } else {
        std::fs::File::open(source).and_then(|mut f| f.read_to_end(&mut bytes))
    };
    read.map_err(Error::io(source.as_ref()))?;
    Ok(bytes)
}

/// Reads JSON from a file, or from standard input for `-`.
pub fn read_json<T: DeserializeOwned>(source: &str) -> Result<T> {
    let bytes = read_input(source)?;
    serde_json::from_slice(&bytes).map_err(|e| Error::new(format!("{source}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mas_core::Range;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn templates_and_tuples() {
        let args = strings(&[
            "realm=b",
            "round={\"range\":{\"min\":2}}",
            "note=a=b",
            "empty=",
            "digits=\"12\"",
            "@leased=false",
        ]);
        let expected = Template::new("dev", "task")
            .eq("realm", "b")
            .eq("note", "a=b")
            .eq("empty", "")
            .eq("digits", "12")
            .leased(false);
        let mut expected = expected;
        let range = Range {
            min: Some(2),
            max: None,
        };
        expected
            .fields
            .insert("round".into(), Constraint::Range(range));
        assert_eq!(template("dev", "task", &args).unwrap(), expected);

        let args = strings(&["n=-3", "zero=007", "yes=true", "s=x"]);
        let expected = Tuple::new("dev", "k")
            .field("n", -3)
            .field("zero", "007")
            .field("yes", true)
            .field("s", "x");
        assert_eq!(tuple("dev", "k", &args).unwrap(), expected);

        for bad in [&["x"][..], &["=1"], &["a=1", "a=2"], &["a={}"], &["@no=1"]] {
            assert!(template("dev", "k", &strings(bad)).is_err(), "{bad:?}");
        }
    }
}
