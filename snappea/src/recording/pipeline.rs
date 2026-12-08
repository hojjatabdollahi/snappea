// SPDX-License-Identifier: GPL-3.0-only

//! `GStreamer` pipeline construction.

use anyhow::{Context, Result};
use drm_fourcc::{DrmFourcc, DrmModifier};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_allocators as gst_allocators;
use gstreamer_allocators::DmaBufAllocatorExtManual;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gstreamer_video::prelude::*;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

use super::dmabuf::{
    DmabufBuffer, DmabufContext, byte_reversed, drm_format_to_gst_video_format, red_pixel,
};
use super::encoder::EncoderInfo;
use crate::config::Container;

/// Region to crop from captured frame
#[derive(Clone, Copy, Debug)]
pub struct CropRegion {
    pub left: u32,
    pub top: u32,
    pub width: u32,
    pub height: u32,
}

fn align_crop_axis(offset: u32, length: u32, capture_length: u32) -> (u32, u32) {
    if capture_length == 0 {
        return (0, 0);
    }

    let mut start = offset.min(capture_length.saturating_sub(1));
    let mut end = start.saturating_add(length.max(1)).min(capture_length);

    if capture_length > 1 && start % 2 == 1 {
        start -= 1;
    }

    if end <= start {
        end = (start + 1).min(capture_length);
    }

    // Even crop origins and sizes for hardware post-processing. Shrink inside the frame if needed.
    if capture_length > 1 && end % 2 == 1 {
        if end < capture_length {
            end += 1;
        } else if end > start + 1 {
            end -= 1;
        }
    }

    (start, end - start)
}

/// Clamp and align the crop region. Returns `(left, top, width, height, right, bottom)`,
/// where `right` and `bottom` are the amounts left over on those edges.
fn calculate_aligned_crop(
    region: &CropRegion,
    capture_width: u32,
    capture_height: u32,
) -> (u32, u32, u32, u32, u32, u32) {
    let (left, width) = align_crop_axis(region.left, region.width, capture_width);
    let (top, height) = align_crop_axis(region.top, region.height, capture_height);
    // What is left over past the far edges, which is what videocrop takes.
    let right = capture_width.saturating_sub(left).saturating_sub(width);
    let bottom = capture_height.saturating_sub(top).saturating_sub(height);
    log::debug!(
        "Crop alignment: input {capture_width}x{capture_height}, region ({},{} {}x{}) -> ({left},{top} {width}x{height}), crop r={right} b={bottom}",
        region.left,
        region.top,
        region.width,
        region.height,
    );
    (left, top, width, height, right, bottom)
}

pub fn aligned_crop_output_size(
    region: &CropRegion,
    capture_width: u32,
    capture_height: u32,
) -> (u32, u32) {
    let (_, _, width, height, _, _) = calculate_aligned_crop(region, capture_width, capture_height);
    (width, height)
}

pub fn pipeline_output_size(
    crop: Option<CropRegion>,
    capture_width: u32,
    capture_height: u32,
) -> (u32, u32) {
    crop.as_ref()
        .map_or((capture_width, capture_height), |region| {
            aligned_crop_output_size(region, capture_width, capture_height)
        })
}

pub fn crop_touches_trailing_edge(
    region: &CropRegion,
    capture_width: u32,
    capture_height: u32,
) -> bool {
    let (_, _, _, _, right, bottom) = calculate_aligned_crop(region, capture_width, capture_height);
    right == 0 || bottom == 0
}

fn encoder_input_caps(encoder: &EncoderInfo, width: u32, height: u32, framerate: u32) -> gst::Caps {
    let mut caps = gst::Caps::builder("video/x-raw")
        .field("width", width as i32)
        .field("height", height as i32)
        .field("framerate", gst::Fraction::new(framerate as i32, 1))
        .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
        .field("colorimetry", "bt709");

    if !encoder.hardware {
        caps = caps.field("format", "I420");
    }

    caps.build()
}

