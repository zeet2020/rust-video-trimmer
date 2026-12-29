//! Reading keyframes with ffprobe, cutting and joining with ffmpeg.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
    },
};

use same_file::is_same_file;

/// A piece of the source to copy. `start` is 0 or a keyframe.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Part {
    pub start: f64,
    pub end: f64,
    /// Time from `start` to the following keyframe.
    pub gap: f64,
}

/// A part of a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    pub source: PathBuf,
    pub part: Part,
}

/// What has to match for files to be joined without re-encoding.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Info {
    pub duration: f64,
    /// The time the file itself gives its beginning.
    pub start: f64,
    /// MPEG files, where seeking ends one keyframe late.
    pub late: bool,
    /// One readable line for each picture, sound and subtitle track.
    pub tracks: Vec<String>,
    /// Decoder setup of tracks where it can't change in the middle of a file.
    setup: Vec<String>,
}

impl Info {
    /// Why `other` can't be joined to this.
    pub fn mismatch(&self, other: &Info) -> Option<String> {
        if self.tracks.len() != other.tracks.len() {
            let (n, first) = (other.tracks.len(), self.tracks.len());
            return Some(format!("{n} tracks, but clip 1 has {first}"));
        }
        let mut tracks = self.tracks.iter().zip(&other.tracks);
        if let Some((first, this)) = tracks.find(|(a, b)| a != b) {
            return Some(format!("{this}, but clip 1 is {first}"));
        }
        // ffmpeg joins these without a warning, but the picture is destroyed.
        (self.setup != other.setup).then(|| "encoded with other settings than clip 1".into())
    }
}

/// On Windows it is found next to this program first.
fn program(name: &str) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(name);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW, or a console would flash up each time.
        std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    }
    command
}

pub fn info(path: &Path) -> Result<Info, String> {
    let output = program("ffprobe")
        .args(["-v", "error", "-show_data_hash", "md5", "-show_entries"])
        .arg(
            "stream=codec_name,codec_type,profile,width,height,pix_fmt,sample_rate,channels,\
             color_transfer,extradata_hash:stream_disposition=attached_pic:\
             stream_side_data=rotation:format=duration,start_time,format_name",
        )
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("ffprobe: {e}"))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    parse_info(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| format!("{name} is not a video this program can edit"))
}

fn parse_info(text: &str) -> Option<Info> {
    let (mut video, mut sound, mut subtitles) = (Vec::new(), Vec::new(), Vec::new());
    let mut info = Info::default();
    // Most versions of ffprobe (6.1 and 8.0, for example) list the tracks of MPEG-TS files twice:
    // first in their programs.
    let text = text.rsplit("[/PROGRAM]").next().unwrap_or(text);
    for section in text.split("[STREAM]") {
        let get = |key: &str| {
            section
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
                .unwrap_or("")
        };
        if let Ok(duration) = get("duration").parse() {
            info.duration = duration;
            info.start = get("start_time").parse().unwrap_or(0.);
            info.late = matches!(get("format_name"), "mpegts" | "mpeg");
        }
        let codec = get("codec_name");
        match get("codec_type") {
            "video" if get("DISPOSITION:attached_pic") != "1" => {
                let mut track = format!("{codec} {}x{}", get("width"), get("height"));
                track += &format!(" {}", get("pix_fmt"));
                if !matches!(get("rotation"), "" | "0") {
                    track += &format!(" rotated {}", get("rotation"));
                }
                if matches!(get("color_transfer"), "smpte2084" | "arib-std-b67") {
                    track += " HDR";
                }
                // H.264 repeats its setup inside the video, so it may change.
                if codec != "h264" {
                    info.setup.push(get("extradata_hash").into());
                }
                video.push(track);
            }
            "audio" => sound.push(format!(
                "{codec} {} {} Hz {} channels",
                get("profile"),
                get("sample_rate"),
                get("channels")
            )),
            "subtitle" => subtitles.push(format!("{codec} subtitles")),
            _ => {}
        }
    }
    if video.is_empty() || info.duration <= 0. {
        return None;
    }
    // The order in which they are copied.
    info.tracks = [video, sound, subtitles].concat();
    Some(info)
}

#[derive(Default)]
pub struct Job {
    pub cancel: AtomicBool,
    pub permille: AtomicU32,
    pub result: Mutex<Option<Result<String, String>>>,
}

