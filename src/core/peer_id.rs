use std::fmt::{Debug, Formatter};

use anyhow::{Error, Result, anyhow};
use rand::RngCore;

#[derive(PartialEq, Clone)]
pub struct PeerId(pub [u8; 20]);

impl PeerId {
    pub fn random() -> Self {
        let mut data = [0; 20];
        rand::rng().fill_bytes(&mut data);
        Self(data)
    }
}

impl TryFrom<Vec<u8>> for PeerId {
    type Error = Error;

    fn try_from(value: Vec<u8>) -> Result<Self> {
        let bytes = value
            .try_into()
            .map_err(|err| anyhow!("invalid peer id {:?}", err))?;
        Ok(PeerId(bytes))
    }
}

impl Debug for PeerId {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match String::from_utf8(self.0.to_vec()) {
            Ok(string) => write!(f, "{:?}", string),
            Err(_) => write!(f, "<peer id={}>", hex::encode(self.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_exactly_20_bytes() {
        assert_eq!(PeerId::try_from(vec![7; 20]).unwrap(), PeerId([7; 20]));
        assert!(PeerId::try_from(vec![7; 19]).is_err());
        assert!(PeerId::try_from(vec![7; 21]).is_err());
    }

    #[test]
    fn prints_as_text_when_it_is_text_and_as_hex_otherwise() {
        assert_eq!(
            format!("{:?}", PeerId(*b"-TR3000-47qm0ov7eav4")),
            "\"-TR3000-47qm0ov7eav4\""
        );
        assert_eq!(
            format!("{:?}", PeerId([0xff; 20])),
            format!("<peer id={}>", "ff".repeat(20))
        );
    }
}
