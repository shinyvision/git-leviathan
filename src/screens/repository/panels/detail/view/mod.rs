//! Detail panel views.
//!
//! The detail panel has three mutually-exclusive modes, each split into its
//! own sibling module:
//!
//! - single-commit view (this file) — normal commit / stash metadata + files.
//! - [`dirty_files_view`]   — working-tree uncommitted-changes staging UI.
//! - [`multi_commit_view`]  — merged-diff view when 2+ commits are selected.
//! - [`reword_view`]        — commit-message editor, embedded in single-commit.
//! - [`styles`]             — shared button/editor palettes.
//!
//! Shared primitives (`file_row_view`, `truncate_path_for_width`) live here
//! because every mode lists files.

mod dirty_files_view;
mod multi_commit_view;
mod reword_view;
mod styles;

use iced::{
    widget::{column, container, mouse_area, responsive, row, scrollable, text, MouseArea, Space},
    Border, Color, Element, Length, Padding, Theme,
};

use crate::{
    assets,
    core::{ChangeKind, ChangedFile, Commit, CommitKind},
    message::Message,
    services::text_measurement::{cached_measure_width, floor_char_boundary, FontFamily},
    style, theme,
    utils::{initials, split_path},
    widgets::{
        primitives::hoverable::{hoverable_swap, HoverStatus, Hoverable},
        shared::{h_divider, horizontal_space, scrollbar_style, v_divider},
    },
};

use super::super::super::{
    panel_messages::{CenterAction, DetailAction, DetailFileListKind},
    RepositoryMessage,
};
use super::state::{detail_file_list_scroll_id, DetailViewModel};
use super::DetailOrientation;

use dirty_files_view::{
    dirty_detail_panel_content, dirty_detail_panel_content_horizontal, DirtyFileSection,
};

pub(super) const FILE_ROW_HEIGHT: f32 = theme::ROW_H;
const FILE_LIST_OVERSCAN_ROWS: usize = 8;

pub fn dirty_file_context_menu(
    state: &super::super::super::state::DirtyFileContextMenuState,
) -> Element<'static, Message> {
    use crate::widgets::context_menu::{context_menu_item, ContextMenu, ContextMenuItem};

    let path = state.path.clone();
    let items: Vec<ContextMenuItem> = vec![context_menu_item(
        "Discard Changes",
        Some(Message::repo(RepositoryMessage::Detail(
            DetailAction::DiscardFileRequested(path),
        ))),
    )];

    ContextMenu::new(items).into()
}

pub fn detail_panel_view<'a>(
    screen: DetailViewModel<'a>,
    top_slot: Option<Element<'a, Message>>,
    bottom_slot: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    match screen.orientation {
        DetailOrientation::Vertical => {
            let resize_handle = resize_handle_view(screen.is_resizing, screen.width);
            let panel_content = detail_panel_content(screen);
            let panel_with_slots = wrap_with_slots(panel_content, top_slot, bottom_slot);
            MouseArea::new(row![resize_handle, panel_with_slots])
                .on_press(Message::repo(RepositoryMessage::Center(
                    CenterAction::PanelFocused(super::super::super::state::FocusedPanel::Detail),
                )))
                .into()
        }
        DetailOrientation::Horizontal => {
            let panel_content = detail_panel_content(screen);
            let panel_with_slots = wrap_with_slots(panel_content, top_slot, bottom_slot);
            MouseArea::new(panel_with_slots)
                .on_press(Message::repo(RepositoryMessage::Center(
                    CenterAction::PanelFocused(super::super::super::state::FocusedPanel::Detail),
                )))
                .into()
        }
    }
}

fn wrap_with_slots<'a>(
    body: Element<'a, Message>,
    top_slot: Option<Element<'a, Message>>,
    bottom_slot: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    if top_slot.is_none() && bottom_slot.is_none() {
        return body;
    }
    let mut col_items: Vec<Element<'a, Message>> = Vec::with_capacity(3);
    if let Some(top) = top_slot {
        col_items.push(top);
    }
    col_items.push(body);
    if let Some(bottom) = bottom_slot {
        col_items.push(bottom);
    }
    column(col_items)
        .spacing(0)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

