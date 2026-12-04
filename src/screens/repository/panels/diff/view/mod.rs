//! Top-level view composition for the diff panel. Two entry points:
//! `diff_center_view` for single-file diffs (dirty / commit / merged) and
//! `conflict_center_view` for the three-buffer conflict resolver. Both share
//! the same header via `diff_header`. Sub-modules carry the specialised
//! pieces: `rows` transforms diff/conflict data into canvas rows, `buffers`
//! builds the conflict side/output panels, `styles` holds scrollbar/button
//! styling.

use iced::{
    widget::{button, column, container, row, scrollable, text, MouseArea},
    Element, Length, Padding, Theme,
};

use crate::{
    assets,
    message::{AppMessage, Message},
    style, theme,
    widgets::{
        conflict_canvas,
        diff_canvas::{
            self, diff_char_width, diff_content_canvas, diff_gutter_canvas, DiffCanvasData,
            DiffSelection,
        },
        shared::horizontal_space,
        text::TextCanvasData,
    },
};

use std::sync::Arc;

use crate::screens::repository::{
    panel_messages::{CenterAction, DetailAction, DiffPanelAction},
    panels::diff::DiffGrammarStatusView,
    state::{diff_content_scroll_id, FocusedPanel},
    RepositoryMessage,
};

use super::conflict::ConflictResolverViewModel;

mod buffers;
mod media_view;
mod rows;
mod styles;

pub(in crate::screens::repository) use media_view::{media_center_view, MediaViewModel};
pub(in crate::screens::repository) use rows::{
    build_conflict_rows_for_canvas, build_diff_rows_public,
};

use buffers::{conflict_buffer_panel, output_buffer_panel, ConflictBufferPanelInput};
use styles::{diff_scrollbar_style, save_button_style, DIFF_SCROLLBAR_WIDTH};

pub(in crate::screens::repository) struct DiffViewModel<'a> {
    pub(in crate::screens::repository) file_path: &'a str,
    pub(in crate::screens::repository) render_data: Option<Arc<DiffCanvasData>>,
    pub(in crate::screens::repository) load_error: Option<&'a str>,
    pub(in crate::screens::repository) selection: Option<DiffSelection>,
    pub(in crate::screens::repository) scroll_y: f32,
    pub(in crate::screens::repository) shift_held: bool,
    pub(in crate::screens::repository) search_bar: Option<Element<'a, Message>>,
    pub(in crate::screens::repository) grammar_status: Option<DiffGrammarStatusView>,
}

/// Shared header row: "Back to graph" button + right-aligned file path,
/// optionally followed by a trailing element (e.g. the Save button on the
/// conflict resolver). Identical styling/padding in both views.
pub(super) fn diff_header<'a>(
    file_path: &'a str,
    grammar_status: Option<Element<'a, Message>>,
    trailing: Option<Element<'a, Message>>,
) -> Element<'a, Message> {
    let back_btn = button(
        row![
            assets::icon(assets::UNDO, 14.0, theme::TEXT_SECONDARY),
            text("Back to graph")
                .size(theme::FONT_SM)
                .style(style::dim_text),
        ]
        .spacing(4)
        .align_y(iced::Alignment::Center),
    )
    .style(|_: &Theme, _: button::Status| button::Style {
        background: None,
        text_color: theme::TEXT_SECONDARY,
        border: Default::default(),
        shadow: Default::default(),
        snap: false,
    })
    .on_press(Message::repo(RepositoryMessage::Detail(
        DetailAction::CloseDirtyFileDiff,
    )))
    .padding(Padding::from([4, 8]));

    let file_label = text(file_path)
        .size(theme::FONT_SM)
        .style(|_: &Theme| text::Style {
            color: Some(theme::ACCENT_BLUE),
        });
    let header_row = match trailing {
        Some(trailing) => {
            let mut row = row![back_btn].spacing(10).align_y(iced::Alignment::Center);
            if let Some(status) = grammar_status {
                row = row.push(status);
            }
            row.push(horizontal_space())
                .push(file_label)
                .push(trailing)
                .padding(Padding::from([6, 10]))
                .width(Length::Fill)
        }
        None => {
            let mut row = row![back_btn].spacing(10).align_y(iced::Alignment::Center);
            if let Some(status) = grammar_status {
                row = row.push(status);
            }
            row.push(horizontal_space())
                .push(file_label)
                .padding(Padding::from([6, 10]))
                .width(Length::Fill)
        }
    };

    container(header_row)
        .width(Length::Fill)
        .style(style::header_container)
        .into()
}

