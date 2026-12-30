//! Ratatui rendering, based on `tui-term`'s `PseudoTerminal` widget.
//!
//! Each pane's `vt100::Screen` is rendered via `tui_term::widget::PseudoTerminal`
//! (ANSI parsing, colors, cursor all handled there). This module owns the
//! split-tree layout, focused-pane chrome, the top status bar (workspace tabs,
//! a `throbber-widgets-tui` liveness spinner), and one-shot `tachyonfx`
//! transitions for splits (dissolve-in) and focus changes (fade flash).

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, StatefulWidget, Wrap};
use tachyonfx::fx::{self, EvolveSymbolSet};
use tachyonfx::{CellFilter, EffectTimer, Interpolation, Motion};
use throbber_widgets_tui::Throbber;
use tui_big_text::{BigText, PixelSize};
use tui_menu::Menu;
use tui_term::widget::PseudoTerminal;

use crate::config::CursorShape;

use crate::app::{App, HelpRow};
use crate::config::FxKind;
use crate::image_gpu::{BRAILLE_DOT_FILL, Dot};
use crate::workspace::{Node, SplitDir};

use std::sync::Arc;
use std::sync::Mutex;

// File order (§7-module-map §3): §4 `draw` entry → pane/status/menu helpers →
// §6 overlays/fx → §7 pure helpers (`collect_*`). `draw` stays first so the
// frame pipeline reads top-down.

/// Draw whole app: menu bar, panes, prompt, overlays, fx transitions.
pub fn draw(frame: &mut Frame, app: &mut App) {
    let tick = app.frame_tick();
    let area = frame.area();
    // Menu bar, panes, optional textarea prompt, transient status line.
    let prompt_open = app.prompt().is_some();
    let status_open = !app.status.is_empty();
    let mut rows = vec![Constraint::Length(1), Constraint::Min(1)];
    if prompt_open {
        rows.push(Constraint::Length(4));
    }
    if status_open {
        rows.push(Constraint::Length(1));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(rows)
        .split(area);
    let (bar, main) = (chunks[0], chunks[1]);
    let mut idx = 2;
    let prompt_area = prompt_open.then(|| {
        let a = chunks[idx];
        idx += 1;
        a
    });
    let status_area = status_open.then(|| chunks[idx]);

    // Assign rects, then resize PTYs to fit. A zoomed pane takes the whole
    // area; the split tree underneath is untouched so unzoom restores it.
    // (The id must still exist; remove_leaf clears zoom, this is backup.)
    // Tiled rects are always computed too: directional focus reads them when
    // a focus key restores a maximized pane and moves in one press.
    let mut rects = Vec::new();
    let zoomed = app
        .ws()
        .zoomed()
        .filter(|id| app.ws().pane(*id).is_some());
    if let Some(zid) = zoomed {
        rects.push((zid, main));
    } else if let Some(root) = app.ws().root() {
        collect_rects(root, main, &mut rects);
    }
    let mut tiled = Vec::new();
    if let Some(root) = app.ws().root() {
        collect_rects(root, main, &mut tiled);
    }
    app.ws_mut().set_rects(&rects);
    app.ws_mut().set_tiled_rects(&tiled);
    let focused = app.ws().focused;
    let theme = app.theme_colors();
    // Snapshot the shared braille dot list and clear it for this frame; the
    // per-pane pass below refills it while blanking the braille font glyphs.
    let braille = app.braille.clone();
    if let Ok(mut b) = braille.lock() {
        b.clear();
    }
    for (id, rect) in &rects {
        let inner = Block::default().borders(Borders::ALL).inner(*rect);
        if inner.width >= 2 && inner.height >= 2
            && let Some(p) = app.ws_mut().pane_mut(*id) {
                p.resize(inner.width, inner.height);
            }
    }

    // Render panes (re-borrow after resize).
    for (id, rect) in &rects {
        let Some(pane) = app.ws().pane(*id) else { continue };
        let is_focused = *id == focused;
        let title = if pane.dead {
            format!(" {} [exited] ", pane.id)
        } else if is_focused {
            format!(" {} ● {} ", pane.id, pane.title)
        } else {
            format!(" {} ", pane.id)
        };
        // Persistent zoom indicator on the maximized pane.
        let title = if app.ws().zoomed() == Some(*id) {
            format!("{title}[zoom] ")
        } else {
            title
        };
        // Pane-scoped share/MCP status (see `crate::share`, `crate::mcp`)
        // sits at the top of the title.
        let title = match (&pane.share_status, &pane.mcp_status) {
            (Some(s), Some(m)) => format!("{s}  {m}  {title}"),
            (Some(s), None) => format!("{s}  {title}"),
            (None, Some(m)) => format!("{m}  {title}"),
            (None, None) => title,
        };
        let accent = theme
            .accent
            .map(|[r, g, b]| Color::Rgb(r, g, b))
            .unwrap_or(Color::Yellow);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(if is_focused {
                Style::default().fg(accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::DarkGray)
            });
        let term = PseudoTerminal::new(pane.screen()).block(block);
        frame.render_widget(term, *rect);
        // Solid-block normalization: the GPU backend rasterizes `█` as a
        // font glyph, whose outline rarely reaches the exact cell edges, so
        // stacked blocks (progress gauges, solid art) show thin grid lines.
        // Real terminals draw blocks as fills; emulate that here by turning
        // a full block into a space painted with the glyph's color. Only the
        // hosted pane area is touched, never termrs's own chrome.
        {
            let inner = Block::default().borders(Borders::ALL).inner(*rect);
            normalize_block_cells(frame.buffer_mut(), inner, theme);
            normalize_placeholder_cells(frame.buffer_mut(), inner);
        }

        // The wgpu backend does not draw a cursor. A `block` cursor is painted
        // into the cell buffer here; `bar`/`underline` are drawn as thin GPU
        // quads by the post-process pass (window::sync_cursor).
        if is_focused && !pane.dead {
            let (cr, cc) = pane.screen().cursor_position();
            let inner = Block::default().borders(Borders::ALL).inner(*rect);
            if !pane.screen().hide_cursor()
                && cc < inner.width
                && cr < inner.height
                && theme.cursor_shape == CursorShape::Block
            {
                frame.set_cursor_position((inner.x + cc, inner.y + cr));
                paint_cursor(frame, inner.x + cc, inner.y + cr, theme);
            }
        }
    }

    render_menu_bar(frame, app, bar);
    render_palette(frame, app, area);
    render_command_picker(frame, app, area);
    render_cheat_picker(frame, app, area);
    render_font_picker(frame, app, area);
    render_theme_picker(frame, app, area);
    render_command_form(frame, app, area);
    render_command_args(frame, app, area);
    if app.env_editor_mut().is_some() {
        render_env_editor(frame, app, centered(area, 85, 80));
    }
    if let Some(pa) = prompt_area {
        render_prompt(frame, app, pa);
    }
    if let Some(sa) = status_area {
        render_status(frame, app, sa);
    }
    render_selection(frame, app, &rects, focused, theme);
    fire_pending_fx(app, &rects, main);

    // Modal scrollback overlay (full history of focused pane).
    if app.scrollback_mut().is_some() {
        let popup = centered(area, 90, 85);
        if let Some(v) = app.scrollback_mut() {
            v.render(frame, popup);
        }
    }

    // Big-text help overlay.
    if app.about {
        render_about(frame, app, centered(area, 80, 70));
    }

    // Modal share-link QR card (scan from a phone).
    if let Some(qr) = app.share_qr() {
        render_share_qr(frame, app, qr, area);
    }

    // Image overlay: draw its chrome here; the texture itself is drawn by the
    // GPU post-process pass (crisp, full resolution) at the same rect.
    if let Some(img) = app.image_ref() {
        // Aspect-fitted rect from the window host (computed with real pixel
        // metrics just before this draw); falls back to the plain max box.
        let popup = app.image_rect().unwrap_or_else(|| image_popup(area));
        frame.render_widget(Clear, popup);
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!(
                " {} ({}x{}, esc=close) ",
                img.path, img.dims.0, img.dims.1
            ))
            .border_style(Style::default().fg(Color::Magenta));
        frame.render_widget(block, popup);
    }

    // Run transitions on top of the rendered frame.
    if app.effects.is_running() {
        app.effects.process_effects(tick, frame.buffer_mut(), area);
    }

    // Braille cells are drawn as GPU dot quads instead of font glyphs (fonts
    // leave inconsistent rows/columns gaps). Scanning the final buffer means
    // overlays that cover a pane also suppress the dots they hide.
    collect_braille(frame.buffer_mut(), area, area, &braille, theme.fg);
}

