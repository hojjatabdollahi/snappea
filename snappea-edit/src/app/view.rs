// SPDX-License-Identifier: GPL-3.0-only

use super::{Editor, Message, SPEED_OPTIONS};
use crate::export::{self, Format};
use crate::fl;
use crate::save_location::SaveLocation;
use crate::widgets::track_bar::{track_bar, track_height};
use cosmic::iced::{Alignment, ContentFit, Length};
use cosmic::widget::{self, RcElementWrapper, icon, menu};
use iced_video_player::VideoPlayer;
use std::collections::HashMap;

const CONDENSED_WIDTH: f32 = 640.0;

pub fn view(editor: &Editor) -> cosmic::Element<'_, Message> {
    let preview = widget::container(
        VideoPlayer::new(&editor.video)
            .on_new_frame(Message::NewFrame)
            .on_end_of_stream(Message::EndOfStream)
            .on_duration_changed(Message::DurationChanged)
            .width(Length::Fill)
            .height(Length::Fill)
            .content_fit(ContentFit::Contain),
    )
    .width(Length::Fill)
    .height(Length::Fill)
    .align_x(Alignment::Center)
    .align_y(Alignment::Center);

    widget::column::with_children(vec![preview.into(), controls(editor), actions(editor)])
        .spacing(8)
        .padding(12)
        .width(Length::Fill)
        .height(Length::Fill)
        .into()
}

/// A blocking modal
pub fn dialog(editor: &Editor) -> Option<cosmic::Element<'_, Message>> {
    let Some(export) = editor.export.as_ref() else {
        return editor.confirm_close.then(close_dialog);
    };
    let progress = cosmic::iced::widget::progress_bar(0.0..=1.0, export.fraction)
        .girth(Length::Fixed(8.0))
        .length(Length::Fill);
    Some(
        widget::dialog()
            .title(fl!("converting"))
            .body(format!("{}%", (export.fraction * 100.0).round() as u32))
            .control(progress)
            .primary_action(widget::button::standard(fl!("cancel")).on_press(Message::CancelExport))
            .into(),
    )
}

fn close_dialog<'a>() -> cosmic::Element<'a, Message> {
    widget::dialog()
        .title(fl!("save-changes-title"))
        .body(fl!("save-changes-body"))
        .icon(icon::from_name("dialog-question").size(64))
        .primary_action(widget::button::suggested(fl!("save")).on_press(Message::Save))
        .secondary_action(widget::button::standard(fl!("save-as")).on_press(Message::SaveAs))
        .tertiary_action(destructive_text_button(fl!("discard")).on_press(Message::Close))
        .into()
}

fn destructive_text_button<'a>(label: String) -> widget::Button<'a, Message> {
    widget::button::custom(
        widget::text(label).class(cosmic::theme::Text::Custom(|theme| {
            cosmic::iced::widget::text::Style {
                color: Some(theme.cosmic().destructive_color().into()),
                ..Default::default()
            }
        })),
    )
    .class(cosmic::theme::Button::Text)
}

fn controls(editor: &Editor) -> cosmic::Element<'_, Message> {
    cosmic::iced::widget::responsive(move |size| {
        control_layout(editor, size.width < CONDENSED_WIDTH)
    })
    .height(Length::Shrink)
    .into()
}

fn control_layout<'a>(editor: &'a Editor, condensed: bool) -> cosmic::Element<'a, Message> {
    let icon_button = |name: &'static str, message: Message| {
        widget::button::custom(icon::from_name(name).size(16).icon())
            .class(cosmic::theme::Button::Icon)
            .on_press(message)
    };
    let play = icon_button(
        if editor.playing {
            "media-playback-pause-symbolic"
        } else {
            "media-playback-start-symbolic"
        },
        Message::TogglePlay,
    );
    let mute = icon_button(
        if editor.muted {
            "audio-volume-muted-symbolic"
        } else {
            "audio-volume-high-symbolic"
        },
        Message::ToggleMute,
    );
    let speeds: Vec<String> = SPEED_OPTIONS.iter().map(|s| format!("{s}x")).collect();
    let selected = SPEED_OPTIONS
        .iter()
        .position(|&s| (editor.speed - s).abs() < 0.01);
    let speed = widget::dropdown(speeds, selected, Message::SetSpeed);

    // Removed audio is not in the export, so it is not on the track either.
    let peaks: &[f32] = if editor.audio && editor.audio_lane {
        &editor.peaks
    } else {
        &[]
    };
    let track = track_bar(
        editor.duration,
        editor.trim_start,
        editor.trim_end,
        editor.position,
    )
    .minimum_span(editor.frame_duration())
    .frames(&editor.frames)
    .on_frame_count(editor.frame_aspect(), Message::FrameCount)
    .audio(peaks)
    .on_seek(Message::Seek)
    .on_seek_release(Message::SeekReleased)
    .on_trim(Message::TrimChanged)
    .on_release(Message::TrimReleased);

    let track_height = track_height(!peaks.is_empty());
    let fit = |element: cosmic::Element<'a, Message>| -> cosmic::Element<'a, Message> {
        if condensed {
            element
        } else {
            widget::container(element)
                .height(Length::Fixed(track_height))
                .align_y(Alignment::Center)
                .into()
        }
    };

    let mut leading = Vec::new();
    // No audio track, nothing to mute.
    if editor.audio && !editor.peaks.is_empty() {
        leading.push(fit(mute.into()));
    }
    leading.push(fit(play.into()));
    let trailing = [fit(speed.into()), fit(settings_menu(editor))];

    if condensed {
        let mut buttons = leading;
        buttons.push(cosmic::iced::widget::space().width(Length::Fill).into());
        buttons.extend(trailing);
        widget::column::with_children(vec![
            widget::row::with_children(buttons)
                .spacing(8)
                .align_y(Alignment::Center)
                .into(),
            track.into(),
        ])
        .spacing(4)
        .into()
    } else {
        let mut children = leading;
        children.push(track.into());
        children.extend(trailing);
        widget::row::with_children(children)
            .spacing(8)
            .align_y(Alignment::Start)
            .into()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    SaveTo(SaveLocation),
    BrowseSaveFolder,
    ToggleAudioLane,
    SetAudio(bool),
    VideoFps(usize),
    Format(usize),
    Encoder(usize),
    Quality(usize),
    GifFps(usize),
    GifScale(usize),
}