fn resize_handle_view(is_resizing: bool, effective_width: f32) -> Element<'static, Message> {
    let handle = container(horizontal_space())
        .width(Length::Fixed(theme::PANE_SPLITTER_SIZE))
        .height(Length::Fill)
        .style(move |_: &Theme| container::Style {
            background: if is_resizing {
                Some(theme::ACCENT_BLUE.into())
            } else {
                None
            },
            ..Default::default()
        });

    mouse_area(handle)
        .on_press(Message::repo(RepositoryMessage::Center(
            CenterAction::DetailResizeStarted { effective_width },
        )))
        .interaction(iced::mouse::Interaction::ResizingHorizontally)
        .into()
}

fn detail_panel_content(screen: DetailViewModel<'_>) -> Element<'_, Message> {
    let orientation = screen.orientation;
    let width = screen.width;
    if !screen.multi_commits.is_empty() {
        return multi_commit_view::multi_commit_detail_panel_content(screen);
    }
    let Some(commit) = screen.commit else {
        let base = container(
            text("Loading repository…")
                .size(theme::FONT_LG)
                .style(style::dim_text),
        )
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .style(style::panel_container);
        return match orientation {
            DetailOrientation::Vertical => base.width(Length::Fixed(width)).into(),
            DetailOrientation::Horizontal => base.width(Length::Fill).into(),
        };
    };

    if commit.kind == CommitKind::Dirty {
        if let Some(reason) = screen
            .commit_diff_state
            .and_then(|d| d.status_error.as_deref())
        {
            return container(
                column![
                    text("Working tree status unavailable").size(theme::FONT_LG),
                    text(reason).size(theme::FONT_SM)
                ]
                .spacing(8),
            )
            .padding(12)
            .width(match orientation {
                DetailOrientation::Vertical => Length::Fixed(width),
                DetailOrientation::Horizontal => Length::Fill,
            })
            .height(Length::Fill)
            .style(style::panel_container)
            .into();
        }
        return match orientation {
            DetailOrientation::Vertical => dirty_detail_panel_content(screen, commit),
            DetailOrientation::Horizontal => dirty_detail_panel_content_horizontal(screen, commit),
        };
    }

    let hash_label = if commit.kind == CommitKind::Stash {
        "stash: "
    } else {
        "commit: "
    };
    let sha_text = text(&commit.short_hash)
        .size(theme::FONT_SM)
        .style(|_: &Theme| text::Style {
            color: Some(theme::ACCENT_BLUE),
        });
    let sha_clickable = mouse_area(sha_text)
        .interaction(iced::mouse::Interaction::Pointer)
        .on_press(Message::repo(RepositoryMessage::Detail(
            DetailAction::CopyCommitShaRequested(commit.hash.clone()),
        )));

    // Always render the tooltip container with identical dimensions; only
    // swap colors based on the flash state. This keeps the hash_bar's width
    // AND height constant so nothing shifts when the flash toggles.
    let flash = screen.copied_sha_flash;
    let tooltip_slot =
        container(
            text("Copied")
                .size(theme::FONT_SM)
                .style(move |_: &Theme| text::Style {
                    color: Some(if flash {
                        Color::WHITE
                    } else {
                        Color::TRANSPARENT
                    }),
                }),
        )
        .padding(Padding::from([3, 8]))
        .style(move |_: &Theme| container::Style {
            background: Some(
                if flash {
                    Color::BLACK
                } else {
                    Color::TRANSPARENT
                }
                .into(),
            ),
            border: Border {
                radius: 6.0.into(),
                ..Default::default()
            },
            ..Default::default()
        });

    let hash_bar = row![
        text(hash_label).size(theme::FONT_SM).style(style::dim_text),
        sha_clickable,
        iced::widget::Space::new().width(Length::Fixed(10.0)),
        tooltip_slot,
    ]
    .align_y(iced::Alignment::Center)
    .spacing(2)
    .padding(Padding::from([6, 10]));

    let commit_msg: Element<Message> = reword_view::reword_message_view(
        commit,
        screen.reword.clone(),
        screen.reword_allowed,
        screen.reword_descendant_count,
    );

    let author_row = row![
        container(
            text(initials(&commit.author))
                .size(theme::FONT_SM)
                .style(style::white_text)
        )
        .width(Length::Fixed(36.0))
        .height(Length::Fixed(36.0))
        .style(|_: &Theme| container::Style {
            background: Some(Color::from_rgb(0.4, 0.3, 0.7).into()),
            border: Border {
                radius: 18.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center),
        column![
            text(&commit.author)
                .size(theme::FONT_MD)
                .style(style::primary_text),
            text(format!("authored {}", commit.date))
                .size(theme::FONT_SM)
                .style(style::secondary_text),
        ]
        .spacing(2),
        horizontal_space(),
        parent_hash_column(commit),
    ]
    .spacing(8)
    .align_y(iced::Alignment::Center)
    .padding(Padding::from([6, 10]));

    let diff_modified = screen
        .commit_diff_state
        .map(|d| d.modified_count)
        .unwrap_or(0);
    let diff_added = screen.commit_diff_state.map(|d| d.added_count).unwrap_or(0);
    let diff_deleted = screen
        .commit_diff_state
        .map(|d| d.deleted_count)
        .unwrap_or(0);

    let mut stats_items: Vec<Element<Message>> = Vec::new();
    if diff_modified > 0 {
        stats_items.push(
            row![
                assets::sidebar_icon(assets::PENCIL, theme::ACCENT_ORANGE),
                text(format!("{} modified", diff_modified)).size(theme::FONT_SM),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .into(),
        );
    }
    let renamed = screen
        .commit_diff_state
        .map(|d| d.renamed_count)
        .unwrap_or(0);
    if renamed > 0 {
        stats_items.push(
            row![
                assets::sidebar_icon(assets::SWIPE, theme::ACCENT_ORANGE),
                text(format!("{renamed} renamed")).size(theme::FONT_SM),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .into(),
        );
    }
    if diff_added > 0 {
        stats_items.push(
            row![
                assets::sidebar_icon(assets::PLUS, theme::ACCENT_GREEN),
                text(format!("{} added", diff_added)).size(theme::FONT_SM),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .into(),
        );
    }
    if diff_deleted > 0 {
        stats_items.push(
            row![
                assets::sidebar_icon(assets::MINUS, theme::ACCENT_RED),
                text(format!("{} removed", diff_deleted)).size(theme::FONT_SM),
            ]
            .spacing(4)
            .align_y(iced::Alignment::Center)
            .into(),
        );
    }
    stats_items.push(horizontal_space().into());
    let stats_row = row(stats_items)
        .padding(Padding::from([6, 10]))
        .spacing(10)
        .align_y(iced::Alignment::Center);

    let diff_loaded = screen
        .commit_diff_state
        .map(|d| d.diff_loaded)
        .unwrap_or(false);
    let commit_files: Option<&'_ [ChangedFile]> =
        screen.commit_diff_state.map(|d| d.files.as_slice());

    let file_list = if !diff_loaded {
        file_list_status("Loading files…")
    } else if commit_files.map(|f| f.is_empty()).unwrap_or(true) {
        // Genuinely zero-diff commit (e.g. a merge whose first-parent tree
        // matches the merge tree). Render an explicit empty state instead of
        // looping on "Loading files…".
        file_list_status("No file changes")
    } else {
        file_list_view(
            commit_files.unwrap_or(&[]),
            FileListClickTarget::Commit(screen.commit_idx),
            DetailFileListKind::Commit,
            screen.commit_file_list_scroll_y,
            screen.selected_file_path,
        )
    };

    match orientation {
        DetailOrientation::Vertical => {
            let detail_col = column![
                hash_bar,
                h_divider(),
                commit_msg,
                author_row,
                stats_row,
                files_separator(),
                file_list,
            ]
            .spacing(0)
            .height(Length::Fill);

            container(detail_col)
                .width(Length::Fixed(width))
                .height(Length::Fill)
                .style(style::panel_container)
                .into()
        }
        DetailOrientation::Horizontal => {
            let left_col = column![hash_bar, h_divider(), commit_msg, author_row,]
                .spacing(0)
                .height(Length::Fill)
                .width(Length::FillPortion(3));

            let right_col = column![stats_row, files_separator(), file_list,]
                .spacing(0)
                .height(Length::Fill)
                .width(Length::FillPortion(2));

            container(row![left_col, v_divider(), right_col].spacing(0))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(style::panel_container)
                .into()
        }
    }
}

fn files_separator<'a>() -> Element<'a, Message> {
    container(h_divider())
        .padding(Padding::from([5, 0]))
        .width(Length::Fill)
        .into()
}

#[derive(Clone, Copy)]
pub(super) enum FileListClickTarget {
    Commit(usize),
    Merged,
}

pub(super) fn file_list_status<'a>(label: &'static str) -> Element<'a, Message> {
    container(text(label).size(theme::FONT_SM).style(style::dim_text))
        .padding(Padding::from([6, 10]))
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

pub(super) fn file_list_view<'a>(
    files: &'a [ChangedFile],
    target: FileListClickTarget,
    scroll_kind: DetailFileListKind,
    scroll_y: f32,
    active_diff_file_path: Option<&'a str>,
) -> Element<'a, Message> {
    virtualized_file_list_view(files.len(), scroll_kind, scroll_y, move |index, width| {
        let (commit_idx, is_merged) = match target {
            FileListClickTarget::Commit(idx) => (Some(idx), false),
            FileListClickTarget::Merged => (None, true),
        };
        file_row_view(
            &files[index],
            FileRowContext {
                dirty_section: None,
                commit_idx,
                is_merged,
                active_diff_path: active_diff_file_path,
                dirty_actions_busy: false,
                is_selected: false,
            },
            width,
        )
    })
}

pub(super) fn virtualized_file_list_view<'a>(
    row_count: usize,
    scroll_kind: DetailFileListKind,
    scroll_y: f32,
    row: impl Fn(usize, f32) -> Element<'a, Message> + 'a,
) -> Element<'a, Message> {
    responsive(move |size| {
        let window = virtual_file_window(row_count, scroll_y, size.height);
        let visible_count = window.end.saturating_sub(window.start);
        let mut rows: Vec<Element<Message>> = Vec::with_capacity(visible_count + 2);

        if window.top_spacer > 0.0 {
            rows.push(
                Space::new()
                    .width(Length::Fill)
                    .height(Length::Fixed(window.top_spacer))
                    .into(),
            );
        }

        rows.extend((window.start..window.end).map(|index| row(index, size.width)));

        if window.bottom_spacer > 0.0 {
            rows.push(
                Space::new()
                    .width(Length::Fill)
                    .height(Length::Fixed(window.bottom_spacer))
                    .into(),
            );
        }

        scrollable(column(rows).spacing(0).width(Length::Fill))
            .id(detail_file_list_scroll_id())
            .height(Length::Fill)
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new().width(5).scroller_width(5),
            ))
            .style(scrollbar_style)
            .on_scroll(move |viewport| {
                Message::repo(RepositoryMessage::Detail(DetailAction::FileListScrolled {
                    kind: scroll_kind,
                    viewport,
                }))
            })
            .into()
    })
    .into()
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct VirtualFileWindow {
    start: usize,
    end: usize,
    top_spacer: f32,
    bottom_spacer: f32,
}

