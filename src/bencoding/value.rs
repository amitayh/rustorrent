use std::{
    collections::BTreeMap,
    fmt::{Debug, Formatter},
    time::Duration,
};

use anyhow::{Error, Result, anyhow};
use sha1::Digest;

use crate::core::{Md5, Sha1};

#[derive(PartialEq, Clone)]
pub enum Value {
    String(Vec<u8>),
    Integer(i64),
    List(Vec<Value>),
    Dictionary(BTreeMap<String, Value>),
}

impl Value {
    pub fn string(str: &str) -> Self {
        Self::String(str.as_bytes().to_vec())
    }

    pub fn list() -> Self {
        Self::List(Vec::new())
    }

    pub fn with_value(mut self, value: Value) -> Self {
        if let Self::List(values) = &mut self {
            values.push(value);
        } else {
            panic!("unable to add values to {}", self.type_name());
        }
        self
    }

    pub fn dictionary() -> Self {
        Self::Dictionary(BTreeMap::new())
    }

    pub fn with_entry(mut self, key: &str, value: Value) -> Self {
        if let Self::Dictionary(entries) = &mut self {
            entries.insert(key.to_string(), value);
        } else {
            panic!("unable to add entries to {}", self.type_name());
        }
        self
    }

    pub fn try_remove_entry(&mut self, key: &str) -> Result<Option<Value>> {
        match self {
            Value::Dictionary(entries) => Ok(entries.remove(key)),
            _ => Err(self.type_mismatch("Dictionary")),
        }
    }

    pub fn remove_entry(&mut self, key: &str) -> Result<Value> {
        match self.try_remove_entry(key) {
            Ok(Some(value)) => Ok(value),
            Ok(None) => Err(anyhow!("key missing: {:?}", key)),
            Err(err) => Err(err),
        }
    }

    fn type_name(&self) -> &'static str {
        match self {
            Self::String(_) => "String",
            Self::Integer(_) => "Integer",
            Self::List(_) => "List",
            Self::Dictionary(_) => "Dictionary",
        }
    }

    /// Names only the type of `self`: the value may be huge, and errors are logged.
    fn type_mismatch(&self, expected: &str) -> Error {
        anyhow!(
            "type mismatch. expected {expected}, got {}",
            self.type_name()
        )
    }
}

impl Debug for Value {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::String(bytes) => match String::from_utf8(bytes.clone()) {
                Ok(string) => write!(f, "{:?}", string),
                Err(_) => write!(f, "<binary length={}>", bytes.len()),
            },
            Self::Integer(integer) => write!(f, "{}", integer),
            Self::List(list) => write!(f, "{:?}", list),
            Self::Dictionary(dictionary) => write!(f, "{:?}", dictionary),
        }
    }
}

impl TryFrom<Value> for Vec<u8> {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        match value {
            Value::String(bytes) => Ok(bytes),
            _ => Err(value.type_mismatch("String")),
        }
    }
}

impl TryFrom<Value> for String {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        Ok(String::from_utf8(value.try_into()?)?)
    }
}

impl TryFrom<Value> for i64 {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        match value {
            Value::Integer(integer) => Ok(integer),
            _ => Err(value.type_mismatch("Integer")),
        }
    }
}

impl TryFrom<Value> for u16 {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        Ok(i64::try_from(value)?.try_into()?)
    }
}

impl TryFrom<Value> for usize {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        Ok(i64::try_from(value)?.try_into()?)
    }
}

impl TryFrom<Value> for Duration {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let seconds = i64::try_from(value)?.try_into()?;
        Ok(Duration::from_secs(seconds))
    }
}

impl TryFrom<Value> for Vec<Value> {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        match value {
            Value::List(list) => Ok(list),
            _ => Err(value.type_mismatch("List")),
        }
    }
}

impl TryFrom<Value> for Md5 {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        let text: Vec<u8> = value.try_into()?;
        match hex::decode(text)?.try_into() {
            Ok(md5) => Ok(Md5(md5)),
            Err(_) => Err(anyhow!("invalid md5")),
        }
    }
}

impl From<&Value> for Sha1 {
    fn from(value: &Value) -> Self {
        Sha1(sha1::Sha1::digest(value.encode()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_mismatch_names_the_types_and_not_the_value() {
        let big = Value::List(vec![Value::string("secret"); 1000]);

        let as_text = String::try_from(big.clone()).unwrap_err();
        let as_dictionary = big.clone().remove_entry("key").unwrap_err();

        assert_eq!(
            as_text.to_string(),
            "type mismatch. expected String, got List"
        );
        assert_eq!(
            as_dictionary.to_string(),
            "type mismatch. expected Dictionary, got List"
        );
        assert!(format!("{as_text:?}").len() < 1000);
    }

    #[test]
    fn numbers_that_do_not_fit_are_refused() {
        u16::try_from(Value::Integer(-1)).unwrap_err();
        u16::try_from(Value::Integer(1 << 16)).unwrap_err();
        usize::try_from(Value::Integer(-1)).unwrap_err();
        Duration::try_from(Value::Integer(-1)).unwrap_err();
    }
}
