//! Embedded SSH session for the TUI: a real PTY running `ssh`, with its
//! output parsed by vt100 and drawn as ratatui cells. One Session per TUI
//! tab; Ctrl-] returns to the dashboard with the tab still connected (and
//! the remote tmux session keeps running regardless).

use crate::spec::Res;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use vt100::Parser;

pub struct Session {
    master: File,
    child: Child,
    parser: Parser,
    rx: Receiver<Vec<u8>>,
    closed: bool,
}

impl Session {
    /// Spawn `cmd` attached to a new PTY sized `rows` x `cols`.
    pub fn spawn(mut cmd: Command, rows: u16, cols: u16) -> Res<Session> {
        let rows = rows.max(2);
        let cols = cols.max(20);
        let mut master_fd: libc::c_int = 0;
        let mut slave_fd: libc::c_int = 0;
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null(),
                &ws,
            )
        };
        if rc != 0 {
            return Err(format!("openpty failed: {}", std::io::Error::last_os_error()).into());
        }

        let dup_slave = || -> Stdio {
            let fd = unsafe { libc::dup(slave_fd) };
            unsafe { Stdio::from(File::from_raw_fd(fd)) }
        };
        cmd.env("TERM", "xterm-256color")
            .stdin(dup_slave())
            .stdout(dup_slave())
            .stderr(dup_slave());
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Make the PTY slave this session's controlling terminal
                // (already attached to fd 0/1/2 via Stdio).
                if libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                unsafe {
                    libc::close(master_fd);
                    libc::close(slave_fd);
                }
                return Err(format!("failed to start ssh session: {e}").into());
            }
        };
        unsafe {
            libc::close(slave_fd);
        }

        let master = unsafe { File::from_raw_fd(master_fd) };
        let read_fd = unsafe { libc::dup(master_fd) };
        let mut reader = unsafe { File::from_raw_fd(read_fd) };
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok(Session {
            master,
            child,
            parser: Parser::new(rows, cols, 0),
            rx,
            closed: false,
        })
    }

    /// Drain terminal output from the reader thread into the parser.
    pub fn pump(&mut self) {
        if self.closed {
            return;
        }
        loop {
            match self.rx.try_recv() {
                Ok(bytes) => self.parser.process(&bytes),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.closed = true;
                    break;
                }
            }
        }
        if !self.closed {
            if let Ok(Some(_)) = self.child.try_wait() {
                // Child exited; let the reader drain, mark closed next pump.
                if matches!(self.rx.try_recv(), Err(TryRecvError::Disconnected)) {
                    self.closed = true;
                }
            }
        }
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn write_input(&mut self, bytes: &[u8]) {
        let _ = self.master.write_all(bytes);
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(2);
        let cols = cols.max(20);
        let (cur_rows, cur_cols) = self.parser.screen().size();
        if cur_rows == rows && cur_cols == cols {
            return;
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws);
        }
        self.parser.set_size(rows, cols);
    }

    pub fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.closed = true;
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}

use std::os::fd::AsRawFd;

