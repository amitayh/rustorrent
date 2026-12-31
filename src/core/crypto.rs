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
        write!(f, "Md5({})", hex::encode(self.0))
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
        write!(f, "Sha1({})", hex::encode(self.0))
    }
}