fn grammar_status_badge<'a>(status: DiffGrammarStatusView) -> Element<'a, Message> {
    let mut content = row![text(status.label)
        .size(theme::FONT_XS)
        .style(style::secondary_text)]
    .spacing(6)
    .align_y(iced::Alignment::Center);

    if let Some(action) = status.action {
        let command_id = action.command_id.to_string();
        let language = action.language;
        content = content.push(
            button(text(action.label).size(theme::FONT_XS))
                .style(grammar_action_button_style)
                .padding(Padding::from([2, 8]))
                .on_press(Message::App(AppMessage::InvokeCommand {
                    id: command_id,
                    args: serde_json::json!({ "language": language }),
                })),
        );
    }

    container(content)
        .padding(Padding::from([2, 8]))
        .style(grammar_status_container_style)
        .into()
}

fn grammar_status_container_style(_: &Theme) -> container::Style {
    container::Style {
        background: Some(theme::BG_BASE.into()),
        ..Default::default()
    }
}

fn grammar_action_button_style(_: &Theme, status: button::Status) -> button::Style {
    let background = if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        theme::ACCENT_BLUE
    } else {
        theme::BG_SELECTED
    };
    button::Style {
        background: Some(background.into()),
        text_color: theme::TEXT_PRIMARY,
        border: iced::Border {
            color: theme::BORDER,
            width: 1.0,
            radius: 3.0.into(),
        },
        shadow: Default::default(),
        snap: false,
    }
}

pub(in crate::screens::repository) fn diff_center_view<'a>(
    model: DiffViewModel<'a>,
) -> Element<'a, Message> {
    let DiffViewModel {
        file_path,
        render_data,
        load_error,
        selection,
        scroll_y,
        shift_held,
        search_bar,
        grammar_status,
    } = model;
    let _span = crate::perf::Span::new("ui.diff_view").field("path", file_path);

    let header_container = diff_header(file_path, grammar_status.map(grammar_status_badge), None);

    let body: Element<'_, Message> = if let Some(reason) = load_error {
        container(
            column![
                text("Could not load diff").size(theme::FONT_MD),
                text(reason).size(theme::FONT_SM)
            ]
            .spacing(8),
        )
        .padding(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
    } else if render_data
        .as_ref()
        .is_some_and(|data| data.rows().is_empty())
    {
        container(
            text("No diff content")
                .size(theme::FONT_MD)
                .style(style::dim_text),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    } else if let Some(data) = render_data {
        let gutter_data = data.clone();
        let body_content = iced::widget::responsive(move |size| {
            let inner_viewport = iced::Size::new(
                diff_canvas::available_content_width(size.width),
                size.height,
            );
            let content = diff_content_canvas(
                data.clone(),
                selection,
                inner_viewport,
                DIFF_SCROLLBAR_WIDTH,
                scroll_y,
            );
            let scroller = scrollable(content)
                .id(diff_content_scroll_id())
                .width(Length::Fill)
                .height(Length::Fill)
                .direction(scrollable::Direction::Both {
                    vertical: scrollable::Scrollbar::new()
                        .width(DIFF_SCROLLBAR_WIDTH)
                        .scroller_width(DIFF_SCROLLBAR_WIDTH),
                    horizontal: scrollable::Scrollbar::new()
                        .width(DIFF_SCROLLBAR_WIDTH)
                        .scroller_width(DIFF_SCROLLBAR_WIDTH),
                })
                .style(diff_scrollbar_style)
                .on_scroll(|viewport| {
                    Message::repo(RepositoryMessage::DiffPanel(
                        DiffPanelAction::DiffContentScrolled { viewport },
                    ))
                });
            let scroller_el =
                crate::widgets::text::shift_wheel_lock(scroller, shift_held, |delta_lines| {
                    Message::repo(RepositoryMessage::DiffPanel(
                        DiffPanelAction::DiffShiftWheel { delta_lines },
                    ))
                });

            row![
                diff_gutter_canvas(gutter_data.clone(), scroll_y),
                scroller_el,
            ]
            .spacing(0)
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
        });

        container(body_content)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(|_: &Theme| container::Style {
                background: Some(theme::BG_PANEL.into()),
                ..Default::default()
            })
            .into()
    } else {
        container(
            text("Loading diff...")
                .size(theme::FONT_MD)
                .style(style::dim_text),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .into()
    };

    let body = crate::widgets::search_widget::overlay(body, search_bar);
    let body = MouseArea::new(body)
        .on_enter(Message::repo(RepositoryMessage::DiffPanel(
            DiffPanelAction::CanvasHoverEntered(diff_canvas::CANVAS_ID),
        )))
        .on_press(Message::repo(RepositoryMessage::Center(
            CenterAction::PanelFocused(FocusedPanel::Center),
        )));

    let full = column![header_container, body]
        .spacing(0)
        .height(Length::Fill);

    MouseArea::new(
        container(full)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::panel_container),
    )
    .on_press(Message::repo(RepositoryMessage::Center(
        CenterAction::PanelFocused(FocusedPanel::Center),
    )))
    .into()
}

