/// Scroll position for a panel whose content is taller than its viewport.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PanelScroll {
    pub offset: usize,
}

impl PanelScroll {
    pub fn clamp(&mut self, total: usize, viewport: usize) {
        if viewport == 0 {
            self.offset = 0;
            return;
        }
        self.offset = self.offset.min(total.saturating_sub(viewport));
    }

    pub fn scroll_by(&mut self, delta: isize, total: usize, viewport: usize) {
        self.offset = if delta < 0 {
            self.offset.saturating_sub(delta.unsigned_abs())
        } else {
            self.offset.saturating_add(delta as usize)
        };
        self.clamp(total, viewport);
    }

    pub fn keep_visible(&mut self, selected: usize, total: usize, viewport: usize) {
        if viewport == 0 || total == 0 {
            self.offset = 0;
            return;
        }
        if selected < self.offset {
            self.offset = selected;
        } else if selected >= self.offset.saturating_add(viewport) {
            self.offset = selected.saturating_add(1).saturating_sub(viewport);
        }
        self.clamp(total, viewport);
    }

    pub fn apply_key(
        &mut self,
        code: crossterm::event::KeyCode,
        total: usize,
        viewport: usize,
    ) -> bool {
        use crossterm::event::KeyCode;
        let page = viewport.saturating_sub(1).max(1) as isize;
        let delta = match code {
            KeyCode::Up | KeyCode::Char('k') => -1,
            KeyCode::Down | KeyCode::Char('j') => 1,
            KeyCode::PageUp => -page,
            KeyCode::PageDown => page,
            KeyCode::Home => {
                self.offset = 0;
                return true;
            }
            KeyCode::End => {
                self.offset = total.saturating_sub(viewport);
                self.clamp(total, viewport);
                return true;
            }
            _ => return false,
        };
        self.scroll_by(delta, total, viewport);
        true
    }
}