fn virtual_file_window(row_count: usize, scroll_y: f32, viewport_height: f32) -> VirtualFileWindow {
    if row_count == 0 {
        return VirtualFileWindow {
            start: 0,
            end: 0,
            top_spacer: 0.0,
            bottom_spacer: 0.0,
        };
    }

    let viewport_height = viewport_height.max(FILE_ROW_HEIGHT);
    let total_height = row_count as f32 * FILE_ROW_HEIGHT;
    let max_scroll_y = (total_height - viewport_height).max(0.0);
    let scroll_y = scroll_y.clamp(0.0, max_scroll_y);
    let first_visible = (scroll_y / FILE_ROW_HEIGHT).floor() as usize;
    let visible_rows = (viewport_height / FILE_ROW_HEIGHT).ceil() as usize + 1;
    let start = first_visible.saturating_sub(FILE_LIST_OVERSCAN_ROWS);
    let end = (first_visible + visible_rows + FILE_LIST_OVERSCAN_ROWS).min(row_count);

    VirtualFileWindow {
        start,
        end,
        top_spacer: start as f32 * FILE_ROW_HEIGHT,
        bottom_spacer: total_height - end as f32 * FILE_ROW_HEIGHT,
    }
}

fn parent_hash_column<'a>(commit: &'a Commit) -> Element<'a, Message> {
    let label_text = if commit.parent_hashes.len() > 1 {
        "parents:"
    } else {
        "parent:"
    };
    let label = text(label_text).size(theme::FONT_XS).style(style::dim_text);

    let hashes_row: Element<'a, Message> = if commit.parent_hashes.is_empty() {
        let fallback = if commit.kind == crate::core::CommitKind::Dirty {
            "HEAD"
        } else {
            ""
        };
        text(fallback)
            .size(theme::FONT_SM)
            .style(|_: &Theme| text::Style {
                color: Some(theme::ACCENT_BLUE),
            })
            .into()
    } else {
        let mut items: Vec<Element<'a, Message>> = Vec::new();
        for (i, parent_hash) in commit.parent_hashes.iter().enumerate() {
            if i > 0 {
                items.push(
                    text(", ")
                        .size(theme::FONT_SM)
                        .style(style::dim_text)
                        .into(),
                );
            }
            let short = parent_hash.chars().take(7).collect::<String>();
            let hash_text = text(short)
                .size(theme::FONT_SM)
                .style(|_: &Theme| text::Style {
                    color: Some(theme::ACCENT_BLUE),
                });
            items.push(
                mouse_area(hash_text)
                    .interaction(iced::mouse::Interaction::Pointer)
                    .on_press(Message::repo(RepositoryMessage::Detail(
                        DetailAction::ParentCommitPressed(parent_hash.clone()),
                    )))
                    .into(),
            );
        }
        row(items).spacing(0).into()
    };

    column![label, hashes_row].spacing(2).into()
}

