use std::{
    collections::BTreeMap,
    io::{Error, ErrorKind, Result},
};

use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;

use crate::bencoding::Value;
use crate::core::AsyncDecoder;

const BUFFER_SIZE: usize = 1024 * 8;
/// The most lists and dictionaries inside one another. A value nested any deeper
/// could overflow the stack, when it is dropped if not before.
const MAX_DEPTH: usize = 64;

impl AsyncDecoder for Value {
    async fn decode<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Self> {
        let mut parser = Parser::new();
        let mut buf = [0; BUFFER_SIZE];
        loop {
            let read = stream.read(&mut buf).await?;
            if read == 0 {
                break;
            }
            parser.consume_slice(&buf[0..read])?
        }
        parser.result()
    }
}

#[derive(Debug)]
struct Parser {
    state: State,
    stack: Vec<StackState>,
    position: usize,
}

#[derive(Debug)]
enum State {
    Ready,
    Integer(Option<i64>, i64),
    StringLength(usize),
    /// The bytes so far, and how many there will be
    StringContents(Vec<u8>, usize),
    Done(Value),
}

#[derive(Debug)]
enum StackState {
    List(Vec<Value>),
    Dictionary(Option<String>, BTreeMap<String, Value>),
}

impl StackState {
    fn new_list() -> Self {
        Self::List(Vec::new())
    }

    fn new_dictionary() -> Self {
        Self::Dictionary(None, BTreeMap::new())
    }
}

impl Parser {
    fn new() -> Self {
        Self {
            state: State::Ready,
            stack: Vec::new(),
            position: 0,
        }
    }

    fn consume_slice(&mut self, bytes: &[u8]) -> Result<()> {
        for byte in bytes {
            self.consume(*byte)?;
        }
        Ok(())
    }

