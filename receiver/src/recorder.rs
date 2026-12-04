// 录像：把分发用的那一路数据（Matroska，见 relay.rs）另外交给一个 ffmpeg 存成 MP4。
// 视频原样拷贝、音频转成 AAC，和分发那条路一样，只是不推流而是写文件。
// 写盘放在单独的线程里，盘再慢也不会让收流的循环停下来等；积压的数据有上限，超了就结束这段录像。
// 什么时候开始、从哪一帧开始录由 relay 决定；管理页和收流循环之间用的指令、状态和文件清单在这里
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicI64, AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

const FFMPEG: &str = "/usr/bin/ffmpeg";
// 和分发那条路一样的 ffmpeg 参数，只是输出换成 MP4 文件：视频原样拷贝，音频转 AAC
const FFMPEG_ARGS: [&str; 34] = [
    "-hide_banner", "-nostdin", "-loglevel", "warning",
    "-fflags", "+genpts+discardcorrupt", "-analyzeduration", "1000000", "-probesize", "2000000",
    "-f", "matroska", "-i", "pipe:0", "-map", "0:v:0", "-map", "0:a:0",
    "-c:v", "copy", "-c:a", "aac", "-ar", "48000", "-ac", "2", "-b:a", "160k",
    "-af", "aresample=async=1:first_pts=0", "-max_interleave_delta", "1000000",
    "-f", "mp4",
];
// 录制中的文件先带这个后缀，ffmpeg 正常收尾后改成 .mp4。看到 .part 就说明这一段没存完整
const PART_SUFFIX: &str = ".part";
// 录像的起止时间记在同名的小文件里，管理页用它显示录了多长
const INFO_SUFFIX: &str = "json";
// 文件名是开始时的本地时间，例如 20261204-103905.mp4，按名字排序就是按时间排序
const NAME_FORMAT: &str = "%Y%m%d-%H%M%S";
pub const NAME_SUFFIX: &str = ".mp4";
// 还没写进文件的录像数据最多积压这么多，约等于 27 Mbps 下 9 秒的画面。超过说明盘跟不上，
// 这段录像到此为止，不能让收流的循环停下来等它
const PENDING_LIMIT_BYTES: usize = 32 * 1024 * 1024;
// 队列的格数。真正的上限是上面按字节算的那个，这里只要保证不比它先满
const QUEUE_SLOTS: usize = 4096;
// 管理页到收流循环的指令队列长度
pub const COMMAND_QUEUE: usize = 4;
// 停止之后等 ffmpeg 收尾（把文件尾写完）的最长时间；过了就结束它，这一段算没存成
const FINALIZE_LIMIT: Duration = Duration::from_secs(30);
// 会话结束时最多等这么久让录像收尾，之后才去结束分发用的 ffmpeg
pub const SHUTDOWN_FINALIZE_WAIT: Duration = Duration::from_secs(3);
const FINALIZE_POLL: Duration = Duration::from_millis(100);
// 录像中途出错的两种原因。管理页按代码翻译成当前语言的说明
pub const OVERFLOW_CODE: &str = "recording_overflow";
pub const FAILED_CODE: &str = "recording_failed";

// 录像收不下新数据的原因
#[derive(Debug, PartialEq)]
pub enum FeedError {
    // 积压超过了上限：盘跟不上
    Overloaded,
    // 录像已经结束，或者 ffmpeg 已经退出
    Closed,
}

// 开始录像没成的原因
#[derive(Debug, PartialEq)]
pub enum StartFailure {
    // 画面还没开始（Matroska 的头要等第一个关键帧才有）
    NotReady,
    // 已经在录，或者上一段还没存完
    Busy,
    // ffmpeg 没能启动，或者录像目录写不进去
    Failed(String),
}

// 录像为什么结束
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum StopReason { User, SessionEnded, Overflow }
impl StopReason {
    pub fn label(self) -> &'static str {
        match self { Self::User => "user", Self::SessionEnded => "session_end", Self::Overflow => "overflow" }
    }
}

