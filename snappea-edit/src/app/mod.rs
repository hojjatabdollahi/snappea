// SPDX-License-Identifier: GPL-3.0-only

mod view;

use crate::export::{self, Cancel, Codec, Encoder, Format};
use crate::fl;
use crate::save_location::{self, SaveLocation};
use cosmic::app::Task;
use cosmic::iced::core::image;
use cosmic::{Application, executor};
use iced_video_player::Video;
use std::path::PathBuf;
use std::time::Duration;

pub const SPEED_OPTIONS: &[f64] = &[0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 4.0];

/// limit preview seeks so scrubbing cannot build a `GStreamer` backlog
const SEEK_PREVIEW_INTERVAL: Duration = Duration::from_millis(50);
const PROGRESS_INTERVAL: Duration = Duration::from_millis(120);
/// wait for a resize to settle down
const FRAMES_DEBOUNCE: Duration = Duration::from_millis(250);

pub struct Flags {
    pub path: PathBuf,
    pub can_discard: bool,
}

/// When saving/converting using ffmpeg
struct Export {
    fraction: f32,
    output_secs: f64,
    progress_file: PathBuf,
    ticks: u32,
    out: PathBuf,
    cancel: Cancel,
    close_when_done: bool,
}

/// The edits that change what Save writes
#[derive(Debug, Clone, Copy, PartialEq)]
struct Edits {
    trim_start: f64,
    trim_end: f64,
    speed: f64,
    audio: bool,
    /// index into `export::VIDEO_FPS`
    video_fps: usize,
}

impl Edits {
    /// Whether these differ from the `duration` long file as it was opened, and
    /// from the `saved` copy, if one was written
    fn unsaved(self, duration: f64, saved: Option<Self>) -> bool {
        let untouched = self.trim_start <= 0.0
            && self.trim_end >= duration
            && (self.speed - 1.0).abs() < f64::EPSILON
            && self.audio
            && self.video_fps == 0;
        !untouched && Some(self) != saved
    }
}

pub struct Editor {
    core: cosmic::Core,
    path: PathBuf,
    video: Video,
    can_discard: bool,
    duration: f64,
    position: f64,
    trim_start: f64,
    trim_end: f64,
    speed: f64,
    playing: bool,
    dragging: bool,
    /// silences the preview only
    muted: bool,
    /// keep the audio in the export and on the track
    audio: bool,
    audio_lane: bool,
    save_location: SaveLocation,
    custom_save_path: String,

    /// Latest scrub position to be sent to `GStreamer`
    pending_seek: Option<f64>,
    seek_scheduled: bool,
    seek_generation: u64,

    frames: Vec<image::Handle>,
    frame_count: usize,
    frames_generation: u64,
    /// the audio overlay's bars, empty when the file has no audio
    peaks: Vec<f32>,

    export: Option<Export>,
    export_generation: u64,
    /// The edits in the last copy written, so closing after it does not ask
    saved: Option<Edits>,
    /// The close dialog is up
    confirm_close: bool,

    source_codec: Option<Codec>,
    /// Encoders that work here, `Encoder::fallback` until the probe finishes
    encoders: Vec<Encoder>,

    /// Chosen in the settings menu, `None` keeps the source's. Save always keeps it.
    format: Option<Format>,
    /// Chosen in the settings menu, `None` picks one: see `out_encoder`
    encoder: Option<Encoder>,
    /// index into `export::QUALITY_LEVELS`
    quality: usize,
    /// indices into `export::GIF_FPS` and `GIF_SCALE`
    gif_fps: usize,
    gif_scale: usize,
    /// index into `export::VIDEO_FPS`
    video_fps: usize,
    gifski: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    Surface(cosmic::surface::Action<Message>),
    // Trimming
    Seek(f64),
    FlushSeek(u64),
    SeekReleased,
    TrimChanged(f64, f64),
    TrimReleased,
    FrameCount(usize),
    ExtractFrames(u64),
    FramesExtracted(u64, Vec<image::Handle>),
    PeaksExtracted(Vec<f32>),
    // Speed
    SetSpeed(usize),
    // Playback
    TogglePlay,
    NewFrame,
    DurationChanged(Duration),
    EndOfStream,
    ToggleMute,
    SetAudio(bool),
    ToggleAudioLane,
    SetSaveLocation(SaveLocation),
    BrowseSaveFolder,
    SaveFolderChosen(Option<PathBuf>),
    SetVideoFps(usize),
    // Settings menu
    SetFormat(usize),
    SetEncoder(usize),
    SetQuality(usize),
    EncodersProbed(Vec<Encoder>),
    SetGifFps(usize),
    SetGifScale(usize),
    // Export
    ExportTick,
    ExportFinished(u64, Result<u64, String>),
    CancelExport,
    // Actions
    Save,
    SaveAs,
    SaveAsChosen(Format, Option<Encoder>, Option<PathBuf>),
    Discard,
    ConfirmClose,
    Close,
}