/// The DMA-BUF formats and modifiers `vapostproc` can import, read from its sink
/// template. The `va` plugin fills that in from the driver at registration, so
/// this is per GPU. Empty when the element is missing.
pub fn vapostproc_dmabuf_formats() -> Vec<(DrmFourcc, Vec<DrmModifier>)> {
    let Some(factory) = gst::ElementFactory::find("vapostproc") else {
        return Vec::new();
    };
    let mut out: Vec<(DrmFourcc, Vec<DrmModifier>)> = Vec::new();
    for template in factory.static_pad_templates() {
        if template.direction() != gst::PadDirection::Sink {
            continue;
        }
        for (s, features) in template.caps().iter_with_features() {
            if !features.contains("memory:DMABuf") || s.get::<&str>("format") != Ok("DMA_DRM") {
                continue;
            }
            let Ok(value) = s.value("drm-format") else {
                continue;
            };
            let entries: Vec<String> = value.get::<gst::List>().map_or_else(
                |_| value.get::<String>().into_iter().collect(),
                |list| list.iter().filter_map(|v| v.get::<String>().ok()).collect(),
            );
            for entry in entries {
                let Some((fourcc, modifier)) = parse_drm_format(&entry) else {
                    continue;
                };
                match out.iter_mut().find(|(f, _)| *f == fourcc) {
                    Some((_, mods)) => {
                        if !mods.contains(&modifier) {
                            mods.push(modifier);
                        }
                    }
                    None => out.push((fourcc, vec![modifier])),
                }
            }
        }
    }
    out
}

/// `XR24` or `XR24:0x0200000010401b04`, as `GStreamer` prints DRM formats. No
/// modifier means linear.
fn parse_drm_format(s: &str) -> Option<(DrmFourcc, DrmModifier)> {
    let (fourcc, modifier) = s.split_once(':').unwrap_or((s, "0x0"));
    let fourcc = u32::from_le_bytes(fourcc.as_bytes().try_into().ok()?);
    let fourcc = DrmFourcc::try_from(fourcc).ok()?;
    let modifier = u64::from_str_radix(modifier.strip_prefix("0x")?, 16).ok()?;
    Some((fourcc, DrmModifier::from(modifier)))
}

/// Tune `elem` for live screen capture: constant quality, no B-frames, a
/// keyframe every two seconds, and the fastest presets. Every property is set
/// by name only if the element has it, since names differ across plugins and
/// versions.
fn configure_encoder(elem: &gst::Element, encoder: &EncoderInfo, framerate: u32) {
    let keyint = (framerate * 2).to_string();
    let settings: &[(&str, &str)] = match encoder.gst_element.as_str() {
        "x264enc" => &[
            ("speed-preset", "ultrafast"),
            ("tune", "zerolatency"),
            ("pass", "qual"),
            ("quantizer", "22"),
            ("bframes", "0"),
            ("key-int-max", &keyint),
        ],
        name if name.starts_with("va") => &[
            ("rate-control", "cqp"),
            ("qpi", "22"),
            ("qpp", "22"),
            ("qpb", "22"),
            ("qp", "22"),
            ("b-frames", "0"),
            // 1 is best quality, 7 fastest.
            ("target-usage", "6"),
            ("key-int-max", &keyint),
        ],
        name if name.starts_with("nv") => &[
            ("preset", "low-latency-hq"),
            ("zerolatency", "true"),
            ("bframes", "0"),
            ("gop-size", &keyint),
        ],
        _ => &[],
    };
    for (name, value) in settings {
        if elem.has_property(name) {
            elem.set_property_from_str(name, value);
        } else {
            log::debug!("{} has no `{name}` property; skipped", encoder.gst_element);
        }
    }
}

/// A short leaky queue after `appsrc`, so a slow encoder drops frames instead
/// of stalling capture.
fn frame_queue() -> Result<gst::Element> {
    gst::ElementFactory::make("queue")
        .property("max-size-buffers", 3u32)
        .property("max-size-bytes", 0u32)
        .property("max-size-time", 0u64)
        .property_from_str("leaky", "downstream")
        .build()
        .context("Failed to create queue element")
}

/// The container muxer. MP4 is written fragmented so a crash mid-recording
/// still leaves a playable file.
fn make_muxer(container: Container) -> Result<gst::Element> {
    let muxer = gst::ElementFactory::make(container.muxer_element())
        .build()
        .with_context(|| format!("Failed to create muxer: {}", container.muxer_element()))?;
    if container == Container::Mp4 && muxer.has_property("fragment-mode") {
        muxer.set_property("fragment-duration", 500u32);
        muxer.set_property_from_str("fragment-mode", "first-moov-then-finalise");
    }
    Ok(muxer)
}