fn to_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// Render the emulated screen into `area`, reserving the first row for the
/// tab bar and the last row for the detach hint.
pub fn draw(f: &mut ratatui::Frame, session: &mut Session, tabs: &[String], active: usize, area: Rect) {
    let rows = area.height.saturating_sub(2);
    let cols = area.width;
    session.resize(rows, cols);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Min(0), Constraint::Length(1)])
        .split(area);
    let term_area = chunks[1];

    // --- tab bar -------------------------------------------------------------
    let mut bar: Vec<Span> = vec![Span::styled(
        " ▸ sessions ",
        Style::default().fg(Color::Rgb(0, 255, 170)).add_modifier(Modifier::BOLD),
    )];
    for (i, label) in tabs.iter().enumerate() {
        let text = format!("[{} {}] ", i + 1, label);
        let style = if i == active {
            Style::default().fg(Color::Rgb(230, 245, 240)).bg(Color::Rgb(0, 64, 54)).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(72, 104, 100))
        };
        bar.push(Span::styled(text, style));
    }
    bar.push(Span::styled(
        "  [Alt-1-9] jump · [Ctrl-T] new shell · [Ctrl-W] close · [Ctrl-]] dashboard",
        Style::default().fg(Color::Rgb(72, 104, 100)),
    ));
    let bar_widget = Paragraph::new(Line::from(bar)).style(Style::default().bg(Color::Rgb(7, 16, 18)));
    f.render_widget(bar_widget, chunks[0]);

    let screen = session.parser.screen();
    let (srows, scols) = screen.size();
    let buf = f.buffer_mut();

    // Clear the terminal area.
    for y in term_area.top()..term_area.bottom() {
        for x in term_area.left()..term_area.right() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ");
                cell.set_style(Style::default().bg(Color::Rgb(3, 8, 10)).fg(Color::Rgb(210, 235, 228)));
            }
        }
    }

    for row in 0..srows.min(term_area.height) {
        for col in 0..scols.min(term_area.width) {
            let Some(cell) = screen.cell(row, col) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let mut st = Style::default()
                .fg(to_color(cell.fgcolor()))
                .bg(to_color(cell.bgcolor()));
            if cell.bold() {
                st = st.add_modifier(Modifier::BOLD);
            }
            if cell.italic() {
                st = st.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                st = st.add_modifier(Modifier::UNDERLINED);
            }
            if cell.inverse() {
                st = st.add_modifier(Modifier::REVERSED);
            }
            let x = term_area.left() + col;
            let y = term_area.top() + row;
            buf.set_string(x, y, cell.contents(), st);
        }
    }

    if !screen.hide_cursor() {
        let (crow, ccol) = screen.cursor_position();
        if crow < term_area.height && ccol < term_area.width {
            f.set_cursor_position((term_area.left() + ccol, term_area.top() + crow));
        }
    }

    let hint = Paragraph::new(Line::from(vec![
        Span::styled(" ▸ ssh session", Style::default().fg(Color::Rgb(0, 255, 170)).add_modifier(Modifier::BOLD)),
        Span::styled("  ·  ", Style::default().fg(Color::Rgb(72, 104, 100))),
        Span::styled("[Ctrl-]] dashboard", Style::default().fg(Color::Rgb(255, 180, 0))),
        Span::styled("  ·  [Ctrl-T] new shell tab  [Ctrl-W] close tab  [Alt-[/]] switch", Style::default().fg(Color::Rgb(72, 104, 100))),
        Span::styled("  ·  tmux inside the VM keeps your session running", Style::default().fg(Color::Rgb(72, 104, 100))),
    ]))
    .style(Style::default().bg(Color::Rgb(7, 16, 18)));
    f.render_widget(hint, chunks[2]);
}

/// Translate a crossterm key event into bytes for the PTY.
pub fn encode_key(key: &KeyEvent) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut out: Vec<u8> = Vec::new();
    if alt && !matches!(key.code, KeyCode::Char(_)) {
        // Alt+arrows etc: not essential; send ESC prefix for simple codes.
    }
    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                // Ctrl + letter -> 0x01..=0x1a; punctuation via & 0x1f.
                let b = (c as u32 & 0x1f) as u8;
                out.push(b);
            } else {
                let mut tmp = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut tmp).as_bytes());
            }
        }
        KeyCode::Enter => out.push(b'\r'),
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Backspace => out.push(0x7f),
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => out.extend_from_slice(b"\x1b[B"),
        KeyCode::Right => out.extend_from_slice(b"\x1b[C"),
        KeyCode::Left => out.extend_from_slice(b"\x1b[D"),
        KeyCode::Home => out.extend_from_slice(b"\x1b[H"),
        KeyCode::End => out.extend_from_slice(b"\x1b[F"),
        KeyCode::PageUp => out.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => out.extend_from_slice(b"\x1b[6~"),
        KeyCode::Delete => out.extend_from_slice(b"\x1b[3~"),
        KeyCode::Insert => out.extend_from_slice(b"\x1b[2~"),
        _ => {}
    }
    if alt && !out.starts_with(&[0x1b]) {
        let mut v = vec![0x1b];
        v.extend(out);
        return v;
    }
    out
}
