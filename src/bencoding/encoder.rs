use crate::bencoding::Value;

impl Value {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        self.append_to(&mut bytes);
        bytes
    }

    fn append_to(&self, dest: &mut Vec<u8>) {
        match self {
            Self::String(string) => append_string(string, dest),
            Self::Integer(integer) => dest.extend_from_slice(format!("i{}e", integer).as_bytes()),
            Self::List(values) => {
                dest.push(b'l');
                for value in values {
                    value.append_to(dest);
                }
                dest.push(b'e');
            }
            Self::Dictionary(entries) => {
                dest.push(b'd');
                for (key, value) in entries {
                    append_string(key.as_bytes(), dest);
                    value.append_to(dest);
                }
                dest.push(b'e');
            }
        }
    }
}

fn append_string(string: &[u8], dest: &mut Vec<u8>) {
    dest.extend_from_slice(format!("{}:", string.len()).as_bytes());
    dest.extend_from_slice(string);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer() {
        let buffer = Value::Integer(42).encode();

        assert_eq!(buffer, "i42e".as_bytes());
    }

    #[test]
    fn string() {
        let buffer = Value::string("foo").encode();

        assert_eq!(buffer, "3:foo".as_bytes());
    }

    #[test]
    fn list() {
        let buffer = Value::list()
            .with_value(Value::string("foo"))
            .with_value(Value::string("bar"))
            .encode();

        assert_eq!(buffer, "l3:foo3:bare".as_bytes());
    }

    #[test]
    fn dictionary() {
        let buffer = Value::dictionary()
            .with_entry("foo", Value::Integer(1))
            .with_entry("bar", Value::Integer(2))
            .encode();

        // Dictionary keys are sorted
        assert_eq!(buffer, "d3:bari2e3:fooi1ee".as_bytes());
    }
}
