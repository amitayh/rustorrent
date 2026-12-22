use crate::core::TransferRate;

/// Traffic with a single peer during one stats interval (not cumulative).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerTraffic {
    pub upload: TransferRate,
    pub download: TransferRate,
}