// 收流循环报给管理页的录像状态
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RecordingState {
    pub phase: Phase,
    // 正在录或者正在存的那一段的文件名；没在录时是 None
    pub name: Option<String>,
    pub started_at: Option<i64>,
    // 最近一段录像没存成、或者没录完就停了的原因；开始下一段时清掉
    pub error: Option<RecordingError>,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase { #[default] Idle, Recording, Saving }
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RecordingError { pub code: &'static str, pub name: String }
impl RecordingState {
    pub fn recording(name: &str, started_at: i64) -> Self {
        Self { phase: Phase::Recording, name: Some(name.to_owned()), started_at: Some(started_at), error: None }
    }
    pub fn saving(name: &str) -> Self {
        Self { phase: Phase::Saving, name: Some(name.to_owned()), started_at: None, error: None }
    }
    pub fn finished(error: Option<RecordingError>) -> Self { Self { error, ..Self::default() } }
    // 正在录或者正在存的那一段的文件名
    pub fn current_name(&self) -> Option<&str> { self.name.as_deref() }
}

// 管理页发给收流循环的录制指令。reply 把结果同步告诉管理页；没有会话在收流时没人应答
pub enum RecordCommand {
    Start { reply: oneshot::Sender<Result<(), StartFailure>> },
    Stop { reply: oneshot::Sender<()> },
}
impl RecordCommand {
    pub fn start() -> (Self, oneshot::Receiver<Result<(), StartFailure>>) {
        let (reply, receiver) = oneshot::channel();
        (Self::Start { reply }, receiver)
    }
    pub fn stop() -> (Self, oneshot::Receiver<()>) {
        let (reply, receiver) = oneshot::channel();
        (Self::Stop { reply }, receiver)
    }
}

// 一段进行中的录像：一个 ffmpeg 进程和一个专门写盘的线程
pub struct Recording {
    name: String,
    sender: Option<SyncSender<Vec<u8>>>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    // 录像中途因为积压太多被结束时记下的原因，和写盘线程的结果合在一起报出去
    error_code: Option<&'static str>,
}
// 收流的循环和写盘线程共用的几项：积压的字节数、起止时间、最终结果
#[derive(Default)]
struct Shared { pending: AtomicUsize, timeline: Timeline, outcome: Mutex<Option<Outcome>> }
// 起止时间（Unix 秒），0 表示还没定。开始时间在第一块数据到手时记，结束时间在 stop 时记
#[derive(Default)]
struct Timeline { started_at: AtomicI64, ended_at: AtomicI64 }
enum Outcome { Saved, Failed(String) }
struct Files { part: PathBuf, target: PathBuf, info: PathBuf }

// 录像结束后的结果
#[derive(Debug, PartialEq)]
pub struct Finished {
    pub name: String,
    // 录了多长（秒）
    pub seconds: u64,
    // 没存成的原因代码；存成了、或者正常录完是 None
    pub error: Option<&'static str>,
}

// 管理页上列出来的一段录像
#[derive(Debug, PartialEq, Serialize)]
pub struct RecordingInfo { pub name: String, pub bytes: u64, pub started_at: Option<i64>, pub ended_at: Option<i64> }
// 录像旁边记起止时间的小文件
#[derive(Default, Serialize, Deserialize)]
struct InfoFile { started_at: Option<i64>, ended_at: Option<i64> }

// 录像目录。镜像里设成数据目录下的 recordings（见 Dockerfile 的 RECORDING_DIR）
pub fn directory() -> PathBuf {
    std::env::var_os("RECORDING_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/recordings"))
}

fn file_name(at: chrono::DateTime<chrono::Local>) -> String { at.format(NAME_FORMAT).to_string() + NAME_SUFFIX }

// 给新的一段起名。同一秒里已经有一段（停了马上又开）就往后挪一秒，免得新的一段盖掉旧的
fn free_name(dir: &Path) -> String {
    let mut at = chrono::Local::now();
    loop {
        let name = file_name(at);
        let taken = dir.join(&name).exists() || dir.join(format!("{name}{PART_SUFFIX}")).exists();
        if !taken { return name; }
        at += chrono::Duration::seconds(1);
    }
}

// 管理页只能拿到我们自己起的名字，别的一律不认，路径里的 ../ 之类也就进不来
pub fn is_recording_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(NAME_SUFFIX) else { return false; };
    let Some((date, time)) = stem.split_once('-') else { return false; };
    date.len() == 8 && time.len() == 6 && date.bytes().chain(time.bytes()).all(|byte| byte.is_ascii_digit())
}

// 列出已经存好的录像，新的在前。只认 .mp4：录制中的（.part）和别的文件不列
pub fn list(dir: &Path) -> Vec<RecordingInfo> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![]; };
    let mut found: Vec<RecordingInfo> = entries.flatten().filter_map(|entry| info_of(&entry.path())).collect();
    found.sort_by(|a, b| b.name.cmp(&a.name));
    found
}
fn info_of(path: &Path) -> Option<RecordingInfo> {
    let name = path.file_name()?.to_str()?;
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !is_recording_name(name) || !meta.is_file() { return None; }
    let info = read_info(&path.with_extension(INFO_SUFFIX));
    Some(RecordingInfo { name: name.to_owned(), bytes: meta.len(), started_at: info.started_at, ended_at: info.ended_at })
}
fn read_info(path: &Path) -> InfoFile {
    std::fs::read(path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

// 删除一段录像：文件和它旁边记时间的小文件。文件已经不在了也算删掉
pub fn remove(dir: &Path, name: &str) -> std::io::Result<()> {
    if !is_recording_name(name) { return Err(std::io::ErrorKind::NotFound.into()); }
    let path = dir.join(name);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    std::fs::remove_file(path.with_extension(INFO_SUFFIX)).or_else(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Ok(()),
        _ => Err(error),
    })
}

// 锁被污染说明写盘线程或者收流的循环里有地方 panic 过，这一项照常读写即可
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) }
fn unix_now() -> i64 { chrono::Utc::now().timestamp() }
// 还不是 0 的时间才拿出来，0 表示还没定
fn known(value: i64) -> Option<i64> { (value != 0).then_some(value) }