struct TruncatedPath {
    dir_display: String,
    file_display: String,
}

fn truncate_path_for_width(path: &str, max_width: f32) -> TruncatedPath {
    let font_size = theme::FONT_SM;
    let (dir_part, file_part) = split_path(path);

    // Measure full combined width
    let full_width = cached_measure_width(path, FontFamily::Default, font_size);
    if full_width <= max_width {
        return TruncatedPath {
            dir_display: dir_part.to_string(),
            file_display: file_part.to_string(),
        };
    }

    let file_width = cached_measure_width(file_part, FontFamily::Default, font_size);
    let separator_width = cached_measure_width("/", FontFamily::Default, font_size);
    let ellipsis_width = cached_measure_width("…", FontFamily::Default, font_size);

    // If even filename barely fits, show only filename
    let min_needed = file_width + separator_width + ellipsis_width;
    if max_width <= min_needed {
        if file_width <= max_width {
            return TruncatedPath {
                dir_display: String::new(),
                file_display: file_part.to_string(),
            };
        }
        let avail = (max_width - ellipsis_width).max(0.0);
        let byte_end = longest_prefix_within(file_part, avail, font_size);
        if byte_end == 0 {
            return TruncatedPath {
                dir_display: String::new(),
                file_display: "…".to_string(),
            };
        }
        return TruncatedPath {
            dir_display: String::new(),
            file_display: format!("{}…", &file_part[..byte_end]),
        };
    }

    let dir_avail = max_width - file_width - separator_width - ellipsis_width;
    if dir_part.is_empty() || dir_avail <= 0.0 {
        return TruncatedPath {
            dir_display: "…/".to_string(),
            file_display: file_part.to_string(),
        };
    }

    let byte_end = longest_prefix_within(dir_part, dir_avail, font_size);
    if byte_end == 0 {
        TruncatedPath {
            dir_display: "…/".to_string(),
            file_display: file_part.to_string(),
        }
    } else {
        TruncatedPath {
            dir_display: format!("{}…/", &dir_part[..byte_end]),
            file_display: file_part.to_string(),
        }
    }
}

