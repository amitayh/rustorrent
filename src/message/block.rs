use crate::message::Message;

/// A piece, offset and length as sent on the wire, not checked yet.
#[derive(Debug, PartialEq, Clone, Copy, Eq, Hash)]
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

#[derive(PartialEq, Eq, Clone)]
pub struct BlockData {
    pub piece: usize,
    pub offset: usize,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for BlockData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockData")
            .field("piece", &self.piece)
            .field("offset", &self.offset)
            .field("data", &format_args!("<{} bytes>", self.data.len()))
            .finish()
    }
}

impl From<BlockData> for Message {
    fn from(value: BlockData) -> Self {
        Self::Block {
            piece: value.piece,
            offset: value.offset,
            data: value.data.into(),
        }
    }
}

impl From<&BlockData> for WireRange {
    fn from(value: &BlockData) -> Self {
        Self::new(value.piece, value.offset, value.data.len())
    }
}