impl Timeline {
    // 第一块数据到手的时间只记一次
    fn start(&self) {
        if self.started_at.load(Ordering::Relaxed) == 0 { self.started_at.store(unix_now(), Ordering::Relaxed); }
    }
    fn seconds(&self) -> u64 {
        match (known(self.started_at.load(Ordering::Relaxed)), known(self.ended_at.load(Ordering::Relaxed))) {
            (Some(start), Some(end)) => end.saturating_sub(start).max(0) as u64,
            _ => 0,
        }
    }
    fn to_info(&self) -> InfoFile {
        InfoFile { started_at: known(self.started_at.load(Ordering::Relaxed)), ended_at: known(self.ended_at.load(Ordering::Relaxed)) }
    }
}

// ffmpeg 和 ffprobe 的位置。测试时可以用 FFMPEG_BIN 指定别的路径（例如 macOS 上 Homebrew 装的）
pub(crate) fn ffmpeg_path() -> PathBuf { PathBuf::from(std::env::var_os("FFMPEG_BIN").unwrap_or_else(|| FFMPEG.into())) }
#[cfg(test)]
pub(crate) fn ffprobe_path() -> PathBuf { ffmpeg_path().with_file_name("ffprobe") }
// 录像用的 ffmpeg，参数已带好，调用方只要接上输出文件
fn command_ffmpeg() -> Command {
    let mut command = Command::new(ffmpeg_path());
    command.args(FFMPEG_ARGS);
    command
}

// 先记上这块数据占的积压额度。总额超了就不再收：宁可这段录像到此为止，也不让收流的循环等盘
fn reserve(pending: &AtomicUsize, bytes: usize) -> Result<(), FeedError> {
    let mut queued = pending.load(Ordering::Acquire);
    loop {
        let Some(total) = queued.checked_add(bytes).filter(|total| *total <= PENDING_LIMIT_BYTES) else { return Err(FeedError::Overloaded); };
        match pending.compare_exchange_weak(queued, total, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(current) => queued = current,
        }
    }
}

