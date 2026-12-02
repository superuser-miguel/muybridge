//! The engine behind Muybridge: everything about *what ffmpeg gets asked to
//! do*, with no GTK anywhere in sight. Never add a UI dependency to this crate
//! — the whole point is that the command contract is testable on its own.
//!
//! The app builds exactly one kind of command line, the one the project was
//! started from:
//!
//! ```text
//! ffmpeg -i INPUT -vf fps=9.99 OUTDIR/NAME_%04d.png
//! ffmpeg -ss 00:17:11.448 -to 00:38:54.374 -i INPUT -vf fps=3.33 OUTDIR/NAME_%04d_test.png
//! ```
//!
//! How often a frame is taken is a [`Rate`]: so many per second (the two lines
//! above), one every so many seconds (`-vf fps=1/N`), or every frame the video
//! has (`-fps_mode passthrough`, and no `fps` filter at all).
//!
//! [`Job::build_argv`] is the single source of truth for it. Two flags are
//! added that a GUI cannot do without: `-nostdin` (so ffmpeg never blocks
//! waiting on a terminal that isn't there) and `-progress pipe:1 -nostats`
//! (machine-readable progress instead of the redrawing status line). Overwrite
//! is always stated explicitly as `-y` or `-n`, because the interactive
//! "File exists. Overwrite?" prompt would hang the app forever.
//!
//! One other command exists, and only one: [`preview::thumbnail_argv`], which
//! reads a single frame back on stdout so the range can be picked by eye
//! instead of typed. It writes nothing and is built from the same `-ss`-before
//! `-i` seek as the real job, so what the preview shows is what an extraction
//! starting there would produce.
//!
//! Commands are spawned as an argv vector, never as a shell string, so a
//! filename with a space, a quote or a `$` in it is just a filename.

pub mod preview;
pub mod probe;
pub mod progress;
pub mod timecode;

pub use preview::{thumbnail_argv, tile_times, Scale};
pub use probe::{count_frames_argv, parse_probe, probe_argv, Probe};
pub use progress::{Event, Progress, StreamParser};
pub use timecode::{field_at_cursor, step_at_cursor, Field, Timecode, TimecodeError};

use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};

/// Output image format. PNG is lossless and the default; JPEG is there for
/// when a few thousand frames of PNG is more disk than the job is worth.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Format {
    #[default]
    Png,
    Jpeg,
}

impl Format {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Png => "PNG",
            Self::Jpeg => "JPEG",
        }
    }

    /// Whether the quality setting applies (ffmpeg's `-q:v`).
    pub fn is_lossy(self) -> bool {
        matches!(self, Self::Jpeg)
    }

    /// Bytes per pixel of a written frame, for the size estimate. Measured on
    /// real phone and camera video (PLAN §8): PNG ran from 0.2 to 2.2 depending
    /// on the content, JPEG at `-q:v 3` about an eighth of the PNG. The figures
    /// lean high on purpose, because the estimate exists to warn about a full
    /// disk. `quality` is ffmpeg's `-q:v`, 2 best to 31 worst.
    pub fn bytes_per_pixel(self, quality: u8) -> f64 {
        match self {
            Self::Png => PNG_BYTES_PER_PIXEL,
            Self::Jpeg => JPEG_BYTES_PER_PIXEL_Q2 * 2.0 / f64::from(quality.clamp(2, 31)),
        }
    }

    /// Index order used by the format combo row in the UI.
    pub fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Jpeg,
            _ => Self::Png,
        }
    }

    pub fn index(self) -> u32 {
        match self {
            Self::Png => 0,
            Self::Jpeg => 1,
        }
    }
}