/// Capture each PulseAudio device, mixed into one Opus track on `muxer`
fn add_audio(
    pipeline: &gst::Pipeline,
    muxer: &gst::Element,
    devices: &[&str],
) -> Result<Vec<gst::Element>> {
    if devices.is_empty() {
        return Ok(Vec::new());
    }
    let build = |name: &str| {
        gst::ElementFactory::make(name)
            .build()
            .with_context(|| format!("Failed to create {name} element"))
    };
    // Frames are stamped with wall-clock time, so keep audio on the same clock.
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
    let mix = build("audiomixer")?;
    pipeline.add(&mix)?;
    let mut sources = Vec::new();
    for device in devices {
        let src = gst::ElementFactory::make("pulsesrc")
            .property("device", *device)
            .build()
            .context("Failed to create pulsesrc element")?;
        // Each input in the mixer's format before it is summed.
        let convert = build("audioconvert")?;
        let resample = build("audioresample")?;
        // Float samples, so the start fade can scale them in place.
        let caps = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                gst::Caps::builder("audio/x-raw")
                    .field("format", "F32LE")
                    .build(),
            )
            .build()
            .context("Failed to create capsfilter element")?;
        pipeline.add_many([&src, &convert, &resample, &caps])?;
        gst::Element::link_many([&src, &convert, &resample, &caps, &mix])?;
        if *device == "@DEFAULT_SOURCE@" {
            soften_mic_start(
                &caps
                    .static_pad("src")
                    .context("capsfilter has no src pad")?,
            );
        }
        sources.push(src);
    }
    let convert = build("audioconvert")?;
    let resample = build("audioresample")?;
    // `level` is before `volume`, so the gauge keeps moving while muted.
    let level = gst::ElementFactory::make("level")
        .property("interval", 100_000_000u64)
        .build()
        .context("Failed to create level element")?;
    let volume = build("volume")?;
    let encoder = build("opusenc")?;
    let queue = build("queue")?;
    pipeline.add_many([&convert, &resample, &level, &volume, &encoder, &queue])?;
    gst::Element::link_many([
        &mix, &convert, &resample, &level, &volume, &encoder, &queue, muxer,
    ])?;
    // Muting sets the volume, so we stay in sync.
    super::state::set_audio_volume(Some(volume));
    super::state::start_audio_levels();
    pipeline
        .bus()
        .context("pipeline has no bus")?
        .set_sync_handler(level_to_gauge);
    Ok(sources)
}

/// The microphone's first samples after the device wakes up create a pop
fn soften_mic_start(pad: &gst::Pad) {
    let first_pts: std::sync::Mutex<Option<gst::ClockTime>> = std::sync::Mutex::new(None);
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data else {
            return gst::PadProbeReturn::Ok;
        };
        let Some(pts) = buffer.pts() else {
            return gst::PadProbeReturn::Ok;
        };
        let t0 = *first_pts.lock().unwrap().get_or_insert(pts);
        let duration = buffer.duration().unwrap_or(gst::ClockTime::ZERO);
        let start = mic_start_gain(pts.saturating_sub(t0));
        let end = mic_start_gain((pts + duration).saturating_sub(t0));
        if end <= 0.0 {
            return gst::PadProbeReturn::Drop;
        }
        if start >= 1.0 {
            // Faded in; stop touching buffers.
            return gst::PadProbeReturn::Remove;
        }
        let buffer = buffer.make_mut();
        let Ok(mut map) = buffer.map_writable() else {
            return gst::PadProbeReturn::Ok;
        };
        let data = map.as_mut_slice();
        let n = (data.len() / 4) as f32;
        for (i, sample) in data.chunks_exact_mut(4).enumerate() {
            let gain = start + (end - start) * i as f32 / n;
            let v = f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]) * gain;
            sample.copy_from_slice(&v.to_le_bytes());
        }
        gst::PadProbeReturn::Ok
    });
}

const MIC_START_DROP: gst::ClockTime = gst::ClockTime::from_mseconds(50);
const MIC_START_FADE: gst::ClockTime = gst::ClockTime::from_mseconds(600);

/// Gain for the microphone `t` after its first sample
fn mic_start_gain(t: gst::ClockTime) -> f32 {
    ((t.nseconds() as f32 - MIC_START_DROP.nseconds() as f32) / MIC_START_FADE.nseconds() as f32)
        .clamp(0.0, 1.0)
}

/// Bus handler sending `level` readings to the gauge
fn level_to_gauge(_bus: &gst::Bus, msg: &gst::Message) -> gst::BusSyncReply {
    let Some(s) = msg.structure().filter(|s| s.name() == "level") else {
        return gst::BusSyncReply::Pass;
    };
    if let Ok(peaks) = s.get::<gst::glib::ValueArray>("peak") {
        let peak = peaks
            .iter()
            .filter_map(|v| v.get::<f64>().ok())
            .fold(f64::NEG_INFINITY, f64::max);
        super::state::push_audio_level(super::state::level_from_db(peak));
    }
    gst::BusSyncReply::Drop
}