impl Recording {
    // 开始一段：在 dir 里起一个文件，拉起 ffmpeg。log 是 ffmpeg 的报错写到哪里
    pub fn start(dir: &Path, log: Stdio) -> Result<Self> {
        std::fs::create_dir_all(dir).context("recordings directory")?;
        let name = free_name(dir);
        let files = Files {
            part: dir.join(format!("{name}{PART_SUFFIX}")),
            target: dir.join(&name),
            info: dir.join(format!("{}.{INFO_SUFFIX}", name.trim_end_matches(NAME_SUFFIX))),
        };
        let mut child = command_ffmpeg().arg(&files.part).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(log).spawn()?;
        let stdin = child.stdin.take().context("piped FFmpeg input")?;
        let (sender, receiver) = mpsc::sync_channel(QUEUE_SLOTS);
        let shared = Arc::new(Shared::default());
        let writer_shared = Arc::clone(&shared);
        let worker = thread::Builder::new().name("recording".into())
            .spawn(move || run_writer(receiver, stdin, child, files, writer_shared))?;
        Ok(Self { name, sender: Some(sender), shared, worker: Some(worker), error_code: None })
    }
    pub fn name(&self) -> &str { &self.name }
    pub fn is_active(&self) -> bool { self.sender.is_some() }
    // 交给录像一块数据。从不等待：积压满了、或者录像已经结束就报错，由调用方决定怎么办
    pub fn feed(&mut self, bytes: &[u8]) -> Result<(), FeedError> {
        let sender = self.sender.as_ref().ok_or(FeedError::Closed)?;
        self.shared.timeline.start();
        reserve(&self.shared.pending, bytes.len())?;
        sender.try_send(bytes.to_vec()).map_err(|error| {
            self.shared.pending.fetch_sub(bytes.len(), Ordering::AcqRel);
            match error { TrySendError::Full(_) => FeedError::Overloaded, TrySendError::Disconnected(_) => FeedError::Closed }
        })
    }
    // 结束这段录像：之后的数据不再收。返回之前是不是还在录
    pub fn stop(&mut self, reason: StopReason) -> bool {
        if self.sender.take().is_none() { return false; }
        self.shared.timeline.ended_at.store(unix_now(), Ordering::Relaxed);
        if reason == StopReason::Overflow { self.error_code = Some(OVERFLOW_CODE); }
        true
    }
    // 录像存好（或者没存成）之后取一次结果，还没结束返回 None。不等待
    pub fn poll(&mut self) -> Option<Finished> {
        let outcome = lock(&self.shared.outcome).take()?;
        self.worker.take().map(JoinHandle::join);
        Some(Finished { name: self.name.clone(), seconds: self.shared.timeline.seconds(), error: self.error_of(outcome) })
    }
    // 最多等这么久让录像收尾。会话或者服务要结束时用
    pub fn wait(&mut self, limit: Duration) -> Option<Finished> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(finished) = self.poll() { return Some(finished); }
            if Instant::now() >= deadline { return None; }
            thread::sleep(FINALIZE_POLL);
        }
    }
    // 文件没存成是 ffmpeg 的问题；存成了却带着积压超限的标记，说明画面没录全
    fn error_of(&self, outcome: Outcome) -> Option<&'static str> {
        match outcome { Outcome::Saved => self.error_code, Outcome::Failed(_) => Some(FAILED_CODE) }
    }
}
// 没有人调用 stop 就被丢掉（例如会话异常结束）：按会话结束处理，写盘线程照常把文件收尾
impl Drop for Recording {
    fn drop(&mut self) { self.stop(StopReason::SessionEnded); }
}