/// Scrollable help card: a colored tree of actions and their live key
/// bindings, built from the config that was actually loaded.
fn render_about(frame: &mut Frame, app: &mut App, area: Rect) {
    frame.render_widget(Clear, area);
    let theme = app.theme_colors();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" help · ↑/↓/j/k scroll · f1/esc close ")
        .border_style(Style::default().fg(Color::Green));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(9), Constraint::Min(1)])
        .split(inner);
    let banner = BigText::builder()
        .pixel_size(PixelSize::Full)
        .style(Style::default().fg(Color::Cyan))
        .centered()
        .lines(vec![Line::from("TERMRS")])
        .build();
    frame.render_widget(banner, rows[0]);

    let help = crate::app::help_rows(&app.config.keys);
    let action_width = help
        .iter()
        .filter_map(|row| match row {
            HelpRow::Entry { action, .. } => Some(action.chars().count()),
            HelpRow::Section(_) => None,
        })
        .max()
        .unwrap_or(0);

    let tree_style = Style::default().fg(Color::DarkGray);
    let section_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);
    let number_style = Style::default().fg(Color::Yellow);
    let action_style = Style::default().fg(Color::Rgb(theme.fg[0], theme.fg[1], theme.fg[2]));
    let key_style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let palette_style = Style::default().fg(Color::DarkGray);

    let mut lines: Vec<Line> = Vec::with_capacity(help.len() + 1);
    lines.push(Line::from(Span::styled(
        "termrs",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    let mut section_last = false;
    let mut number = 0usize;
    for (i, row) in help.iter().enumerate() {
        match row {
            HelpRow::Section(name) => {
                section_last = !help[i + 1..]
                    .iter()
                    .any(|r| matches!(r, HelpRow::Section(_)));
                let branch = if section_last { "└─ " } else { "├─ " };
                lines.push(Line::from(vec![
                    Span::styled(branch, tree_style),
                    Span::styled(*name, section_style),
                ]));
            }
            HelpRow::Entry { action, keys } => {
                number += 1;
                let last = help
                    .get(i + 1)
                    .is_none_or(|r| matches!(r, HelpRow::Section(_)));
                let cont = if section_last { "   " } else { "│  " };
                let branch = if last { "└─ " } else { "├─ " };
                let pad = " ".repeat(action_width.saturating_sub(action.chars().count()) + 2);
                let (label, style) = if keys.is_empty() {
                    ("palette".to_string(), palette_style)
                } else {
                    (keys.clone(), key_style)
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("{cont}{branch}"), tree_style),
                    Span::styled(format!("{number:>2}  "), number_style),
                    Span::styled(*action, action_style),
                    Span::styled(pad, action_style),
                    Span::styled(label, style),
                ]));
            }
        }
    }

    // Clamp to the scrollable range, then draw the slice that fits.
    let view = rows[1].height as usize;
    let max_scroll = lines.len().saturating_sub(view) as u16;
    app.help_scroll = app.help_scroll.min(max_scroll);
    frame.render_widget(
        Paragraph::new(lines).scroll((app.help_scroll, 0)),
        rows[1],
    );
}

/// Modal share QR card: the share link encoded as a QR code using upper-half
/// block glyphs (two module rows per terminal cell) on an explicit black/white
/// palette, plus the session code and a copy hint. Falls back to text when the
/// window is too small to fit the matrix.
fn render_share_qr(frame: &mut Frame, app: &App, qr: &crate::share::ShareQr, area: Rect) {
    let accent = accent_or(app, Color::Cyan);
    let side_u = u16::try_from(qr.side()).unwrap_or(u16::MAX);
    let rows_u = u16::try_from(qr.rows()).unwrap_or(u16::MAX);
    let max_w = area.width.saturating_sub(2).max(1);
    let max_h = area.height.saturating_sub(2).max(1);
    // Below the matrix: code line + hint/notice line, with room for two wrapped
    // link lines when the window allows it.
    let info_h = 4u16;
    let gap = 1u16;
    let desired_w = side_u.max(36).saturating_add(2);
    let desired_h = rows_u
        .saturating_add(gap)
        .saturating_add(info_h)
        .saturating_add(2);
    let w = desired_w.min(max_w);
    let h = desired_h.min(max_h);
    let popup = Rect::new(
        area.x + (area.width - w) / 2,
        area.y + (area.height - h) / 2,
        w,
        h,
    );
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" share pane {} · scan QR · esc close ", qr.pane_id))
        .border_style(Style::default().fg(accent));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if side_u > inner.width || rows_u > inner.height {
        let hint = match &qr.notice {
            Some(n) => format!("{n} · enlarge the window · esc close"),
            None => "Enlarge the window · c copy link · esc close".to_string(),
        };
        let lines = vec![
            Line::from(Span::styled(
                "Terminal is too small for the QR code",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                format!("code {}", qr.code),
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                qr.link.clone(),
                Style::default().fg(Color::Gray),
            )),
            Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines))
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: false }),
            inner,
        );
        return;
    }

    let qr_area = Rect::new(
        inner.x + (inner.width - side_u) / 2,
        inner.y,
        side_u,
        rows_u,
    );
    let dark = Color::Rgb(0, 0, 0);
    let light = Color::Rgb(255, 255, 255);
    let cols = usize::from(side_u);
    let row_count = usize::from(rows_u);
    let mut qr_lines: Vec<Line> = Vec::with_capacity(row_count);
    for row in 0..row_count {
        let y = row.saturating_mul(2);
        let mut spans = Vec::with_capacity(cols);
        for col in 0..cols {
            let top = qr.is_dark(col, y);
            let bottom = qr.is_dark(col, y.saturating_add(1));
            spans.push(Span::styled(
                "▀",
                Style::default()
                    .fg(if top { dark } else { light })
                    .bg(if bottom { dark } else { light }),
            ));
        }
        qr_lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(Text::from(qr_lines)), qr_area);

    let inner_bottom = inner.y.saturating_add(inner.height);
    let info_top = inner.y.saturating_add(rows_u).saturating_add(gap);
    if info_top >= inner_bottom {
        return;
    }
    let info_area = Rect::new(
        inner.x,
        info_top,
        inner.width,
        inner_bottom.saturating_sub(info_top),
    );
    let hint = match &qr.notice {
        Some(n) => format!("{n} · c copy link · esc close"),
        None => "c copy link · esc close".to_string(),
    };
    let mut info = vec![
        Line::from(Span::styled(
            format!("code {}", qr.code),
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))),
    ];
    // Wrap the full link into whatever rows remain below the hint.
    let width = usize::from(info_area.width).max(1);
    let remaining = usize::from(info_area.height).saturating_sub(info.len());
    let mut chars = qr.link.chars();
    for _ in 0..remaining {
        let line: String = chars.by_ref().take(width).collect();
        if line.is_empty() {
            break;
        }
        info.push(Line::from(Span::styled(
            line,
            Style::default().fg(Color::Gray),
        )));
    }
    frame.render_widget(
        Paragraph::new(Text::from(info)).alignment(Alignment::Center),
        info_area,
    );
}

