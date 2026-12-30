use ratatui::layout::Rect;

// At 96 cells or more the pane sits beside the list, which takes 44 cells; narrower bodies stack the pane under the list.
const WIDE_COLS: u16 = 96;
const LIST_COLS: u16 = 44;
const DIVIDER_X: u16 = 45;
const PANE_X: u16 = 47;

pub struct Areas {
    pub list: Rect,
    pub rule: Option<Rect>,
    pub divider: Option<Rect>,
    pub pane: Rect,
}

/// The mobile layout: the list takes the whole body and no pane is drawn beside or under it.
pub fn list_only(body: Rect) -> Areas {
    Areas {
        list: body,
        rule: None,
        divider: None,
        pane: Rect { height: 0, ..body },
    }
}

pub fn split(body: Rect, list_rows: u16) -> Areas {
    if body.width >= WIDE_COLS {
        return Areas {
            list: Rect { width: LIST_COLS, ..body },
            rule: None,
            divider: Some(Rect {
                x: body.x.saturating_add(DIVIDER_X),
                width: 1,
                ..body
            }),
            pane: Rect {
                x: body.x.saturating_add(PANE_X),
                width: body.width.saturating_sub(PANE_X),
                ..body
            },
        };
    }
    let list_height = list_rows.min(body.height);
    let below = body.height.saturating_sub(list_height);
    let list = Rect { height: list_height, ..body };
    let rule_y = body.y.saturating_add(list_height);
    let rule = (below >= 1).then_some(Rect { y: rule_y, height: 1, ..body });
    let rule_height = u16::from(rule.is_some());
    Areas {
        list,
        rule,
        divider: None,
        pane: Rect {
            y: rule_y.saturating_add(rule_height),
            height: below.saturating_sub(rule_height),
            ..body
        },
    }
}
