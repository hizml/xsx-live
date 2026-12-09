// 按主机的同步报告给声音定时间轴的起点。
// 主机给声音和画面标的时间戳是两套，各数各的，起点互不相干，接收端没法直接比。
// 主机每隔几秒为每种流发一份同步报告（RTCP 发送报告）：主机时钟走到某一刻时，这条流的时间戳是多少。
// 画面和声音各有一份报告，就能知道同一主机时刻的画面和声音各是什么，不用看它们什么时候到达
use std::time::SystemTime;

// 主机给两种流的时间戳每秒各走多少个刻度
const VIDEO_CLOCK_HZ: u64 = 90_000;
const AUDIO_CLOCK_HZ: u64 = 48_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Video,
    Audio,
}

impl Stream {
    pub fn label(self) -> &'static str {
        match self {
            Stream::Video => "video",
            Stream::Audio => "audio",
        }
    }

    pub fn clock_hz(self) -> u64 {
        match self {
            Stream::Video => VIDEO_CLOCK_HZ,
            Stream::Audio => AUDIO_CLOCK_HZ,
        }
    }

    pub fn slot(self) -> usize {
        match self {
            Stream::Video => 0,
            Stream::Audio => 1,
        }
    }
}

// 主机发来的一份同步报告：主机时钟走到 ntp_us（1970 年以来的微秒）时，这条流的时间戳折合 rtp_us 微秒。
// 时间戳 32 位会回绕，报告里的值不一定跟媒体时间戳的回绕扩展对得上，所以还记着一圈有多长
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Report {
    pub ntp_us: i64,
    pub rtp_us: i64,
    wrap_us: i64,
}

impl Report {
    // rtp 是报告里时间戳的刻度数，clock_hz 是这种流的时钟频率
    pub fn new(ntp: SystemTime, rtp: u64, clock_hz: u64) -> Self {
        let hz = clock_hz as i64;
        Self { ntp_us: unix_micros(ntp), rtp_us: rtp as i64 * 1_000_000 / hz, wrap_us: (1i64 << 32) * 1_000_000 / hz }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    // 还在等两种流的同步报告
    #[default]
    Waiting,
    // 声音的起点按同步报告定了
    Aligned,
    // 没用上同步报告：声音的起点按第一个包到达的时刻，和原来一样
    Unaligned,
}

// 画面时间轴上的一个已知点：源时间戳是 source_us 的这一帧，输出时间戳是 out_us
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub source_us: u64,
    pub out_us: i64,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Aligner {
    state: State,
    reports: [Option<Report>; 2],
}

impl Aligner {
    pub fn state(&self) -> State {
        self.state
    }

    // 记下一种流的报告。已经不等待了就不记，返回有没有记下
    pub fn report(&mut self, stream: Stream, report: Report) -> bool {
        if self.state != State::Waiting {
            return false;
        }
        self.reports[stream.slot()] = Some(report);
        true
    }

    // 两种流的报告是不是都到齐了
    pub fn is_complete(&self) -> bool {
        self.state == State::Waiting && self.reports.iter().all(Option::is_some)
    }

    // 不再等了。aligned 表示声音的起点按报告定了
    pub fn finish(&mut self, aligned: bool) {
        self.state = if aligned { State::Aligned } else { State::Unaligned };
    }