/// Paint the terminal cursor cell: theme cursor color on the theme
/// background, or inverted colors when no cursor color is configured.
fn paint_cursor(frame: &mut Frame, x: u16, y: u16, theme: crate::config::ThemeColors) {
    let buf = frame.buffer_mut();
    if x >= buf.area.width || y >= buf.area.height {
        return;
    }
    let cell = &mut buf[(x, y)];
    match theme.cursor {
        Some([r, g, b]) => {
            let [br, bg, bb] = theme.bg;
            cell.set_fg(Color::Rgb(br, bg, bb)).set_bg(Color::Rgb(r, g, b));
        }
        None => {
            let (fg, bg) = (cell.fg, cell.bg);
            cell.set_fg(bg).set_bg(fg);
        }
    }
}

/// Full-block fill character: covers its whole cell by definition.
const FULL_BLOCK: &str = "█";

/// Turn `█` cells into solid background fills.
///
/// The GPU backend draws text by rasterizing font glyphs, and a font's block
/// outline almost never reaches the exact cell edges (baseline rounding,
/// side bearings, fallback-width scaling). Stacked blocks then show thin
/// grid lines: multi-row gauges stripe, halfblock art looks pixelated.
/// Real terminals (WezTerm, Kitty) draw block elements as rectangles.
///
/// A full block hides its background by definition, so replacing it with a
/// space painted in the glyph's effective color is faithful: the backend
/// draws spaces as background quads, which tile seamlessly. `Reset` colors
/// resolve against the theme (the backend maps them the same way).
/// `REVERSED` is consumed (the swap is baked into the fill); other
/// modifiers are kept. Half blocks (`▀`/`▄`) still need two colors per cell
/// and are intentionally left for the font path.
pub(crate) fn normalize_block_cells(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    theme: crate::config::ThemeColors,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let area_rect = buf.area;
    let x_end = area.x.saturating_add(area.width).min(area_rect.width);
    let y_end = area.y.saturating_add(area.height).min(area_rect.height);
    let def_fg = Color::Rgb(theme.fg[0], theme.fg[1], theme.fg[2]);
    let def_bg = Color::Rgb(theme.bg[0], theme.bg[1], theme.bg[2]);
    let resolve = |c: Color, def: Color| if c == Color::Reset { def } else { c };
    for y in area.y..y_end {
        for x in area.x..x_end {
            let cell = &mut buf[(x, y)];
            if cell.symbol() != FULL_BLOCK {
                continue;
            }
            let reversed = cell.modifier.contains(Modifier::REVERSED);
            let (fg, bg) = (cell.fg, cell.bg);
            let fill = if reversed {
                resolve(bg, def_bg)
            } else {
                resolve(fg, def_fg)
            };
            cell.set_symbol(" ").set_fg(fill).set_bg(fill);
            cell.modifier.remove(Modifier::REVERSED);
        }
    }
}

/// Kitty graphics placeholder character (`ratatui-image`). A hosted program
/// writes it (plus combining diacritics) where it wants an image; the image
/// itself is drawn as a GPU texture by the post-process pass, so the font
/// must not also paint a missing-glyph box there.
pub(crate) const PLACEHOLDER: char = '\u{10EEEE}';

/// Blank kitty graphics placeholder cells over `area` (see [`PLACEHOLDER`]).
fn normalize_placeholder_cells(buf: &mut ratatui::buffer::Buffer, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let area_rect = buf.area;
    let x_end = area.x.saturating_add(area.width).min(area_rect.width);
    let y_end = area.y.saturating_add(area.height).min(area_rect.height);
    for y in area.y..y_end {
        for x in area.x..x_end {
            let cell = &mut buf[(x, y)];
            if cell.symbol().starts_with(PLACEHOLDER) {
                // A space paints only the background, hiding the placeholder.
                cell.set_symbol(" ");
            }
        }
    }
}

/// Braille dot `bit` (0..=7) to its `(column, row)` inside the 2×4 cell.
pub(crate) fn braille_dot_cell(bit: u8) -> (u8, u8) {
    match bit {
        0 => (0, 0),
        1 => (0, 1),
        2 => (0, 2),
        3 => (1, 0),
        4 => (1, 1),
        5 => (1, 2),
        6 => (0, 3),
        _ => (1, 3),
    }
}

/// Resolve a ratatui colour to sRGB bytes (`Reset` falls back to `reset`).
fn color_rgb(c: Color, reset: [u8; 3]) -> [u8; 3] {
    match c {
        Color::Reset => reset,
        Color::Black => [0, 0, 0],
        Color::Red => [205, 0, 0],
        Color::Green => [0, 205, 0],
        Color::Yellow => [205, 205, 0],
        Color::Blue => [0, 0, 238],
        Color::Magenta => [205, 0, 205],
        Color::Cyan => [0, 205, 205],
        Color::Gray => [229, 229, 229],
        Color::DarkGray => [127, 127, 127],
        Color::LightRed => [255, 0, 0],
        Color::LightGreen => [0, 255, 0],
        Color::LightYellow => [255, 255, 0],
        Color::LightBlue => [92, 92, 255],
        Color::LightMagenta => [255, 0, 255],
        Color::LightCyan => [0, 255, 255],
        Color::White => [255, 255, 255],
        Color::Rgb(r, g, b) => [r, g, b],
        Color::Indexed(i) => indexed_rgb(i),
    }
}

/// xterm 256-colour palette lookup.
fn indexed_rgb(i: u8) -> [u8; 3] {
    const BASE: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 0, 0],
        [0, 205, 0],
        [205, 205, 0],
        [0, 0, 238],
        [205, 0, 205],
        [0, 205, 205],
        [229, 229, 229],
        [127, 127, 127],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [92, 92, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    match i {
        0..=15 => BASE[i as usize],
        16..=231 => {
            let i = i - 16;
            let steps = [0u8, 95, 135, 175, 215, 255];
            [
                steps[(i / 36) as usize],
                steps[((i % 36) / 6) as usize],
                steps[(i % 6) as usize],
            ]
        }
        _ => {
            let v = 8 + (i - 232) * 10;
            [v, v, v]
        }
    }
}