/// The VA encoders in `GStreamer` 1.24 ignore the timestamps they are given and
/// stamp output as `frame index / framerate`, on a timeline they shift by a
/// large constant (and announce in their segment). Screen capture is
/// damage-driven, so that plays a mostly static desktop back at fast-forward.
/// Remember each input PTS and put it back on the matching output buffer,
/// keeping the encoder's shift. With no B-frames the order is unchanged, so DTS
/// is the same value.
/// Workaround for the va plugin. Drop once the encoders keep PTS.
fn restamp_from_input(encoder: &gst::Element) -> Result<()> {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct State {
        input: VecDeque<gst::ClockTime>,
        /// Encoder output timeline minus ours, taken from the first frame.
        shift: Option<gst::ClockTime>,
    }
    let state: Arc<Mutex<State>> = Arc::default();
    let sink = encoder
        .static_pad("sink")
        .context("encoder has no sink pad")?;
    let src = encoder
        .static_pad("src")
        .context("encoder has no src pad")?;
    let s = state.clone();
    sink.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = &info.data
            && let Some(pts) = buffer.pts()
        {
            s.lock().unwrap().input.push_back(pts);
        }
        gst::PadProbeReturn::Ok
    });
    src.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buffer)) = &mut info.data {
            let mut s = state.lock().unwrap();
            if let (Some(input), Some(out)) = (s.input.pop_front(), buffer.pts()) {
                let shift = *s.shift.get_or_insert_with(|| out.saturating_sub(input));
                let pts = input + shift;
                let buffer = buffer.make_mut();
                buffer.set_pts(pts);
                buffer.set_dts(pts);
            }
        }
        gst::PadProbeReturn::Ok
    });
    Ok(())
}

/// `GStreamer` pipeline for encoding screen capture to video file
pub struct Pipeline {
    pipeline: gst::Pipeline,
    appsrc: gst_app::AppSrc,
    output_path: PathBuf,
    /// On the DMA-BUF path: the allocator wrapping each fd, and how the frames
    /// are described to the importer, which may differ from their memory
    /// layout, see [`probe_import_fourcc`].
    zero_copy: Option<(gst_allocators::DmaBufAllocator, gst_video::VideoFormat)>,
    /// `(x, y, w, h)` attached to every DMA-BUF frame. `vapostproc` crops to it.
    crop_meta: Option<(u32, u32, u32, u32)>,
    audio_src: Vec<gst::Element>,
}

/// Wrap a DMA-BUF as a `GstBuffer` described as `format`, without copying.
fn dmabuf_gst_buffer(
    allocator: &gst_allocators::DmaBufAllocator,
    dmabuf: &DmabufBuffer,
    format: gst_video::VideoFormat,
    timestamp: u64,
) -> Result<gst::Buffer> {
    let owned_fd = unsafe { libc::dup(dmabuf.fd.as_raw_fd()) };
    if owned_fd < 0 {
        return Err(anyhow::anyhow!("Failed to dup DMA-BUF fd for GStreamer"));
    }
    let memory = unsafe { allocator.alloc_dmabuf(owned_fd, dmabuf.size) }
        .context("Failed to wrap DMA-BUF fd as GStreamer memory")?;
    let mut buffer = gst::Buffer::new();
    {
        let buffer_mut = buffer.get_mut().unwrap();
        buffer_mut.append_memory(memory);
        buffer_mut.set_pts(gst::ClockTime::from_nseconds(timestamp));
        gst_video::VideoMeta::add_full(
            buffer_mut,
            gst_video::VideoFrameFlags::empty(),
            format,
            dmabuf.padded_width,
            dmabuf.height,
            &[dmabuf.offset as usize],
            &[dmabuf.stride as i32],
        )
        .context("Failed to attach video metadata to DMA-BUF buffer")?;
    }
    Ok(buffer)
}

/// `appsrc` caps for DMA-BUF frames: `vapostproc` only imports them as `DMA_DRM`,
/// with the fourcc and modifier in the caps and the plane layout in `VideoMeta`.
fn dmabuf_caps(
    format: gst_video::VideoFormat,
    fourcc: DrmFourcc,
    modifier: DrmModifier,
    width: u32,
    height: u32,
    framerate: u32,
) -> Result<gst::Caps> {
    let info = gst_video::VideoInfo::builder(format, width, height)
        .fps(gst::Fraction::new(framerate as i32, 1))
        .build()
        .context("Invalid video info for the DMA-BUF caps")?;
    gst_video::VideoInfoDmaDrm::new(info, fourcc as u32, u64::from(modifier))
        .to_caps()
        .context("Failed to build DMA-BUF caps")
}

