//! Video in and out through the ffmpeg command-line tools, on platforms
//! without Media Foundation. ffprobe reads the clip's shape and rate; ffmpeg
//! decodes constant-rate RGBA frames on stdout and takes encoded frames on
//! stdin. The processes stay external: the crate keeps the Mac's frame
//! numbering and the Windows reader and writer's interface.
//!
//! `NTSCRT_FFMPEG` and `NTSCRT_FFPROBE` name the tools when they aren't
//! `ffmpeg` and `ffprobe` on PATH.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::{Codec, Encoder, Frame, VideoInfo};

fn ffmpeg() -> OsString {
    std::env::var_os("NTSCRT_FFMPEG").unwrap_or_else(|| "ffmpeg".into())
}

fn ffprobe() -> OsString {
    std::env::var_os("NTSCRT_FFPROBE").unwrap_or_else(|| "ffprobe".into())
}

/// A child process's stderr, drained on a thread so a full pipe can't hold
/// the child while its stdout or stdin is being served.
struct Drain {
    text: Arc<Mutex<String>>,
    thread: Option<JoinHandle<()>>,
}

impl Drain {
    fn start(mut pipe: ChildStderr) -> Self {
        let text = Arc::new(Mutex::new(String::new()));
        let out = text.clone();
        let thread = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let piece = String::from_utf8_lossy(&buf[..n]);
                        let mut text = out.lock().unwrap_or_else(|e| e.into_inner());
                        text.push_str(&piece);
                        // Errors are short at `-loglevel error`; even so, keep
                        // the end rather than growing without bound.
                        if text.len() > 32 * 1024 {
                            let mut keep = text.len() - 24 * 1024;
                            while !text.is_char_boundary(keep) {
                                keep += 1;
                            }
                            text.drain(..keep);
                        }
                    }
                }
            }
        });
        Self {
            text,
            thread: Some(thread),
        }
    }

    fn peek(&self) -> String {
        self.text
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trim()
            .to_string()
    }

    fn finish(mut self) -> String {
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.peek()
    }
}

fn status_error(what: &str, status: std::process::ExitStatus, stderr: String) -> anyhow::Error {
    if stderr.is_empty() {
        anyhow::anyhow!("{what} ({status})")
    } else {
        anyhow::anyhow!("{what} ({status}): {stderr}")
    }
}

/// The probe: the clip as shown (rotation applied), and ffmpeg's own rate.
struct Probe {
    info: VideoInfo,
}

