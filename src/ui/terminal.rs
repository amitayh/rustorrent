//! Drawing to the terminal: redraw in place, or print lines when not a tty.

use std::io::{self, IsTerminal, Stdout, Write};

use crossterm::{
    cursor::{Hide, MoveToColumn, MoveUp, Show},
    queue,
    style::Print,
    terminal::{self, Clear, ClearType},
};

use super::{UiState, render, render_line};

/// Where the UI goes: a table redrawn in place on a terminal, or one plain
/// line per update when stdout is piped or redirected.
pub enum Screen {
    Terminal(TableScreen<Stdout>),
    Plain(Stdout),
}

impl Screen {
    pub fn stdout() -> io::Result<Self> {
        let stdout = io::stdout();
        Ok(if stdout.is_terminal() {
            Self::Terminal(TableScreen::new(stdout)?)
        } else {
            Self::Plain(stdout)
        })
    }

    pub fn draw(&mut self, state: &UiState) -> io::Result<()> {
        match self {
            Self::Terminal(screen) => {
                // Some pseudo-terminals report zero columns: treat that as unknown
                let width = terminal::size()
                    .ok()
                    .map(|(columns, _)| columns)
                    .filter(|&columns| columns > 0);
                screen.draw(&render(state, width))
            }
            Self::Plain(stdout) => writeln!(stdout, "{}", render_line(state)),
        }
    }
}

/// Text redrawn in place: each draw replaces the lines of the one before.
///
/// The cursor is hidden while it is shown and restored when it is dropped.
pub struct TableScreen<W: Write> {
    out: W,
    drawn_lines: u16,
}

impl<W: Write> TableScreen<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        queue!(out, Hide)?;
        out.flush()?;
        Ok(Self {
            out,
            drawn_lines: 0,
        })
    }

    pub fn draw(&mut self, text: &str) -> io::Result<()> {
        if self.drawn_lines > 0 {
            queue!(self.out, MoveUp(self.drawn_lines), MoveToColumn(0))?;
        }
        queue!(self.out, Clear(ClearType::FromCursorDown))?;
        let mut lines = 0;
        for line in text.lines() {
            queue!(self.out, Print(line), Print("\n"))?;
            lines += 1;
        }
        self.drawn_lines = lines;
        self.out.flush()
    }
}

impl<W: Write> Drop for TableScreen<W> {
    fn drop(&mut self) {
        let _ = queue!(self.out, Show);
        let _ = self.out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIDE: &str = "\x1b[?25l";
    const SHOW: &str = "\x1b[?25h";
    const CLEAR_DOWN: &str = "\x1b[J";

    fn output(screen: &TableScreen<Vec<u8>>) -> String {
        String::from_utf8(screen.out.clone()).unwrap()
    }

    #[test]
    fn first_draw_hides_the_cursor_and_prints_below_it() {
        let mut screen = TableScreen::new(Vec::new()).unwrap();
        screen.draw("one\ntwo").unwrap();
        assert_eq!(output(&screen), format!("{HIDE}{CLEAR_DOWN}one\ntwo\n"));
    }

    #[test]
    fn later_draws_replace_the_lines_drawn_before() {
        let mut screen = TableScreen::new(Vec::new()).unwrap();
        screen.draw("one\ntwo").unwrap();
        screen.out.clear();
        screen.draw("three").unwrap();
        // Up over both lines, back to the first column, clear, redraw
        assert_eq!(
            output(&screen),
            format!("\x1b[2A\x1b[1G{CLEAR_DOWN}three\n")
        );
    }

    #[test]
    fn dropping_shows_the_cursor() {
        let mut out = Vec::new();
        {
            let mut screen = TableScreen::new(&mut out).unwrap();
            screen.draw("one").unwrap();
        }
        assert!(String::from_utf8(out).unwrap().ends_with(SHOW));
    }
}
