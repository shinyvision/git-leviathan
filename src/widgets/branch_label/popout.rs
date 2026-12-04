//! Floating popout panel listing every `BranchDisplayRow` for a commit.
//! Thin wrapper over `widgets::list::HoverableList`.
use iced::{border, Color, Element};

use crate::message::Message;
use crate::theme;
use crate::view_model::BranchDisplayRow;
use crate::widgets::list::{HoverableList, HoverableListItem, HoverableListStyle};
use crate::widgets::palette;

use super::cell::{branch_checkout_message, branch_context_menu_message, branch_label_row};
use super::layout::{display_name, BRANCH_STACK_BADGE_COVER_W, PILL_HEIGHT};
use super::BRANCH_POPOUT_RADIUS;

// ─── Row colors ───────────────────────────────────────────────────────────────

fn branch_popout_text_color(row: &BranchDisplayRow) -> Color {
    palette::tint(palette::lane_color(row.lane_color), 0.4, 0.6)
}

fn branch_popout_base_background(row: &BranchDisplayRow) -> Color {
    if row.is_tag {
        super::cell::branch_lane_background(row.lane_color)
    } else {
        super::cell::branch_stack_background(row)
    }
}

fn inactive_popout_row_background(background: Color) -> Color {
    Color {
        r: (background.r * 0.86 + theme::BG_PANEL.r * 0.14) * 0.75,
        g: (background.g * 0.86 + theme::BG_PANEL.g * 0.14) * 0.75,
        b: (background.b * 0.86 + theme::BG_PANEL.b * 0.14) * 0.75,
        a: 1.0,
    }
}

fn branch_popout_row_radius(index: usize, row_count: usize) -> border::Radius {
    if row_count <= 1 {
        BRANCH_POPOUT_RADIUS.into()
    } else if index == 0 {
        border::Radius::default().top(BRANCH_POPOUT_RADIUS)
    } else if index + 1 == row_count {
        border::Radius::default().bottom(BRANCH_POPOUT_RADIUS)
    } else {
        border::Radius::default()
    }
}

// ─── The popout panel ─────────────────────────────────────────────────────────

/// A floating panel containing one row per `BranchDisplayRow`.
/// `max_name_len` controls how many characters are shown before truncation;
/// pass `usize::MAX` to always show the full name.
pub fn branch_popout_panel(
    rows: &[BranchDisplayRow],
    _background: Color,
    max_name_len: usize,
) -> Element<'static, Message> {
    let row_count = rows.len();
    let border_color = rows
        .first()
        .map(super::cell::branch_stack_border)
        .unwrap_or(theme::BORDER);

    let items: Vec<HoverableListItem<Message>> = rows
        .iter()
        .enumerate()
        .map(|(idx, row_data)| {
            let content = branch_label_row(
                row_data,
                display_name(&row_data.name, max_name_len),
                if idx == 0 && row_count > 1 {
                    BRANCH_STACK_BADGE_COVER_W
                } else {
                    0.0
                },
                branch_popout_text_color(row_data),
            );
            let base_bg = branch_popout_base_background(row_data);
            // Current branch always paints at full intensity (matches the pill
            // it visually replaces); everything else dims until hover.
            let idle_bg = if row_data.is_current {
                base_bg
            } else {
                inactive_popout_row_background(base_bg)
            };
            HoverableListItem {
                content: content.into(),
                on_press: branch_checkout_message(row_data),
                on_right_press: branch_context_menu_message(row_data),
                on_hover_enter: None,
                on_hover_exit: None,
                row_bg_idle: Some(idle_bg),
                row_bg_hover: Some(base_bg),
                row_border_radius: Some(branch_popout_row_radius(idx, row_count)),
            }
        })
        .collect();

    let style = HoverableListStyle {
        row_height: PILL_HEIGHT,
        row_spacing: 0.0,
        outer_padding: 0.0,
        row_padding_x: 0.0,
        border_color,
        border_radius: BRANCH_POPOUT_RADIUS,
        border_width: 1.0,
        background: theme::BG_PANEL,
        shadow: None,
        row_bg_idle: theme::BG_PANEL,
        row_bg_hover: theme::BG_PANEL,
    };

    HoverableList::new(items, style).sticky_active(true).into()
}
