//! Video in and out off Windows, through the `ffmpeg` and `ffprobe` programs
//! on the PATH. Same numbering as mf.rs: frame n shows at n × the frame length.

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use anyhow::{bail, ensure, Context, Result};

use crate::{Codec, Frame, VideoInfo};

fn probe(path: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("ffprobe").args(["-v", "error"]).args(args).arg("-i").arg(path).output().context("couldn't run ffprobe (is ffmpeg installed?)")?;
    ensure!(out.status.success(), "ffprobe: {}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn ratio(s: &str) -> Option<(u32, u32)> {
    let (n, d) = s.split_once('/')?;
    let (n, d) = (n.parse().ok()?, d.parse().ok()?);
    (n > 0 && d > 0).then_some((n, d))
}

struct Decode {
    child: Child,
    out: ChildStdout,
    next: usize,
}

impl Drop for Decode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub struct Reader {
    path: std::path::PathBuf,
    info: VideoInfo,
    decode: Option<Decode>,
    last: Option<Frame>,
}

impl Reader {
    pub fn open(path: &Path) -> Result<Self> {
        let text = probe(path, &["-select_streams", "v:0", "-show_entries", "stream=width,height,avg_frame_rate,r_frame_rate,duration:stream_side_data=rotation:format=duration", "-of", "default=noprint_wrappers=1"])?;
        let all = |key: &str| text.lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| *k == key).map(|(_, v)| v.to_string()).collect::<Vec<_>>();
        let first = |key: &str| all(key).into_iter().next();
        let mut width: u32 = first("width").and_then(|v| v.parse().ok()).context("no video in this file")?;
        let mut height: u32 = first("height").and_then(|v| v.parse().ok()).context("no video in this file")?;
        // ffmpeg turns the frames upright itself; only the size needs to follow.
        let turn = first("rotation").and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        if (turn.round() as i64).rem_euclid(180) == 90 {
            std::mem::swap(&mut width, &mut height);
        }
        let fps_rational = first("avg_frame_rate").and_then(|v| ratio(&v)).or_else(|| first("r_frame_rate").and_then(|v| ratio(&v))).unwrap_or((30, 1));
        let fps = fps_rational.0 as f64 / fps_rational.1 as f64;
        let duration = all("duration").iter().find_map(|v| v.parse::<f64>().ok()).context("the clip doesn't say how long it is")?;
        let info = VideoInfo { width, height, fps, fps_rational, total_frames: VideoInfo::frames_for(duration, fps), duration, rotation: 0 };
        Ok(Self { path: path.to_path_buf(), info, decode: None, last: None })
    }

    pub fn info(&self) -> VideoInfo {
        self.info
    }

    fn start(&self, index: usize) -> Result<Decode> {
        let mut c = Command::new("ffmpeg");
        c.args(["-v", "error", "-nostdin"]);
        if index > 0 {
            // A little before the frame, so its own timestamp is included.
            c.arg("-ss").arg(format!("{:.6}", (index as f64 - 0.25) * self.info.frame_seconds()));
        }
        let (n, d) = self.info.fps_rational;
        let filter = format!("fps={n}/{d}:start_time=0,scale={}:{}:flags=bicubic+accurate_rnd+full_chroma_int,format=rgba", self.info.width, self.info.height);
        c.arg("-i").arg(&self.path).args(["-map", "0:v:0", "-vf", &filter, "-f", "rawvideo", "-"]);
        let mut child = c.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().context("couldn't run ffmpeg")?;
        let out = child.stdout.take().context("ffmpeg has no output")?;
        Ok(Decode { child, out, next: index })
    }

    pub fn frame(&mut self, index: usize) -> Result<Frame> {
        if let Some(f) = self.last.as_ref().filter(|f| f.index == index) {
            return Ok(f.clone());
        }
        // Read on through short gaps; anything else seeks.
        if !self.decode.as_ref().is_some_and(|d| index >= d.next && index - d.next < 30) {
            self.decode = Some(self.start(index)?);
        }
        let (width, height) = (self.info.width, self.info.height);
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        let d = self.decode.as_mut().unwrap();
        while d.next <= index {
            match d.out.read_exact(&mut rgba) {
                Ok(()) => {
                    d.next += 1;
                    self.last = Some(Frame { index: d.next - 1, width, height, rgba: rgba.clone() });
                }
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    // The picture track may end a frame or so before the
                    // clip's stated length: hold its last frame.
                    self.decode = None;
                    match &self.last {
                        Some(f) if f.index < index && index - f.index <= 3 => return Ok(Frame { index, ..f.clone() }),
                        _ if index > 0 && index + 3 >= self.info.total_frames => {
                            let f = self.frame(index - 1)?;
                            return Ok(Frame { index, ..f });
                        }
                        _ => bail!("couldn't decode frame {index}"),
                    }
                }
                Err(e) => return Err(e).context("reading from ffmpeg"),
            }
        }
        self.last.clone().context("no frame decoded")
    }
}

pub struct Writer {
    child: Child,
    input: Option<ChildStdin>,
    frame_bytes: usize,
}

impl Writer {
    pub fn create(path: &Path, size: (u32, u32), fps: (u32, u32), codec: Codec, bitrate: u32, audio_from: Option<&Path>, loops: usize) -> Result<Self> {
        let audio = match audio_from {
            Some(p) if !probe(p, &["-select_streams", "a:0", "-show_entries", "stream=index", "-of", "csv=p=0"])?.trim().is_empty() => Some(p),
            _ => None,
        };
        let mut c = Command::new("ffmpeg");
        c.args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgba", "-s", &format!("{}x{}", size.0, size.1), "-r", &format!("{}/{}", fps.0, fps.1), "-i", "-"]);
        if let Some(p) = audio {
            c.args(["-stream_loop", &loops.saturating_sub(1).to_string()]).arg("-i").arg(p);
            // Silence past the sound's end, and the picture decides the length.
            c.args(["-map", "0:v", "-map", "1:a:0", "-af", "apad", "-shortest", "-c:a", "aac", "-b:a", "192k"]);
        }
        c.args(["-vf", "scale=out_color_matrix=bt709:out_range=tv:flags=bicubic+accurate_rnd+full_chroma_int,format=yuv420p"]);
        c.args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-color_range", "tv"]);
        match codec {
            Codec::H264 => c.args(["-c:v", "libx264", "-preset", "medium"]),
            Codec::Hevc => c.args(["-c:v", "libx265", "-preset", "medium", "-tag:v", "hvc1", "-x265-params", "log-level=error"]),
        };
        c.args(["-b:v", &bitrate.to_string(), "-movflags", "+faststart", "-f", "mp4"]).arg(path);
        let mut child = c.stdin(Stdio::piped()).stdout(Stdio::null()).spawn().context("couldn't run ffmpeg")?;
        let input = child.stdin.take();
        Ok(Self { child, input, frame_bytes: size.0 as usize * size.1 as usize * 4 })
    }

    pub fn write(&mut self, rgba: &[u8]) -> Result<()> {
        ensure!(rgba.len() == self.frame_bytes, "a frame of the wrong size");
        self.input.as_mut().context("already finished")?.write_all(rgba).context("ffmpeg stopped taking frames")
    }

    pub fn finish(mut self) -> Result<()> {
        drop(self.input.take());
        let status = self.child.wait()?;
        ensure!(status.success(), "ffmpeg failed to write the video ({status})");
        Ok(())
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Dropped without finish (a cancelled export): don't leave it running.
        if self.input.take().is_some() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