/// sRGB bytes to linear RGBA (the sRGB surface re-encodes on write).
pub(crate) fn srgb_to_linear(rgb: [u8; 3]) -> [f32; 4] {
    let f = |v: u8| {
        let c = v as f32 / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    [f(rgb[0]), f(rgb[1]), f(rgb[2]), 1.0]
}

/// Replace braille cells in `buf` with GPU dot quads.
///
/// Font braille glyphs do not fill their cell (advance/line-height and glyph
/// coverage differ per font), so stacking them leaves inconsistent gaps
/// between rows. Instead each set dot becomes a small quad, placed on the
/// regular 2×4 sub-grid of the full terminal grid; the GPU post-processor
/// snaps those quads to whole physical pixels (see `image_gpu::snapped_dot_ndc`)
/// so every dot has the same size and even gaps. The font glyph is blanked so
/// only the quads show.
pub(crate) fn collect_braille(
    buf: &mut ratatui::buffer::Buffer,
    inner: Rect,
    area: Rect,
    out: &Arc<Mutex<Vec<Dot>>>,
    reset: [u8; 3],
) {
    if inner.width == 0 || inner.height == 0 || area.width == 0 || area.height == 0 {
        return;
    }
    let Ok(mut dots) = out.lock() else {
        return;
    };
    let cols = area.width as f32;
    let rows = area.height as f32;
    let buf_area = buf.area;
    let x_end = inner.x.saturating_add(inner.width).min(buf_area.width);
    let y_end = inner.y.saturating_add(inner.height).min(buf_area.height);
    for y in inner.y..y_end {
        for x in inner.x..x_end {
            let cell = &mut buf[(x, y)];
            let Some(ch) = cell.symbol().chars().next() else {
                continue;
            };
            let cp = ch as u32;
            if !(0x2800..=0x28FF).contains(&cp) {
                continue;
            }
            let pattern = (cp - 0x2800) as u8;
            let color = srgb_to_linear(color_rgb(cell.fg, reset));
            // The font glyph is replaced by the quads below.
            cell.set_symbol(" ");
            if pattern == 0 {
                continue;
            }
            for bit in 0..8u8 {
                if pattern & (1 << bit) == 0 {
                    continue;
                }
                let (dx, dy) = braille_dot_cell(bit);
                let cx = x as f32 + (dx as f32 + 0.5) * 0.5;
                let cy = y as f32 + (dy as f32 + 0.5) * 0.25;
                let ndc_x = cx / cols * 2.0 - 1.0;
                let ndc_y = 1.0 - cy / rows * 2.0;
                let hw = BRAILLE_DOT_FILL * 0.5 / cols;
                let hh = BRAILLE_DOT_FILL * 0.25 / rows;
                dots.push(Dot {
                    ndc: [ndc_x - hw, ndc_y + hh, ndc_x + hw, ndc_y - hh],
                    color,
                });
            }
        }
    }
}

/// Popup rect used for the image overlay (shared with the GPU image pass so
/// the drawn texture lines up with the border drawn here).
pub(crate) fn image_popup(area: Rect) -> Rect {
    centered(area, 80, 80)
}

/// Inner rect of the font-picker's preview box, in cells. Shared with the
/// GPU overlay pass so the rasterized preview lands inside the border.
pub(crate) fn font_preview_inner(area: Rect) -> Rect {
    let popup = centered(area, 64, 64);
    let inner = Block::default().borders(Borders::ALL).inner(popup);
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(8),
            Constraint::Min(1),
        ])
        .split(inner);
    Block::default().borders(Borders::ALL).inner(rows[2])
}

/// Aspect-preserving popup rect for an image of `dims` (pixels).
///
/// The plain [`image_popup`] box is only the *maximum*: the image is fitted
/// inside its bordered inner area using real cell pixel metrics, then the
/// border is re-added around the fitted cells. Both this border and the GPU
/// texture pass (`window.rs`) use this one rect, so they line up exactly
/// and the image is never stretched.
pub(crate) fn image_popup_fitted(area: Rect, dims: (u32, u32), cell_w: f32, cell_h: f32) -> Rect {
    let outer = image_popup(area);
    let inner = Block::default().borders(Borders::ALL).inner(outer);
    let (iw, ih) = (dims.0, dims.1);
    if iw == 0
        || ih == 0
        || inner.width < 2
        || inner.height < 2
        || cell_w.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
        || cell_h.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater)
    {
        return outer;
    }
    let scale = ((inner.width as f32 * cell_w) / iw as f32)
        .min((inner.height as f32 * cell_h) / ih as f32);
    if !scale.is_finite() || scale <= 0.0 {
        return outer;
    }
    let fw = ((iw as f32 * scale) / cell_w).round() as u32;
    let fh = ((ih as f32 * scale) / cell_h).round() as u32;
    let fw = fw.clamp(1, inner.width as u32) as u16;
    let fh = fh.clamp(1, inner.height as u32) as u16;
    // Center the fitted cells inside the max box, then re-add the border.
    let fx = inner.x + (inner.width - fw) / 2;
    let fy = inner.y + (inner.height - fh) / 2;
    Rect::new(
        fx.saturating_sub(1),
        fy.saturating_sub(1),
        fw.saturating_add(2),
        fh.saturating_add(2),
    )
}

/// Centered rect covering `pct_x`% x `pct_y`% of `area`.
fn centered(area: Rect, pct_x: u16, pct_y: u16) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - pct_y) / 2),
            Constraint::Percentage(pct_y),
            Constraint::Percentage((100 - pct_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - pct_x) / 2),
            Constraint::Percentage(pct_x),
            Constraint::Percentage((100 - pct_x) / 2),
        ])
        .split(v[1])[1]
}

/// Theme accent color or `fallback` when the config leaves it unset.
fn accent_or(app: &App, fallback: Color) -> Color {
    app.theme_colors()
        .accent
        .map(|[r, g, b]| Color::Rgb(r, g, b))
        .unwrap_or(fallback)
}

/// First visible row index keeping `selected` in a `view_h`-row viewport.
fn visible_start(selected: usize, view_h: usize) -> usize {
    if selected >= view_h {
        selected.saturating_add(1).saturating_sub(view_h)
    } else {
        0
    }
}

/// Draw a modal popup chrome (clear + border + title) and return its inner rect.
fn popup_inner(
    frame: &mut Frame,
    area: Rect,
    pct_x: u16,
    pct_y: u16,
    title: impl Into<Line<'static>>,
    border: Color,
) -> Rect {
    let popup = centered(area, pct_x, pct_y);
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .border_style(Style::default().fg(border));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    inner
}

/// Single-line bordered query/filter field shared by picker overlays.
fn render_query_field(frame: &mut Frame, area: Rect, title: &str, query: &str, border: Color) {
    let qblock = Block::default()
        .borders(Borders::ALL)
        .title(title.to_string())
        .border_style(Style::default().fg(border));
    let qinner = qblock.inner(area);
    frame.render_widget(qblock, area);
    if qinner.width > 0 && qinner.height > 0 {
        frame.render_widget(
            Paragraph::new(format!("{query}▏")).style(Style::default().fg(Color::White)),
            qinner,
        );
    }
}

/// Append fuzzy-matched text, bolding matched character indices.
fn push_marked_text(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    indices: &[usize],
    selected: bool,
    accent: Color,
) {
    for (idx, ch) in text.chars().enumerate() {
        let style = if indices.contains(&idx) {
            Style::default().fg(accent).add_modifier(Modifier::BOLD)
        } else if selected {
            Style::default().fg(Color::White)
        } else {
            Style::default().fg(Color::Gray)
        };
        spans.push(Span::styled(ch.to_string(), style));
    }
}

/// Fire queued transitions against computed layout rects. A workspace switch
/// plays on the whole pane area `main`, the others on their pane. Effects come
/// from `[fx]`; disabled/unknown/zero means no effect.
fn fire_pending_fx(app: &mut App, rects: &[(usize, Rect)], main: Rect) {
    let theme = app.theme_colors();
    for pend in app.drain_fx() {
        let pane = rects.iter().find(|(id, _)| *id == pend.pane).map(|(_, r)| *r);
        let rect = match pend.kind {
            FxKind::Workspace => Some(main),
            _ => pane,
        };
        let Some(rect) = rect else { continue };
        for effect in build_fx(pend.kind, &app.config.fx, theme, rect) {
            app.effects.add_effect(effect);
        }
    }
}