/// How to describe an RGB DMA-BUF laid out as `memory` so the VA driver reads it
/// correctly. Some drivers (radeonsi on AMD, at least) read every imported
/// fourcc byte-reversed, so a buffer the compositor fills as AR24 has to be
/// called BA24. Fills a small buffer red and looks at what `vapostproc` makes
/// of it under each description.
pub fn probe_import_fourcc(
    ctx: &DmabufContext,
    memory: DrmFourcc,
    modifier: DrmModifier,
    encoder: &EncoderInfo,
) -> Result<DrmFourcc> {
    gst::init().context("Failed to initialize GStreamer")?;
    let importer = vapostproc_dmabuf_formats();
    let accepted = |f: DrmFourcc| {
        importer
            .iter()
            .any(|(g, mods)| *g == f && mods.contains(&modifier))
    };
    let red = red_pixel(memory).context("not an RGB format")?;
    let buffer = ctx.allocate_filled(128, 128, memory, modifier, red)?;
    for candidate in std::iter::once(memory).chain(byte_reversed(memory)) {
        if !accepted(candidate) {
            continue;
        }
        match import_reads_red(&buffer, candidate, modifier, encoder) {
            Ok(true) => return Ok(candidate),
            Ok(false) => log::info!("DMA-BUF import as {candidate:?} reads wrong colors"),
            Err(e) => log::warn!("DMA-BUF import probe as {candidate:?} failed: {e:#}"),
        }
    }
    anyhow::bail!("no fourcc description makes vapostproc read a {memory:?} DMA-BUF correctly")
}

/// Push `buffer` through the zero-copy encode path described as `fourcc`, decode
/// the result in software, and check that the center pixel comes back red. The
/// detour through the encoder is deliberate: downloading an imported tiled
/// buffer straight out of `vapostproc` crashes the AMD driver.
fn import_reads_red(
    buffer: &DmabufBuffer,
    fourcc: DrmFourcc,
    modifier: DrmModifier,
    encoder: &EncoderInfo,
) -> Result<bool> {
    let format = drm_format_to_gst_video_format(fourcc).context("unsupported fourcc")?;
    let decoder = encoder
        .codec
        .software_decoder()
        .with_context(|| format!("no software decoder for {:?}", encoder.codec))?;
    let appsrc = gst_app::AppSrc::builder()
        .caps(&dmabuf_caps(
            format,
            fourcc,
            modifier,
            buffer.padded_width,
            buffer.height,
            30,
        )?)
        .format(gst::Format::Time)
        .build();
    let make = |name: &str| {
        gst::ElementFactory::make(name)
            .build()
            .with_context(|| format!("Failed to create {name}"))
    };
    let vapostproc = make("vapostproc")?;
    let to_encoder = gst::ElementFactory::make("capsfilter")
        .property(
            "caps",
            gst::Caps::from_iter([(
                gst::Structure::builder("video/x-raw")
                    .field("format", "NV12")
                    .build(),
                gst::CapsFeatures::new(["memory:VAMemory"]),
            )]),
        )
        .build()?;
    let encoder_elem = make(&encoder.gst_element)?;
    let parser = encoder.codec.parser_element().map(make).transpose()?;
    let decoder = make(decoder)?;
    // Software decoders emit I420. Read NV12 regardless of the codec.
    let convert = make("videoconvert")?;
    let appsink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", "NV12")
                .build(),
        )
        .sync(false)
        .build();
    let pipeline = gst::Pipeline::new();
    let mut chain: Vec<&gst::Element> =
        vec![appsrc.upcast_ref(), &vapostproc, &to_encoder, &encoder_elem];
    chain.extend(parser.as_ref());
    chain.extend([&decoder, &convert, appsink.upcast_ref()]);
    pipeline.add_many(chain.iter().copied())?;
    gst::Element::link_many(chain.iter().copied())?;
    pipeline.set_state(gst::State::Playing)?;
    let result = (|| {
        let allocator = gst_allocators::DmaBufAllocator::new();
        for i in 0..3u64 {
            appsrc
                .push_buffer(dmabuf_gst_buffer(
                    &allocator,
                    buffer,
                    format,
                    i * 33_333_333,
                )?)
                .map_err(|e| anyhow::anyhow!("push failed: {e:?}"))?;
        }
        let _ = appsrc.end_of_stream();
        let sample = appsink
            .try_pull_sample(gst::ClockTime::from_seconds(3))
            .ok_or_else(|| {
                let error = pipeline
                    .bus()
                    .and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]))
                    .and_then(|msg| match msg.view() {
                        gst::MessageView::Error(e) => {
                            Some(format!("{} ({})", e.error(), e.debug().unwrap_or_default()))
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| "no error on the bus".into());
                anyhow::anyhow!("probe pipeline produced no frame: {error}")
            })?;
        let caps = sample.caps().context("sample without caps")?;
        let info = gst_video::VideoInfo::from_caps(caps)?;
        let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(
            sample.buffer().context("sample without buffer")?,
            &info,
        )?;
        let (x, y) = (buffer.width as usize / 2, buffer.height as usize / 2);
        let luma = frame.plane_data(0)?[y * frame.plane_stride()[0] as usize + x];
        let chroma = frame.plane_data(1)?;
        let at = (y / 2) * frame.plane_stride()[1] as usize + (x / 2) * 2;
        let (u, v) = (chroma[at], chroma[at + 1]);
        log::debug!("DMA-BUF import as {fourcc:?}: red reads back as YUV ({luma}, {u}, {v})");
        // Red is dark, blue-poor and very red-different: roughly (81, 90, 240) in BT.601.
        Ok(luma < 130 && u < 110 && v > 200)
    })();
    let _ = pipeline.set_state(gst::State::Null);
    result
}