fn empty_conflict_canvas() -> Arc<TextCanvasData> {
    conflict_canvas::build_output_canvas_data(Vec::new(), diff_char_width())
}

pub(in crate::screens::repository) fn conflict_center_view<'a>(
    model: ConflictResolverViewModel<'a>,
) -> Element<'a, Message> {
    let ConflictResolverViewModel {
        file_path,
        result,
        selections,
        ours_canvas,
        theirs_canvas,
        output_canvas,
        ours_scroll_offset_y,
        theirs_scroll_offset_y,
        output_scroll_offset_y,
        ours_selection,
        theirs_selection,
        output_selection,
        shift_held,
        search_overlay,
        save_busy,
    } = model;
    let _span = crate::perf::Span::new("ui.diff_view")
        .field("kind", "conflict")
        .field("path", file_path);

    let save_button: Option<Element<Message>> = result.map(|result| {
        let label = if save_busy { "Saving..." } else { "Save" };
        let button = button(text(label).size(theme::FONT_SM).style(style::white_text))
            .style(save_button_style)
            .padding(Padding::from([4, 14]));
        let button = if save_busy || !super::conflict::selections_complete(result, selections) {
            button
        } else {
            button.on_press(Message::repo(RepositoryMessage::DiffPanel(
                DiffPanelAction::ConflictResolutionSaveRequested,
            )))
        };
        button.into()
    });

    let header_container = diff_header(file_path, None, save_button);

    let body: Element<'a, Message> = match result {
        Some(result) => {
            use super::conflict::ConflictSide;
            use crate::widgets::conflict_canvas::{
                CANVAS_ID_OURS, CANVAS_ID_OUTPUT, CANVAS_ID_THEIRS,
            };
            let resolve = |cached: Option<Arc<TextCanvasData>>, canvas_id| {
                cached.unwrap_or_else(|| {
                    build_conflict_rows_for_canvas(canvas_id, result, selections, None, None)
                        .unwrap_or_else(empty_conflict_canvas)
                })
            };
            let ours_data = resolve(ours_canvas, CANVAS_ID_OURS);
            let theirs_data = resolve(theirs_canvas, CANVAS_ID_THEIRS);
            let output_data = resolve(output_canvas, CANVAS_ID_OUTPUT);
            let ours = conflict_buffer_panel(ConflictBufferPanelInput {
                prefix: "A",
                label: &result.ours_label,
                side: ConflictSide::Ours,
                result,
                selections,
                data: ours_data,
                scroll_offset_y: ours_scroll_offset_y,
                selection: ours_selection,
                shift_held,
            });
            let theirs = conflict_buffer_panel(ConflictBufferPanelInput {
                prefix: "B",
                label: &result.theirs_label,
                side: ConflictSide::Theirs,
                result,
                selections,
                data: theirs_data,
                scroll_offset_y: theirs_scroll_offset_y,
                selection: theirs_selection,
                shift_held,
            });
            let top_buffers = row![
                ours,
                container(horizontal_space())
                    .width(Length::Fixed(1.0))
                    .height(Length::Fill)
                    .style(|_: &Theme| container::Style {
                        background: Some(theme::BORDER.into()),
                        ..Default::default()
                    }),
                theirs,
            ]
            .spacing(0)
            .height(Length::FillPortion(2));

            let output = output_buffer_panel(
                output_data,
                output_scroll_offset_y,
                output_selection,
                shift_held,
            );

            let body: Element<'a, Message> = column![top_buffers, output]
                .spacing(0)
                .height(Length::Fill)
                .into();

            // Single search overlay lives at a stable tree position so the
            // text_input keeps its state (caret, selection) when the hovered
            // buffer changes.
            crate::widgets::search_widget::overlay(body, search_overlay)
        }
        None => container(
            text("Loading conflict…")
                .size(theme::FONT_MD)
                .style(style::dim_text),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .align_x(iced::alignment::Horizontal::Center)
        .align_y(iced::alignment::Vertical::Center)
        .into(),
    };

    let full = column![header_container, body]
        .spacing(0)
        .height(Length::Fill);

    MouseArea::new(
        container(full)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::panel_container),
    )
    .on_press(Message::repo(RepositoryMessage::Center(
        CenterAction::PanelFocused(FocusedPanel::Center),
    )))
    .into()
}