impl menu::Action for MenuAction {
    type Message = Message;

    fn message(&self) -> Message {
        match *self {
            Self::SaveTo(location) => Message::SetSaveLocation(location),
            Self::BrowseSaveFolder => Message::BrowseSaveFolder,
            Self::ToggleAudioLane => Message::ToggleAudioLane,
            Self::SetAudio(keep) => Message::SetAudio(keep),
            Self::VideoFps(i) => Message::SetVideoFps(i),
            Self::Format(i) => Message::SetFormat(i),
            Self::Encoder(i) => Message::SetEncoder(i),
            Self::Quality(i) => Message::SetQuality(i),
            Self::GifFps(i) => Message::SetGifFps(i),
            Self::GifScale(i) => Message::SetGifScale(i),
        }
    }
}

/// A submenu row showing its current value: `Format   MKV >`
/// TODO: move this to libcosmic
fn folder(
    label: String,
    value: String,
    options: Vec<String>,
    selected: Option<usize>,
    action: fn(usize) -> MenuAction,
) -> menu::Tree<Message> {
    let items = options
        .into_iter()
        .enumerate()
        .map(|(i, option)| menu::Item::CheckBox(option, None, selected == Some(i), action(i)))
        .collect();
    menu::Tree::with_children(
        RcElementWrapper::new(cosmic::Element::from(
            menu::menu_button(vec![
                widget::text(label).into(),
                cosmic::iced::widget::space().width(Length::Fill).into(),
                widget::text(value).into(),
                icon::from_name("pan-end-symbolic").size(16).icon().into(),
            ])
            .class(cosmic::theme::Button::MenuFolder),
        )),
        menu::items(&HashMap::new(), items),
    )
}