// 写盘线程：把队列里的数据依次写给 ffmpeg。发送端一关（录像结束）就停，
// 关掉 ffmpeg 的输入让它把文件尾写完，然后改名、记下起止时间。结果放进 shared.outcome
fn run_writer(mut queue: Receiver<Vec<u8>>, stdin: ChildStdin, mut child: Child, files: Files, shared: Arc<Shared>) {
    let pumped = pump(&mut queue, stdin, &shared.pending);
    let outcome = match (pumped, wait_for_exit(&mut child)) {
        (Ok(()), Some(status)) if status.success() => save(&files, &shared.timeline),
        (result, status) => Outcome::Failed(format!("{result:?} {status:?}")),
    };
    if let Outcome::Failed(error) = &outcome {
        crate::log!("RECORDING_FILE name={} saved=false error={error}", file_label(&files.target));
    }
    *lock(&shared.outcome) = Some(outcome);
}
// 一直写到队列关掉为止。每写完一块就归还它占的积压额度
fn pump(queue: &Receiver<Vec<u8>>, mut stdin: ChildStdin, pending: &AtomicUsize) -> std::io::Result<()> {
    while let Ok(chunk) = queue.recv() {
        let result = stdin.write_all(&chunk);
        pending.fetch_sub(chunk.len(), Ordering::AcqRel);
        result?;
    }
    // 关掉输入，ffmpeg 把手里的数据写完、补上文件尾再退出
    drop(stdin);
    Ok(())
}
// 等 ffmpeg 退出。它写完文件尾就会自己退；卡住超过 FINALIZE_LIMIT 就结束它，返回 None
fn wait_for_exit(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + FINALIZE_LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(FINALIZE_POLL),
            _ => { let _ = child.kill(); let _ = child.wait(); return None; }
        }
    }
}
// ffmpeg 正常退出：把 .part 改成正式的文件名，旁边记下起止时间
fn save(files: &Files, timeline: &Timeline) -> Outcome {
    let saved = std::fs::rename(&files.part, &files.target).and_then(|()| write_info(&files.info, timeline));
    match saved {
        Ok(()) => {
            let bytes = std::fs::metadata(&files.target).map(|meta| meta.len()).unwrap_or(0);
            crate::log!("RECORDING_FILE name={} saved=true bytes={} seconds={}", file_label(&files.target), bytes, timeline.seconds());
            Outcome::Saved
        }
        Err(error) => Outcome::Failed(error.to_string()),
    }
}
fn file_label(path: &Path) -> &str { path.file_name().and_then(|name| name.to_str()).unwrap_or("?") }
fn write_info(path: &Path, timeline: &Timeline) -> std::io::Result<()> {
    std::fs::write(path, serde_json::to_vec(&timeline.to_info()).expect("serialize recording info"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xsx-recording-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn recorded(name: &str, bytes: u64, started_at: i64, ended_at: i64) -> RecordingInfo {
        RecordingInfo { name: name.to_owned(), bytes, started_at: Some(started_at), ended_at: Some(ended_at) }
    }

    #[test]
    fn file_names_are_the_local_start_time() {
        let at = chrono::Local.with_ymd_and_hms(2026, 12, 4, 10, 39, 5).unwrap();
        assert_eq!(file_name(at), "20261204-103905.mp4");
    }

    // 同一秒里的名字已经被占用时（上一段刚存好，或者没存完的 .part 还在）往后挪，不覆盖已有的文件
    #[test]
    fn a_taken_name_is_skipped_instead_of_overwritten() {
        let dir = temp_dir("taken");
        std::fs::write(dir.join("20250101-000000.mp4"), b"old").unwrap();
        assert_eq!(free_name(&dir), file_name(chrono::Local::now()), "目录里没有同名的就用当前时间");
        let at = chrono::Local::now();
        let (first, second) = (file_name(at), file_name(at + chrono::Duration::seconds(1)));
        std::fs::write(dir.join(format!("{first}.part")), b"unfinished").unwrap();
        std::fs::write(dir.join(&second), b"next second").unwrap();
        let picked = free_name(&dir);
        assert!(is_recording_name(&picked) && picked > second, "跳过被占的两个名字：{picked}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 管理页拿文件名来下载和删除，所以只认「日期-时间.mp4」这一种写法
    #[test]
    fn only_our_own_recording_names_are_accepted() {
        assert!(is_recording_name("20261204-103905.mp4"));
        for name in ["", "20261204-103905", "20261204-103905.mp4.part", "../../auth/session.json", "20261204-1039a5.mp4",
                     "2026120-103905.mp4", "20261204-10390.mp4", "20261204_103905.mp4", "x20261204-103905.mp4", "20261204-103905.mp4/"] {
            assert!(!is_recording_name(name), "{name} 不该被当成录像文件名");
        }
    }

    #[test]
    fn listing_shows_finished_recordings_newest_first() {
        let dir = temp_dir("list");
        std::fs::write(dir.join("20261204-103905.mp4"), vec![0u8; 300]).unwrap();
        std::fs::write(dir.join("20261204-103905.json"), r#"{"started_at":100,"ended_at":160}"#).unwrap();
        std::fs::write(dir.join("20261204-110000.mp4"), vec![0u8; 200]).unwrap();
        std::fs::write(dir.join("20261204-120000.mp4.part"), b"in progress").unwrap();
        std::fs::write(dir.join("notes.txt"), "not a recording").unwrap();
        std::fs::create_dir(dir.join("20261205-090000.mp4")).unwrap();
        let newest = RecordingInfo { name: "20261204-110000.mp4".to_owned(), bytes: 200, started_at: None, ended_at: None };
        assert_eq!(list(&dir), vec![newest, recorded("20261204-103905.mp4", 300, 100, 160)]);
        let empty = temp_dir("empty");
        assert!(list(&empty).is_empty());
        assert!(list(&empty.join("nowhere")).is_empty(), "目录还没有时按没有录像算");
        std::fs::remove_dir_all(dir).unwrap();
        std::fs::remove_dir_all(empty).unwrap();
    }

    // 积压按字节算：够放就收，放不下就报「跟不上」，从不等待
    #[test]
    fn pending_bytes_are_capped_without_waiting() {
        let pending = AtomicUsize::new(0);
        assert_eq!(reserve(&pending, 16 * 1024 * 1024), Ok(()));
        assert_eq!(reserve(&pending, 16 * 1024 * 1024), Ok(()));
        assert_eq!(reserve(&pending, 1), Err(FeedError::Overloaded));
        pending.fetch_sub(1024, Ordering::AcqRel);
        assert_eq!(reserve(&pending, 1024), Ok(()), "写盘线程归还额度之后又能收了");
        assert_eq!(reserve(&pending, usize::MAX), Err(FeedError::Overloaded), "溢出也算放不下");
    }

    #[test]
    fn removing_a_recording_takes_its_info_file_too() {
        let dir = temp_dir("remove");
        std::fs::write(dir.join("20261204-103905.mp4"), b"video").unwrap();
        std::fs::write(dir.join("20261204-103905.json"), b"{}").unwrap();
        std::fs::write(dir.join("20261204-110000.mp4"), b"video").unwrap();
        assert_eq!(list(&dir).len(), 2);
        remove(&dir, "20261204-103905.mp4").unwrap();
        remove(&dir, "20261204-103905.mp4").unwrap();
        assert!(remove(&dir, "../../auth/session.json").is_err(), "不是录像文件名的删不了");
        assert_eq!(list(&dir).len(), 1, "只删指定的那一段");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recording_state_has_a_shape_the_page_can_read() {
        let value = serde_json::to_value(RecordingState::recording("20261204-103905.mp4", 100)).unwrap();
        assert_eq!(value, serde_json::json!({"phase":"recording","name":"20261204-103905.mp4","started_at":100,"error":null}));
        let failed = RecordingState::finished(Some(RecordingError { code: OVERFLOW_CODE, name: "20261204-103905.mp4".to_owned() }));
        assert_eq!(failed.current_name(), None);
        assert_eq!(serde_json::to_value(&failed).unwrap()["error"]["code"], "recording_overflow");
    }

    // 下面两个用例需要系统里有 ffmpeg，默认跳过，在装了 ffmpeg 的环境里加 --ignored 运行
    fn dev_null() -> Stdio { Stdio::from(std::fs::File::open("/dev/null").unwrap()) }

    // 喂给 ffmpeg 的不是它能认的数据：它退出，这段录像报「没存成」，不进录像列表
    #[test] #[ignore="需要系统里有 ffmpeg"]
    fn a_dead_ffmpeg_is_reported_and_nothing_enters_the_list() {
        let dir = temp_dir("dead");
        let mut recording = Recording::start(&dir, dev_null()).unwrap();
        assert!(is_recording_name(recording.name()), "文件名按开始的本地时间起");
        recording.feed(b"this is not a matroska stream").unwrap();
        assert!(recording.stop(StopReason::User));
        assert!(!recording.stop(StopReason::User), "停过一次再停，之前已经不在录了");
        let finished = recording.wait(Duration::from_secs(60)).expect("ffmpeg 应该很快就退出");
        assert_eq!(finished.error, Some(FAILED_CODE));
        assert!(!dir.join(&finished.name).exists(), "没存成的不改成正式的文件名");
        assert!(list(&dir).is_empty(), "没存成的不进列表");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