impl Editor {
    const fn cancel_pending_seek(&mut self) {
        self.pending_seek = None;
        self.seek_scheduled = false;
        self.seek_generation = self.seek_generation.wrapping_add(1);
    }

    /// Smallest meaningful trim span, one frame of the loaded video
    fn frame_duration(&self) -> f64 {
        1.0 / self.video.framerate().max(1.0)
    }

    /// Width over height of the video, 16:9 until it is known
    fn frame_aspect(&self) -> f32 {
        let (w, h) = self.video.size();
        if w > 0 && h > 0 {
            w as f32 / h as f32
        } else {
            16.0 / 9.0
        }
    }

    const fn edits(&self) -> Edits {
        Edits {
            trim_start: self.trim_start,
            trim_end: self.trim_end,
            speed: self.speed,
            audio: self.audio,
            video_fps: self.video_fps,
        }
    }

    /// Whether closing now would lose edits
    fn has_changes(&self) -> bool {
        self.edits().unsaved(self.duration, self.saved)
    }

    /// Whether Save has anything to write.
    pub(super) fn can_save(&self) -> bool {
        self.has_changes()
            || self
                .save_dir()
                .is_some_and(|dir| self.path.parent() != Some(dir.as_path()))
    }

    /// snappea's video folder
    fn save_dir(&self) -> Option<PathBuf> {
        self.save_location.dir().or_else(|| {
            (!self.custom_save_path.is_empty()).then(|| PathBuf::from(&self.custom_save_path))
        })
    }

