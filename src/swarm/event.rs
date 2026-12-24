/// One connection to a peer. An id is never reused, so a late event of a closed
/// connection can't be taken for one of the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

/// Makes every [`SessionId`] of a client, each one once.
#[derive(Debug, Default)]
pub struct SessionIds {
    next: u64,
}

impl SessionIds {
    pub fn next_id(&mut self) -> SessionId {
        let id = SessionId(self.next);
        self.next += 1;
        id
    }
}