    // 声音包 audio_source_us 在画面时间轴上的位置。画面首帧的源时间戳是 video.source_us、输出时间戳是 video.out_us。
    // 依次是：画面首帧到画面报告那一刻过了多久（按画面的时间戳算），同一主机时刻换到声音的报告上（按主机时钟算），
    // 再从那一刻到这个声音包过了多久（按声音的时间戳算）
    pub fn audio_start(&self, video: Anchor, audio_source_us: u64) -> Option<i64> {
        let video_report = self.reports[Stream::Video.slot()]?;
        let audio_report = self.reports[Stream::Audio.slot()]?;
        let video_rtp = unwrap_near(video_report.rtp_us, video.source_us as i64, video_report.wrap_us);
        let audio_rtp = unwrap_near(audio_report.rtp_us, audio_source_us as i64, audio_report.wrap_us);
        let to_video_report = video_rtp - video.source_us as i64;
        let between_reports = audio_report.ntp_us - video_report.ntp_us;
        let to_audio_packet = audio_source_us as i64 - audio_rtp;
        Some(video.out_us + to_video_report + between_reports + to_audio_packet)
    }
}

// 时间戳每 wrap_us 微秒转一圈。把报告里的时间戳挪到离 near 最近的那一圈上
fn unwrap_near(value: i64, near: i64, wrap_us: i64) -> i64 {
    value + (near - value + wrap_us / 2).div_euclid(wrap_us) * wrap_us
}

fn unix_micros(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => since.as_micros() as i64,
        Err(error) => -(error.duration().as_micros() as i64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const S: i64 = 1_000_000;

    fn video_report(ntp_us: i64, rtp_us: i64) -> Report {
        Report { ntp_us, rtp_us, wrap_us: (1i64 << 32) * 1_000_000 / VIDEO_CLOCK_HZ as i64 }
    }

    fn audio_report(ntp_us: i64, rtp_us: i64) -> Report {
        Report { ntp_us, rtp_us, wrap_us: (1i64 << 32) * 1_000_000 / AUDIO_CLOCK_HZ as i64 }
    }

    // 两种流同时开始、同时到达：同一主机时刻的声音和画面，时间戳之差是固定的 70 秒
    fn aligned(start_ntp_us: i64) -> Aligner {
        let mut aligner = Aligner::default();
        aligner.report(Stream::Video, video_report(start_ntp_us + 2 * S, 12 * S));
        aligner.report(Stream::Audio, audio_report(start_ntp_us + 2 * S, 82 * S));
        aligner
    }

    #[test]
    fn a_report_is_reduced_to_microseconds() {
        let report = Report::new(SystemTime::UNIX_EPOCH + Duration::from_micros(1_500_000), 900_000, VIDEO_CLOCK_HZ);
        assert_eq!(report.ntp_us, 1_500_000);
        assert_eq!(report.rtp_us, 10 * S);
        assert_eq!(report.wrap_us, 47_721_858_844);
        let audio = Report::new(SystemTime::UNIX_EPOCH, 48, AUDIO_CLOCK_HZ);
        assert_eq!(audio.rtp_us, 1_000);
        assert_eq!(audio.wrap_us, 89_478_485_333);
    }

    #[test]
    fn a_time_before_1970_counts_negative() {
        assert_eq!(unix_micros(SystemTime::UNIX_EPOCH - Duration::from_micros(3)), -3);
        assert_eq!(unix_micros(SystemTime::UNIX_EPOCH), 0);
    }

    #[test]
    fn both_reports_are_needed() {
        let mut aligner = Aligner::default();
        assert_eq!(aligner.state(), State::Waiting);
        assert!(!aligner.is_complete());
        assert!(aligner.report(Stream::Video, video_report(0, 0)));
        assert!(!aligner.is_complete(), "只有画面的报告还不够");
        assert!(aligner.report(Stream::Audio, audio_report(0, 0)));
        assert!(aligner.is_complete());
    }

    // 画面首帧在输出时间轴的 0.43 秒，声音首包比它晚 3.6 秒才到，但两者的内容只差 0.17 秒。
    // 按报告算，声音首包要放在画面首帧之后 0.169 秒，而不是 3.6 秒之后
    #[test]
    fn audio_follows_the_host_clock_not_the_arrival() {
        let aligner = aligned(1_794_000_000 * S);
        let first_video_out = 431_803;
        let anchor = Anchor { source_us: 10 * S as u64, out_us: first_video_out };
        let audio_source = (80 * S + 168_894) as u64;
        let out = aligner.audio_start(anchor, audio_source).expect("两种报告都有");
        assert_eq!(out - first_video_out, 168_894);
    }

    #[test]
    fn a_later_report_of_the_same_stream_replaces_the_earlier_one() {
        let mut aligner = aligned(0);
        let anchor = Anchor { source_us: 10 * S as u64, out_us: 1_000_000 };
        // 新报告说：同一主机时刻下，声音的时间戳比上一份报告说的早 0.5 秒（82 秒的时刻对应的主机时钟从 2 秒变成 2.5 秒）。
        // 那么同一个声音包对应的时刻就晚了 0.5 秒
        assert!(aligner.report(Stream::Audio, audio_report(3 * S, 82 * S + 500_000)));
        let out = aligner.audio_start(anchor, (80 * S + 168_894) as u64).expect("两种报告都有");
        assert_eq!(out - anchor.out_us, 168_894 + 500_000);
    }

    #[test]
    fn reports_after_the_wait_are_ignored() {
        let mut aligner = Aligner::default();
        aligner.finish(false);
        assert!(!aligner.report(Stream::Video, video_report(0, 0)));
        assert!(!aligner.is_complete());
        assert_eq!(aligner.state(), State::Unaligned);
        aligner.finish(true);
        assert_eq!(aligner.state(), State::Aligned);
    }

    #[test]
    fn a_missing_report_leaves_the_start_undecided() {
        let mut aligner = Aligner::default();
        aligner.report(Stream::Video, video_report(0, 10 * S));
        let anchor = Anchor { source_us: 10 * S as u64, out_us: 0 };
        assert_eq!(aligner.audio_start(anchor, 0), None, "没有声音的报告就定不了");
    }

    // 报告里的时间戳差了一整圈（画面 13.25 小时一圈）：要按离媒体时间戳最近的那一圈算
    #[test]
    fn a_report_one_lap_off_is_brought_next_to_the_media() {
        let mut aligner = aligned(0);
        let lap = (1i64 << 32) * 1_000_000 / VIDEO_CLOCK_HZ as i64;
        aligner.report(Stream::Video, video_report(2 * S, 12 * S - lap));
        let anchor = Anchor { source_us: 10 * S as u64, out_us: 0 };
        let out = aligner.audio_start(anchor, (80 * S + 168_894) as u64).expect("两种报告都有");
        assert_eq!(out, 168_894);
    }

    #[test]
    fn unwrap_moves_to_the_nearest_lap() {
        assert_eq!(unwrap_near(10, 14, 100), 10, "差不到半圈不动");
        assert_eq!(unwrap_near(10, -14, 100), 10);
        assert_eq!(unwrap_near(10, 95, 100), 110);
        assert_eq!(unwrap_near(10, -95, 100), -90);
    }

    #[test]
    fn streams_have_their_own_clocks() {
        assert_eq!(Stream::Video.clock_hz(), VIDEO_CLOCK_HZ);
        assert_eq!(Stream::Audio.clock_hz(), AUDIO_CLOCK_HZ);
        assert_eq!(Stream::Video.label(), "video");
        assert_eq!(Stream::Audio.label(), "audio");
    }
}