/// How often a frame is taken from the video.
///
/// The three are the three ways the job gets described out loud: "ten a
/// second", "one every five seconds", "all of them".
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rate {
    /// So many frames per second of video: `-vf fps=RATE`.
    PerSecond(f64),
    /// One frame every so many seconds: `-vf fps=1/SECONDS`. The same filter,
    /// spelled the way the job is thought about, and exact where a typed
    /// reciprocal (0.333…) would not be.
    EverySeconds(f64),
    /// Every decoded frame, each exactly once: `-fps_mode passthrough` and
    /// **no** `fps` filter. This is not `fps=<source rate>`: on variable frame
    /// rate video a fixed fps re-times the stream, duplicating some frames and
    /// dropping others, and without passthrough the image2 muxer does the same.
    EveryFrame,
}

impl Rate {
    /// Frames per second of video this takes, where that is a fixed number.
    /// None for [`Rate::EveryFrame`], which follows the source.
    pub fn per_second(self) -> Option<f64> {
        match self {
            Self::PerSecond(fps) => Some(fps),
            Self::EverySeconds(seconds) => Some(1.0 / seconds),
            Self::EveryFrame => None,
        }
    }

    /// The `fps=` filter value, or None when no filter is used.
    fn filter(self) -> Option<String> {
        match self {
            Self::PerSecond(fps) => Some(format!("fps={}", format_number(fps))),
            Self::EverySeconds(seconds) => Some(format!("fps=1/{}", format_number(seconds))),
            Self::EveryFrame => None,
        }
    }
}

/// Counter width that every-frame jobs start from. Four digits run out at
/// 9999, which is under three minutes of 60 fps video.
pub const EVERY_FRAME_DIGITS: u8 = 5;

/// Estimated output size past which the UI asks before starting.
pub const LARGE_OUTPUT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

const PNG_BYTES_PER_PIXEL: f64 = 1.0;
const JPEG_BYTES_PER_PIXEL_Q2: f64 = 0.18;

/// A byte count the way a person reads it: `850 MB`, `2.4 GB`.
pub fn format_size(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.1} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.0} MB", bytes / MB)
    } else {
        "under 1 MB".to_string()
    }
}

/// One configured extraction.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub input: PathBuf,
    /// Trim start. Placed *before* `-i` so ffmpeg seeks the input rather than
    /// decoding-and-discarding everything up to that point.
    pub start: Option<Timecode>,
    /// Trim end, an absolute position in the source (not a duration).
    pub end: Option<Timecode>,
    /// How often a frame is taken.
    pub rate: Rate,
    pub output_dir: PathBuf,
    /// Base name for the written frames, before the counter.
    pub stem: String,
    /// Optional tail after the counter: `NAME_0001_test.png`.
    pub suffix: String,
    /// Counter width: 4 gives `%04d`.
    pub digits: u8,
    pub format: Format,
    /// ffmpeg `-q:v` for lossy formats: 2 is best, 31 is smallest.
    pub quality: u8,
    pub overwrite: bool,
}

impl Job {
    /// A job with the defaults the UI starts from.
    pub fn new(input: impl Into<PathBuf>, output_dir: impl Into<PathBuf>) -> Self {
        let input = input.into();
        let stem = input
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self {
            input,
            start: None,
            end: None,
            rate: Rate::PerSecond(3.33),
            output_dir: output_dir.into(),
            stem,
            suffix: String::new(),
            digits: 4,
            format: Format::Png,
            quality: 3,
            overwrite: true,
        }
    }

    /// The filename ffmpeg is given, counter token included: `NAME_%04d.png`.
    pub fn file_pattern(&self) -> OsString {
        let mut name = OsString::from(&self.stem);
        name.push(format!("_%0{}d", self.digits));
        name.push(&self.suffix);
        name.push(".");
        name.push(self.format.extension());
        name
    }

    /// Full output path pattern handed to ffmpeg.
    pub fn output_pattern(&self) -> PathBuf {
        self.output_dir.join(self.file_pattern())
    }

    /// What the first written frame will be called — for showing the user
    /// before anything runs.
    pub fn example_filename(&self) -> String {
        format!(
            "{}_{:0width$}{}.{}",
            self.stem,
            1,
            self.suffix,
            self.format.extension(),
            width = self.digits as usize,
        )
    }