/// Build the effects for one transition: the content effect plus, with
/// `[fx] border`, a border glow. `fade` is direction-aware: fade-in for
/// fresh/focus (from white), fade-out for close (to black).
fn build_fx(
    kind: FxKind,
    cfg: &crate::config::FxConfig,
    theme: crate::config::ThemeColors,
    rect: Rect,
) -> Vec<tachyonfx::Effect> {
    let Some((name, ms)) = cfg.resolve(kind) else {
        return Vec::new();
    };
    let rgb = |[r, g, b]: [u8; 3]| Color::Rgb(r, g, b);
    let accent = theme.accent.map(rgb).unwrap_or(Color::Yellow);
    let bg = rgb(theme.bg);
    let closing = kind == FxKind::Close;
    // A workspace holds several panes, so its effect covers borders too.
    let margin = Margin::new(1, 1);
    let inner = if kind == FxKind::Workspace {
        CellFilter::All
    } else {
        CellFilter::Inner(margin)
    };
    // Color and dissolve effects touch text only; the moving ones also need
    // the blank cells.
    let text = CellFilter::AllOf(vec![inner.clone(), CellFilter::Text]);
    let timer = EffectTimer::from_ms(ms, Interpolation::QuadOut);
    let content = match name.as_str() {
        "dissolve" => fx::dissolve(timer).with_filter(text),
        "fade" if closing => fx::fade_to_fg(Color::Black, timer).with_filter(text),
        "fade" => fx::fade_from_fg(Color::White, timer).with_filter(text),
        "flash" => fx::fade_from_fg(accent, timer).with_filter(text),
        "coalesce" if closing => fx::dissolve(timer).with_filter(text),
        "coalesce" => fx::coalesce(timer).with_filter(text),
        "sweep" if closing => {
            fx::sweep_out(Motion::LeftToRight, 12, 4, bg, timer).with_filter(inner)
        }
        "sweep" => fx::sweep_in(Motion::LeftToRight, 12, 4, bg, timer).with_filter(inner),
        "slide" if closing => {
            fx::slide_out(Motion::UpToDown, 8, 3, bg, timer).with_filter(inner)
        }
        "slide" => fx::slide_in(Motion::UpToDown, 8, 3, bg, timer).with_filter(inner),
        "evolve" if closing => {
            fx::evolve_from(EvolveSymbolSet::Shaded, timer).with_filter(inner)
        }
        "evolve" => fx::evolve_into(EvolveSymbolSet::Shaded, timer).with_filter(inner),
        // A full turn of the hue wheel, ending on the original colors.
        "rainbow" => fx::hsl_shift_fg([360.0, 0.0, 0.0], timer).with_filter(text),
        // Covers the frame too, so it needs no separate border glow.
        "metalheart" => return vec![metalheart(ms, closing, bg).with_area(rect)],
        _ => return Vec::new(),
    };
    let mut effects = vec![content.with_area(rect)];
    if cfg.border && kind != FxKind::Workspace {
        let glow = if closing {
            fx::fade_to_fg(bg, timer)
        } else {
            fx::sweep_in(Motion::LeftToRight, 10, 0, accent, timer)
        };
        effects.push(
            glow.with_filter(CellFilter::Outer(margin))
                .with_area(rect),
        );
    }
    effects
}

/// Y2K chrome transition: a slanted scan front of flickering ASCII machine
/// noise crosses the area, white-hot at its edge and cooling to steel blue.
/// It reveals the content behind it, or with `closing` erases it.
pub(crate) fn metalheart(ms: u32, closing: bool, bg: Color) -> tachyonfx::Effect {
    const GLYPHS: [char; 24] = [
        '╳', '┼', '╋', '◢', '◣', '▓', '▒', '░', '/', '\\', '<', '>', '[', ']', '0', '1', 'Δ', 'Ξ',
        '¤', '×', '+', ':', '#', '=',
    ];
    // Chrome ramp, from the leading edge to the tail.
    const CHROME: [Color; 5] = [
        Color::Rgb(0xff, 0xff, 0xff),
        Color::Rgb(0xc8, 0xf4, 0xff),
        Color::Rgb(0xa9, 0xb8, 0xc8),
        Color::Rgb(0x4f, 0x8f, 0xd0),
        Color::Rgb(0x2a, 0x3f, 0x66),
    ];
    // Width of the noise front and the most a cell lags, as area fractions.
    const BAND: f32 = 0.3;
    const JITTER: f32 = 0.12;

    fn hash(x: u16, y: u16, seed: u32) -> u32 {
        let mut h = (u32::from(x) << 16 | u32::from(y)) ^ seed.wrapping_mul(0x9e37_79b9);
        h = (h ^ (h >> 16)).wrapping_mul(0x45d9_f3b5);
        h = (h ^ (h >> 16)).wrapping_mul(0x45d9_f3b5);
        h ^ (h >> 16)
    }

    let timer = EffectTimer::from_ms(ms, Interpolation::Linear);
    fx::effect_fn((), timer, move |_, ctx, cells| {
        let (area, alpha) = (ctx.area, ctx.alpha());
        let head = alpha * (1.0 + BAND + JITTER);
        // Rows count double: a cell is about twice as tall as it is wide.
        let span = (f32::from(area.width) + 2.0 * f32::from(area.height)).max(1.0);
        let frame = (alpha * 16.0) as u32;
        for (pos, cell) in cells {
            let (x, y) = (pos.x - area.x, pos.y - area.y);
            let lag = (hash(x, y, 0) % 1000) as f32 / 1000.0 * JITTER;
            let depth = head - (f32::from(x) + 2.0 * f32::from(y)) / span - lag;
            if (0.0..BAND).contains(&depth) {
                let noise = hash(x, y, frame + 1);
                let step = (depth / BAND * CHROME.len() as f32) as usize;
                cell.set_char(GLYPHS[noise as usize % GLYPHS.len()]);
                cell.set_fg(CHROME[step.min(CHROME.len() - 1)]);
                cell.set_bg(bg);
            } else if (depth < 0.0) != closing {
                cell.set_char(' ');
                cell.set_bg(bg);
            }
        }
    })
}

/// Recursively split area per tree, honouring each split's ratio.
fn collect_rects(node: &Node, area: Rect, out: &mut Vec<(usize, Rect)>) {
    match node {
        Node::Pane(id) => out.push((*id, area)),
        Node::Split {
            dir, ratio, first, second, ..
        } => {
            let direction = match dir {
                SplitDir::Horizontal => Direction::Vertical,
                SplitDir::Vertical => Direction::Horizontal,
            };
            let pct = (ratio.clamp(0.1, 0.9) * 100.0).round() as u16;
            let chunks = Layout::default()
                .direction(direction)
                .constraints([Constraint::Percentage(pct), Constraint::Percentage(100 - pct)])
                .split(area);
            collect_rects(first, chunks[0], out);
            collect_rects(second, chunks[1], out);
        }
    }
}

/// Top menu bar: just the `[Workspaces]`-style menu (no hints or tabs).
/// The menubar renders every frame; its dropdown opens on the menu key and
/// overlays the panes below because it renders after them.
fn render_menu_bar(frame: &mut Frame, app: &mut App, area: Rect) {
    // Keep the bar's workspace list current while the inbox is closed.
    app.sync_menu();
    let menu = app.menu_mut();
    Menu::new().render(area, frame.buffer_mut(), menu);
}