    fn save_path(&self) -> Option<PathBuf> {
        let Some(dir) = self.save_dir() else {
            return Some(self.path.clone());
        };
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log::error!("cannot create {}: {e}", dir.display());
            return None;
        }
        Some(save_location::output_path(&self.path, &dir))
    }

    fn source_format(&self) -> Format {
        Format::from_path(&self.path)
    }

    /// The working encoders `format` can hold
    fn encoders_for(&self, format: Format) -> impl Iterator<Item = &Encoder> {
        self.encoders
            .iter()
            .filter(move |e| format.codecs().contains(&e.kind.codec()))
    }

    /// Software, and the source's codec when `format` holds it, so an untouched
    /// export can stream-copy
    fn default_encoder(&self, format: Format) -> Option<Encoder> {
        self.encoders_for(format)
            .find(|e| Some(e.kind.codec()) == self.source_codec)
            .or_else(|| self.encoders_for(format).next())
            .cloned()
    }

    /// Whether saving as `format` re-encodes the video, which is when Quality applies
    fn re_encodes(&self, format: Format) -> bool {
        self.out_encoder(format).is_some_and(|encoder| {
            !export::copies(
                self.source_codec,
                format,
                &encoder,
                self.trim_start,
                self.speed,
                export::VIDEO_FPS[self.video_fps],
            )
        })
    }

    /// The container Save As writes
    fn out_format(&self) -> Format {
        self.format.unwrap_or_else(|| self.source_format())
    }

    /// The chosen encoder while `format` can hold it, else the default. `None` for GIF.
    fn out_encoder(&self, format: Format) -> Option<Encoder> {
        self.encoder
            .as_ref()
            .and_then(|chosen| self.encoders_for(format).find(|e| e.kind == chosen.kind))
            .cloned()
            .or_else(|| self.default_encoder(format))
    }

    /// Asks where to write a `format` file, defaulting next to the source
    fn save_dialog(&self, format: Format, encoder: Option<Encoder>) -> Task<Message> {
        let stem = self
            .path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let default_name = format!("{stem}.{}", format.extension());
        let start_dir = self.path.parent().map(std::path::Path::to_path_buf);
        Task::perform(
            async move {
                let mut dialog = rfd::AsyncFileDialog::new().set_file_name(&default_name);
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                dialog.save_file().await.map(|f| f.path().to_path_buf())
            },
            move |path| cosmic::Action::App(Message::SaveAsChosen(format, encoder, path)),
        )
    }

    /// Starts an export on a worker thread and opens the progress dialog
    fn begin_export(
        &mut self,
        out: PathBuf,
        format: Format,
        encoder: Option<Encoder>,
        close_when_done: bool,
    ) -> Task<Message> {
        if self.export.is_some() {
            return Task::none();
        }
        let cancel = Cancel::new();
        let progress_file = std::env::temp_dir().join(format!(
            "snappea-edit-export-{}.progress",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&progress_file);

        self.export_generation = self.export_generation.wrapping_add(1);
        let generation = self.export_generation;
        self.export = Some(Export {
            fraction: 0.0,
            output_secs: ((self.trim_end - self.trim_start) / self.speed).max(0.0),
            progress_file: progress_file.clone(),
            ticks: 0,
            out: out.clone(),
            cancel: cancel.clone(),
            close_when_done,
        });

        let req = export::Request {
            source: self.path.clone(),
            source_codec: self.source_codec,
            start: self.trim_start,
            end: self.trim_end,
            speed: self.speed,
            out,
            progress_file,
            cancel,
            format,
            encoder,
            quality: self.quality,
            fps: export::GIF_FPS[self.gif_fps],
            video_fps: export::VIDEO_FPS[self.video_fps],
            scale: export::GIF_SCALE[self.gif_scale],
            gifski: self.gifski,
            audio: self.audio && !self.peaks.is_empty(),
        };
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || export::run(req))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            },
            move |res| cosmic::Action::App(Message::ExportFinished(generation, res)),
        )
    }
}

impl Application for Editor {
    type Executor = executor::Default;
    type Flags = Flags;
    type Message = Message;

    const APP_ID: &'static str = "io.github.hojjatabdollahi.snappea.edit";

    fn core(&self) -> &cosmic::Core {
        &self.core
    }

    fn core_mut(&mut self) -> &mut cosmic::Core {
        &mut self.core
    }

    fn init(mut core: cosmic::Core, flags: Self::Flags) -> (Self, Task<Self::Message>) {
        let uri = url::Url::from_file_path(&flags.path).expect("absolute media path");
        let mut video = Video::new(&uri).unwrap_or_else(|e| {
            eprintln!("cannot open {}: {e}", flags.path.display());
            std::process::exit(1);
        });
        video.set_paused(true);
        // Mute goes to the app's stream on the server, make sure to clean up previous sessions
        video.set_muted(false);
        let duration = video.duration().as_secs_f64();

        let name = flags.path.file_name().unwrap_or(flags.path.as_os_str());
        let title = format!("{} - SnapPea Edit", name.to_string_lossy());
        core.window.show_headerbar = true;
        core.set_header_title(title.clone());
        let title_task = core.set_title(None, title);

        let peaks_path = flags.path.clone();
        let peaks_task = Task::perform(
            async move {
                tokio::task::spawn_blocking(move || crate::peaks::extract(&peaks_path))
                    .await
                    .unwrap_or_default()
            },
            |peaks| cosmic::Action::App(Message::PeaksExtracted(peaks)),
        );

        let probe_task = Task::perform(
            async {
                tokio::task::spawn_blocking(export::probe_encoders)
                    .await
                    .unwrap_or_else(|_| Encoder::fallback())
            },
            |encoders| cosmic::Action::App(Message::EncodersProbed(encoders)),
        );

        let (save_location, custom_save_path) = save_location::load();
        let editor = Self {
            core,
            source_codec: export::source_codec(&flags.path),
            encoders: Encoder::fallback(),
            format: None,
            encoder: None,
            path: flags.path,
            video,
            can_discard: flags.can_discard,
            duration,
            position: 0.0,
            trim_start: 0.0,
            trim_end: duration,
            speed: 1.0,
            playing: false,
            dragging: false,
            muted: false,
            audio: true,
            audio_lane: true,
            save_location,
            custom_save_path,
            pending_seek: None,
            seek_scheduled: false,
            seek_generation: 0,
            frames: Vec::new(),
            frame_count: 0,
            frames_generation: 0,
            peaks: Vec::new(),
            export: None,
            export_generation: 0,
            saved: None,
            confirm_close: false,
            quality: 1,
            gif_fps: 1,
            gif_scale: 0,
            video_fps: 0,
            gifski: export::gifski_available(),
        };
        (editor, Task::batch([title_task, peaks_task, probe_task]))
    }

