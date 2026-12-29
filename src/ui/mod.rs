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
    total_pieces: usize,
    /// `None` until the client has checked which pieces are on disk already
    stats: Option<Stats>,
    stage: Stage,
}

/// Whether the client goes on.
#[derive(Debug, Clone, Copy)]
enum Stage {
    Running,
    Stopping,
}

impl UiState {
    pub fn new(metainfo: &Metainfo) -> Self {
        let info = &metainfo.info;
        Self {
            name: info.name().to_string(),
            total_size: info.total_size(),
            total_pieces: info.total_pieces(),
            stats: None,
            stage: Stage::Running,
        }
    }

    /// The client has checked the files, and these are its latest stats.
    pub fn update(&mut self, stats: Stats) {
        self.stats = Some(stats);
    }

    /// The client is told to stop, or stopped by itself.
    pub fn stop(&mut self) {
        self.stage = Stage::Stopping;
    }

    fn status(&self) -> &'static str {
        match self.stage {
            Stage::Running => match self.stats.as_ref().map(Stats::phase) {
                None => "Checking",
                Some(Phase::Leeching) => "Leeching",
                Some(Phase::Seeding) => "Seeding",
            },
            Stage::Stopping => "Shutting down",
        }
    }

    /// The progress, the rates down and up, and the number of peers. They are all 0 until
    /// there are stats.
    fn numbers(&self) -> [String; 4] {
        match &self.stats {
            None => [
                format!("0/{} (0.0%)", self.total_pieces),
                TransferRate::EMPTY.to_string(),
                TransferRate::EMPTY.to_string(),
                "0".to_string(),
            ],
            Some(stats) => [
                format!(
                    "{}/{} ({:.1}%)",
                    stats.completed_pieces,
                    stats.total_pieces,
                    stats.completed_percentage()
                ),
                stats.download.rate.to_string(),
                stats.upload.rate.to_string(),
                stats.connected_peers.to_string(),
            ],
        }
    }
}

/// The progress table; with a width, cells wrap so no line is wider.
pub fn render(state: &UiState, width: Option<u16>) -> String {
    let [progress, down, up, peers] = state.numbers();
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
        progress,
        down,
        up,
        peers,
        state.status().to_string(),
    ]);
    if let Some(column) = table.column_mut(PEERS_COLUMN) {
        column.set_cell_alignment(CellAlignment::Right);
    }
    table.to_string()
}

/// One plain line, for when the output is not a terminal.
pub fn render_line(state: &UiState) -> String {
    let [progress, down, up, peers] = state.numbers();
    format!(
        "{} | {progress} | Down: {down} | Up: {up} | Peers: {peers} | {}",
        state.name,
        state.status()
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
    use rustorrent::Traffic;

    use super::*;

    /// Before the files are checked
    fn state(name: &str) -> UiState {
        UiState {
            name: name.to_string(),
            total_size: 6 * 32 * 1024,
            total_pieces: 6,
            stats: None,
            stage: Stage::Running,
        }
    }

    fn stats(completed_pieces: usize) -> Stats {
        Stats {
            total_pieces: 6,
            completed_pieces,
            connected_peers: 3,
            left: (6 - completed_pieces as u64) * 32 * 1024,
            download: Traffic {
                bytes: 0,
                rate: TransferRate::from_bytes_per_second(2048),
            },
            upload: Traffic {
                bytes: 0,
                rate: TransferRate::from_bytes_per_second(512),
            },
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
        let table = render(&state, None);
        assert!(table.contains("│ alice.txt ┆ 192 KiB ┆ 0/6 (0.0%) ┆ 0 bytes/s ┆ 0 bytes/s ┆     0 ┆ Shutting down │"), "{table}");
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

    #[test]
    fn plain_line_while_the_files_are_checked() {
        assert_eq!(
            render_line(&state("alice.txt")),
            "alice.txt | 0/6 (0.0%) | Down: 0 bytes/s | Up: 0 bytes/s | Peers: 0 | Checking"
        );
    }
}