    /// The one and only ffmpeg command line.
    pub fn build_argv(&self) -> Vec<OsString> {
        let mut argv: Vec<OsString> = Vec::new();
        let mut push = |s: &str| argv.push(OsString::from(s));

        push("-hide_banner");
        push("-nostdin");
        push(if self.overwrite { "-y" } else { "-n" });

        // Input options: seeking before -i is the fast path, and -to is then
        // an absolute position in the source, matching the reference command.
        if let Some(start) = self.start {
            push("-ss");
            push(&start.format());
        }
        if let Some(end) = self.end {
            push("-to");
            push(&end.format());
        }

        argv.push(OsString::from("-i"));
        argv.push(self.input.as_os_str().to_os_string());

        match self.rate.filter() {
            Some(filter) => {
                argv.push(OsString::from("-vf"));
                argv.push(OsString::from(filter));
            }
            // Every frame: no filter, and tell the muxer not to re-time
            // anything either.
            None => {
                argv.push(OsString::from("-fps_mode"));
                argv.push(OsString::from("passthrough"));
            }
        }

        if self.format.is_lossy() {
            argv.push(OsString::from("-q:v"));
            argv.push(OsString::from(self.quality.to_string()));
        }

        // Machine-readable progress on stdout instead of the redrawing
        // terminal status line; see the progress module.
        argv.push(OsString::from("-progress"));
        argv.push(OsString::from("pipe:1"));
        argv.push(OsString::from("-nostats"));

        argv.push(self.output_pattern().into_os_string());
        argv
    }

    /// `ffprobe` arguments for this job's input.
    pub fn probe_argv(&self) -> Vec<OsString> {
        probe_argv(&self.input)
    }

    /// Length of the selected span in seconds, given the video's full duration
    /// (which may be unknown). None when it cannot be worked out.
    pub fn range_seconds(&self, total_duration: Option<f64>) -> Option<f64> {
        let start = self.start.map(Timecode::seconds).unwrap_or(0.0);
        let end = self
            .end
            .map(Timecode::seconds)
            .or(total_duration)
            .filter(|e| *e > 0.0)?;
        let span = end - start;
        (span > 0.0).then_some(span)
    }

    /// Roughly how many frames this will write, given what ffprobe said about
    /// the video. Approximate by nature: the exact count depends on where the
    /// source's frames actually fall.
    pub fn estimated_frames(&self, probe: &Probe) -> Option<u64> {
        let frames = match self.rate.per_second() {
            Some(fps) => self.range_seconds(probe.duration)? * fps,
            None => {
                // Every frame of the whole video: the container's own count,
                // when it has one, is exact where duration × rate is not.
                if self.start.is_none() && self.end.is_none() {
                    if let Some(count) = probe.frame_count {
                        return Some(count);
                    }
                }
                // A range: prefer the true average (count ÷ duration) over
                // the container's stated rate, which on variable frame rate
                // video can be far off.
                let rate = match (probe.frame_count, probe.duration) {
                    (Some(count), Some(duration)) => count as f64 / duration,
                    _ => probe.frame_rate?,
                };
                self.range_seconds(probe.duration)? * rate
            }
        };
        let frames = frames.round();
        (frames >= 1.0).then_some(frames as u64)
    }

    /// Roughly how much disk `frames` frames will take. A guide for "is this
    /// megabytes or gigabytes", not a promise: image size swings several-fold
    /// with the content. None when the frame size is unknown.
    pub fn estimated_bytes(&self, frames: u64, probe: &Probe) -> Option<u64> {
        let pixels = f64::from(probe.width?) * f64::from(probe.height?);
        let per_frame = pixels * self.format.bytes_per_pixel(self.quality);
        Some((per_frame * frames as f64) as u64)
    }