    fn consume(&mut self, byte: u8) -> Result<()> {
        match (&mut self.state, byte) {
            // Integer
            (State::Ready, b'i') => {
                self.state = State::Integer(None, 1);
            }
            (State::Integer(None, sign), b'-') => {
                *sign = -1;
            }
            (State::Integer(Some(0), _), b'0'..=b'9') => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "leading zeros not allowed",
                ));
            }
            (State::Integer(integer, sign), b'0'..=b'9') => {
                // The sign goes on each digit, so that i64::MIN fits
                let digit = *sign * i64::from(byte - b'0');
                let value = integer
                    .unwrap_or(0)
                    .checked_mul(10)
                    .and_then(|value| value.checked_add(digit))
                    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "integer too large"))?;
                *integer = Some(value);
            }
            (State::Integer(Some(0), -1), b'e') => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "negative zero not allowed",
                ));
            }
            (&mut State::Integer(Some(integer), _), b'e') => {
                self.emit(Value::Integer(integer))?;
            }

            // List
            (State::Ready, b'l') => {
                self.open(StackState::new_list())?;
            }

            // Dictionary
            (State::Ready, b'd') => {
                self.open(StackState::new_dictionary())?;
            }

            // String
            (State::Ready, b'0'..=b'9') => {
                let digit = usize::from(byte - b'0');
                self.state = State::StringLength(digit);
            }
            (State::StringLength(0), b'0'..=b'9') => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "leading zeros not allowed",
                ));
            }
            (State::StringLength(length), b'0'..=b'9') => {
                let digit = usize::from(byte - b'0');
                *length = length
                    .checked_mul(10)
                    .and_then(|length| length.checked_add(digit))
                    .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "string too long"))?;
            }
            (State::StringLength(0), b':') => {
                self.emit(Value::String(Vec::new()))?;
            }
            (&mut State::StringLength(length), b':') => {
                // The string grows as its bytes arrive: the length is only a claim
                self.state = State::StringContents(Vec::new(), length);
            }
            (State::StringContents(bytes, length), _) => {
                bytes.push(byte);
                if bytes.len() == *length {
                    let string = std::mem::take(bytes);
                    self.emit(Value::String(string))?;
                }
            }

            // End collection (only valid between tokens)
            (State::Ready, b'e') => match self.stack.pop() {
                Some(StackState::List(list)) => {
                    self.emit(Value::List(list))?;
                }
                Some(StackState::Dictionary(_, entries)) => {
                    self.emit(Value::Dictionary(entries))?;
                }
                None => {
                    return Err(Error::new(ErrorKind::InvalidInput, "nothing to close"));
                }
            },

            // Ignore trailing whitespace
            (State::Done(_), b'\n' | b'\r' | b' ') => return Ok(()),

            // Unexpected input
            _ => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    format!("unexpected byte 0x{byte:02x} at position {}", self.position),
                ));
            }
        }
        self.position += 1;
        Ok(())
    }

    /// Starts a list or a dictionary.
    fn open(&mut self, collection: StackState) -> Result<()> {
        if self.stack.len() == MAX_DEPTH {
            return Err(Error::new(ErrorKind::InvalidInput, "nested too deeply"));
        }
        self.stack.push(collection);
        Ok(())
    }

    fn emit(&mut self, value: Value) -> Result<()> {
        match (self.stack.last_mut(), value) {
            (Some(StackState::List(list)), value) => {
                list.push(value);
                self.state = State::Ready;
            }
            (Some(StackState::Dictionary(key @ None, _)), Value::String(string)) => {
                let string = String::from_utf8(string).map_err(|_| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "dictionary key should be valid utf8",
                    )
                })?;
                *key = Some(string);
                self.state = State::Ready;
            }
            (Some(StackState::Dictionary(None, _)), _) => {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "only string keys are allowed in dictionaries",
                ));
            }
            (Some(StackState::Dictionary(key, entries)), value) => {
                let key = key.take().expect("key must be present");
                entries.insert(key, value);
                self.state = State::Ready;
            }
            (None, value) => {
                self.state = State::Done(value);
            }
        }
        Ok(())
    }

    fn result(self) -> Result<Value> {
        match self.state {
            State::Done(value) => Ok(value),
            _ => Err(Error::new(ErrorKind::UnexpectedEof, "incomplete")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use tokio::io::BufReader;

    use super::*;

    async fn decode<const N: usize>(input: &[u8; N]) -> Result<Value> {
        let cursor = Cursor::new(input);
        let mut buf = BufReader::new(cursor);
        Value::decode(&mut buf).await
    }

    #[tokio::test]
    async fn parse_error() {
        let result = decode(b"foo").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn string() {
        let result = decode(b"3:foo").await;

        assert_eq!(result.unwrap(), Value::string("foo"));
    }

    #[tokio::test]
    async fn positive_integer() {
        let result = decode(b"i3e").await;

        assert_eq!(result.unwrap(), Value::Integer(3));
    }

    #[tokio::test]
    async fn multi_digit_integer() {
        let result = decode(b"i42e").await;

        assert_eq!(result.unwrap(), Value::Integer(42));
    }

    #[tokio::test]
    async fn negative_integer() {
        let result = decode(b"i-1e").await;

        assert_eq!(result.unwrap(), Value::Integer(-1));
    }

    #[tokio::test]
    async fn zero() {
        let result = decode(b"i0e").await;

        assert_eq!(result.unwrap(), Value::Integer(0));
    }

    #[tokio::test]
    async fn integer_with_inner_zeros() {
        let result = decode(b"i100e").await;

        assert_eq!(result.unwrap(), Value::Integer(100));
    }

    #[tokio::test]
    async fn fail_for_double_zero() {
        let result = decode(b"i00e").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fail_for_empty_integer_inside_list() {
        let result = decode(b"lie").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fail_for_sign_only_integer_inside_list() {
        let result = decode(b"li-e").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fail_for_unterminated_string_length_inside_list() {
        let result = decode(b"l3e").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fail_for_minus_zero() {
        let result = decode(b"i-0e").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn fail_for_leading_zero() {
        let result = decode(b"i03e").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn empty_list() {
        let result = decode(b"le").await;

        assert_eq!(result.unwrap(), Value::list());
    }

    #[tokio::test]
    async fn non_empty_list() {
        let result = decode(b"li1ei2ei3ee").await;

        assert_eq!(
            result.unwrap(),
            Value::list()
                .with_value(Value::Integer(1))
                .with_value(Value::Integer(2))
                .with_value(Value::Integer(3))
        );
    }

    #[tokio::test]
    async fn nested_list() {
        let result = decode(b"li1eli2ei3eee").await;

        assert_eq!(
            result.unwrap(),
            Value::list().with_value(Value::Integer(1)).with_value(
                Value::list()
                    .with_value(Value::Integer(2))
                    .with_value(Value::Integer(3))
            )
        );
    }

    #[tokio::test]
    async fn heterogeneous_list() {
        let result = decode(b"l3:fooi42ee").await;

        assert_eq!(
            result.unwrap(),
            Value::list()
                .with_value(Value::string("foo"))
                .with_value(Value::Integer(42))
        );
    }

    #[tokio::test]
    async fn empty_dictionary() {
        let result = decode(b"de").await;

        assert_eq!(result.unwrap(), Value::dictionary());
    }

    #[tokio::test]
    async fn non_empty_dictionary() {
        let result = decode(b"d3:cow3:moo4:spam4:eggse").await;

        assert_eq!(
            result.unwrap(),
            Value::dictionary()
                .with_entry("cow", Value::string("moo"))
                .with_entry("spam", Value::string("eggs"))
        );
    }

    #[tokio::test]
    async fn fail_for_non_string_keys() {
        let result = decode(b"di1ei2ee").await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn deeply_nested_structure() {
        let result = decode(b"d3:food3:barl3:bazee3:quxi42ee").await;

        assert_eq!(
            result.unwrap(),
            Value::dictionary()
                .with_entry(
                    "foo",
                    Value::dictionary()
                        .with_entry("bar", Value::list().with_value(Value::string("baz")))
                )
                .with_entry("qux", Value::Integer(42))
        );
    }

    #[tokio::test]
    async fn ignore_trailing_whitespace() {
        let result = decode(b"i42e ").await;

        assert_eq!(result.unwrap(), Value::Integer(42));
    }

    async fn decode_slice(mut input: &[u8]) -> Result<Value> {
        Value::decode(&mut input).await
    }

    fn nested(depth: usize) -> Vec<u8> {
        [b"l".repeat(depth), b"e".repeat(depth)].concat()
    }

    #[tokio::test]
    async fn empty_string() {
        assert_eq!(decode(b"0:").await.unwrap(), Value::string(""));
        assert_eq!(
            decode(b"d5:peers0:e").await.unwrap(),
            Value::dictionary().with_entry("peers", Value::string(""))
        );
        assert_eq!(
            decode(b"l0:0:e").await.unwrap(),
            Value::list()
                .with_value(Value::string(""))
                .with_value(Value::string(""))
        );
    }

    #[tokio::test]
    async fn fail_for_leading_zero_in_a_string_length() {
        assert!(decode(b"03:foo").await.is_err());
        assert!(decode(b"00:").await.is_err());
    }

    #[tokio::test]
    async fn fail_for_a_string_longer_than_the_input() {
        assert!(decode(b"d5:peers99999999999999999:").await.is_err());
        assert!(decode(b"9999999999:abc").await.is_err());
    }

    #[tokio::test]
    async fn fail_for_a_string_length_that_overflows() {
        // 2^64 + 1, which would wrap to 1
        assert!(decode(b"18446744073709551617:a").await.is_err());
    }

    #[tokio::test]
    async fn integers_up_to_the_limits() {
        assert_eq!(
            decode(b"i9223372036854775807e").await.unwrap(),
            Value::Integer(i64::MAX)
        );
        assert_eq!(
            decode(b"i-9223372036854775808e").await.unwrap(),
            Value::Integer(i64::MIN)
        );
    }

    #[tokio::test]
    async fn fail_for_an_integer_that_overflows() {
        assert!(decode(b"i9223372036854775808e").await.is_err());
        assert!(decode(b"i-9223372036854775809e").await.is_err());
        assert!(decode(b"i99999999999999999999e").await.is_err());
    }

    #[tokio::test]
    async fn nesting_is_limited() {
        assert!(decode_slice(&nested(32)).await.is_ok());
        assert!(decode_slice(&nested(65)).await.is_err());
        let dictionaries = b"d1:a".repeat(65);
        assert!(decode_slice(&dictionaries).await.is_err());
    }

    #[tokio::test]
    async fn very_deep_nesting_is_an_error() {
        assert!(decode_slice(&nested(20_000)).await.is_err());
    }

    #[tokio::test]
    async fn errors_are_short() {
        let mut input = b"l100000:".to_vec();
        input.extend_from_slice(&[b'a'; 100_000]);
        input.push(b'?');

        let error = decode_slice(&input).await.unwrap_err().to_string();

        assert!(error.len() < 100, "{} bytes", error.len());
    }
}
