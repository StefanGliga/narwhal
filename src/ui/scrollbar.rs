use ratatui::{Frame, layout::Rect, style::Stylize};

use super::{ACCENT, RULE};

/// Painting and hit testing use the same geometry. Offsets count wrapped rows
/// from the bottom, so a thumb at the bottom means following the conversation.
#[derive(Clone, Copy)]
pub(super) struct Scrollbar {
    track: Rect,
    thumb: Rect,
    max: usize,
    offset: usize,
}

impl Scrollbar {
    pub(super) fn draw(frame: &mut Frame, bounds: Rect, max: usize, offset: usize) -> Option<Self> {
        if max == 0 || bounds.height < 2 {
            return None;
        }
        let track = Rect::new(bounds.right() - 1, bounds.top(), 1, bounds.height);
        let rows = usize::from(track.height);
        let total = max + rows;
        // Even one line of overflow needs at least one cell of travel.
        let length = ((rows * rows + total / 2) / total).clamp(1, rows - 1);
        let above = ((max - offset) * (rows - length) + max / 2) / max;
        let thumb = Rect::new(track.x, track.y + above as u16, 1, length as u16);
        for cell in track.rows() {
            if thumb.contains(cell.as_position()) {
                frame.render_widget("█".fg(ACCENT), cell);
            } else {
                frame.render_widget("│".fg(RULE), cell);
            }
        }
        Some(Self {
            track,
            thumb,
            max,
            offset,
        })
    }

    pub(super) fn grab(self, x: u16, y: u16) -> Option<Drag> {
        if !self.track.contains((x, y).into()) {
            return None;
        }
        let grip = if self.thumb.contains((x, y).into()) {
            y - self.thumb.y
        } else {
            self.thumb.height / 2
        };
        Some(Drag { bar: self, grip })
    }
}

pub(super) struct Drag {
    bar: Scrollbar,
    grip: u16,
}

impl Drag {
    pub(super) fn offset(&self, row: u16) -> usize {
        let Scrollbar {
            track,
            thumb,
            max,
            offset,
        } = self.bar;
        let travel = usize::from(track.height - thumb.height);
        let y = row.saturating_sub(self.grip);
        if y == thumb.y {
            // Multiple logical positions can occupy the same terminal cell.
            // Clicking the thumb without moving must preserve the exact row.
            return offset;
        }
        let above = usize::from(y.saturating_sub(track.y)).min(travel);
        max - (above * max + travel / 2) / travel
    }
}