    fn update(&mut self, message: Self::Message) -> Task<Self::Message> {
        match message {
            Message::Surface(action) => {
                return cosmic::task::message(cosmic::Action::Surface(action));
            }
            Message::Seek(position) => {
                self.position = position.clamp(0.0, self.duration);
                self.playing = false;
                self.dragging = true;
                self.video.set_paused(true);
                self.pending_seek = Some(self.position);
                if !self.seek_scheduled {
                    self.seek_scheduled = true;
                    self.seek_generation = self.seek_generation.wrapping_add(1);
                    let generation = self.seek_generation;
                    return Task::perform(
                        async move {
                            tokio::time::sleep(SEEK_PREVIEW_INTERVAL).await;
                            generation
                        },
                        |generation| cosmic::Action::App(Message::FlushSeek(generation)),
                    );
                }
            }
            Message::FlushSeek(generation) => {
                if generation != self.seek_generation {
                    return Task::none();
                }
                self.seek_scheduled = false;
                if let Some(position) = self.pending_seek.take() {
                    // iced_video_player sets GStreamer's FLUSH flag, so this
                    // request supersedes any older preview seek.
                    let _ = self.video.seek(Duration::from_secs_f64(position), false);
                }
            }
            Message::SeekReleased => {
                self.dragging = false;
                self.cancel_pending_seek();
                let _ = self
                    .video
                    .seek(Duration::from_secs_f64(self.position), true);
            }
            Message::TrimChanged(new_start, new_end) => {
                // Follow whichever handle moved, so the frame being cut on is
                // the frame on screen.
                let follow = if (new_start - self.trim_start).abs() > f64::EPSILON {
                    new_start
                } else {
                    new_end
                };
                self.trim_start = new_start;
                self.trim_end = new_end;
                self.dragging = true;
                self.position = follow;
                self.video.set_paused(true);
            }
            Message::TrimReleased => {
                self.dragging = false;
                self.cancel_pending_seek();
                self.position = self.position.clamp(self.trim_start, self.trim_end);
                let _ = self
                    .video
                    .seek(Duration::from_secs_f64(self.position), true);
            }
            Message::FrameCount(count) => {
                if count == self.frame_count {
                    return Task::none();
                }
                self.frame_count = count;
                self.frames_generation = self.frames_generation.wrapping_add(1);
                let generation = self.frames_generation;
                return Task::perform(
                    async move {
                        tokio::time::sleep(FRAMES_DEBOUNCE).await;
                        generation
                    },
                    |generation| cosmic::Action::App(Message::ExtractFrames(generation)),
                );
            }
            Message::ExtractFrames(generation) => {
                if generation != self.frames_generation {
                    return Task::none();
                }
                let (path, duration, count) = (self.path.clone(), self.duration, self.frame_count);
                let aspect = self.frame_aspect();
                return Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            crate::frames::extract(&path, duration, count, aspect)
                                .into_iter()
                                .map(|(w, h, px)| image::Handle::from_rgba(w, h, px))
                                .collect()
                        })
                        .await
                        .unwrap_or_default()
                    },
                    move |frames| cosmic::Action::App(Message::FramesExtracted(generation, frames)),
                );
            }
            Message::FramesExtracted(generation, frames) => {
                // Keep the old tiles if a newer count is pending or this run failed.
                if generation == self.frames_generation && !frames.is_empty() {
                    self.frames = frames;
                }
            }
            Message::PeaksExtracted(peaks) => {
                log::debug!("{} audio peaks", peaks.len());
                self.peaks = peaks;
            }

            Message::ToggleMute => {
                self.muted = !self.muted;
                self.video.set_muted(self.muted || !self.audio);
            }
            Message::SetAudio(keep) => {
                self.audio = keep;
                self.video.set_muted(self.muted || !self.audio);
            }
            Message::ToggleAudioLane => self.audio_lane = !self.audio_lane,
            Message::SetSaveLocation(location) => {
                self.save_location = location;
                save_location::store(location, self.custom_save_path.clone());
            }
            Message::BrowseSaveFolder => {
                return Task::perform(
                    async {
                        rfd::AsyncFileDialog::new()
                            .pick_folder()
                            .await
                            .map(|f| f.path().to_path_buf())
                    },
                    |dir| cosmic::Action::App(Message::SaveFolderChosen(dir)),
                );
            }
            Message::SaveFolderChosen(Some(dir)) => {
                self.custom_save_path = dir.to_string_lossy().into_owned();
                return self.update(Message::SetSaveLocation(SaveLocation::Custom));
            }
            Message::SetVideoFps(index) => {
                self.video_fps = index.min(export::VIDEO_FPS.len() - 1);
            }
            Message::SetSpeed(index) => {
                self.speed = SPEED_OPTIONS[index.min(SPEED_OPTIONS.len() - 1)];
            }

            Message::TogglePlay => {
                self.playing = !self.playing;
                // Play always starts inside the kept span.
                if self.playing {
                    if self.position < self.trim_start || self.position >= self.trim_end {
                        self.position = self.trim_start;
                    }
                    self.video.set_paused(true);
                    let _ = self.video.set_speed(self.speed);
                    let _ = self
                        .video
                        .seek(Duration::from_secs_f64(self.position), true);
                    self.video.set_paused(false);
                } else {
                    self.video.set_paused(true);
                }
            }
            Message::NewFrame => {
                if self.dragging {
                    return Task::none();
                }
                let pos = self.video.position().as_secs_f64();
                if self.playing && !(self.trim_start..self.trim_end).contains(&pos) {
                    // Playback loops within the kept span.
                    let _ = self
                        .video
                        .seek(Duration::from_secs_f64(self.trim_start), true);
                    self.position = self.trim_start;
                } else {
                    if self.playing && (self.speed - self.video.speed()).abs() > 0.001 {
                        let _ = self.video.set_speed(self.speed);
                    }
                    self.position = pos;
                }
            }
            Message::DurationChanged(duration) => {
                let secs = duration.as_secs_f64();
                if secs > 0.0 {
                    let untrimmed = self.trim_end >= self.duration;
                    self.duration = secs;
                    if untrimmed || self.trim_end <= 0.0 || self.trim_end > secs {
                        self.trim_end = secs;
                    }
                }
            }
            Message::EndOfStream => {
                if self.playing {
                    // The player has paused itself and flagged the end. A bare seek
                    // would leave it there. Restart it, then jump to the kept span.
                    let _ = self.video.restart_stream();
                    let _ = self
                        .video
                        .seek(Duration::from_secs_f64(self.trim_start), true);
                    self.position = self.trim_start;
                }
            }

            // Index 0 is Keep / Auto, the rest follow the lists.
            Message::SetFormat(index) => {
                self.format = index
                    .checked_sub(1)
                    .and_then(|i| Format::ALL.get(i))
                    .copied();
            }
            Message::SetEncoder(index) => {
                self.encoder = index
                    .checked_sub(1)
                    .and_then(|i| self.encoders_for(self.out_format()).nth(i))
                    .cloned();
            }
            Message::SetQuality(index) => self.quality = index.min(export::QUALITY_LEVELS - 1),
            Message::EncodersProbed(encoders) => {
                // An empty probe means ffmpeg misbehaved, so keep the fallback.
                if !encoders.is_empty() {
                    self.encoders = encoders;
                }
            }
            Message::SetGifFps(index) => self.gif_fps = index.min(export::GIF_FPS.len() - 1),
            Message::SetGifScale(index) => {
                self.gif_scale = index.min(export::GIF_SCALE.len() - 1);
            }

            Message::ExportTick => {
                if let Some(export) = &mut self.export {
                    // ffmpeg's own position when it reports one
                    // we add a fake progress so the bar never looks frozen
                    export.ticks = export.ticks.saturating_add(1);
                    let elapsed = f64::from(export.ticks) * PROGRESS_INTERVAL.as_secs_f64();
                    let creep = 0.92 * (1.0 - (-elapsed / 10.0).exp());
                    let real = if export.output_secs > 0.0 {
                        export::progress_seconds(&export.progress_file)
                            .map_or(0.0, |s| (s / export.output_secs).clamp(0.0, 0.99))
                    } else {
                        0.0
                    };
                    export.fraction = creep.max(real) as f32;
                }
            }
            Message::CancelExport => {
                if let Some(export) = self.export.take() {
                    export.cancel.request();
                    let _ = std::fs::remove_file(&export.progress_file);
                }
                // Drop the in-flight result when it arrives.
                self.export_generation = self.export_generation.wrapping_add(1);
            }
            Message::ExportFinished(generation, result) => {
                if generation != self.export_generation {
                    return Task::none();
                }
                let Some(export) = self.export.take() else {
                    return Task::none();
                };
                let _ = std::fs::remove_file(&export.progress_file);
                match result {
                    Ok(size) => {
                        log::info!("wrote {} ({size} bytes)", export.out.display());
                        self.saved = Some(self.edits());
                        if export.close_when_done {
                            let body = fl!("saved-to", path = export.out.display().to_string());
                            return Task::perform(
                                async move {
                                    // A stuck notification service must not keep the editor open.
                                    let sent = notify(fl!("video-saved"), body);
                                    if let Ok(Err(e)) =
                                        tokio::time::timeout(Duration::from_secs(2), sent).await
                                    {
                                        log::warn!("cannot show the saved notification: {e}");
                                    }
                                },
                                |()| cosmic::Action::App(Message::Close),
                            );
                        }
                    }
                    Err(e) => log::error!("export failed: {e}"),
                }
            }

            Message::Save => {
                let Some(out) = self.save_path() else {
                    return Task::none();
                };
                let format = self.source_format();
                return self.begin_export(out, format, self.out_encoder(format), true);
            }
            Message::SaveAs => {
                let format = self.out_format();
                return self.save_dialog(format, self.out_encoder(format));
            }
            Message::SaveAsChosen(format, encoder, Some(path)) => {
                // Asked for from the close dialog, the editor closes after it.
                return self.begin_export(path, format, encoder, self.confirm_close);
            }
            Message::SaveAsChosen(_, _, None) | Message::SaveFolderChosen(None) => {}
            Message::ConfirmClose => self.confirm_close = true,
            Message::Close => std::process::exit(0),
            Message::Discard => {
                let _ = std::fs::remove_file(&self.path);
                std::process::exit(0);
            }
        }
        Task::none()
    }

    fn subscription(&self) -> cosmic::iced::Subscription<Self::Message> {
        if self.export.is_some() {
            cosmic::iced::time::every(PROGRESS_INTERVAL).map(|_| Message::ExportTick)
        } else {
            cosmic::iced::Subscription::none()
        }
    }

    fn dialog(&self) -> Option<cosmic::Element<'_, Self::Message>> {
        view::dialog(self)
    }

    /// Closing with unsaved edits asks first
    fn on_app_exit(&mut self) -> Option<Self::Message> {
        self.has_changes().then_some(Message::ConfirmClose)
    }

    /// Escape backs out of the close dialog
    fn on_escape(&mut self) -> Task<Self::Message> {
        self.confirm_close = false;
        Task::none()
    }

    fn view(&self) -> cosmic::Element<'_, Self::Message> {
        view::view(self)
    }
}

/// A desktop notification over `org.freedesktop.Notifications`
async fn notify(summary: String, body: String) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let hints: std::collections::HashMap<&str, zbus::Variant<'_>> =
        std::collections::HashMap::new();
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "SnapPea Edit",
            0u32,
            "video-x-generic",
            summary,
            body,
            Vec::<&str>::new(),
            hints,
            5000i32,
        ),
    )
    .await?;
    Ok(())
}
