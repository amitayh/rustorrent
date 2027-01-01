/// A piece, offset and length as sent on the wire, not checked yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireRange {
    pub piece: u32,
    pub offset: u32,
    pub length: u32,
}

impl WireRange {
    pub fn new(piece: u32, offset: u32, length: u32) -> Self {
        Self {
            piece,
            offset,
            length,
        }
    }
}
