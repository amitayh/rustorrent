use tokio_util::bytes::Bytes;

/// The bytes of a whole piece: the data of its blocks, in order.
#[derive(PartialEq, Eq, Clone)]
pub struct PieceData(Vec<Bytes>);

impl PieceData {
    /// The data of each block, in order.
    pub fn blocks(&self) -> impl Iterator<Item = &Bytes> {
        self.0.iter()
    }
}

impl From<Vec<Bytes>> for PieceData {
    fn from(blocks: Vec<Bytes>) -> Self {
        Self(blocks)
    }
}

impl std::fmt::Debug for PieceData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let size: usize = self.blocks().map(Bytes::len).sum();
        write!(f, "PieceData(<{size} bytes>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_blocks_in_order() {
        let blocks = [Bytes::from_static(b"abc"), Bytes::from_static(b"de")];
        let data = PieceData::from(blocks.to_vec());
        assert!(data.blocks().eq(&blocks));
    }

    #[test]
    fn debug_shows_the_size_and_not_the_bytes() {
        let data = PieceData::from(vec![Bytes::from_static(b"abc"), Bytes::from_static(b"de")]);
        assert_eq!(format!("{data:?}"), "PieceData(<5 bytes>)");
    }
}