/// Binary-search the longest byte-boundary prefix of `text` whose pixel width
/// is `<= budget`. Returns the prefix length in bytes (0 when nothing fits).
fn longest_prefix_within(text: &str, budget: f32, font_size: f32) -> usize {
    let mut best_byte = 0usize;
    let mut low = 0usize;
    let mut high = text.len();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let boundary = floor_char_boundary(text, mid);
        let w = cached_measure_width(&text[..boundary], FontFamily::Default, font_size);
        if w <= budget {
            best_byte = boundary;
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    best_byte
}

pub(in crate::screens::repository::panels::detail::view) struct FileRowContext<'a> {
    pub(in crate::screens::repository::panels::detail::view) dirty_section:
        Option<DirtyFileSection>,
    pub(in crate::screens::repository::panels::detail::view) commit_idx: Option<usize>,
    pub(in crate::screens::repository::panels::detail::view) is_merged: bool,
    pub(in crate::screens::repository::panels::detail::view) active_diff_path: Option<&'a str>,
    pub(in crate::screens::repository::panels::detail::view) dirty_actions_busy: bool,
    pub(in crate::screens::repository::panels::detail::view) is_selected: bool,
}

pub(in crate::screens::repository::panels::detail::view) fn file_row_view<'a>(
    file: &'a ChangedFile,
    ctx: FileRowContext<'a>,
    available_width: f32,
) -> Element<'a, Message> {
    fn make_indicator(kind: &ChangeKind) -> Element<'static, Message> {
        match kind {
            ChangeKind::Renamed => assets::sidebar_icon(assets::SWIPE, theme::ACCENT_ORANGE),
            ChangeKind::Modified => assets::sidebar_icon(assets::PENCIL, theme::ACCENT_ORANGE),
            ChangeKind::Added => assets::sidebar_icon(assets::PLUS, theme::ACCENT_GREEN),
            ChangeKind::Deleted => assets::sidebar_icon(assets::MINUS, theme::ACCENT_RED),
        }
    }

    let is_active_diff = ctx.active_diff_path == Some(file.path.as_str());
    let is_highlighted = is_active_diff || ctx.is_selected;

    let row_padding = if ctx.dirty_section.is_some() {
        Padding::from([0, 10])
    } else {
        Padding::from([3, 10])
    };

    if let Some(section) = ctx.dirty_section {
        let indicator_width = 14.0;
        let row_padding_h = 10.0;
        let row_h_padding = Padding {
            top: 0.0,
            right: row_padding_h,
            bottom: 0.0,
            left: row_padding_h,
        };
        let text_max_width =
            (available_width - indicator_width - row_padding_h * 2.0 - 9.0).max(0.0);
        let truncated = truncate_path_for_width(&file.path, text_max_width);
        let trunc_dir = truncated.dir_display;
        let trunc_file = truncated.file_display;
        let trunc_dir_hover = trunc_dir.clone();
        let trunc_file_hover = trunc_file.clone();

        let action_button = dirty_files_view::dirty_action_button(
            section.file_action_label(),
            section.file_action_message(file.path.clone()),
            section.action_tone(),
            !ctx.dirty_actions_busy,
        );

        let path_row = row![
            container(make_indicator(&file.kind))
                .width(Length::Fixed(indicator_width))
                .align_x(iced::alignment::Horizontal::Center),
            text(trunc_dir).size(theme::FONT_SM).style(style::path_text),
            text(trunc_file)
                .size(theme::FONT_SM)
                .style(style::primary_text),
            horizontal_space(),
        ]
        .spacing(0)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill);

        let idle_content = container(path_row)
            .padding(row_h_padding)
            .width(Length::Fill)
            .height(Length::Fill)
            .align_y(iced::alignment::Vertical::Center);

        let button_overlay = container(action_button)
            .width(Length::Fill)
            .height(Length::Fill)
            .padding(row_h_padding)
            .align_x(iced::alignment::Horizontal::Right)
            .align_y(iced::alignment::Vertical::Center);

        let hover_underlay = container(
            row![
                container(make_indicator(&file.kind))
                    .width(Length::Fixed(indicator_width))
                    .align_x(iced::alignment::Horizontal::Center),
                text(trunc_dir_hover)
                    .size(theme::FONT_SM)
                    .style(style::path_text),
                text(trunc_file_hover)
                    .size(theme::FONT_SM)
                    .style(style::primary_text),
                horizontal_space(),
            ]
            .spacing(0)
            .align_y(iced::Alignment::Center)
            .width(Length::Fill),
        )
        .padding(row_h_padding)
        .width(Length::Fill)
        .height(Length::Fill)
        .align_y(iced::alignment::Vertical::Center);

        use iced::widget::Stack;
        let hover_content =
            Stack::with_children(vec![hover_underlay.into(), button_overlay.into()])
                .width(Length::Fill)
                .height(Length::Fill);

        let idle_style = move |_: &Theme| container::Style {
            background: if is_highlighted {
                Some(theme::BG_SELECTED.into())
            } else {
                None
            },
            ..Default::default()
        };

        let hover_style = move |_: &Theme| container::Style {
            background: Some(
                if is_highlighted {
                    theme::BG_SELECTED
                } else {
                    theme::BG_HOVER
                }
                .into(),
            ),
            ..Default::default()
        };

        let on_click_msg =
            Message::repo(RepositoryMessage::Detail(DetailAction::DirtyFileClicked {
                path: file.path.clone(),
                is_staged: section.is_staged_for_diff(),
            }));

        let idle_row = container(idle_content)
            .width(Length::Fill)
            .height(Length::Fixed(FILE_ROW_HEIGHT))
            .align_y(iced::alignment::Vertical::Center);

        let hover_row = container(hover_content)
            .width(Length::Fill)
            .height(Length::Fixed(FILE_ROW_HEIGHT))
            .align_y(iced::alignment::Vertical::Center);

        let right_click_msg = Message::repo(RepositoryMessage::Detail(
            DetailAction::DirtyFileRightClicked(file.path.clone()),
        ));
        MouseArea::new(hoverable_swap(idle_row, hover_row, idle_style, hover_style))
            .on_press(on_click_msg)
            .on_right_press(right_click_msg)
            .into()
    } else {
        let indicator_width = 14.0;
        let row_padding_h = 10.0;
        let text_max_width =
            (available_width - indicator_width - row_padding_h * 2.0 - 9.0).max(0.0);
        let truncated = truncate_path_for_width(&file.path, text_max_width);

        let row_content = row![
            container(make_indicator(&file.kind))
                .width(Length::Fixed(indicator_width))
                .align_x(iced::alignment::Horizontal::Center),
            text(truncated.dir_display)
                .size(theme::FONT_SM)
                .style(style::path_text),
            text(truncated.file_display)
                .size(theme::FONT_SM)
                .style(style::primary_text),
            horizontal_space(),
        ]
        .spacing(2)
        .align_y(iced::Alignment::Center)
        .width(Length::Fill);

        let idle_style = move |_: &Theme| container::Style {
            background: if is_highlighted {
                Some(theme::BG_SELECTED.into())
            } else {
                None
            },
            ..Default::default()
        };

        let hover_style = move |_: &Theme| container::Style {
            background: Some(
                if is_active_diff {
                    theme::BG_SELECTED
                } else {
                    theme::BG_HOVER
                }
                .into(),
            ),
            ..Default::default()
        };

        let idle_row = container(row_content)
            .padding(row_padding)
            .width(Length::Fill)
            .height(Length::Fixed(FILE_ROW_HEIGHT))
            .align_y(iced::alignment::Vertical::Center);

        let interactive = Hoverable::new(idle_row, move |theme, status: HoverStatus| {
            if status.is_hovered() {
                hover_style(theme)
            } else {
                idle_style(theme)
            }
        });

        if let Some(idx) = ctx.commit_idx {
            let on_click_msg =
                Message::repo(RepositoryMessage::Detail(DetailAction::CommitFileClicked {
                    commit_idx: idx,
                    path: file.path.clone(),
                }));
            MouseArea::new(interactive).on_press(on_click_msg).into()
        } else if ctx.is_merged {
            let on_click_msg =
                Message::repo(RepositoryMessage::Detail(DetailAction::MergedFileClicked {
                    path: file.path.clone(),
                }));
            MouseArea::new(interactive).on_press(on_click_msg).into()
        } else {
            interactive.into()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_file_window_renders_small_lists_fully() {
        let window = virtual_file_window(5, 0.0, FILE_ROW_HEIGHT * 20.0);

        assert_eq!(window.start, 0);
        assert_eq!(window.end, 5);
        assert_eq!(window.top_spacer, 0.0);
        assert_eq!(window.bottom_spacer, 0.0);
    }

    #[test]
    fn virtual_file_window_keeps_only_visible_rows_plus_overscan() {
        let window = virtual_file_window(6_000, FILE_ROW_HEIGHT * 100.0, 340.0);

        assert_eq!(window.start, 92);
        assert_eq!(window.end, 119);
        assert_eq!(window.top_spacer, 92.0 * FILE_ROW_HEIGHT);
        assert_eq!(window.bottom_spacer, (6_000 - 119) as f32 * FILE_ROW_HEIGHT);
    }

    #[test]
    fn virtual_file_window_clamps_scroll_to_content_end() {
        let window = virtual_file_window(20, FILE_ROW_HEIGHT * 100.0, 170.0);

        assert!(window.end <= 20);
        assert_eq!(window.end, 20);
        assert_eq!(window.bottom_spacer, 0.0);
    }
}
