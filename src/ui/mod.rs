//! The terminal UI: a progress table, redrawn in place.
//!
//! It knows only the library's public API: what the `.torrent` file says and
//! the `Stats` the client publishes.

mod terminal;

pub use terminal::Screen;

use comfy_table::{CellAlignment, ContentArrangement, Table, presets};
use rustorrent::{Metainfo, Phase, Stats, TransferRate};
use size::Size;

/// Longer names are cut short, ending in an ellipsis.
const MAX_NAME_WIDTH: usize = 40;

const HEADER: [&str; 7] = ["Name", "Size", "Progress", "Down", "Up", "Peers", "Status"];
const PEERS_COLUMN: usize = 5;

/// What the UI shows: the torrent, its latest stats, and what the client is doing.
#[derive(Debug, Clone)]
pub struct UiState {
    name: String,
    total_size: usize,
    stats: Stats,
    stage: Stage,
}

/// What the client is doing.
#[derive(Debug, Clone, Copy)]
enum Stage {
    /// It is finding the pieces that are on disk already, and has no stats yet
    Checking,
    Running,
    Stopping,
}

impl UiState {
    pub fn new(metainfo: &Metainfo) -> Self {
        let info = &metainfo.info;
        Self {
            name: info.name().to_string(),
            total_size: info.total_size(),
            stats: Stats {
                total_pieces: info.total_pieces(),
                completed_pieces: 0,
                connected_peers: 0,
                left: info.total_size() as u64,
                downloaded: 0,
                uploaded: 0,
                download_rate: TransferRate::EMPTY,
                upload_rate: TransferRate::EMPTY,
            },
            stage: Stage::Checking,
        }
    }

    /// The client has checked the files, and these are its latest stats.
    pub fn update(&mut self, stats: Stats) {
        self.stats = stats;
        self.stage = match self.stage {
            Stage::Checking | Stage::Running => Stage::Running,
            Stage::Stopping => Stage::Stopping,
        };
    }

    /// The client is told to stop, or stopped by itself.
    pub fn stop(&mut self) {
        self.stage = Stage::Stopping;
    }

    fn status(&self) -> &'static str {
        match self.stage {
            Stage::Checking => "Checking",
            Stage::Running => match self.stats.phase() {
                Phase::Leeching => "Leeching",
                Phase::Seeding => "Seeding",
            },
            Stage::Stopping => "Shutting down",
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

fn progress(stats: &Stats) -> String {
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
    use super::*;

    /// Before the files are checked
    fn state(name: &str) -> UiState {
        UiState {
            name: name.to_string(),
            total_size: 6 * 32 * 1024,
            stats: Stats {
                connected_peers: 0,
                download_rate: TransferRate::EMPTY,
                upload_rate: TransferRate::EMPTY,
                ..stats(0)
            },
            stage: Stage::Checking,
        }
    }

    fn stats(completed_pieces: usize) -> Stats {
        Stats {
            total_pieces: 6,
            completed_pieces,
            connected_peers: 3,
            left: (6 - completed_pieces as u64) * 32 * 1024,
            downloaded: 0,
            uploaded: 0,
            download_rate: TransferRate::from_bps(2048.0),
            upload_rate: TransferRate::from_bps(512.0),
        }
    }

    #[test]
    fn while_the_files_are_checked() {
        let table = render(&state("alice.txt"), None);
        assert_eq!(
            table,
            "\
┌───────────┬─────────┬────────────┬───────────┬───────────┬───────┬──────────┐
│ Name      ┆ Size    ┆ Progress   ┆ Down      ┆ Up        ┆ Peers ┆ Status   │
╞═══════════╪═════════╪════════════╪═══════════╪═══════════╪═══════╪══════════╡
│ alice.txt ┆ 192 KiB ┆ 0/6 (0.0%) ┆ 0 bytes/s ┆ 0 bytes/s ┆     0 ┆ Checking │
└───────────┴─────────┴────────────┴───────────┴───────────┴───────┴──────────┘"
        );
    }

    #[test]
    fn mid_download() {
        let mut state = state("alice.txt");
        state.update(stats(3));
        let table = render(&state, None);
        assert!(table.contains("│ alice.txt ┆ 192 KiB ┆ 3/6 (50.0%) ┆ 2.00 KiB/s ┆ 512 bytes/s ┆     3 ┆ Leeching │"), "{table}");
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
        state.stop();
        assert!(render(&state, None).contains("┆ Shutting down "));
        state.update(stats(6));
        assert!(render(&state, None).contains("┆ Shutting down "));
    }

    #[test]
    fn shutting_down_while_the_files_are_checked() {
        let mut state = state("alice.txt");
        state.stop();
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
            "alice.txt | 3/6 (50.0%) | Down: 2.00 KiB/s | Up: 512 bytes/s | Peers: 3 | Leeching"
        );
    }
}