    /// Whether `frames` frames fit the counter. Past it ffmpeg keeps writing,
    /// but the names grow a digit and no longer sort in order.
    pub fn counter_fits(&self, frames: u64) -> bool {
        frames < 10u64.pow(u32::from(self.digits))
    }

    /// Catch what would otherwise become a confusing ffmpeg error, or worse, a
    /// command that silently does the wrong thing.
    pub fn validate(&self) -> Result<(), JobError> {
        if self.input.as_os_str().is_empty() {
            return Err(JobError::NoInput);
        }
        if self.output_dir.as_os_str().is_empty() {
            return Err(JobError::NoOutputDir);
        }
        if self.stem.trim().is_empty() {
            return Err(JobError::EmptyName);
        }
        // A '%' in the name would be read by ffmpeg as another counter token.
        if self.stem.contains('%') || self.suffix.contains('%') {
            return Err(JobError::PercentInName);
        }
        if self.stem.contains('/') || self.suffix.contains('/') {
            return Err(JobError::SlashInName);
        }
        match self.rate {
            Rate::PerSecond(fps) if !fps.is_finite() || fps <= 0.0 => {
                return Err(JobError::BadFps);
            }
            Rate::EverySeconds(seconds) if !seconds.is_finite() || seconds <= 0.0 => {
                return Err(JobError::BadInterval);
            }
            _ => {}
        }
        if self.digits == 0 || self.digits > 9 {
            return Err(JobError::BadDigits);
        }
        if let (Some(start), Some(end)) = (self.start, self.end) {
            if end.seconds() <= start.seconds() {
                return Err(JobError::RangeInverted);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobError {
    NoInput,
    NoOutputDir,
    EmptyName,
    PercentInName,
    SlashInName,
    BadFps,
    BadInterval,
    BadDigits,
    RangeInverted,
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            Self::NoInput => "Choose a video first",
            Self::NoOutputDir => "Choose an output folder",
            Self::EmptyName => "Give the frames a name",
            Self::PercentInName => "The name cannot contain “%” — ffmpeg reads it as a counter",
            Self::SlashInName => "The name cannot contain “/”",
            Self::BadFps => "Frames per second must be greater than zero",
            Self::BadInterval => "Seconds between frames must be greater than zero",
            Self::BadDigits => "Counter digits must be between 1 and 9",
            Self::RangeInverted => "The end time must come after the start time",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for JobError {}

/// Format a float the way a person would write it: `9.99`, `3.33`, `30`, not
/// `9.9900000000000002`. Used for the `fps=` filter value, where the string is
/// part of the command contract.
pub fn format_number(value: f64) -> String {
    let mut s = format!("{value:.6}");
    if s.contains('.') {
        s = s.trim_end_matches('0').trim_end_matches('.').to_string();
    }
    s
}

/// Display form of a command line, for logs and the “what will run” tooltip.
/// Not a shell string — arguments are quoted only so they read clearly.
pub fn argv_display(program: &str, argv: &[OsString]) -> String {
    let mut out = String::from(program);
    for arg in argv {
        let text = arg.to_string_lossy();
        out.push(' ');
        if text.contains(' ') || text.contains('\'') {
            out.push_str(&format!("\"{text}\""));
        } else {
            out.push_str(&text);
        }
    }
    out
}

/// Convenience for callers that need the input path's stem as a default name.
pub fn default_stem(input: &Path) -> String {
    input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_strs(argv: &[OsString]) -> Vec<&str> {
        argv.iter().map(|a| a.to_str().unwrap()).collect()
    }

    /// The first reference command:
    /// `ffmpeg -i .../3454287235535885570.mp4 -vf fps=9.99 .../3454287235535885570_%04d.png`
    #[test]
    fn reproduces_the_whole_video_reference_command() {
        let mut job = Job::new(
            "/home/definitive_group/Pictures/Instagram/__nadiag/3454287235535885570.mp4",
            "/home/definitive_group/Pictures/VlcSnapshots",
        );
        job.rate = Rate::PerSecond(9.99);

        assert_eq!(
            as_strs(&job.build_argv()),
            [
                "-hide_banner",
                "-nostdin",
                "-y",
                "-i",
                "/home/definitive_group/Pictures/Instagram/__nadiag/3454287235535885570.mp4",
                "-vf",
                "fps=9.99",
                "-progress",
                "pipe:1",
                "-nostats",
                "/home/definitive_group/Pictures/VlcSnapshots/3454287235535885570_%04d.png",
            ]
        );
    }

    /// The second reference command, trimmed and suffixed:
    /// `ffmpeg -ss 00:17:11.448 -to 00:38:54.374 -i … -vf fps=3.33 …_%04d_test.png`
    #[test]
    fn reproduces_the_trimmed_reference_command() {
        let mut job = Job::new(
            "/home/definitive_group/Pictures/Instagram/veradijkmansofficial/3676914608518943927.mp4",
            "/home/definitive_group/Pictures/VlcSnapshots",
        );
        job.start = Some(Timecode::parse("00:17:11.448").unwrap());
        job.end = Some(Timecode::parse("00:38:54.374").unwrap());
        job.rate = Rate::PerSecond(3.33);
        job.suffix = "_test".to_string();

        let built = job.build_argv();
        assert_eq!(
            as_strs(&built),
            [
                "-hide_banner",
                "-nostdin",
                "-y",
                "-ss",
                "00:17:11.448",
                "-to",
                "00:38:54.374",
                "-i",
                "/home/definitive_group/Pictures/Instagram/veradijkmansofficial/3676914608518943927.mp4",
                "-vf",
                "fps=3.33",
                "-progress",
                "pipe:1",
                "-nostats",
                "/home/definitive_group/Pictures/VlcSnapshots/3676914608518943927_%04d_test.png",
            ]
        );
    }

    /// Seeking must stay in front of `-i`: after it, ffmpeg decodes and throws
    /// away everything before the start instead of seeking to it.
    #[test]
    fn seek_options_precede_the_input() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.start = Some(Timecode::from_seconds(10.0));
        job.end = Some(Timecode::from_seconds(20.0));
        let built = job.build_argv();
        let argv = as_strs(&built);
        let i = argv.iter().position(|a| *a == "-i").unwrap();
        assert!(argv.iter().position(|a| *a == "-ss").unwrap() < i);
        assert!(argv.iter().position(|a| *a == "-to").unwrap() < i);
    }

    #[test]
    fn overwrite_is_always_explicit_so_ffmpeg_never_prompts() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        assert!(as_strs(&job.build_argv()).contains(&"-y"));
        job.overwrite = false;
        let built = job.build_argv();
        let argv = as_strs(&built);
        assert!(argv.contains(&"-n"));
        assert!(!argv.contains(&"-y"));
    }

    #[test]
    fn quality_only_applies_to_lossy_formats() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        assert!(!as_strs(&job.build_argv()).contains(&"-q:v"));

        job.format = Format::Jpeg;
        job.quality = 5;
        let built = job.build_argv();
        let argv = as_strs(&built);
        let q = argv.iter().position(|a| *a == "-q:v").unwrap();
        assert_eq!(argv[q + 1], "5");
        assert!(argv.last().unwrap().ends_with("_%04d.jpg"));
    }

    #[test]
    fn digits_set_the_counter_width() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.digits = 6;
        assert_eq!(job.file_pattern().to_str().unwrap(), "clip_%06d.png");
        assert_eq!(job.example_filename(), "clip_000001.png");
    }

    #[test]
    fn stem_defaults_to_the_video_name() {
        let job = Job::new("/v/3454287235535885570.mp4", "/out");
        assert_eq!(job.stem, "3454287235535885570");
        assert_eq!(job.example_filename(), "3454287235535885570_0001.png");
    }

    #[test]
    fn paths_with_spaces_stay_single_argv_entries() {
        let job = Job::new("/v/my clip 'one'.mp4", "/out dir");
        let argv = job.build_argv();
        assert!(argv.iter().any(|a| a == "/v/my clip 'one'.mp4"));
        assert!(argv.iter().any(|a| a == "/out dir/my clip 'one'_%04d.png"));
    }

    #[test]
    fn estimates_frames_from_the_selected_span() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.rate = Rate::PerSecond(3.33);
        let probe = Probe {
            duration: Some(1303.448),
            ..Probe::default()
        };
        let unknown = Probe::default();
        // Whole video: 1303.448s at 3.33 fps.
        assert_eq!(job.estimated_frames(&probe), Some(4340));
        // Trimmed: the reference command's 21m43s span.
        job.start = Some(Timecode::parse("00:17:11.448").unwrap());
        job.end = Some(Timecode::parse("00:38:54.374").unwrap());
        assert_eq!(job.range_seconds(None).map(|s| s.round()), Some(1303.0));
        assert_eq!(job.estimated_frames(&unknown), Some(4339));
        // Unknown duration and no end: no estimate rather than a made-up one.
        job.end = None;
        assert_eq!(job.estimated_frames(&unknown), None);
    }