impl Pipeline {
    /// Create an encoding pipeline for CPU frames of `capture_width` x `capture_height`.
    pub fn new(
        encoder: &EncoderInfo,
        container: Container,
        output_path: &Path,
        capture_width: u32,
        capture_height: u32,
        crop: Option<CropRegion>,
        framerate: u32,
        audio_devices: &[&str],
    ) -> Result<Self> {
        gst::init().context("Failed to initialize GStreamer")?;

        let pipeline = gst::Pipeline::new();

        // Create elements
        let appsrc = gst_app::AppSrc::builder()
            .name("screen-source")
            .is_live(true)
            .format(gst::Format::Time)
            .build();
        let queue = frame_queue()?;

        let videoconvert = gst::ElementFactory::make("videoconvert")
            .build()
            .context("Failed to create videoconvert element")?;

        // Add videoscale to handle dimension alignment for hardware encoders
        let videoscale = gst::ElementFactory::make("videoscale")
            .build()
            .context("Failed to create videoscale element")?;

        let encoder_elem = gst::ElementFactory::make(&encoder.gst_element)
            .build()
            .with_context(|| format!("Failed to create encoder: {}", encoder.gst_element))?;
        configure_encoder(&encoder_elem, encoder, framerate);
        if encoder.gst_element.starts_with("va") {
            restamp_from_input(&encoder_elem)?;
        }

        // Parser between encoder and muxer, where the codec needs one.
        let parser_elem = encoder
            .codec
            .parser_element()
            .map(|p| {
                gst::ElementFactory::make(p)
                    .build()
                    .with_context(|| format!("Failed to create {p} element"))
            })
            .transpose()?;

        let muxer = make_muxer(container)?;

        let filesink = gst::ElementFactory::make("filesink")
            .property("location", output_path.to_str().unwrap())
            .build()
            .context("Failed to create filesink element")?;

        // Even-aligned output dimensions, enforced after the scaler so the
        // encoder gets exactly them.
        let (output_width, output_height) =
            pipeline_output_size(crop, capture_width, capture_height);
        let capsfilter = gst::ElementFactory::make("capsfilter")
            .property(
                "caps",
                &encoder_input_caps(encoder, output_width, output_height, framerate),
            )
            .build()
            .context("Failed to create capsfilter element")?;

        let videocrop = crop
            .as_ref()
            .map(|region| {
                let (left, top, width, height, right, bottom) =
                    calculate_aligned_crop(region, capture_width, capture_height);
                log::info!(
                    "Crop region requested: ({}, {}, {}x{}), clamped to capture {capture_width}x{capture_height}: ({left}, {top}, {width}x{height}) [even-aligned]",
                    region.left,
                    region.top,
                    region.width,
                    region.height,
                );
                gst::ElementFactory::make("videocrop")
                    .property("left", left as i32)
                    .property("top", top as i32)
                    .property("right", right as i32)
                    .property("bottom", bottom as i32)
                    .build()
                    .context("Failed to create videocrop element")
            })
            .transpose()?;

        let mut chain: Vec<&gst::Element> = vec![appsrc.upcast_ref(), &queue];
        chain.extend(videocrop.as_ref());
        chain.extend([&videoconvert, &videoscale, &capsfilter, &encoder_elem]);
        chain.extend(parser_elem.as_ref());
        chain.extend([&muxer, &filesink]);
        pipeline.add_many(chain.iter().copied())?;
        gst::Element::link_many(chain.iter().copied())?;

        let audio_src = add_audio(&pipeline, &muxer, audio_devices)?;

        // Configure appsrc caps (raw RGBA video at capture size)
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .field("width", capture_width as i32)
            .field("height", capture_height as i32)
            .field("framerate", gst::Fraction::new(framerate as i32, 1))
            .build();
        appsrc.set_caps(Some(&caps));

        Ok(Self {
            pipeline,
            appsrc,
            output_path: output_path.to_path_buf(),
            zero_copy: None,
            crop_meta: None,
            audio_src,
        })
    }