fn settings_menu(editor: &Editor) -> cosmic::Element<'_, Message> {
    let mut items = Vec::new();
    for (label, location) in [
        (fl!("save-to-screencasts"), SaveLocation::Screencasts),
        (fl!("save-to-videos"), SaveLocation::Videos),
        (fl!("save-to-documents"), SaveLocation::Documents),
    ] {
        items.push(menu::Item::CheckBox(
            label,
            None,
            editor.save_location == location,
            MenuAction::SaveTo(location),
        ));
    }
    if editor.save_location == SaveLocation::Custom
        && let Some(folder) = std::path::Path::new(&editor.custom_save_path).file_name()
    {
        let folder = folder.to_string_lossy().into_owned();
        items.push(menu::Item::CheckBox(
            fl!("save-to-folder", folder = folder),
            None,
            true,
            MenuAction::SaveTo(SaveLocation::Custom),
        ));
    }
    items.push(menu::Item::CheckBox(
        fl!("save-to-custom-folder"),
        None,
        false,
        MenuAction::BrowseSaveFolder,
    ));
    if !editor.peaks.is_empty() {
        items.push(menu::Item::Divider);
        if editor.audio {
            items.push(menu::Item::CheckBox(
                fl!("audio-track"),
                None,
                editor.audio_lane,
                MenuAction::ToggleAudioLane,
            ));
            items.push(menu::Item::Divider);
        }
        let (label, keep) = if editor.audio {
            (fl!("remove-audio"), false)
        } else {
            (fl!("restore-audio"), true)
        };
        items.push(menu::Item::Button(label, None, MenuAction::SetAudio(keep)));
    }
    let mut trees = menu::items(&HashMap::new(), items);
    trees.push(menu::Tree::from(cosmic::Element::from(
        widget::divider::horizontal::light(),
    )));

    // Keep and Auto head their lists, so a list index is the option index minus one.
    let format = editor.out_format();
    let keep = format!("{} ({})", fl!("keep"), editor.source_format().label());
    let formats = std::iter::once(keep)
        .chain(Format::ALL.iter().map(|f| f.label().to_string()))
        .collect();
    trees.push(folder(
        fl!("format"),
        editor
            .format
            .map_or_else(|| fl!("keep"), |f| f.label().to_string()),
        formats,
        Some(
            editor
                .format
                .and_then(|chosen| Format::ALL.iter().position(|&f| f == chosen))
                .map_or(0, |i| i + 1),
        ),
        MenuAction::Format,
    ));

    match format {
        Format::Mp4 | Format::Mkv | Format::Webm => {
            let encoders: Vec<_> = editor.encoders_for(format).collect();
            // A choice this container cannot hold falls back to Auto, so show Auto.
            let chosen = editor
                .encoder
                .as_ref()
                .and_then(|chosen| encoders.iter().position(|e| e.kind == chosen.kind));
            let labels = std::iter::once(fl!("auto"))
                .chain(encoders.iter().map(|e| {
                    let kind = if e.kind.is_hardware() {
                        fl!("hardware")
                    } else {
                        fl!("software")
                    };
                    format!("{} · {} ({kind})", e.kind.codec().label(), e.kind.name())
                }))
                .collect();
            let value = chosen.map_or_else(
                || fl!("auto"),
                |i| encoders[i].kind.codec().label().to_string(),
            );
            trees.push(folder(
                fl!("encoder"),
                value,
                labels,
                Some(chosen.map_or(0, |i| i + 1)),
                MenuAction::Encoder,
            ));
            // Quality only matters when the video is encoded, not copied.
            if editor.re_encodes(format) {
                let qualities = vec![
                    fl!("quality-low"),
                    fl!("quality-medium"),
                    fl!("quality-high"),
                ];
                trees.push(folder(
                    fl!("quality"),
                    qualities[editor.quality].clone(),
                    qualities,
                    Some(editor.quality),
                    MenuAction::Quality,
                ));
            }
            let rates: Vec<String> = export::VIDEO_FPS
                .iter()
                .map(|f| f.map_or_else(|| fl!("keep"), |f| format!("{f} fps")))
                .collect();
            trees.push(folder(
                fl!("frame-rate"),
                rates[editor.video_fps].clone(),
                rates,
                Some(editor.video_fps),
                MenuAction::VideoFps,
            ));
        }
        Format::Gif => {
            let fps: Vec<String> = export::GIF_FPS.iter().map(|f| format!("{f} fps")).collect();
            let scales: Vec<String> = export::GIF_SCALE.iter().map(|s| format!("{s}%")).collect();
            trees.push(folder(
                fl!("frame-rate"),
                fps[editor.gif_fps].clone(),
                fps,
                Some(editor.gif_fps),
                MenuAction::GifFps,
            ));
            trees.push(folder(
                fl!("scale"),
                scales[editor.gif_scale].clone(),
                scales,
                Some(editor.gif_scale),
                MenuAction::GifScale,
            ));
        }
    }

    let button = widget::button::custom(icon::from_name("view-more-symbolic").size(16).icon())
        .class(cosmic::theme::Button::Icon)
        .force_enabled(true);
    menu::bar(vec![menu::Tree::with_children(
        RcElementWrapper::new(cosmic::Element::from(button)),
        trees,
    )])
    .item_height(menu::ItemHeight::Dynamic(40))
    .item_width(menu::ItemWidth::Uniform(280))
    .window_id_maybe(editor.core.main_window_id())
    .on_surface_action(Message::Surface)
    .into()
}

fn actions(editor: &Editor) -> cosmic::Element<'_, Message> {
    let busy = editor.export.is_some();
    let mut children: Vec<cosmic::Element<'_, Message>> = Vec::new();

    if editor.can_discard {
        children.push(
            destructive_text_button(fl!("delete"))
                .on_press(Message::Discard)
                .into(),
        );
    }
    children.push(cosmic::iced::widget::space().width(Length::Fill).into());
    children.push(
        widget::button::standard(fl!("save-as"))
            .on_press_maybe((!busy).then_some(Message::SaveAs))
            .into(),
    );
    let can_save = editor.can_save();
    let save = widget::button::suggested(fl!("save"))
        .on_press_maybe((!busy && can_save).then_some(Message::Save));
    children.push(if can_save {
        save.into()
    } else {
        widget::tooltip(
            save,
            widget::text(fl!(
                "already-saved",
                path = editor.path.display().to_string()
            )),
            widget::tooltip::Position::Top,
        )
        .into()
    });

    widget::container(
        widget::row::with_children(children)
            .spacing(8)
            .align_y(Alignment::Center),
    )
    .width(Length::Fill)
    .padding([8, 12])
    .class(cosmic::theme::Container::Card)
    .into()
}