/// Command palette overlay (ctrl+p): a fuzzy query line over a filtered list.
fn render_palette(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(p) = app.palette_ref() else {
        return;
    };
    let inner = popup_inner(
        frame,
        area,
        60,
        60,
        " command palette (type to filter, enter run, esc close) ",
        Color::Cyan,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(inner);
    // Query line.
    render_query_field(frame, rows[0], " query ", &p.query, Color::DarkGray);

    // Filtered list, scrolled to keep the selection visible.
    let view_h = usize::from(rows[1].height);
    if view_h == 0 {
        return;
    }
    let total = p.results.len();
    let start = visible_start(p.selected, view_h);
    let accent = accent_or(app, Color::Cyan);
    if total == 0 {
        frame.render_widget(
            Paragraph::new("  (no matching command)").style(Style::default().fg(Color::DarkGray)),
            rows[1],
        );
        return;
    }
    let mut lines: Vec<Line> = Vec::new();
    for (i, item) in p.results.iter().enumerate().skip(start).take(view_h) {
        let selected = i == p.selected;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if selected { "▶ " } else { "  " },
            Style::default().fg(accent),
        ));
        // Highlight matched characters.
        push_marked_text(&mut spans, item.label, &item.indices, selected, accent);
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), rows[1]);
}

/// Saved-command picker (ctrl+r): query line over the command database.
fn render_command_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let accent = accent_or(app, Color::Cyan);
    let Some(p) = app.command_picker_ref() else {
        return;
    };
    let inner = popup_inner(
        frame,
        area,
        64,
        64,
        " commands (type to filter, enter run, ctrl+e edit, del remove, esc close) ",
        accent,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(1)])
        .split(inner);
    render_query_field(frame, rows[0], " query ", &p.query, Color::DarkGray);

    let view_h = usize::from(rows[1].height);
    if view_h == 0 {
        return;
    }
    if p.results.is_empty() {
        frame.render_widget(
            Paragraph::new("  (no saved commands match)")
                .style(Style::default().fg(Color::DarkGray)),
            rows[1],
        );
        return;
    }
    let start = visible_start(p.selected, view_h);
    let mut lines: Vec<Line> = Vec::new();
    for (i, hit) in p.results.iter().enumerate().skip(start).take(view_h) {
        let selected = i == p.selected;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if selected { "▶ " } else { "  " },
            Style::default().fg(accent),
        ));
        push_marked_text(
            &mut spans,
            &hit.item.command,
            &hit.indices,
            selected,
            accent,
        );
        if !hit.item.comment.trim().is_empty() {
            spans.push(Span::styled(
                format!("  {}", hit.item.comment.trim()),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let mut extra = String::new();
        if !hit.item.tags.trim().is_empty() {
            extra.push_str(&format!(" [{}]", hit.item.tags.trim()));
        }
        if hit.item.uses > 0 {
            extra.push_str(&format!(" ×{}", hit.item.uses));
        }
        if !extra.is_empty() {
            spans.push(Span::styled(extra, Style::default().fg(Color::DarkGray)));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), rows[1]);
}

/// cheat.sh import review (tick rows with space, then Enter adds them).
fn render_cheat_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let accent = accent_or(app, Color::Cyan);
    let Some(p) = app.cheat_picker_ref() else {
        return;
    };
    let checked = p.checked_count();
    let total = p.items.len();
    let inner = popup_inner(
        frame,
        area,
        72,
        72,
        format!(
            " import cheat.sh/{} ({checked}/{total} ticked, ctrl+e edit, enter add, esc cancel) ",
            p.topic
        ),
        accent,
    );
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);
    render_query_field(frame, rows[0], " filter ", &p.query, Color::DarkGray);
    frame.render_widget(
        Paragraph::new(
            "space tick | ctrl+a all shown | ctrl+u clear | ctrl+e edit | enter add ticked | esc cancel",
        )
        .style(Style::default().fg(Color::DarkGray)),
        rows[2],
    );

    let view_h = usize::from(rows[1].height);
    if view_h == 0 {
        return;
    }
    if p.results.is_empty() {
        frame.render_widget(
            Paragraph::new("  (no rows match)").style(Style::default().fg(Color::DarkGray)),
            rows[1],
        );
        return;
    }
    let start = visible_start(p.selected, view_h);
    let mut lines: Vec<Line> = Vec::new();
    for (i, hit) in p.results.iter().enumerate().skip(start).take(view_h) {
        let Some(item) = p.item(hit) else {
            continue;
        };
        let selected = i == p.selected;
        let mut spans: Vec<Span> = Vec::new();
        spans.push(Span::styled(
            if selected { "▶ " } else { "  " },
            Style::default().fg(accent),
        ));
        spans.push(Span::styled(
            if item.checked { "[x] " } else { "[ ] " },
            Style::default().fg(if item.checked {
                accent
            } else {
                Color::DarkGray
            }),
        ));
        push_marked_text(
            &mut spans,
            &item.entry.command,
            &hit.indices,
            selected,
            accent,
        );
        if !item.entry.comment.trim().is_empty() {
            spans.push(Span::styled(
                format!("  {}", item.entry.comment.trim()),
                Style::default().fg(Color::DarkGray),
            ));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), rows[1]);
}

/// Font picker (palette "Change font..."): installed fonts, fuzzy filter,
/// Enter applies the highlighted one (updates `[general] font` live).
/// Theme color editor: the four colors, sliders for the selected one and a
/// sample, since the terminal itself changes only on save.
fn render_theme_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    use crate::theme_picker::FIELDS;
    let border = accent_or(app, Color::Cyan);
    let Some(p) = app.theme_picker.as_ref() else {
        return;
    };
    let title = " theme (tab: color, enter save, esc cancel) ";
    let inner = popup_inner(frame, area, 60, 70, title, border);
    let rows = Layout::vertical([
        Constraint::Length(FIELDS.len() as u16 + 1),
        Constraint::Length(8),
        Constraint::Min(0),
    ])
    .split(inner);
    let rgb = |i: usize| {
        let [r, g, b] = p.rgb(i);
        Color::Rgb(r, g, b)
    };

    let list: Vec<Line> = FIELDS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let (swatch, value) = if p.set[i] {
                (Style::default().bg(rgb(i)), p.pickers[i].hex())
            } else {
                (Style::default(), "auto".to_string())
            };
            let (marker, style) = if i == p.field {
                (">", Style::default().add_modifier(Modifier::BOLD))
            } else {
                (" ", Style::default())
            };
            Line::from(vec![
                Span::styled(format!("{marker} {name:<12}"), style),
                Span::styled("    ", swatch),
                Span::styled(format!(" {value}"), style),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(list), rows[0]);

    let style = tui_rgb_picker::ColorPickerStyle::default();
    let labels = tui_rgb_picker::ColorPickerLabels {
        hint: Some("up/down channel, left/right 1, shift 16, type a value, del auto"),
        ..Default::default()
    };
    frame.render_widget(p.pickers[p.field].widget(&style, &labels), rows[1]);

    let cursor = if p.set[2] { rgb(2) } else { rgb(0) };
    let accent = if p.set[3] { rgb(3) } else { Color::Yellow };
    let sample = Paragraph::new(Line::from(vec![
        Span::raw(" $ echo sample text "),
        Span::styled(" ", Style::default().bg(cursor)),
    ]))
    .style(Style::default().fg(rgb(0)).bg(rgb(1)))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" sample ")
            .border_style(Style::default().fg(accent)),
    );
    let height = rows[2].height.min(3);
    frame.render_widget(sample, Rect { height, ..rows[2] });
}

