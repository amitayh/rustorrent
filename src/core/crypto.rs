use sha1::Digest;

use crate::{bencoding::Value, core::Encoder};

#[derive(PartialEq, Clone)]
pub struct Md5(pub [u8; 16]);

impl Md5 {
    #[cfg(test)]
    pub fn from_hex(hex: &str) -> Option<Self> {
        let bytes = hex::decode(hex).ok()?;
        let bytes = bytes.try_into().ok()?;
        Some(Self(bytes))
    }
}

impl std::fmt::Debug for Md5 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Md5(")?;
        for byte in self.0 {
            write!(f, "{:02x}", byte)?;
        }
        write!(f, ")")
    }
}

#[derive(PartialEq, Eq, Clone)]
pub struct Sha1(pub [u8; 20]);

impl Sha1 {
    #[cfg(test)]
    pub fn from_hex(hex: &str) -> Option<Self> {
        let bytes = hex::decode(hex).ok()?;
        let bytes = bytes.try_into().ok()?;
        Some(Self(bytes))
    }
}

impl std::fmt::Debug for Sha1 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Sha1(")?;
        for byte in self.0 {
            write!(f, "{:02x}", byte)?;
        }
        write!(f, ")")
    }
}

impl From<&Value> for Sha1 {
    fn from(value: &Value) -> Self {
        let mut encoded = Vec::new();
        value
            .encode(&mut encoded)
            .expect("encoding to memory can't fail");
        Sha1(sha1::Sha1::digest(&encoded).into())
    }
}
