/// Whether any connected peer has announced a piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    Orphan,
    Available,
}