    #[test]
    fn validation_catches_what_ffmpeg_would_only_complain_about_later() {
        let good = Job::new("/v/clip.mp4", "/out");
        assert!(good.validate().is_ok());

        let mut job = good.clone();
        job.stem = "100%".to_string();
        assert_eq!(job.validate(), Err(JobError::PercentInName));

        let mut job = good.clone();
        job.stem = "  ".to_string();
        assert_eq!(job.validate(), Err(JobError::EmptyName));

        let mut job = good.clone();
        job.suffix = "a/b".to_string();
        assert_eq!(job.validate(), Err(JobError::SlashInName));

        let mut job = good.clone();
        job.rate = Rate::PerSecond(0.0);
        assert_eq!(job.validate(), Err(JobError::BadFps));

        let mut job = good.clone();
        job.rate = Rate::EverySeconds(0.0);
        assert_eq!(job.validate(), Err(JobError::BadInterval));

        let mut job = good.clone();
        job.rate = Rate::EveryFrame;
        assert!(job.validate().is_ok());

        let mut job = good.clone();
        job.start = Some(Timecode::from_seconds(30.0));
        job.end = Some(Timecode::from_seconds(10.0));
        assert_eq!(job.validate(), Err(JobError::RangeInverted));

        let mut job = good;
        job.input = PathBuf::new();
        assert_eq!(job.validate(), Err(JobError::NoInput));
    }

