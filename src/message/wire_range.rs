/// A piece, offset and length as sent on the wire, not checked yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireRange {
    pub piece: usize,
    pub offset: usize,
    pub length: usize,
}

impl WireRange {
    pub fn new(piece: usize, offset: usize, length: usize) -> Self {
        Self {
            piece,
            offset,
            length,
        }
    }
}