    /// Create an encoding pipeline fed from DMA-buf file descriptors, without CPU copies.
    pub fn new_dmabuf(
        encoder: &EncoderInfo,
        container: Container,
        output_path: &Path,
        capture_width: u32,
        capture_height: u32,
        padded_width: u32,
        crop: Option<CropRegion>,
        framerate: u32,
        import_fourcc: DrmFourcc,
        modifier: DrmModifier,
        audio_devices: &[&str],
    ) -> Result<Self> {
        gst::init().context("Failed to initialize GStreamer")?;

        if !encoder.supports_dmabuf_zero_copy {
            anyhow::bail!(
                "Encoder {} is not wired for the real DMA-BUF zero-copy path",
                encoder.gst_element
            );
        }

        let video_format = drm_format_to_gst_video_format(import_fourcc).ok_or_else(|| {
            anyhow::anyhow!("Unsupported DRM format for GStreamer: {import_fourcc:?}")
        })?;

        let output_size = pipeline_output_size(crop, capture_width, capture_height);
        log::info!(
            "Creating DMA-buf pipeline: capture {}x{}, output {}x{} @ {} fps, format={:?}:{:?} ({:?})",
            capture_width,
            capture_height,
            output_size.0,
            output_size.1,
            framerate,
            import_fourcc,
            modifier,
            video_format
        );

        let pipeline = gst::Pipeline::new();
        let dmabuf_allocator = gst_allocators::DmaBufAllocator::new();

        // Create elements
        let appsrc = gst_app::AppSrc::builder()
            .name("screen-source")
            .is_live(true)
            .format(gst::Format::Time)
            .build();
        let queue = frame_queue()?;

        // Imports the DMA-BUF, crops (from the buffers' `VideoCropMeta`) and converts
        // to NV12 on the GPU.
        let vapostproc = gst::ElementFactory::make("vapostproc")
            .build()
            .context("Failed to create vapostproc element for zero-copy path")?;

        let encoder_elem = gst::ElementFactory::make(&encoder.gst_element)
            .build()
            .with_context(|| format!("Failed to create encoder: {}", encoder.gst_element))?;
        configure_encoder(&encoder_elem, encoder, framerate);
        if encoder.gst_element.starts_with("va") {
            restamp_from_input(&encoder_elem)?;
        }

        // Parser between encoder and muxer, where the codec needs one.
        let parser_elem = encoder
            .codec
            .parser_element()
            .map(|p| {
                gst::ElementFactory::make(p)
                    .build()
                    .with_context(|| format!("Failed to create {p} element"))
            })
            .transpose()?;

        let muxer = make_muxer(container)?;

        let filesink = gst::ElementFactory::make("filesink")
            .property("location", output_path.to_str().unwrap())
            .build()
            .context("Failed to create filesink element")?;

        let (clamped_left, clamped_top, clamped_width, clamped_height, right, bottom) = crop
            .as_ref()
            .map_or((0, 0, capture_width, capture_height, 0, 0), |region| {
                calculate_aligned_crop(region, capture_width, capture_height)
            });

        // Always crop: at the least it trims the tiler's padding off the right edge.
        log::info!(
            "Zero-copy crop: left={clamped_left}, top={clamped_top}, right={right}, bottom={bottom} (output {clamped_width}x{clamped_height}, buffer {padded_width}x{capture_height})"
        );
        let crop_meta = Some((clamped_left, clamped_top, clamped_width, clamped_height));

        let input_caps = dmabuf_caps(
            video_format,
            import_fourcc,
            modifier,
            padded_width,
            capture_height,
            framerate,
        )?;
        appsrc.set_caps(Some(&input_caps));

        // Square pixels, or `vapostproc` keeps the uncropped frame's display aspect
        // by stretching the crop's pixel aspect ratio.
        let output_structure = gst::Structure::builder("video/x-raw")
            .field("format", "NV12")
            .field("width", clamped_width as i32)
            .field("height", clamped_height as i32)
            .field("framerate", gst::Fraction::new(framerate as i32, 1))
            .field("pixel-aspect-ratio", gst::Fraction::new(1, 1))
            .field("colorimetry", "bt709")
            .build();
        let output_caps: gst::Caps = [(
            output_structure,
            gst::CapsFeatures::new(["memory:VAMemory"]),
        )]
        .into();
        let capsfilter = gst::ElementFactory::make("capsfilter")
            .property("caps", &output_caps)
            .build()
            .context("Failed to create zero-copy capsfilter element")?;

        log::info!("Zero-copy input caps: {input_caps}");
        log::info!("Zero-copy output caps (postproc->encoder): {output_caps}");

        pipeline.add_many([
            appsrc.upcast_ref(),
            &queue,
            &vapostproc,
            &capsfilter,
            &encoder_elem,
        ])?;
        if let Some(ref parser) = parser_elem {
            pipeline.add(parser)?;
        }
        pipeline.add_many([&muxer, &filesink])?;

        gst::Element::link_many([
            appsrc.upcast_ref(),
            &queue,
            &vapostproc,
            &capsfilter,
            &encoder_elem,
        ])?;
        if let Some(ref parser) = parser_elem {
            encoder_elem.link(parser)?;
            parser.link(&muxer)?;
        } else {
            encoder_elem.link(&muxer)?;
        }
        muxer.link(&filesink)?;

        let audio_src = add_audio(&pipeline, &muxer, audio_devices)?;

        Ok(Self {
            pipeline,
            appsrc,
            output_path: output_path.to_path_buf(),
            zero_copy: Some((dmabuf_allocator, video_format)),
            crop_meta,
            audio_src,
        })
    }

