// 诊断记录：只写日志，不碰任何数据。
// 用来查「声音的时间戳比画面早」从哪来。每个会话开头的一段里，画面和声音每到达一帧（一个包）记一行：
// 收齐的时刻、这一帧第一个包到达的时刻、主机给的时间戳；主机发来的同步报告（RTCP 发送报告，
// 里面是主机时钟和它的时间戳的对应关系）每份记一行。拿到数据、定下修法以后撤掉
use std::time::{Instant, SystemTime};

use str0m::media::{MediaData, Mid, SenderFeedback};

// 每种流各记这么多帧（包）：画面约 5 秒，声音约 6 秒
const FRAME_LIMIT: u32 = 300;
// 同步报告一般几秒一份，记 4 份够看主机时钟稳不稳
const REPORT_LIMIT: u32 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
}

impl Kind {
    // 数据通道里画面那条流的中层标识（mid）是建会话时定下的，和声音的不一样
    pub fn from_mid(mid: Mid, video_mid: Mid) -> Self {
        if mid == video_mid { Kind::Video } else { Kind::Audio }
    }

    fn slot(self) -> usize {
        match self {
            Kind::Video => 0,
            Kind::Audio => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Audio => "audio",
        }
    }
}

// 一帧画面或一个声音包到达时的情况。时刻都是会话开始以来的微秒数
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrival {
    // 这一帧收齐、交给我们的时刻。接收端写下的时间戳就是从这一刻起算的
    pub done_us: u64,
    // 这一帧第一个包到达的时刻。和收齐的时刻相差越大，说明这一帧传得越慢
    pub first_us: u64,
    // 主机给的时间戳，换算成微秒
    pub source_us: u64,
    pub bytes: u64,
    // 这一帧首尾两个包的序号，各 16 位。中间丢过包时跨度会比收到的包数大
    pub first_seq: u16,
    pub last_seq: u16,
    pub is_complete: bool,
    pub is_keyframe: bool,
}

impl Arrival {
    pub fn from_media(data: &MediaData, started: Instant, now: Instant) -> Self {
        Self {
            done_us: microseconds_since(now, started),
            first_us: microseconds_since(data.network_time, started),
            source_us: data.time.as_micros(),
            bytes: data.data.len() as u64,
            first_seq: data.seq_range.start().as_u16(),
            last_seq: data.seq_range.end().as_u16(),
            is_complete: data.contiguous,
            is_keyframe: data.is_keyframe(),
        }
    }
}

// 主机发来的一份同步报告：主机时钟的一个读数，和同一时刻对应的时间戳
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncReport {
    // 这份报告到达的时刻，会话开始以来的微秒数
    pub at_us: u64,
    pub ssrc: u32,
    // 主机的时钟，换算成 1970 年以来的微秒数
    pub ntp_us: u64,
    // 和上面这个时刻对应的时间戳，以及这份报告认定的时钟频率（每秒多少个刻度）
    pub rtp: u64,
    pub clock: u32,
    pub packets: u32,
    pub octets: u32,
}

impl SyncReport {
    pub fn from_feedback(feedback: &SenderFeedback, started: Instant) -> Self {
        let info = feedback.sender_info;
        Self {
            at_us: microseconds_since(feedback.received_at, started),
            ssrc: *info.ssrc,
            ntp_us: unix_micros(info.ntp_time),
            rtp: info.rtp_time.numer(),
            clock: info.rtp_time.denom(),
            packets: info.sender_packet_count,
            octets: info.sender_octet_count,
        }
    }
}

// 一个会话的诊断记录。帧和同步报告各记到上限为止，之后不再写
#[derive(Debug)]
pub struct Probe {
    frames: [u32; 2],
    reports: [u32; 2],
}

impl Probe {
    // 开头先记一行本机时钟，日志里的相对时刻靠它对上具体时间
    pub fn new(started: Instant) -> Self {
        let unix_us = unix_micros(SystemTime::now());
        let at_us = microseconds_since(Instant::now(), started);
        crate::log!("MEDIA_PROBE kind=clock unix_us={unix_us} at_us={at_us}");
        Self { frames: [0; 2], reports: [0; 2] }
    }

    pub fn media(&mut self, kind: Kind, arrival: &Arrival) {
        let count = &mut self.frames[kind.slot()];
        let line = next_line(count, FRAME_LIMIT, |index| arrival_line(kind, index, arrival));
        if let Some(line) = line { crate::log!("{line}"); }
    }

