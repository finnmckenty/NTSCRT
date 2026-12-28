//! Video in and out through the ffmpeg and ffprobe programs (not Windows).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{bail, Context, Result};

use crate::{Codec, Frame, VideoInfo};

fn probe(path: &Path, stream: &str, entries: &str) -> Result<String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", stream, "-show_entries", entries])
        .args(["-of", "default=noprint_wrappers=1"])
        .arg(path)
        .output()
        .context("couldn't run ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        bail!("ffprobe: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn values<'a>(text: &'a str, key: &'a str) -> impl Iterator<Item = &'a str> {
    text.lines().filter_map(move |l| l.split_once('=').filter(|(k, _)| *k == key).map(|(_, v)| v.trim()))
}

fn rate(s: &str) -> Option<(u32, u32)> {
    let (n, d) = s.split_once('/')?;
    let (n, d) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

pub struct Reader {
    pub info: VideoInfo,
    path: PathBuf,
    decoder: Option<(Child, ChildStdout)>,
    next: usize,
    last: Option<Frame>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let text = probe(
            path,
            "v:0",
            "stream=width,height,r_frame_rate,avg_frame_rate,duration:stream_side_data=rotation:format=duration",
        )?;
        let number = |key| values(&text, key).find_map(|v| v.parse::<f64>().ok());
        let mut width = number("width").context("no video track")? as u32;
        let mut height = number("height").context("no video track")? as u32;
        // ffmpeg turns rotated clips upright itself; only the size swaps.
        if (number("rotation").unwrap_or(0.0).abs() as u32) % 180 == 90 {
            std::mem::swap(&mut width, &mut height);
        }
        let fps_rational = values(&text, "avg_frame_rate")
            .find_map(rate)
            .or_else(|| values(&text, "r_frame_rate").find_map(rate))
            .unwrap_or((30, 1));
        let fps = fps_rational.0 as f64 / fps_rational.1 as f64;
        let duration = number("duration").unwrap_or(0.0);
        let total_frames = VideoInfo::frames_for(duration, fps);
        let info = VideoInfo { width, height, fps, fps_rational, total_frames, duration, rotation: 0 };
        let mut reader = Self { info, path: path.to_owned(), decoder: None, next: 0, last: None };
        reader.frame(0)?;
        Ok(reader)
    }

    fn stop(&mut self) {
        if let Some((mut child, _)) = self.decoder.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn start(&mut self, index: usize) -> Result<()> {
        self.stop();
        let at = ((index as f64 - 0.25) * self.info.frame_seconds()).max(0.0);
        let (num, den) = self.info.fps_rational;
        let filter = format!("fps={num}/{den},scale={}:{}", self.info.width, self.info.height);
        let mut child = Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-ss", &format!("{at:.6}"), "-i"])
            .arg(&self.path)
            .args(["-map", "0:v:0", "-vf", &filter, "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("couldn't run ffmpeg")?;
        let out = child.stdout.take().context("no output from ffmpeg")?;
        self.decoder = Some((child, out));
        self.next = index;
        Ok(())
    }

    pub fn frame(&mut self, index: usize) -> Result<Frame> {
        if let Some(last) = &self.last {
            if last.index == index {
                return Ok(last.clone());
            }
        }
        // A short way ahead, decoding on is cheaper than starting again.
        if self.decoder.is_none() || index < self.next || index - self.next > 12 {
            self.start(index)?;
        }
        let (width, height) = (self.info.width, self.info.height);
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        while self.next <= index {
            let (_, out) = self.decoder.as_mut().context("no decoder")?;
            if out.read_exact(&mut rgba).is_err() {
                // The end of the clip: hold the last frame.
                self.stop();
                return self.last.clone().context("couldn't decode this video");
            }
            self.next += 1;
        }
        let frame = Frame { index, width, height, rgba };
        self.last = Some(frame.clone());
        Ok(frame)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop();
    }
}

pub struct Writer {
    child: Option<Child>,
    input: Option<ChildStdin>,
    len: usize,
}

impl Writer {
    pub fn create(
        path: &Path,
        size: (u32, u32),
        fps: (u32, u32),
        codec: Codec,
        bitrate: u32,
        audio_from: Option<&Path>,
        loops: usize,
    ) -> Result<Self> {
        let (w, h) = size;
        if w % 2 != 0 || h % 2 != 0 {
            bail!("video sizes must be even ({w} x {h})");
        }
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgba"])
            .args(["-s", &format!("{w}x{h}"), "-r", &format!("{}/{}", fps.0, fps.1), "-i", "pipe:0"]);
        let sound = match audio_from {
            Some(src) if !probe(src, "a:0", "stream=index")?.trim().is_empty() => Some(src),
            _ => None,
        };
        if let Some(src) = sound {
            cmd.args(["-stream_loop", &(loops.max(1) - 1).to_string(), "-i"]).arg(src);
        }
        cmd.args(["-map", "0:v:0"]);
        if sound.is_some() {
            // Pad short sound with silence, and stop when the picture does.
            cmd.args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "192k", "-af", "apad", "-shortest"]);
        }
        match codec {
            Codec::H264 => cmd.args(["-c:v", "libx264"]),
            Codec::Hevc => cmd.args(["-c:v", "libx265", "-tag:v", "hvc1"]),
        };
        let mut child = cmd
            .args(["-b:v", &bitrate.to_string(), "-pix_fmt", "yuv420p", "-movflags", "+faststart", "-f", "mp4"])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .context("couldn't run ffmpeg")?;
        let input = child.stdin.take();
        Ok(Self { child: Some(child), input, len: w as usize * h as usize * 4 })
    }

    pub fn write(&mut self, rgba: &[u8]) -> Result<()> {
        if rgba.len() != self.len {
            bail!("frame is {} bytes, expected {}", rgba.len(), self.len);
        }
        let input = self.input.as_mut().context("the encoder is closed")?;
        input.write_all(rgba).context("ffmpeg stopped (see the terminal)")
    }

    pub fn finish(mut self) -> Result<()> {
        drop(self.input.take());
        let mut child = self.child.take().context("the encoder is closed")?;
        if !child.wait()?.success() {
            bail!("ffmpeg couldn't write the video (see the terminal)");
        }
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