/// Calls `found` with each keyframe, counted from the start of the file as mpv does.
/// Stops early when `found` returns false. Finding none at all is an error.
// ponytail: reads through the whole file; read around the playhead first if huge files feel slow.
pub fn keyframes(path: &Path, mut found: impl FnMut(f64) -> bool) -> Result<(), String> {
    let offset = probe(path, "format=start_time").unwrap_or(0.);
    let mut child = program("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time,flags", "-of", "csv=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ffprobe: {e}"))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let mut any = false;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(time) = keyframe(&line) {
            any = true;
            if !found((time - offset).max(0.)) {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(());
            }
        }
    }
    let status = child.wait().map_err(|e| format!("ffprobe: {e}"))?;
    if !status.success() {
        return Err(format!("ffprobe failed ({status})"));
    }
    // AVI, for one, doesn't say when its pictures are shown.
    any.then_some(())
        .ok_or("the file has none with a time".into())
}

fn keyframe(line: &str) -> Option<f64> {
    let (time, flags) = line.split_once(',')?;
    flags.starts_with('K').then(|| time.parse().ok())?
}

fn probe(path: &Path, entry: &str) -> Option<f64> {
    let output = program("ffprobe")
        .args(["-v", "error", "-show_entries", entry, "-of", "csv=p=0"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

/// How long after the start of the file its first picture comes.
fn first_picture(path: &Path) -> Option<f64> {
    let output = program("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-read_intervals", "%+#1", "-of", "csv=p=0"])
        .args(["-show_entries", "packet=pts_time:format=start_time"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let first: f64 = text.lines().next()?.split(',').next()?.parse().ok()?;
    let start: f64 = text.lines().last()?.parse().ok()?;
    Some(first - start)
}

/// Containers that hold the same kinds of tracks. Cameras write the ending in capitals.
fn family(path: &Path) -> String {
    let ending = path.extension().unwrap_or_default().to_string_lossy();
    let ending = ending.to_lowercase();
    match ending.as_str() {
        "mp4" | "m4v" | "mov" => "MP4/MOV".into(),
        "mkv" | "webm" => "MKV".into(),
        "ts" | "m2ts" | "mts" => "TS".into(),
        _ => ending,
    }
}

/// What some containers need, although picture and sound are only copied.
fn convert(command: &mut Command, from: &str, to: &str, info: &Info) {
    let images = ["dvd_sub", "hdmv_pgs", "dvb_sub"];
    let text = !(info.tracks.iter()).any(|t| images.iter().any(|name| t.starts_with(name)));
    match (from, to) {
        // Each has its own format for text subtitles.
        ("MP4/MOV", "MKV") if text => drop(command.args(["-c:s", "srt"])),
        // Also from MP4 to MP4: it fills gaps with long empty subtitles, which would reach over
        // the cut and move all later ones.
        (_, "MP4/MOV") if text => drop(command.args(["-c:s", "mov_text"])),
        _ => {}
    }
    // Apple's players ignore H.265 under ffmpeg's usual name for it.
    if from != to && to == "MP4/MOV" && info.tracks[0].starts_with("hevc") {
        command.args(["-tag:v", "hvc1"]);
    }
}

/// Some containers take any track without an error, but nothing can play it afterwards.
fn check_converted(before: &Info, output: &Path) -> Result<(), String> {
    let after = info(output)?;
    let codec = |track: &str| track.split(' ').next().unwrap_or("").to_string();
    for (i, track) in before.tracks.iter().enumerate() {
        let kept = after.tracks.get(i).is_some_and(|new| {
            let subtitles = track.ends_with(" subtitles") && new.ends_with(" subtitles");
            // The first is the picture, which must also keep its size and rotation.
            subtitles
                || if i == 0 {
                    new == track
                } else {
                    codec(new) == codec(track)
                }
        });
        if !kept {
            return Err(format!("it can't hold {track}"));
        }
    }
    Ok(())
}

/// Whether `target` is one of `files`, also when it is a link to it.
pub fn is_one_of<'a>(target: &Path, files: impl IntoIterator<Item = &'a PathBuf>) -> bool {
    files
        .into_iter()
        .any(|file| is_same_file(file, target).unwrap_or(false))
}

/// Copies `clips`, one after the other, into the single file `target` without re-encoding.
pub fn save(clips: &[Clip], target: &Path, job: &Job) -> Result<(), String> {
    if is_one_of(target, clips.iter().map(|clip| &clip.source)) {
        return Err("That is a source file. Choose another name.".into());
    }
    let folder = target.parent().ok_or("no folder to save in")?;
    let extension = target.extension().ok_or("the file name needs an ending")?;
    // Next to the target, so that the final rename can't fail half way.
    let work = WorkFolder::create(folder)?;
    let result = work.0.join(Path::new("result").with_extension(extension));
    let total: f64 = clips.iter().map(|c| c.part.end - c.part.start).sum();
    // Joining copies everything a second time.
    let all = if clips.len() > 1 { total * 2. } else { total };

    let mut done = 0.;
    let mut list = String::new();
    let mixed = clips.iter().any(|clip| clip.source != clips[0].source);
    for (i, Clip { source, part }) in clips.iter().enumerate() {
        let output = if clips.len() == 1 {
            result.clone()
        } else {
            let name = Path::new(&format!("part{i}")).with_extension(extension);
            list += &format!("file '{}'\n", name.display());
            work.0.join(name)
        };
        let mut command = cut_command(source, part);
        let (from, to) = (family(source), family(target));
        if mixed && to == "MP4/MOV" {
            // Files count time in different units, and joining takes the first file's for all.
            command.args(["-video_track_timescale", "90000"]);
        }
        let info = info(source)?;
        convert(&mut command, &from, &to, &info);
        command.arg(&output);
        let result = run(command, &work.0, job, done, all);
        if from == to {
            result?;
        } else {
            result
                .and_then(|()| check_converted(&info, &output))
                .map_err(|e| match job.cancel.load(Relaxed) {
                    true => e,
                    false => format!("Can't save this video as {to}: {e}"),
                })?;
        }
        // If the seek landed too late, there is sound without picture at the start.
        let allowed = (part.gap / 2.).clamp(0.1, 0.5);
        if part.start > 0. && first_picture(&output).is_none_or(|time| time >= allowed) {
            return Err(format!(
                "ffmpeg can't start this file at the keyframe at {:.3} s",
                part.start
            ));
        }
        done += part.end - part.start;
    }
    if clips.len() > 1 {
        let list_file = work.0.join("list.txt");
        fs::write(&list_file, list).map_err(|e| e.to_string())?;
        let mut command = ffmpeg();
        command
            .args(["-f", "concat", "-safe", "0", "-i"])
            .arg(&list_file)
            .args(["-map", "0", "-c", "copy"])
            .arg(&result);
        run(command, &work.0, job, done, all)?;
    }
    fs::rename(&result, target).map_err(|e| format!("{}: {e}", target.display()))
}

struct WorkFolder(PathBuf);

impl WorkFolder {
    fn create(parent: &Path) -> Result<Self, String> {
        (0..100)
            .map(|i| parent.join(format!(".rust-video-trimmer-{}-{i}", std::process::id())))
            .find_map(|path| match fs::create_dir(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                result => Some(result.map(|()| Self(path))),
            })
            .ok_or("could not make a temporary folder")?
            .map_err(|e| format!("{}: {e}", parent.display()))
    }
}

impl Drop for WorkFolder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Where ffmpeg's seek lands depends on the container: MKV can go one keyframe further back,
/// MPEG-TS goes forward to the next one. So seek a bit early and drop what comes before
/// `part.start`. That also drops pictures that follow the keyframe in the file but are shown
/// before it, and need the removed part to decode.
fn cut_command(source: &Path, part: &Part) -> Command {
    let mut command = ffmpeg();
    let seek = (part.start - 0.3).max(0.);
    if seek > 0. {
        command.args(["-ss", &format!("{seek:.6}")]);
    }
    command
        .arg("-i")
        .arg(source)
        .args(["-t", &format!("{:.6}", part.end - seek)])
        // Every sound and subtitle track, but no cover pictures or data tracks.
        .args(["-map", "0:V", "-map", "0:a?", "-map", "0:s?"])
        // Without make_zero MP4 hides the first pictures and joining gives broken times.
        .args(["-c", "copy", "-avoid_negative_ts", "make_zero"]);
    if part.start > 0. {
        // Times count from the seek position here. This filter changes nothing but drops.
        let first = part.start - seek - 0.001;
        command.args([
            "-bsf",
            &format!("noise=amount=0:drop=lt(pts*tb\\,{first:.6})"),
        ]);
    }
    command
}

fn ffmpeg() -> Command {
    let mut command = program("ffmpeg");
    command
        .args(["-v", "error", "-nostdin", "-y", "-nostats"])
        .args(["-stats_period", "0.2", "-progress", "pipe:1"]);
    command
}

fn run(mut command: Command, work: &Path, job: &Job, done: f64, all: f64) -> Result<(), String> {
    // A file, because a full pipe that nobody reads would stop ffmpeg.
    let log = work.join("log.txt");
    let log_file = File::create(&log).map_err(|e| e.to_string())?;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log_file)
        .spawn()
        .map_err(|e| format!("ffmpeg: {e}"))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if job.cancel.load(Relaxed) {
            let _ = child.kill();
            break;
        }
        if let Some(time) = progress(&line) {
            let part = ((done + time) / all).clamp(0., 1.);
            job.permille.store((part * 1000.) as u32, Relaxed);
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if job.cancel.load(Relaxed) {
        return Err("Cancelled".into());
    }
    if status.success() {
        return Ok(());
    }
    let log = fs::read(&log).unwrap_or_default();
    let log = String::from_utf8_lossy(&log);
    // The first line says what is wrong, after "[name @ address] ".
    let line = log.lines().next().unwrap_or("ffmpeg failed");
    Err(line.split_once("] ").map_or(line, |l| l.1).into())
}

fn progress(line: &str) -> Option<f64> {
    let us: f64 = line.strip_prefix("out_time_us=")?.parse().ok()?;
    Some(us / 1e6)
}

/// "film.mp4" becomes "film-cut.mp4", or gets the ending `container` if that isn't empty.
pub fn suggested_name(source: &Path, suffix: &str, container: &str) -> String {
    let text = |s: Option<&OsStr>| s.unwrap_or_default().to_string_lossy().into_owned();
    format!(
        "{}-{suffix}.{}",
        text(source.file_stem()),
        if container.is_empty() {
            text(source.extension())
        } else {
            container.into()
        }
    )
}

/// Endings that choose the kind of file. After any other dot the name goes on: "Trip 12.05".
const ENDINGS: [&str; 20] = [
    "mp4", "m4v", "mov", "mkv", "webm", "ts", "m2ts", "mts", "avi", "flv", "f4v", "mpg", "mpeg",
    "vob", "wmv", "asf", "3gp", "3g2", "ogv", "mxf",
];

/// Gives a typed name without an ending the one of `suggested`. The save dialog only asked about
/// the name as it was typed, so this never picks a file that is already there.
pub fn with_ending(target: PathBuf, suggested: &str) -> Result<PathBuf, String> {
    let ending = Path::new(suggested).extension().unwrap_or_default();
    let typed = target.extension().unwrap_or_default();
    if typed.eq_ignore_ascii_case(ending) || ENDINGS.iter().any(|e| typed.eq_ignore_ascii_case(e)) {
        return Ok(target);
    }
    let mut name = target.into_os_string();
    name.push(".");
    name.push(ending);
    let target = PathBuf::from(name);
    if target.exists() {
        return Err(format!(
            "{} already exists. To replace it, save again and type the name with its ending",
            target.display()
        ));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_adds_an_ending_that_hits_another_file() {
        let folder =
            std::env::temp_dir().join(format!("lossless-name-test-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let (typed, full) = (folder.join("film"), folder.join("film.mp4"));
        assert_eq!(with_ending(typed.clone(), "x-cut.mp4"), Ok(full.clone()));
        fs::write(&full, "").unwrap();
        assert!(with_ending(typed, "x-cut.mp4").is_err());
        // Here the dialog has asked.
        assert_eq!(with_ending(full.clone(), "x-cut.mkv"), Ok(full));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn tells_endings_from_dots_in_names() {
        let named = |typed: &str, suggested| with_ending(typed.into(), suggested).unwrap();
        let folder = "/nonexistent/";
        for (typed, suggested, result) in [
            ("Trip 12.05", "x-cut.mp4", "Trip 12.05.mp4"),
            ("Mr. Smith", "x-cut.mkv", "Mr. Smith.mkv"),
            ("film.MKV", "x-cut.mp4", "film.MKV"),
            // Unusual, but the source has it too.
            ("film.dav", "x-cut.dav", "film.dav"),
        ] {
            let typed = named(&format!("{folder}{typed}"), suggested);
            assert_eq!(typed, PathBuf::from(format!("{folder}{result}")));
        }
    }

    #[test]
    fn notices_files_in_use() {
        let folder = std::env::temp_dir().join(format!("lossless-in-use-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let open = ["1.mp4", "2.mp4"].map(|name| folder.join(name));
        for file in &open {
            fs::write(file, "").unwrap();
        }
        assert!(is_one_of(&folder.join(".").join("2.mp4"), &open));
        assert!(!is_one_of(&folder.join("new.mp4"), &open));
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn counts_tracks_in_programs_once() {
        let tracks = "[STREAM]\ncodec_name=h264\ncodec_type=video\n[/STREAM]\n\
                      [STREAM]\ncodec_name=aac\ncodec_type=audio\n[/STREAM]\n";
        let end = "[FORMAT]\nduration=8.0\n[/FORMAT]\n";
        let new = parse_info(&format!("{tracks}{end}")).unwrap();
        let old = format!("[PROGRAM]\n{tracks}[/PROGRAM]\n{tracks}{end}");
        assert_eq!(new.tracks.len(), 2);
        assert_eq!(parse_info(&old), Some(new));
    }

    #[test]
    fn reports_files_without_keyframes() {
        assert!(keyframes(Path::new("/nonexistent.mp4"), |_| true).is_err());
    }

    #[test]
    fn parses_ffmpeg_output() {
        assert_eq!(keyframe("4.000000,K__"), Some(4.));
        assert_eq!(keyframe("4.100000,___"), None);
        assert_eq!(keyframe("N/A,K__"), None);
        assert_eq!(progress("out_time_us=1500000"), Some(1.5));
        assert_eq!(progress("out_time_us=N/A"), None);
        assert_eq!(
            suggested_name(Path::new("/a/odd #1? x.mp4"), "cut", ""),
            "odd #1? x-cut.mp4"
        );
        assert_eq!(
            suggested_name(Path::new("/a/x.y.mp4"), "cut", "mkv"),
            "x.y-cut.mkv"
        );
    }

    #[test]
    fn builds_cut_arguments() {
        let part = |start| Part {
            start,
            end: 11.,
            gap: 2.,
        };
        let args = |p: Part| {
            let command = cut_command(Path::new("-in.mp4"), &p);
            let args: Vec<_> = command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            args.join(" ")
        };
        assert!(args(part(4.)).contains("-ss 3.700000 -i -in.mp4 -t 7.300000"));
        assert!(args(part(4.)).contains("lt(pts*tb\\,0.299000)"));
        assert!(!args(part(0.)).contains("-ss") && !args(part(0.)).contains("-bsf"));
    }

    fn sh(program: &str, args: &[&str]) -> String {
        let out = Command::new(program).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// One checksum per decoded picture. Fails on any decoding error.
    fn pictures(file: &str) -> Vec<String> {
        let args = [
            "-v",
            "error",
            "-xerror",
            "-i",
            file,
            "-map",
            "0:v",
            "-fps_mode",
            "passthrough",
        ];
        sh("ffmpeg", &[&args[..], &["-f", "framemd5", "-"]].concat())
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.rsplit(',').next().unwrap().trim().to_string())
            .collect()
    }

    /// Removes 3-6 s of a 12 s clip and compares every picture with the source.
    fn cut_and_join(name: &str, video: &[&str]) {
        let folder =
            std::env::temp_dir().join(format!("lossless-cut-test-{}-{name}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        // Windows allows no question mark.
        let odd = if cfg!(windows) { "#1" } else { "#1?" };
        let source = folder.join(format!("odd {odd} it's {name}"));
        let target = folder.join(format!("out {name}"));
        let source_text = source.to_str().unwrap();
        let input = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=s=320x180:r=30:d=12",
            "-f",
            "lavfi",
            "-i",
            "sine=d=12",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "1",
            "-pix_fmt",
            "yuv420p",
        ];
        sh(
            "ffmpeg",
            &[&input[..], video, &["-c:a", "aac", source_text]].concat(),
        );

        let mut keys = Vec::new();
        keyframes(&source, |t| {
            keys.push(t);
            true
        })
        .unwrap();
        assert_eq!(keys.len(), 6, "{keys:?}");
        let parts = [
            Part {
                start: 0.,
                end: 3.,
                gap: 2.,
            },
            Part {
                start: keys[3],
                end: 12.,
                gap: 2.,
            },
        ];
        let parts = parts.map(|part| Clip {
            source: source.clone(),
            part,
        });
        let job = Job::default();
        save(&parts, &target, &job).unwrap();

        let text = target.to_str().unwrap();
        let errors = Command::new("ffmpeg")
            .args(["-v", "error", "-i", text, "-f", "null", "-"])
            .output()
            .unwrap()
            .stderr;
        let errors = String::from_utf8_lossy(&errors);
        // The null output rounds times to whole pictures and then complains about that.
        let mut errors = errors.lines().filter(|l| !l.contains("non monotonically"));
        assert_eq!(errors.next(), None, "{name}: decodes cleanly");
        let length = probe(&target, "format=duration").unwrap();
        assert!(
            (8.9..9.3).contains(&length),
            "{name}: {length} s instead of 9"
        );

        let (before, after) = (pictures(source_text), pictures(target.to_str().unwrap()));
        assert_eq!(before.len(), 360);
        assert_eq!(after[..88], before[..88], "{name}: first part");
        let tail = &after[after.len() - 180..];
        assert!(
            tail == &before[180..],
            "{name}: second part must start at the keyframe"
        );
        // ffmpeg may add a few pictures after an end that isn't a keyframe.
        assert!(
            (270..=275).contains(&after.len()),
            "{name}: {} pictures",
            after.len()
        );
        let tracks = info(&target).unwrap().tracks;
        assert_eq!(
            tracks.iter().filter(|t| t.starts_with("aac")).count(),
            2,
            "{name}: keeps both sound tracks"
        );

        assert!(
            save(&parts, &source, &job).is_err(),
            "never overwrites the source"
        );
        job.cancel.store(true, Relaxed);
        fs::remove_file(&target).unwrap();
        assert_eq!(save(&parts, &target, &job), Err("Cancelled".into()));
        assert_eq!(
            fs::read_dir(&folder).unwrap().count(),
            1,
            "leaves nothing behind"
        );
        fs::remove_dir_all(&folder).unwrap();
    }

    const H264: &[&str] = &["-c:v", "libx264", "-g", "60"];
    const H265: &[&str] = &[
        "-c:v",
        "libx265",
        "-x265-params",
        "keyint=60:log-level=error",
    ];

    #[test]
    fn mp4_h264() {
        cut_and_join("h264.mp4", H264);
    }
    #[test]
    fn mkv_h264() {
        cut_and_join("h264.mkv", H264);
    }
    #[test]
    fn ts_h264() {
        cut_and_join("h264.ts", H264);
    }
    #[test]
    fn mp4_h265() {
        cut_and_join("h265.mp4", H265);
    }
    #[test]
    fn mkv_h265() {
        cut_and_join("h265.mkv", H265);
    }

    fn last_picture(file: &str) -> f64 {
        let args = "-v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0";
        let args: Vec<_> = args.split(' ').chain([file]).collect();
        let times = sh("ffprobe", &args);
        let times = times.lines().filter_map(|l| l.parse().ok());
        times.fold(0., f64::max)
    }

    /// Joins two whole files of 4 s, the first with 30 pictures per second.
    fn join(name: &str, first: &[&str], second: &[&str], second_rate: usize) -> Option<String> {
        let id = std::process::id();
        let folder = std::env::temp_dir().join(format!("lossless-join-test-{id}-{name}"));
        fs::create_dir_all(&folder).unwrap();
        let clips = [("1", 30, first), ("2", second_rate, second)].map(|(number, rate, video)| {
            let source = folder.join(format!("{number} {name}"));
            let picture = format!("testsrc2=s=320x180:r={rate}:d=4");
            let input = [
                "-v", "error", "-f", "lavfi", "-i", &picture, "-f", "lavfi", "-i",
            ];
            let sound = ["sine=d=4", "-pix_fmt", "yuv420p", "-c:a", "aac"];
            let output = [source.to_str().unwrap()];
            sh("ffmpeg", &[&input[..], &sound, video, &output].concat());
            let info = info(&source).unwrap();
            let part = Part {
                start: 0.,
                end: info.duration,
                gap: 4.,
            };
            (Clip { source, part }, info)
        });
        let problem = clips[0].1.mismatch(&clips[1].1);
        if problem.is_none() {
            let target = folder.join(format!("out {name}"));
            let files = clips.map(|c| c.0);
            save(&files, &target, &Job::default()).unwrap();
            let all = files.map(|c| pictures(c.source.to_str().unwrap())).concat();
            assert_eq!(all.len(), 4 * (30 + second_rate));
            assert!(
                pictures(target.to_str().unwrap()) == all,
                "{name}: same pictures"
            );
            let length = probe(&target, "format=duration").unwrap();
            assert!(
                (7.9..8.3).contains(&length),
                "{name}: {length} s instead of 8"
            );
            // The length above can come from the sound alone.
            let last = last_picture(target.to_str().unwrap());
            assert!(
                (7.9..8.1).contains(&last),
                "{name}: last picture at {last} s"
            );
        }
        fs::remove_dir_all(&folder).unwrap();
        problem
    }

    const H264_OTHER: &[&str] = &["-c:v", "libx264", "-profile:v", "main", "-bf", "0"];

    #[test]
    fn joins_h264_files() {
        assert_eq!(join("a.mp4", H264, H264_OTHER, 25), None);
    }
    /// Cameras write the ending in capitals. The names must differ from those of other tests in more
    /// than that, or Windows uses the same folder for both.
    #[test]
    fn joins_files_with_uppercase_endings() {
        assert_eq!(join("upper.MP4", H264, H264_OTHER, 25), None);
        assert_eq!(join("upper.MOV", H264, H264_OTHER, 25), None);
    }
    #[test]
    fn joins_h264_mkv_files() {
        assert_eq!(join("a.mkv", H264, H264_OTHER, 25), None);
    }
    #[test]
    fn joins_equal_h265_files() {
        assert_eq!(join("b.mp4", H265, H265, 30), None);
    }
    #[test]
    fn refuses_files_that_would_break() {
        let other = [
            "-c:v",
            "libx265",
            "-x265-params",
            "ref=1:bframes=0:ctu=32:log-level=error",
        ];
        let problem = join("c.mp4", H265, &other, 30).unwrap();
        assert!(problem.contains("other settings"), "{problem}");
        let small = [H264, &["-s", "160x90"]].concat();
        let problem = join("d.mp4", H264, &small, 30).unwrap();
        assert!(
            problem.contains("160x90") && problem.contains("320x180"),
            "{problem}"
        );
        assert!(join("e.mp4", H264, &[H264, &["-ac", "2"]].concat(), 30).is_some());
        assert!(join("f.mp4", H264, &[H264, &["-an"]].concat(), 30).is_some());
    }

    /// Saves 0-3 s and 6-8 s of an 8 s video in every other container.
    fn change_container(from: &str, video: &[&str], subtitles: &str) {
        let id = std::process::id();
        let folder = std::env::temp_dir().join(format!("lossless-container-test-{id}-{from}"));
        fs::create_dir_all(&folder).unwrap();
        let words = folder.join("words.srt");
        fs::write(&words, "1\n00:00:06,500 --> 00:00:07,000\nhello\n").unwrap();
        let source = folder.join(from);
        let mut args = "-v error -f lavfi -i testsrc2=s=320x180:r=30:d=8 -f lavfi -i sine=d=8 -i"
            .split(' ')
            .collect::<Vec<_>>();
        args.extend([words.to_str().unwrap(), "-map", "0", "-map", "1"]);
        if !subtitles.is_empty() {
            args.extend(["-map", "2", "-c:s", subtitles]);
        }
        args.extend(["-pix_fmt", "yuv420p", "-c:a", "aac"]);
        args.extend(video);
        args.push(source.to_str().unwrap());
        sh("ffmpeg", &args);
        let before = pictures(source.to_str().unwrap());
        let clips = [(0., 3.), (6., 8.)].map(|(start, end)| Clip {
            source: source.clone(),
            part: Part {
                start: if from.ends_with("ts") && start > 0. {
                    // Sound begins a bit before the picture.
                    let mut keys = Vec::new();
                    keyframes(&source, |t| {
                        keys.push(t);
                        true
                    })
                    .unwrap();
                    keys[3]
                } else {
                    start
                },
                end,
                gap: 2.,
            },
        });
        for to in ["mp4", "mkv", "mov", "ts"] {
            let ending = if from.ends_with("MP4") {
                to.to_uppercase()
            } else {
                to.into()
            };
            let target = folder.join("out").with_extension(ending);
            let result = save(&clips, &target, &Job::default());
            if to == "ts" && !subtitles.is_empty() {
                let error = result.unwrap_err();
                assert!(error.contains("can't hold"), "{error}");
                assert!(!target.exists());
                continue;
            }
            result.unwrap_or_else(|e| panic!("{from} to {to}: {e}"));
            let text = target.to_str().unwrap();
            let after = pictures(text);
            assert!(after[..88] == before[..88], "{from} to {to}: first part");
            let end = &before[180..235];
            assert!(
                (88..100).any(|i| after.get(i..i + 55) == Some(end)),
                "{from} to {to}: second part"
            );
            let length = probe(&target, "format=duration").unwrap();
            assert!((4.9..5.4).contains(&length), "{from} to {to}: {length} s");
            if !subtitles.is_empty() {
                let out = ["-v", "error", "-i", text, "-map", "0:s", "-f", "srt", "-"];
                let words = sh("ffmpeg", &out);
                // At 6.5 s in the source, 3.5 s in the result.
                assert!(
                    words.contains("hello")
                        && (words.contains("00:00:03,5") || words.contains("00:00:03,6")),
                    "{from} to {to}: {words}"
                );
            }
            if matches!(to, "mp4" | "mov") && video[1] == "libx265" && from.ends_with("mkv") {
                let tag = [
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=codec_tag_string",
                    text,
                ];
                assert!(sh("ffprobe", &tag).contains("hvc1"));
            }
        }
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn converts_mp4() {
        change_container("a.mp4", H264, "mov_text");
    }
    #[test]
    fn converts_uppercase_endings() {
        change_container("upper.MP4", H264, "mov_text");
    }
    #[test]
    fn converts_mkv() {
        change_container("a.mkv", H264, "srt");
    }
    #[test]
    fn converts_ts() {
        change_container("a.ts", H264, "");
    }
    #[test]
    fn converts_mkv_h265() {
        change_container("b.mkv", H265, "");
    }
    #[test]
    fn converts_ts_h265() {
        change_container("b.ts", H265, "");
    }

    #[test]
    fn refuses_containers_that_lose_the_picture() {
        let folder = std::env::temp_dir().join(format!("lossless-refuse-{}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        let source = folder.join("a.mov");
        let input = ["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=320x180:d=1"];
        let output = ["-c:v", "prores", source.to_str().unwrap()];
        sh("ffmpeg", &[&input[..], &output].concat());
        let part = Part {
            start: 0.,
            end: 1.,
            gap: 1.,
        };
        let target = folder.join("out.ts");
        let clips = [Clip { source, part }];
        assert!(save(&clips, &target, &Job::default()).is_err() && !target.exists());
        assert_eq!(
            save(&clips, &folder.join("out.mkv"), &Job::default()),
            Ok(())
        );
        fs::remove_dir_all(&folder).unwrap();
    }

    /// Joins 4 s files from different containers and compares every picture.
    fn mix(names: [&str; 2], video: &[&str], sound: &str, targets: &[&str]) {
        let id = std::process::id();
        let folder = std::env::temp_dir().join(format!("lossless-mix-{id}-{}", names.concat()));
        fs::create_dir_all(&folder).unwrap();
        let clips = names.map(|name| {
            let source = folder.join(name);
            let input = "-v error -f lavfi -i testsrc2=s=320x180:r=30:d=4 -f lavfi -i sine=d=4";
            let input: Vec<_> = input.split(' ').collect();
            let output = ["-pix_fmt", "yuv420p", "-c:a", sound];
            let file = [source.to_str().unwrap()];
            sh("ffmpeg", &[&input, video, &output, &file].concat());
            let info = info(&source).unwrap();
            let end = info.duration;
            let part = Part {
                start: 0.,
                end,
                gap: end,
            };
            (Clip { source, part }, info)
        });
        assert_eq!(clips[0].1.mismatch(&clips[1].1), None, "{names:?}");
        let clips = clips.map(|c| c.0);
        let all = clips
            .each_ref()
            .map(|c| pictures(c.source.to_str().unwrap()));
        for to in targets {
            let target = folder.join("out").with_extension(to);
            save(&clips, &target, &Job::default())
                .unwrap_or_else(|e| panic!("{names:?} {to}: {e}"));
            let same = pictures(target.to_str().unwrap()) == all.concat();
            let length = probe(&target, "format=duration").unwrap();
            assert!(same, "{names:?} to {to}: same pictures");
            assert!(
                (7.9..8.3).contains(&length),
                "{names:?} to {to}: {length} s"
            );
        }
        fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn mixes_mp4_and_mkv() {
        mix(["a.mp4", "b.mkv"], H264, "aac", &["mp4", "mkv"]);
        mix(["c.mkv", "d.mp4"], H264, "aac", &["mp4", "mkv"]);
    }
    #[test]
    fn mixes_mp4_and_mkv_h265() {
        mix(["e.mp4", "f.mkv"], H265, "aac", &["mp4", "mkv"]);
    }
    #[test]
    fn mixes_webm_and_mkv() {
        let vp9 = ["-c:v", "libvpx-vp9", "-cpu-used", "8", "-g", "60"];
        mix(
            ["g.webm", "h.mkv"],
            &vp9,
            "libopus",
            &["mkv", "webm", "mp4"],
        );
    }
}