    pub fn report(&mut self, kind: Kind, report: &SyncReport) {
        let count = &mut self.reports[kind.slot()];
        let line = next_line(count, REPORT_LIMIT, |index| report_line(kind, index, report));
        if let Some(line) = line { crate::log!("{line}"); }
    }
}

// 记到上限为止：返回这一条的编号和内容，满了返回 None
fn next_line(count: &mut u32, limit: u32, line: impl FnOnce(u32) -> String) -> Option<String> {
    if *count >= limit { return None; }
    *count += 1;
    Some(line(*count))
}

fn arrival_line(kind: Kind, index: u32, arrival: &Arrival) -> String {
    format!(
        "MEDIA_PROBE kind={} index={index} done_us={} first_us={} source_us={} bytes={} seq={}-{} complete={} key={}",
        kind.label(),
        arrival.done_us,
        arrival.first_us,
        arrival.source_us,
        arrival.bytes,
        arrival.first_seq,
        arrival.last_seq,
        arrival.is_complete,
        arrival.is_keyframe
    )
}

fn report_line(kind: Kind, index: u32, report: &SyncReport) -> String {
    format!(
        "SYNC_REPORT kind={} index={index} at_us={} ssrc={} ntp_us={} rtp={} clock={} packets={} octets={}",
        kind.label(),
        report.at_us,
        report.ssrc,
        report.ntp_us,
        report.rtp,
        report.clock,
        report.packets,
        report.octets
    )
}

// instant 比 started 晚多少微秒。媒体和报告都在会话开始以后才到，早了只会是取时刻的先后问题，按 0 记
fn microseconds_since(instant: Instant, started: Instant) -> u64 {
    instant.saturating_duration_since(started).as_micros() as u64
}

// 1970 年以前的读数按 0 记
fn unix_micros(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |since| since.as_micros() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn arrival() -> Arrival {
        Arrival {
            done_us: 215_000,
            first_us: 180_000,
            source_us: 9_876_543_210,
            bytes: 97_123,
            first_seq: 1000,
            last_seq: 1069,
            is_complete: true,
            is_keyframe: true,
        }
    }

    fn report() -> SyncReport {
        SyncReport {
            at_us: 2_345_678,
            ssrc: 1_234_567_890,
            ntp_us: 1_794_000_000_000_000,
            rtp: 987_700_000,
            clock: 90_000,
            packets: 4096,
            octets: 1_048_576,
        }
    }

    #[test]
    fn lines_stop_at_the_limit() {
        let mut count = 0;
        let written = (0..5).map(|_| next_line(&mut count, 3, |index| format!("line {index}"))).collect::<Vec<_>>();
        assert_eq!(written, [Some("line 1".into()), Some("line 2".into()), Some("line 3".into()), None, None]);
    }

    #[test]
    fn an_arrival_line_names_the_times_the_size_and_the_packets() {
        assert_eq!(
            arrival_line(Kind::Video, 7, &arrival()),
            "MEDIA_PROBE kind=video index=7 done_us=215000 first_us=180000 source_us=9876543210 bytes=97123 seq=1000-1069 complete=true key=true"
        );
    }

    #[test]
    fn a_report_line_carries_the_host_clock_and_its_timestamp() {
        assert_eq!(
            report_line(Kind::Audio, 2, &report()),
            "SYNC_REPORT kind=audio index=2 at_us=2345678 ssrc=1234567890 ntp_us=1794000000000000 rtp=987700000 clock=90000 packets=4096 octets=1048576"
        );
    }

    #[test]
    fn a_new_probe_has_recorded_nothing() {
        let probe = Probe { frames: [0; 2], reports: [0; 2] };
        assert_eq!(probe.frames, [0; 2]);
        assert_eq!(probe.reports, [0; 2]);
    }

    #[test]
    fn the_video_stream_is_told_by_its_mid() {
        let video = Mid::from("0");
        let audio = Mid::from("1");
        assert_eq!(Kind::from_mid(video, video), Kind::Video);
        assert_eq!(Kind::from_mid(audio, video), Kind::Audio);
    }

    #[test]
    fn times_before_the_session_start_count_as_zero() {
        let started = Instant::now();
        assert_eq!(microseconds_since(started, started), 0);
        assert_eq!(microseconds_since(started - Duration::from_millis(5), started), 0);
    }

    #[test]
    fn the_host_clock_is_reduced_to_microseconds_since_1970() {
        let time = SystemTime::UNIX_EPOCH + Duration::from_micros(1_500_000);
        assert_eq!(unix_micros(time), 1_500_000);
        assert_eq!(unix_micros(SystemTime::UNIX_EPOCH), 0);
    }
}