fn render_font_picker(frame: &mut Frame, app: &mut App, area: Rect) {
    let accent = accent_or(app, Color::Cyan);
    let preview_loading = app.font_preview_loading();
    // Spinner area captured while the picker is borrowed, rendered after
    // the borrow ends (`&mut app.throbber` would conflict with it).
    let mut spinner_area: Option<Rect> = None;
    {
        let Some(p) = app.font_picker_mut() else {
            return;
        };
        let inner = popup_inner(
            frame,
            area,
            64,
            64,
            " fonts (tab: font/size, enter apply, esc close) ",
            accent,
        );
        if inner.width == 0 || inner.height < 6 {
            return;
        }
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Length(8),
                Constraint::Min(1),
            ])
            .split(inner);
        // Query field.
        let q_focus = p.focus == crate::app::PickerFocus::List;
        render_query_field(
            frame,
            rows[0],
            " query ",
            &p.query,
            if q_focus { accent } else { Color::DarkGray },
        );
        // Size field: focused shows the key hint and the pending digits.
        let s_focus = p.focus == crate::app::PickerFocus::Size;
        let sblock = Block::default()
            .borders(Borders::ALL)
            .title(if s_focus {
                " size (up/down or j/k, digits, tab back) "
            } else {
                " size (tab to edit) "
            })
            .border_style(Style::default().fg(if s_focus { accent } else { Color::DarkGray }));
        let sinner = sblock.inner(rows[1]);
        frame.render_widget(sblock, rows[1]);
        if sinner.width > 0 && sinner.height > 0 {
            let shown = p.size_display(s_focus);
            let style = if s_focus {
                Style::default().fg(accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            frame.render_widget(Paragraph::new(shown).style(style), sinner);
        }
        // Preview box: the GPU image pass draws the rasterized font here
        // (rendered off-thread; see `request_font_preview`). While a render
        // is in flight a spinner shows instead of a stale blank.
        frame.render_widget(Clear, rows[2]);
        let pblock = Block::default()
            .borders(Borders::ALL)
            .title(if preview_loading {
                " preview — loading… "
            } else {
                " preview "
            })
            .border_style(Style::default().fg(Color::DarkGray));
        let pinner = pblock.inner(rows[2]);
        frame.render_widget(pblock, rows[2]);
        if preview_loading && pinner.width > 0 && pinner.height > 0 {
            spinner_area = Some(Rect::new(
                pinner.x,
                pinner.y,
                pinner.width,
                pinner.height.min(1),
            ));
        }
        // List.
        let view_h = usize::from(rows[3].height);
        if view_h > 0 {
            if p.results.is_empty() {
                frame.render_widget(
                    Paragraph::new("  (no installed fonts match)")
                        .style(Style::default().fg(Color::DarkGray)),
                    rows[3],
                );
            } else {
                let start = visible_start(p.selected, view_h);
                let mut lines: Vec<Line> = Vec::new();
                // Lazy monospace flags for the visible rows (one parse per
                // font ever; unreadable stays untagged).
                p.probe_visible(start, view_h);
                for (i, hit) in p.results.iter().enumerate().skip(start).take(view_h) {
                    let selected = i == p.selected;
                    let mut spans: Vec<Span> = Vec::new();
                    spans.push(Span::styled(
                        if selected { "▶ " } else { "  " },
                        Style::default().fg(accent),
                    ));
                    let is_default = hit.item.path.as_os_str().is_empty();
                    let active = if is_default {
                        p.active.trim().is_empty()
                    } else {
                        hit.item.path.to_string_lossy() == p.active
                    };
                    spans.push(Span::styled(
                        if active { "● " } else { "○ " },
                        Style::default().fg(if active { accent } else { Color::DarkGray }),
                    ));
                    push_marked_text(
                        &mut spans,
                        &hit.item.name,
                        &hit.indices,
                        selected,
                        accent,
                    );
                    if hit.mono == Some(false) {
                        spans.push(Span::styled(
                            "  [not monospace]",
                            Style::default().fg(Color::Red),
                        ));
                    }
                    if !is_default {
                        spans.push(Span::styled(
                            format!("  {}", hit.item.path.display()),
                            Style::default().fg(Color::DarkGray),
                        ));
                    }
                    lines.push(Line::from(spans));
                }
                frame.render_widget(Paragraph::new(Text::from(lines)), rows[3]);
            }
        }
    }
    if let Some(area) = spinner_area {
        frame.render_stateful_widget(
            Throbber::default().label("loading"),
            area,
            &mut app.throbber,
        );
    }
}

/// Save-command form (ctrl+shift+r): command text + comment, Tab switches.
fn render_command_form(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(form) = app.command_form_mut() else {
        return;
    };
    let title = match form.edit_id {
        Some(id) => format!(" edit command #{id} (tab field, enter save, esc back) "),
        None => " save command (tab field, enter save, esc cancel) ".to_string(),
    };
    let inner = popup_inner(frame, area, 64, 24, title, Color::Green);
    if inner.width == 0 || inner.height < 4 {
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(2),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner);
    let focused = Style::default().fg(Color::Green);
    let idle = Style::default().fg(Color::DarkGray);
    frame.render_widget(
        Paragraph::new("command (use {name} for placeholders)")
            .style(if form.field == 0 { focused } else { idle }),
        rows[0],
    );
    frame.render_widget(&form.command, rows[1]);
    frame.render_widget(
        Paragraph::new("comment").style(if form.field == 1 { focused } else { idle }),
        rows[2],
    );
    frame.render_widget(&form.comment, rows[3]);
}

/// Placeholder fill-in form for a saved command.
fn render_command_args(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(args) = app.command_args_mut() else {
        return;
    };
    let inner = popup_inner(
        frame,
        area,
        64,
        40,
        " fill placeholders (enter/tab next, esc cancel) ",
        Color::Yellow,
    );
    if inner.width == 0 || inner.height < 2 {
        return;
    }
    let n = args.names.len() as u16;
    let mut constraints = Vec::new();
    constraints.push(Constraint::Length(2));
    for _ in 0..n {
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Min(1));
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);
    frame.render_widget(
        Paragraph::new(format!(" {}", args.template))
            .style(Style::default().fg(Color::Gray))
            .wrap(Wrap { trim: true }),
        rows[0],
    );
    for i in 0..args.names.len() {
        let title = format!(" {} ", args.names[i]);
        let color = if i == args.index {
            Color::Yellow
        } else {
            Color::DarkGray
        };
        let b = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(color));
        let bi = b.inner(rows[1 + i]);
        frame.render_widget(b, rows[1 + i]);
        frame.render_widget(&args.fields[i], bi);
    }
}



