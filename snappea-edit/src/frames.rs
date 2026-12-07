// SPDX-License-Identifier: GPL-3.0-only
use std::path::Path;
use std::process::{Command, Stdio};

/// I'm doing twice the lane height so tiles stay sharp on HiDPI.
const HEIGHT: u32 = crate::widgets::track_bar::TRACK_HEIGHT as u32 * 2;

/// The time tile `i` of `count` shows
pub fn tile_time(i: usize, count: usize, duration: f64) -> f64 {
    duration * (i as f64 + 0.5) / count as f64
}

/// returns `count` RGBA frames
pub fn extract(path: &Path, duration: f64, count: usize, aspect: f32) -> Vec<(u32, u32, Vec<u8>)> {
    if duration <= 0.0 || count == 0 {
        return Vec::new();
    }
    // Even width, as some scalers require.
    let width = ((HEIGHT as f32 * aspect / 2.0).round() as u32).max(1) * 2;
    // One seek per tile beats decoding the whole file, so run them side by side.
    std::thread::scope(|scope| {
        // Collect first so every ffmpeg starts before the first join.
        #[allow(clippy::needless_collect)]
        let jobs: Vec<_> = (0..count)
            .map(|i| scope.spawn(move || frame_at(path, tile_time(i, count, duration), width)))
            .collect();
        jobs.into_iter()
            .map(|job| job.join().ok().flatten().map(|px| (width, HEIGHT, px)))
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    })
}

fn frame_at(path: &Path, time: f64, width: u32) -> Option<Vec<u8>> {
    let output = Command::new("ffmpeg")
        .args(["-ss", &format!("{time:.3}"), "-i"])
        .arg(path)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={width}:{HEIGHT}:flags=area"),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let expected = (width * HEIGHT * 4) as usize;
    (output.status.success() && output.stdout.len() == expected).then_some(output.stdout)
}