    #[test]
    fn fps_is_written_the_way_a_person_writes_it() {
        assert_eq!(format_number(9.99), "9.99");
        assert_eq!(format_number(3.33), "3.33");
        assert_eq!(format_number(30.0), "30");
        assert_eq!(format_number(29.97002997002997), "29.97003");
    }

    #[test]
    fn argv_display_quotes_only_what_needs_it() {
        let job = Job::new("/v/my clip.mp4", "/out");
        let shown = argv_display("ffmpeg", &job.build_argv());
        assert!(shown.starts_with("ffmpeg -hide_banner"));
        assert!(shown.contains("\"/v/my clip.mp4\""));
        assert!(shown.contains("-vf fps=3.33"));
    }

    /// Every frame: `ffmpeg -i clip.mp4 -fps_mode passthrough OUT/clip_%05d.png`.
    /// No `fps` filter may appear — on VFR video it would re-time the stream.
    #[test]
    fn every_frame_uses_passthrough_and_no_fps_filter() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.rate = Rate::EveryFrame;
        job.digits = EVERY_FRAME_DIGITS;
        job.start = Some(Timecode::from_seconds(10.0));

        assert_eq!(
            as_strs(&job.build_argv()),
            [
                "-hide_banner",
                "-nostdin",
                "-y",
                "-ss",
                "00:00:10.000",
                "-i",
                "/v/clip.mp4",
                "-fps_mode",
                "passthrough",
                "-progress",
                "pipe:1",
                "-nostats",
                "/out/clip_%05d.png",
            ]
        );
    }

    #[test]
    fn every_n_seconds_is_the_fps_filter_as_a_fraction() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.rate = Rate::EverySeconds(5.0);
        let built = job.build_argv();
        let argv = as_strs(&built);
        let vf = argv.iter().position(|a| *a == "-vf").unwrap();
        assert_eq!(argv[vf + 1], "fps=1/5");
        assert!(!argv.contains(&"-fps_mode"));

        job.rate = Rate::EverySeconds(2.5);
        assert!(as_strs(&job.build_argv()).contains(&"fps=1/2.5"));

        // One every 5 s over 60 s is 12 frames.
        let probe = Probe {
            duration: Some(60.0),
            ..Probe::default()
        };
        assert_eq!(job.rate.per_second(), Some(0.4));
        job.rate = Rate::EverySeconds(5.0);
        assert_eq!(job.estimated_frames(&probe), Some(12));
    }

    #[test]
    fn every_frame_estimate_follows_the_source() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        job.rate = Rate::EveryFrame;
        let probe = Probe {
            duration: Some(20.0),
            frame_rate: Some(30.0),
            frame_count: Some(601),
            width: Some(960),
            height: Some(720),
            ..Probe::default()
        };
        // Whole video: the container's own count wins.
        assert_eq!(job.estimated_frames(&probe), Some(601));
        // A range: span × the true average rate (601 frames over 20 s).
        job.start = Some(Timecode::from_seconds(5.0));
        job.end = Some(Timecode::from_seconds(15.0));
        assert_eq!(job.estimated_frames(&probe), Some(301));
        // Variable frame rate: the container says 30 fps, the count says 266
        // frames in 20 s. The count is the one to believe.
        let vfr = Probe {
            frame_count: Some(266),
            ..probe.clone()
        };
        assert_eq!(job.estimated_frames(&vfr), Some(133));
        // No count: fall back to the stated rate.
        let uncounted = Probe {
            frame_count: None,
            ..probe.clone()
        };
        assert_eq!(job.estimated_frames(&uncounted), Some(300));
        // No source rate: no estimate rather than a made-up one.
        let no_rate = Probe {
            duration: Some(20.0),
            ..Probe::default()
        };
        assert_eq!(job.estimated_frames(&no_rate), None);
    }

    #[test]
    fn size_estimate_scales_with_frames_pixels_and_format() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        let probe = Probe {
            width: Some(960),
            height: Some(720),
            ..Probe::default()
        };
        // 600 frames of 960×720 PNG: about 400 MB.
        let png = job.estimated_bytes(600, &probe).unwrap();
        assert_eq!(format_size(png), "396 MB");
        assert!(png < LARGE_OUTPUT_BYTES);
        assert!(job.estimated_bytes(6000, &probe).unwrap() > LARGE_OUTPUT_BYTES);

        job.format = Format::Jpeg;
        let best = job.estimated_bytes(600, &probe).unwrap();
        job.quality = 31;
        let worst = job.estimated_bytes(600, &probe).unwrap();
        assert!(best < png && worst < best);

        // Unknown frame size: no estimate.
        assert_eq!(job.estimated_bytes(600, &Probe::default()), None);
    }

    #[test]
    fn sizes_read_the_way_a_person_says_them() {
        assert_eq!(format_size(500), "under 1 MB");
        assert_eq!(format_size(850 * 1024 * 1024), "850 MB");
        assert_eq!(format_size(2_576_980_378), "2.4 GB");
    }

    #[test]
    fn counter_overflow_is_detected() {
        let mut job = Job::new("/v/clip.mp4", "/out");
        assert!(job.counter_fits(9999));
        assert!(!job.counter_fits(10_000));
        job.digits = EVERY_FRAME_DIGITS;
        assert!(job.counter_fits(99_999));
    }
}
