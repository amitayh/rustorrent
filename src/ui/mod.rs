//! The terminal UI: a progress table, redrawn in place.
//!
//! It knows only the library's public API: what the `.torrent` file says and
//! the `TorrentStats` the client publishes.

mod terminal;

pub use terminal::Screen;

use comfy_table::{CellAlignment, ContentArrangement, Table, presets};
use rustorrent::{Metainfo, TorrentStats};
use size::Size;

/// Longer names are cut short, ending in an ellipsis.
const MAX_NAME_WIDTH: usize = 40;

const HEADER: [&str; 7] = ["Name", "Size", "Progress", "Down", "Up", "Peers", "Status"];
const PEERS_COLUMN: usize = 5;

/// What the UI shows: the torrent, its latest stats, and whether it is stopping.
#[derive(Debug, Clone)]
pub struct UiState {
    name: String,
    total_size: usize,
    stats: TorrentStats,
    shutting_down: bool,
}

impl UiState {
    pub fn new(metainfo: &Metainfo) -> Self {
        let info = &metainfo.info;
        Self {
            name: info.name().to_string(),
            total_size: info.total_size(),
            stats: TorrentStats::new(info.total_pieces(), 0),
            shutting_down: false,
        }
    }

    pub fn update(&mut self, stats: TorrentStats) {
        self.stats = stats;
    }

    pub fn shut_down(&mut self) {
        self.shutting_down = true;
    }

    fn status(&self) -> &'static str {
        if self.shutting_down {
            "Shutting down"
        } else if self.stats.download_complete() {
            "Seeding"
        } else {
            "Downloading"
        }
    }
}

/// The progress table; with a width, cells wrap so no line is wider.
pub fn render(state: &UiState, width: Option<u16>) -> String {
    let stats = &state.stats;
    let mut table = Table::new();
    // No terminal queries or colours: the output depends only on the input
    table.force_no_tty().load_preset(presets::UTF8_FULL);
    if let Some(width) = width {
        table
            .set_content_arrangement(ContentArrangement::Dynamic)
            .set_width(width);
    }
    table.set_header(HEADER).add_row([
        truncate(&state.name, MAX_NAME_WIDTH),
        Size::from_bytes(state.total_size).to_string(),
        progress(stats),
        stats.download_rate.to_string(),
        stats.upload_rate.to_string(),
        stats.connected_peers.to_string(),
        state.status().to_string(),
    ]);
    if let Some(column) = table.column_mut(PEERS_COLUMN) {
        column.set_cell_alignment(CellAlignment::Right);
    }
    table.to_string()
}

/// One plain line, for when the output is not a terminal.
pub fn render_line(state: &UiState) -> String {
    let stats = &state.stats;
    format!(
        "{} | {} | Down: {} | Up: {} | Peers: {} | {}",
        state.name,
        progress(stats),
        stats.download_rate,
        stats.upload_rate,
        stats.connected_peers,
        state.status()
    )
}

fn progress(stats: &TorrentStats) -> String {
    format!(
        "{}/{} ({:.1}%)",
        stats.completed_pieces,
        stats.total_pieces,
        stats.completed_percentage()
    )
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let kept: String = text.chars().take(max_chars - 1).collect();
        format!("{kept}…")
    }
}

#[cfg(test)]
mod tests {
    use rustorrent::TransferRate;

    use super::*;

    fn state(name: &str) -> UiState {
        UiState {
            name: name.to_string(),
            total_size: 6 * 32 * 1024,
            stats: TorrentStats::new(6, 0),
            shutting_down: false,
        }
    }

    fn stats(completed_pieces: usize) -> TorrentStats {
        TorrentStats {
            connected_peers: 3,
            download_rate: TransferRate::from_bps(2048.0),
            upload_rate: TransferRate::from_bps(512.0),
            ..TorrentStats::new(6, completed_pieces)
        }
    }

    #[test]
    fn before_the_first_stats() {
        let table = render(&state("alice.txt"), None);
        assert_eq!(
            table,
            "\
┌───────────┬─────────┬────────────┬───────────┬───────────┬───────┬─────────────┐
│ Name      ┆ Size    ┆ Progress   ┆ Down      ┆ Up        ┆ Peers ┆ Status      │
╞═══════════╪═════════╪════════════╪═══════════╪═══════════╪═══════╪═════════════╡
│ alice.txt ┆ 192 KiB ┆ 0/6 (0.0%) ┆ 0 bytes/s ┆ 0 bytes/s ┆     0 ┆ Downloading │
└───────────┴─────────┴────────────┴───────────┴───────────┴───────┴─────────────┘"
        );
    }

    #[test]
    fn mid_download() {
        let mut state = state("alice.txt");
        state.update(stats(3));
        let table = render(&state, None);
        assert!(table.contains("│ alice.txt ┆ 192 KiB ┆ 3/6 (50.0%) ┆ 2.00 KiB/s ┆ 512 bytes/s ┆     3 ┆ Downloading │"), "{table}");
    }

    #[test]
    fn seeding_once_every_piece_is_complete() {
        let mut state = state("alice.txt");
        state.update(stats(6));
        assert!(render(&state, None).contains("┆ Seeding "));
    }

    #[test]
    fn shutting_down_wins_over_seeding() {
        let mut state = state("alice.txt");
        state.update(stats(6));
        state.shut_down();
        assert!(render(&state, None).contains("┆ Shutting down "));
    }

    #[test]
    fn long_names_are_truncated() {
        let table = render(&state(&"x".repeat(100)), None);
        assert!(
            table.contains(&format!("│ {}… ┆", "x".repeat(MAX_NAME_WIDTH - 1))),
            "{table}"
        );
    }

    #[test]
    fn lines_fit_the_given_width() {
        let mut state = state("alice.txt");
        state.update(stats(3));
        let table = render(&state, Some(50));
        assert!(
            table.lines().all(|line| line.chars().count() <= 50),
            "{table}"
        );
    }

    #[test]
    fn plain_line() {
        let mut state = state("alice.txt");
        state.update(stats(3));
        assert_eq!(
            render_line(&state),
            "alice.txt | 3/6 (50.0%) | Down: 2.00 KiB/s | Up: 512 bytes/s | Peers: 3 | Downloading"
        );
    }
}