/// Vim-style environment-variable editor: scrollable list of KEY = VALUE rows
/// (selected row highlights its normal-mode cursor) plus an insert-mode field.
fn render_env_editor(frame: &mut Frame, app: &mut App, area: Rect) {
    let accent = accent_or(app, Color::Green);
    let Some(ed) = app.env_editor_mut() else {
        return;
    };
    ed.list_rect = Rect::default();
    ed.scroll_start = 0;
    let has_insert = ed.insert.is_some();
    frame.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Environment Variables ")
        .border_style(Style::default().fg(accent));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let min_height = if has_insert { 6 } else { 3 };
    if inner.width == 0 || inner.height < min_height {
        return;
    }
    let mut constraints = vec![Constraint::Min(1)];
    if has_insert {
        constraints.push(Constraint::Length(3));
    }
    constraints.push(Constraint::Length(2));
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(inner);
    let list_area = rows[0];
    let field_row = if has_insert { rows.get(1).copied() } else { None };
    let footer = if has_insert { rows.get(2) } else { rows.get(1) };

    ed.list_rect = list_area;
    let view_h = usize::from(list_area.height);
    let start = visible_start(ed.selected, view_h);
    ed.scroll_start = start;

    let mut lines: Vec<Line> = Vec::new();
    if ed.rows.is_empty() {
        lines.push(Line::from(Span::styled(
            "No variables. Press n to add.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    for (i, row) in ed.rows.iter().enumerate().skip(start).take(view_h) {
        let selected = i == ed.selected;
        let marker = if selected { "▶ " } else { "  " };
        let mut spans = vec![Span::styled(
            format!("{marker}{} = ", row.name),
            Style::default()
                .fg(if selected { Color::White } else { Color::Gray })
                .add_modifier(Modifier::BOLD),
        )];
        let safe: Vec<char> = row
            .value
            .chars()
            .map(|c| if c == '\t' { ' ' } else if c.is_control() { '?' } else { c })
            .collect();
        if selected && !ed.is_insert() {
            let cur = ed.cursor_col;
            let before: String = safe.iter().take(cur).collect();
            let at: String = safe.get(cur).map(|c| c.to_string()).unwrap_or_default();
            let after: String = safe
                .iter()
                .skip(cur.saturating_add(1))
                .collect();
            if !before.is_empty() {
                spans.push(Span::styled(before, Style::default().fg(Color::White)));
            }
            if at.is_empty() {
                spans.push(Span::styled(" ", Style::default().bg(accent)));
            } else {
                spans.push(Span::styled(
                    at,
                    Style::default().fg(Color::Black).bg(accent),
                ));
            }
            if !after.is_empty() {
                spans.push(Span::styled(after, Style::default().fg(Color::White)));
            }
        } else {
            let value: String = safe.into_iter().collect();
            spans.push(Span::styled(
                value,
                Style::default().fg(if selected { Color::White } else { Color::Gray }),
            ));
        }
        let tag = match row.kind {
            crate::envcfg::EnvRowKind::Inherited => None,
            crate::envcfg::EnvRowKind::Overridden => Some(" (override)"),
            crate::envcfg::EnvRowKind::New => Some(" (new)"),
            crate::envcfg::EnvRowKind::Unset => Some(" (unset)"),
        };
        if let Some(t) = tag {
            spans.push(Span::styled(t, Style::default().fg(Color::Yellow)));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(Text::from(lines)), list_area);

    if let (Some(fr), Some(ins)) = (field_row, ed.insert.as_ref()) {
        let title = match &ins.kind {
            crate::envcfg::InsertKind::Value { index } => format!(
                " edit {} (enter/esc save) ",
                ed.rows.get(*index).map(|r| r.name.as_str()).unwrap_or("?")
            ),
            crate::envcfg::InsertKind::NewName => {
                " new variable name (enter next, esc cancel) ".to_string()
            }
            crate::envcfg::InsertKind::NewValue { name } => {
                format!(" new variable {name} value (enter save, esc cancel) ")
            }
        };
        let b = Block::default()
            .borders(Borders::ALL)
            .title(title)
            .border_style(Style::default().fg(accent));
        let bi = b.inner(fr);
        frame.render_widget(b, fr);
        frame.render_widget(&ins.text, bi);
    }

    let Some(footer) = footer else {
        return;
    };
    let mode = if ed.is_insert() {
        "-- INSERT --"
    } else if ed.pending_d {
        "-- NORMAL --  d"
    } else {
        "-- NORMAL --"
    };
    let hint = if ed.is_insert() {
        "Enter commit  Esc back"
    } else {
        "j/k select  h/l move  i/a/A/I edit  x del  dd delete  n new  r restore  q close"
    };
    let mut foot = vec![Line::from(vec![
        Span::styled(
            mode,
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(hint, Style::default().fg(Color::DarkGray)),
    ])];
    if let Some(note) = &ed.notice {
        foot.push(Line::from(Span::styled(
            note.clone(),
            Style::default().fg(Color::Red),
        )));
    }
    frame.render_widget(Paragraph::new(Text::from(foot)), *footer);
}

fn render_selection(
    frame: &mut Frame,
    app: &App,
    rects: &[(usize, Rect)],
    focused: usize,
    theme: crate::config::ThemeColors,
) {
    let Some(sel) = app.select() else { return };
    let Some(rect) = rects.iter().find(|(id, _)| *id == focused).map(|(_, r)| *r) else {
        return;
    };
    let inner = Block::default().borders(Borders::ALL).inner(rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let accent = theme
        .accent
        .map(|[r, g, b]| Color::Rgb(r, g, b))
        .unwrap_or(Color::Yellow);
    let base_bg = Color::Rgb(theme.bg[0], theme.bg[1], theme.bg[2]);
    let buf = frame.buffer_mut();

    let mut mark = |r: u16, c: u16| {
        if r >= inner.height || c >= inner.width {
            return;
        }
        let cell = &mut buf[(inner.x + c, inner.y + r)];
        cell.set_bg(accent)
            .set_fg(base_bg)
            .set_style(Style::default().add_modifier(Modifier::BOLD));
    };

    match sel.range() {
        Some((r0, c0, r1, c1)) => {
            for r in r0..=r1 {
                let (start, end) = if r == r0 && r == r1 {
                    (c0, c1)
                } else if r == r0 {
                    (c0, inner.width.saturating_sub(1))
                } else if r == r1 {
                    (0, c1)
                } else {
                    (0, inner.width.saturating_sub(1))
                };
                for c in start..=end {
                    mark(r, c);
                }
            }
        }
        None => {
            let (r, c) = sel.cursor();
            mark(r, c);
        }
    }

    // The cursor end gets its own inverted style (accent text on terminal
    // background, bold + underlined) so it stands out from the rest of the
    // selection; the GPU bar/underline cursor is hidden while selecting.
    let (cr, cc) = sel.cursor();
    if cr < inner.height && cc < inner.width {
        let cell = &mut buf[(inner.x + cc, inner.y + cr)];
        cell.set_style(
            Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )
        .set_fg(accent)
        .set_bg(base_bg);
    }
}

/// Transient bottom status line, only laid out while a message exists.
fn render_status(frame: &mut Frame, app: &App, area: Rect) {
    let bar = Paragraph::new(app.status.clone())
        .style(Style::default().bg(Color::DarkGray).fg(Color::White));
    frame.render_widget(bar, area);
}

/// Textarea prompt below the panes (ratatui-textarea).
fn render_prompt(frame: &mut Frame, app: &mut App, area: Rect) {
    let Some(p) = app.prompt_mut() else { return };
    let label = p.kind.label();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {label} (Enter=run, Tab=complete, Esc=cancel) "))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(&p.editor, inner);

    // Ghost completion: dim text after the typed line.
    if !p.ghost.is_empty() && inner.width > 0 && inner.height > 0 {
        use unicode_width::UnicodeWidthStr;
        let typed = p.editor.lines().last().cloned().unwrap_or_default();
        let x = inner.x + (typed.width() as u16).min(inner.width.saturating_sub(1));
        let room = (inner.width - (x - inner.x)) as usize;
        if room > 0 {
            let ghost: String = p.ghost.chars().take(room).collect();
            frame
                .buffer_mut()
                .set_string(x, inner.y, &ghost, Style::default().fg(Color::DarkGray));
        }
    }
}