    /// Start the pipeline
    pub fn start(&self) -> Result<()> {
        self.pipeline
            .set_state(gst::State::Playing)
            .context("Failed to start pipeline")?;
        Ok(())
    }

    /// Push a ready-made buffer. Its PTS must be set.
    pub fn push_buffer(&self, buffer: gst::Buffer) -> Result<()> {
        self.appsrc
            .push_buffer(buffer)
            .map_err(|_| anyhow::anyhow!("Failed to push buffer to pipeline"))?;
        Ok(())
    }

    /// Push a DMA-buf frame to the pipeline without copying it into system memory.
    pub fn push_dmabuf_frame(&self, dmabuf: &DmabufBuffer, timestamp: u64) -> Result<gst::Buffer> {
        let (allocator, format) = self
            .zero_copy
            .as_ref()
            .context("pipeline is not in DMA-BUF mode")?;
        let mut buffer = dmabuf_gst_buffer(allocator, dmabuf, *format, timestamp)?;
        if let Some(rect) = self.crop_meta {
            gst_video::VideoCropMeta::add(buffer.get_mut().unwrap(), rect);
        }
        let pushed = buffer.clone();
        self.appsrc
            .push_buffer(buffer)
            .map_err(|_| anyhow::anyhow!("Failed to push buffer to pipeline"))?;
        Ok(pushed)
    }

    /// Signal end of stream and finalize the video file
    pub fn finish(&self) -> Result<()> {
        super::state::set_audio_volume(None);
        super::state::clear_audio_levels();
        log::info!("Sending EOS signal to pipeline...");
        self.appsrc
            .end_of_stream()
            .map_err(|_| anyhow::anyhow!("Failed to send EOS"))?;

        for src in &self.audio_src {
            src.send_event(gst::event::Eos::new());
        }

        // Wait for EOS to propagate through pipeline (30 seconds for long recordings)
        log::info!("Waiting for pipeline to finish (up to 30 seconds)...");
        let bus = self.pipeline.bus().unwrap();
        let mut eos_received = false;
        for msg in bus.iter_timed(gst::ClockTime::from_seconds(30)) {
            use gst::MessageView;
            match msg.view() {
                MessageView::Eos(..) => {
                    log::info!("EOS received, finalizing...");
                    eos_received = true;
                    break;
                }
                MessageView::Error(err) => {
                    return Err(anyhow::anyhow!(
                        "Pipeline error: {} ({})",
                        err.error(),
                        err.debug().unwrap_or_default()
                    ));
                }
                MessageView::StateChanged(state_change)
                    if state_change
                        .src()
                        .is_some_and(|s| s.name().as_str() == "pipeline0") =>
                {
                    log::debug!(
                        "Pipeline state changed: {:?} -> {:?}",
                        state_change.old(),
                        state_change.current()
                    );
                }
                _ => {}
            }
        }

        if !eos_received {
            log::warn!("EOS timeout reached, forcing pipeline shutdown");
        }

        self.pipeline
            .set_state(gst::State::Null)
            .context("Failed to stop pipeline")?;

        // Verify output file exists and has data
        self.verify_output()?;

        Ok(())
    }

    /// Verify that the output file exists and has data
    fn verify_output(&self) -> Result<()> {
        if !self.output_path.exists() {
            return Err(anyhow::anyhow!(
                "Output file was not created: {}",
                self.output_path.display()
            ));
        }

        let metadata = std::fs::metadata(&self.output_path).with_context(|| {
            format!(
                "Failed to read output file metadata: {}",
                self.output_path.display()
            )
        })?;

        if metadata.len() == 0 {
            return Err(anyhow::anyhow!(
                "Output file is empty: {}",
                self.output_path.display()
            ));
        }

        log::info!(
            "Output file verified: {} ({} bytes)",
            self.output_path.display(),
            metadata.len()
        );

        Ok(())
    }
}
