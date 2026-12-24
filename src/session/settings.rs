use std::time::Duration;

#[derive(Debug, Clone)]
pub struct SessionSettings {
    /// A session ends when the peer sends nothing for this long, or takes nothing
    /// of what we send for this long. After a write failed, this is also the longest
    /// that we go on reading what the peer sent before.
    pub idle_timeout: Duration,
    /// After we send nothing for this long, we send a keep-alive
    pub keep_alive_interval: Duration,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            // Twice the time after which peers usually send a keep-alive
            idle_timeout: Duration::from_secs(4 * 60),
            keep_alive_interval: Duration::from_secs(2 * 60),
        }
    }
}