fn rational(raw: &str) -> Option<(u32, u32)> {
    let (n, d) = raw.split_once('/')?;
    let (n, d) = (n.parse::<u32>().ok()?, d.parse::<u32>().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

fn rotation(stream: &Value) -> i32 {
    if let Some(list) = stream.get("side_data_list").and_then(Value::as_array) {
        for data in list {
            if let Some(r) = data.get("rotation").and_then(number) {
                return r as i32;
            }
        }
    }
    stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(number)
        .unwrap_or(0.0) as i32
}

/// ffprobe's rotation is counter-clockwise; VideoInfo's is the clockwise
/// rotation the Windows reader applies. Only the quarter turns video files
/// carry are meaningful here.
fn clockwise_rotation(stream: &Value) -> Result<u32> {
    let ccw = rotation(stream).rem_euclid(360);
    let cw = (360 - ccw) % 360;
    if cw % 90 != 0 {
        bail!("unsupported video rotation ({ccw} degrees)");
    }
    Ok(cw as u32)
}

fn parse_probe(bytes: &[u8]) -> Result<Probe> {
    let root: Value = serde_json::from_slice(bytes).context("ffprobe's answer wasn't JSON")?;
    let stream = root
        .get("streams")
        .and_then(Value::as_array)
        .and_then(|s| s.first())
        .context("no video track")?;
    let stored_w = stream
        .get("width")
        .and_then(Value::as_u64)
        .context("no video width")?;
    let stored_h = stream
        .get("height")
        .and_then(Value::as_u64)
        .context("no video height")?;
    let stored_w = u32::try_from(stored_w).context("video width too large")?;
    let stored_h = u32::try_from(stored_h).context("video height too large")?;
    if stored_w == 0 || stored_h == 0 {
        bail!("bad video size ({stored_w} × {stored_h})");
    }
    let rotation = clockwise_rotation(stream)?;
    let (width, height) = if rotation % 180 == 90 {
        (stored_h, stored_w)
    } else {
        (stored_w, stored_h)
    };
    let rate = stream
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .and_then(rational)
        .or_else(|| {
            stream
                .get("r_frame_rate")
                .and_then(Value::as_str)
                .and_then(rational)
        })
        .context("no video frame rate")?;
    let fps = rate.0 as f64 / rate.1 as f64;
    let duration = root
        .get("format")
        .and_then(|f| f.get("duration"))
        .and_then(number)
        .or_else(|| stream.get("duration").and_then(number))
        .or_else(|| {
            stream
                .get("nb_frames")
                .and_then(number)
                .map(|frames| frames / fps.max(1.0))
        })
        .unwrap_or(0.0);
    let total_frames = VideoInfo::frames_for(duration, fps);
    Ok(Probe {
        info: VideoInfo {
            width,
            height,
            fps,
            fps_rational: rate,
            total_frames,
            duration,
            rotation,
        },
    })
}

fn probe(path: &Path) -> Result<Probe> {
    let out = Command::new(ffprobe())
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_streams",
            "-show_format",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .with_context(|| "ffprobe didn't start (install ffmpeg, or set NTSCRT_FFPROBE)")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(status_error(
            &format!("ffprobe couldn't open {}", path.display()),
            out.status,
            stderr,
        ));
    }
    parse_probe(&out.stdout)
}

struct Decode {
    child: Child,
    stdout: ChildStdout,
    stderr: Drain,
}

impl Decode {
    fn stop(self) {
        let mut child = self.child;
        let _ = child.kill();
        let _ = child.wait();
        let _ = self.stderr.finish();
    }

    fn finish(mut self) -> Result<()> {
        let status = self.child.wait().context("waiting for ffmpeg")?;
        let stderr = self.stderr.finish();
        if !status.success() {
            return Err(status_error(
                "ffmpeg couldn't decode the clip",
                status,
                stderr,
            ));
        }
        Ok(())
    }
}

/// The seek time ffmpeg is given, floored to microseconds. Frame times are
/// exact rationals (frame 1 of 29.97 is 33.366... ms); rounding one up would
/// put the seek after the frame's own timestamp, and accurate seeking would
/// start at the next frame instead.
fn seek_time(index: usize, rate: (u32, u32)) -> String {
    let (num, den) = rate;
    let micros = (index as u128) * (den as u128) * 1_000_000 / (num as u128);
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

/// Video decoded by a ffmpeg child, one constant-rate RGBA frame after
/// another. A jump starts ffmpeg again at the frame's own time; the seek is
/// input-accurate, and the fps filter keeps one output index for one frame's
/// place in time.
pub struct Reader {
    path: PathBuf,
    info: VideoInfo,
    decode: Option<Decode>,
    /// The index the next decoded frame stands for.
    next: Option<usize>,
    last: Option<Frame>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let Probe { info } = probe(path)?;
        let mut r = Self {
            path: path.to_path_buf(),
            info,
            decode: None,
            next: None,
            last: None,
        };
        r.start_decode(0)?;
        let first = r.read_next()?.context("the clip has no frames")?;
        r.last = Some(first);
        Ok(r)
    }

    pub fn info(&self) -> VideoInfo {
        self.info
    }

    fn start_decode(&mut self, index: usize) -> Result<()> {
        if let Some(d) = self.decode.take() {
            d.stop();
        }
        let (num, den) = self.info.fps_rational;
        let mut command = Command::new(ffmpeg());
        command
            .args(["-hide_banner", "-loglevel", "error", "-nostats"])
            .arg("-ss")
            .arg(seek_time(index, self.info.fps_rational))
            .arg("-autorotate")
            .arg("-i")
            .arg(&self.path)
            .arg("-map")
            .arg("0:v:0")
            .arg("-vf")
            .arg(format!("fps=fps={num}/{den}:round=near"))
            .arg("-f")
            .arg("rawvideo")
            .arg("-pix_fmt")
            .arg("rgba")
            .arg("-")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| "ffmpeg didn't start (install ffmpeg, or set NTSCRT_FFMPEG)")?;
        let stdout = child.stdout.take().context("ffmpeg's stdout didn't open")?;
        let stderr = Drain::start(child.stderr.take().context("ffmpeg's stderr didn't open")?);
        self.decode = Some(Decode {
            child,
            stdout,
            stderr,
        });
        self.next = Some(index);
        Ok(())
    }

    /// Exactly one frame, or false only when none of it arrived. A short
    /// frame is corrupt, not the end of the clip.
    fn read_frame_bytes(stdout: &mut ChildStdout, buf: &mut [u8]) -> Result<bool> {
        let mut at = 0;
        while at < buf.len() {
            match stdout.read(&mut buf[at..]) {
                Ok(0) if at == 0 => return Ok(false),
                Ok(0) => bail!("short video frame ({at} of {} bytes)", buf.len()),
                Ok(n) => at += n,
                Err(e) => return Err(e).context("reading ffmpeg's video frames"),
            }
        }
        Ok(true)
    }

    fn finish_decode(&mut self) -> Result<()> {
        if let Some(d) = self.decode.take() {
            d.finish()?;
        }
        self.next = None;
        Ok(())
    }

    fn read_next(&mut self) -> Result<Option<Frame>> {
        if self.decode.is_none() {
            return Ok(None);
        }
        let len = self.info.width as usize * self.info.height as usize * 4;
        let mut rgba = vec![0u8; len];
        let have = {
            let decode = self.decode.as_mut().expect("decode");
            Self::read_frame_bytes(&mut decode.stdout, &mut rgba)?
        };
        if !have {
            self.finish_decode()?;
            return Ok(None);
        }
        let index = self.next.unwrap_or(0);
        self.next = Some(index + 1);
        Ok(Some(Frame {
            index,
            width: self.info.width,
            height: self.info.height,
            rgba,
        }))
    }

    pub fn frame(&mut self, index: usize) -> Result<Frame> {
        if let Some(last) = &self.last {
            if last.index == index {
                return Ok(last.clone());
            }
        }
        // A short way ahead, decoding on is cheaper than seeking back to a
        // keyframe and decoding forward from there (the Windows reader's rule).
        let ahead = self.next.is_some_and(|n| n <= index && index - n <= 12);
        if !ahead {
            self.start_decode(index)?;
        }
        loop {
            let Some(frame) = self.read_next()? else {
                self.next = None;
                return self.last.clone().context("the clip has no frames");
            };
            if frame.index < index {
                continue;
            }
            self.last = Some(frame.clone());
            return Ok(frame);
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(d) = self.decode.take() {
            d.stop();
        }
    }
}

struct Encode {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: Drain,
    path: PathBuf,
}

impl Encode {
    fn stop(self) {
        let mut child = self.child;
        drop(self.stdin);
        let _ = child.kill();
        let _ = child.wait();
        let _ = self.stderr.finish();
    }
}

/// An MP4 being written by ffmpeg: raw RGBA frames on stdin, H.264 or HEVC
/// in the file, with the source clip's sound as AAC when one is given.
pub struct Writer {
    inner: Option<Encode>,
    size: (u32, u32),
}

impl Writer {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        path: &Path,
        size: (u32, u32),
        fps: (u32, u32),
        codec: Codec,
        encoder: Encoder,
        bitrate: u32,
        audio_from: Option<&Path>,
        loops: usize,
    ) -> Result<Self> {
        let (w, h) = size;
        if w % 2 != 0 || h % 2 != 0 {
            bail!("video sizes must be even ({w} × {h})");
        }
        // The enum is Windows' choice between Media Foundation transforms.
        // ffmpeg's encoders here are its software ones either way.
        let _ = encoder;
        let (num, den) = if fps.0 > 0 && fps.1 > 0 { fps } else { (30, 1) };
        let codec_name = match codec {
            Codec::H264 => "libx264",
            Codec::Hevc => "libx265",
        };
        let mut command = Command::new(ffmpeg());
        command
            .args(["-hide_banner", "-loglevel", "error", "-nostats", "-y"])
            .args(["-f", "rawvideo", "-pix_fmt", "rgba"])
            .arg("-s")
            .arg(format!("{w}x{h}"))
            .arg("-r")
            .arg(format!("{num}/{den}"))
            .arg("-i")
            .arg("pipe:0");
        if let Some(audio) = audio_from {
            command
                .arg("-stream_loop")
                .arg(loops.max(1).saturating_sub(1).to_string())
                .arg("-i")
                .arg(audio);
        }
        command.arg("-map").arg("0:v:0");
        if audio_from.is_some() {
            command.arg("-map").arg("1:a:0?");
        }
        command
            .arg("-c:v")
            .arg(codec_name)
            .arg("-b:v")
            .arg(bitrate.to_string())
            .arg("-pix_fmt")
            .arg("yuv420p");
        if audio_from.is_some() {
            command.args(["-c:a", "aac", "-b:a", "192k"]);
        }
        command
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| "ffmpeg didn't start (install ffmpeg, or set NTSCRT_FFMPEG)")?;
        let stdin = child.stdin.take().context("ffmpeg's stdin didn't open")?;
        let stderr = Drain::start(child.stderr.take().context("ffmpeg's stderr didn't open")?);
        Ok(Self {
            inner: Some(Encode {
                child,
                stdin: Some(stdin),
                stderr,
                path: path.to_path_buf(),
            }),
            size,
        })
    }

    pub fn write(&mut self, rgba: &[u8]) -> Result<()> {
        let (w, h) = self.size;
        let len = w as usize * h as usize * 4;
        if rgba.len() != len {
            bail!("frame is {} bytes, expected {len}", rgba.len());
        }
        let inner = self
            .inner
            .as_mut()
            .context("the writer is already finished")?;
        let stdin = inner
            .stdin
            .as_mut()
            .context("the writer is already finished")?;
        use std::io::Write;
        stdin.write_all(rgba).map_err(|e| {
            let log = inner.stderr.peek();
            if log.is_empty() {
                anyhow::Error::new(e).context("writing video frames to ffmpeg")
            } else {
                anyhow::Error::new(e).context(format!("writing video frames to ffmpeg: {log}"))
            }
        })
    }

    pub fn finish(mut self) -> Result<()> {
        let mut inner = self
            .inner
            .take()
            .context("the writer is already finished")?;
        drop(inner.stdin.take());
        let status = inner.child.wait().context("waiting for ffmpeg")?;
        let stderr = inner.stderr.finish();
        if !status.success() {
            return Err(status_error(
                &format!("ffmpeg couldn't write {}", inner.path.display()),
                status,
                stderr,
            ));
        }
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            inner.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe_json() -> &'static [u8] {
        br#"{
            "streams": [{
                "width": 1112,
                "height": 834,
                "avg_frame_rate": "30000/1001",
                "r_frame_rate": "30000/1001",
                "duration": "4.004",
                "nb_frames": "120",
                "side_data_list": [{"side_data_type": "Display Matrix", "rotation": -90}]
            }],
            "format": {"duration": "4.004"}
        }"#
    }

    #[test]
    fn the_probe_reads_shape_rate_length_and_rotation() {
        let p = parse_probe(probe_json()).expect("probe");
        assert_eq!((p.info.width, p.info.height), (834, 1112));
        assert_eq!(p.info.fps_rational, (30000, 1001));
        assert_eq!(p.info.total_frames, 120);
        assert_eq!(p.info.rotation, 90);
    }

    #[test]
    fn the_probe_falls_back_and_rejects_bad_shape() {
        let no_rate = br#"{"streams":[{"width":2,"height":2,"avg_frame_rate":"0/0","r_frame_rate":"25/1","duration":"2"}],"format":{}}"#;
        assert_eq!(
            parse_probe(no_rate).expect("probe").info.fps_rational,
            (25, 1)
        );
        let no_video = br#"{"streams":[],"format":{}}"#;
        assert!(parse_probe(no_video).is_err());
        let bad_turn = br#"{"streams":[{"width":2,"height":2,"avg_frame_rate":"30/1","duration":"1","side_data_list":[{"rotation":45}]}],"format":{}}"#;
        assert!(parse_probe(bad_turn).is_err());
    }

    /// The frame index values ffmpeg's filter time base uses are exact at
    /// NTSC rates: frame 30 of 29.97 is a whole second in, not frame 29.
    #[test]
    fn frame_times_keep_their_rational_rate() {
        let p = parse_probe(probe_json()).expect("probe");
        assert!((p.info.seconds(30) - 1.001).abs() < 1e-9);
        assert_eq!(p.info.frame_at(1.001), 30);
    }

    #[test]
    fn seek_times_round_down_never_past_their_frame() {
        assert_eq!(seek_time(0, (30000, 1001)), "0.000000");
        assert_eq!(seek_time(1, (30000, 1001)), "0.033366");
        assert_eq!(seek_time(2, (30000, 1001)), "0.066733");
        assert_eq!(seek_time(30, (30000, 1001)), "1.001000");
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Self {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "ntscrt-ffmpeg-{name}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn have_tools() -> bool {
        Command::new(ffmpeg()).arg("-version").output().is_ok()
            && Command::new(ffprobe()).arg("-version").output().is_ok()
    }

    fn color(n: usize) -> [u8; 4] {
        [(n * 10) as u8, (250 - n * 5) as u8, 7, 255]
    }

    fn first_pixel(frame: &Frame) -> [u8; 4] {
        [frame.rgba[0], frame.rgba[1], frame.rgba[2], frame.rgba[3]]
    }

    /// A lossless Matroska whose frames are solid colors, so a decoded pixel
    /// names the frame it came from.
    fn color_clip(dir: &Path, frames: usize) -> PathBuf {
        let (w, h) = (8, 8);
        let mut bytes = Vec::new();
        for n in 0..frames {
            let px = color(n);
            for _ in 0..w * h {
                bytes.extend_from_slice(&px);
            }
        }
        let raw = dir.join("frames.rgba");
        std::fs::write(&raw, bytes).expect("raw frames");
        let out = dir.join("colors.mkv");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &format!("{w}x{h}"),
                "-r",
                "30/1",
                "-i",
            ])
            .arg(&raw)
            .args(["-c:v", "rawvideo", "-y"])
            .arg(&out)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        out
    }

    #[test]
    fn ffmpeg_frames_decode_in_order_and_after_jumps() {
        if !have_tools() {
            eprintln!("ffmpeg not found: skipped");
            return;
        }
        let temp = Temp::new("decode");
        let clip = color_clip(&temp.0, 18);
        let mut reader = Reader::open(&clip).expect("open");
        assert_eq!((reader.info.width, reader.info.height), (8, 8));
        assert_eq!(reader.info.total_frames, 18);
        for n in [0, 1, 2, 10, 11] {
            let frame = reader.frame(n).expect("frame");
            assert_eq!(frame.index, n);
            assert_eq!(first_pixel(&frame), color(n), "frame {n}");
        }
        // Backwards and forwards both come back to the frame asked for.
        for n in [4, 17, 3, 9] {
            let frame = reader.frame(n).expect("frame");
            assert_eq!(first_pixel(&frame), color(n), "frame {n}");
        }
        // The public reader holds a request past the end to the last frame.
        let mut public = crate::VideoReader::open(&clip).expect("open");
        assert_eq!(public.frame(999).expect("held").index, 17);
    }

    fn sound_clip(dir: &Path) -> PathBuf {
        let out = dir.join("sound.mkv");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=red:size=16x16:rate=30:duration=0.4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=0.4",
                "-c:v",
                "ffv1",
                "-c:a",
                "pcm_s16le",
                "-shortest",
                "-y",
            ])
            .arg(&out)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        out
    }

    /// An H.264 clip with B-frames at 29.97 fps: seeking lands on the frame
    /// whose exact rational time was asked for, not one place early or late.
    fn gray_h264_clip(dir: &Path, frames: usize) -> PathBuf {
        let (w, h) = (16, 16);
        let mut bytes = Vec::new();
        for n in 0..frames {
            let v = (n * 5) as u8;
            for _ in 0..w * h {
                bytes.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let raw = dir.join("gray.rgba");
        std::fs::write(&raw, bytes).expect("raw frames");
        let out = dir.join("gray.mp4");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &format!("{w}x{h}"),
                "-r",
                "30000/1001",
                "-i",
            ])
            .arg(&raw)
            .args([
                "-c:v", "libx264", "-qp", "0", "-g", "12", "-bf", "2", "-pix_fmt", "yuv420p", "-y",
            ])
            .arg(&out)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        out
    }

    #[test]
    fn fractional_rate_frames_keep_their_index_through_compressed_seeks() {
        if !have_tools() {
            eprintln!("ffmpeg not found: skipped");
            return;
        }
        let temp = Temp::new("fractional");
        let clip = gray_h264_clip(&temp.0, 36);
        let mut reader = Reader::open(&clip).expect("open");
        assert_eq!(reader.info.fps_rational, (30000, 1001));
        assert_eq!(reader.info.total_frames, 36);
        for n in [0, 1, 12, 30, 35, 4, 29] {
            let frame = reader.frame(n).expect("frame");
            let want = (n * 5) as u8;
            assert!(
                frame.rgba[0].abs_diff(want) <= 2,
                "frame {n}: got {}, want {want}",
                frame.rgba[0]
            );
        }

        // A track whose timestamps start later still numbers its first frame
        // zero (MP4s with B-frames and edit lists do this in the wild).
        let shifted = temp.0.join("shifted.mp4");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-itsoffset",
                "2.5",
                "-i",
            ])
            .arg(&clip)
            .args(["-c", "copy", "-y"])
            .arg(&shifted)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        let mut shifted = Reader::open(&shifted).expect("shifted");
        assert_eq!(shifted.info.total_frames, 36);
        let frame = shifted.frame(30).expect("shifted frame");
        assert!(frame.rgba[0].abs_diff(150) <= 2);
    }

    /// A 16 × 8 clip, red on the left and blue on the right, with a display
    /// matrix turning it counter-clockwise. Upright it is 8 × 16, blue over
    /// red.
    fn rotated_clip(dir: &Path) -> PathBuf {
        let (w, h) = (16, 8);
        let mut bytes = Vec::new();
        for _y in 0..h {
            for x in 0..w {
                bytes.extend_from_slice(if x < w / 2 {
                    &[255, 0, 0, 255]
                } else {
                    &[0, 0, 255, 255]
                });
            }
        }
        let raw = dir.join("upright.rgba");
        std::fs::write(&raw, bytes).expect("raw frame");
        let base = dir.join("upright.mp4");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "-s",
                &format!("{w}x{h}"),
                "-r",
                "30/1",
                "-i",
            ])
            .arg(&raw)
            .args(["-c:v", "libx264", "-qp", "0", "-pix_fmt", "yuv444p", "-y"])
            .arg(&base)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        let rotated = dir.join("rotated.mp4");
        let status = Command::new(ffmpeg())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-display_rotation",
                "90",
                "-i",
            ])
            .arg(&base)
            .args(["-c", "copy", "-y"])
            .arg(&rotated)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        rotated
    }

    fn pixel(frame: &Frame, x: usize, y: usize) -> [u8; 4] {
        let at = (y * frame.width as usize + x) * 4;
        [
            frame.rgba[at],
            frame.rgba[at + 1],
            frame.rgba[at + 2],
            frame.rgba[at + 3],
        ]
    }

    #[test]
    fn a_turned_clip_comes_out_upright() {
        if !have_tools() {
            eprintln!("ffmpeg not found: skipped");
            return;
        }
        let temp = Temp::new("rotation");
        let clip = rotated_clip(&temp.0);
        let mut reader = Reader::open(&clip).expect("open");
        assert_eq!((reader.info.width, reader.info.height), (8, 16));
        assert_eq!(reader.info.rotation, 270);
        let frame = reader.frame(0).expect("frame");
        assert_eq!((frame.width, frame.height), (8, 16));
        assert!(pixel(&frame, 4, 1)[2] > 200, "blue on top");
        assert!(pixel(&frame, 4, 14)[0] > 200, "red below");
    }

    #[test]
    fn ffmpeg_writes_an_mp4_and_carries_the_clips_sound() {
        if !have_tools() {
            eprintln!("ffmpeg not found: skipped");
            return;
        }
        let temp = Temp::new("encode");
        let source = sound_clip(&temp.0);
        let out = temp.0.join("out.mp4");
        let mut writer = Writer::create(
            &out,
            (16, 16),
            (30000, 1001),
            Codec::H264,
            Encoder::Software,
            2_000_000,
            Some(&source),
            2,
        )
        .expect("writer");
        // Thirty frames are a second of video; the sound loops only to 0.8
        // seconds. The shorter sound must not cut the picture off.
        for n in 0..30 {
            let v = (n * 8) as u8;
            writer
                .write(&[v, v, v, 255].repeat(16 * 16))
                .expect("frame");
        }
        writer.finish().expect("finish");

        let mut reader = Reader::open(&out).expect("read back");
        assert_eq!((reader.info.width, reader.info.height), (16, 16));
        assert_eq!(reader.info.fps_rational, (30000, 1001));
        assert_eq!(reader.info.total_frames, 30);
        let frame = reader.frame(25).expect("frame 25");
        assert!(
            frame.rgba[0].abs_diff(200) <= 4,
            "lossy frame 25 is still its gray"
        );
        let probe = Command::new(ffprobe())
            .args(["-v", "error", "-show_streams", "-of", "json"])
            .arg(&out)
            .output()
            .expect("ffprobe");
        assert!(probe.status.success());
        let json: Value = serde_json::from_slice(&probe.stdout).expect("json");
        let streams = json
            .get("streams")
            .and_then(Value::as_array)
            .expect("streams");
        let audio = streams
            .iter()
            .find(|s| s.get("codec_type").and_then(Value::as_str) == Some("audio"))
            .expect("the sound came along");
        let audio_duration = audio.get("duration").and_then(number).unwrap_or(0.0);
        assert!(
            audio_duration > 0.7,
            "the 0.4-second sound looped: {audio_duration}"
        );
    }
}
