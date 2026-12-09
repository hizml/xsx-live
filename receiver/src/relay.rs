use anyhow::{Result,bail};
use crate::recorder::{FeedError,Finished,Recording,SHUTDOWN_FINALIZE_WAIT,StartFailure,StopReason};
use crate::sync::{Aligner,Anchor,Report,State,Stream};
use std::{path::{Path,PathBuf},process::{Child,ChildStdin,Command,Stdio},time::{Instant,SystemTime},fs::OpenOptions,io::Write,collections::VecDeque,os::unix::fs::OpenOptionsExt};
// 一帧音视频数据：从 WebRTC 收到的数据里取出分发用得上的部分
#[derive(Clone,Copy)]
pub struct Sample<'a>{pub data:&'a [u8],pub time:u64,pub is_contiguous:bool,pub is_keyframe:bool}
fn id(n:u32)->Vec<u8>{let a=n.to_be_bytes();a[a.iter().position(|v|*v!=0).unwrap_or(3)..].to_vec()}
fn size(n:usize)->Vec<u8>{for width in 1..=8{if (n as u64)<(1u64<<(7*width))-1{let v=(1u64<<(7*width))|n as u64;return v.to_be_bytes()[8-width..].to_vec();}}unreachable!()}
fn element(tag:u32,data:&[u8])->Vec<u8>{let mut b=id(tag);b.extend(size(data.len()));b.extend_from_slice(data);b}
fn uint(tag:u32,n:u64)->Vec<u8>{let a=n.to_be_bytes();element(tag,&a[a.iter().position(|v|*v!=0).unwrap_or(7)..])}
fn text(tag:u32,s:&str)->Vec<u8>{element(tag,s.as_bytes())}
fn join(v:&[Vec<u8>])->Vec<u8>{v.concat()}
fn nals(b:&[u8])->Vec<&[u8]>{
 let mut starts=vec![];let mut i=0;while i+3<=b.len(){if i+4<=b.len()&&b[i..i+4]==[0,0,0,1]{starts.push((i,i+4));i+=4;}else if b[i..i+3]==[0,0,1]{starts.push((i,i+3));i+=3;}else{i+=1;}}
 if starts.is_empty(){return if b.is_empty(){vec![]}else{vec![b]};}
 starts.iter().enumerate().filter_map(|(j,(_,from))|{let to=starts.get(j+1).map(|v|v.0).unwrap_or(b.len());if *from<to{Some(&b[*from..to])}else{None}}).collect()
}
struct Bits{b:Vec<u8>,i:usize}
impl Bits{
 fn bit(&mut self)->Result<u32>{if self.i>=self.b.len()*8{bail!("Truncated H264 SPS");}let v=(self.b[self.i/8]>>(7-self.i%8))&1;self.i+=1;Ok(v as u32)}
 fn n(&mut self,n:usize)->Result<u32>{let mut v=0;for _ in 0..n{v=(v<<1)|self.bit()?;}Ok(v)}
 fn ue(&mut self)->Result<u32>{let mut zeros=0;while self.bit()?==0{zeros+=1;if zeros>30{bail!("Invalid SPS integer");}}Ok(((1u32<<zeros)-1)+self.n(zeros)?)}
 fn se(&mut self)->Result<i32>{let n=self.ue()?;Ok(if n%2==1{((n+1)/2)as i32}else{-((n/2)as i32)})}
}
fn dimensions(s:&[u8])->Result<(u32,u32)>{
 let mut b=Vec::new();let mut zero=0;for &v in &s[1..]{if zero>=2&&v==3{zero=0;continue;}b.push(v);zero=if v==0{zero+1}else{0};}
 let mut r=Bits{b,i:0};let profile=r.n(8)?;r.n(16)?;r.ue()?;let mut chroma=1;
 if [100,110,122,244,44,83,86,118,128,138,139,134,135].contains(&profile){
  chroma=r.ue()?;if chroma==3&&r.bit()?==1{chroma=0;}r.ue()?;r.ue()?;r.bit()?;
  if r.bit()?==1{for index in 0..if chroma==3{12}else{8}{if r.bit()?==1{let mut last=8i32;let mut next=8i32;for _ in 0..if index<6{16}else{64}{if next!=0{next=(last+r.se()?+256)%256;}if next!=0{last=next;}}}}}
 }
 r.ue()?;let poc=r.ue()?;if poc==0{r.ue()?;}else if poc==1{r.bit()?;r.se()?;r.se()?;let count=r.ue()?;if count>255{bail!("Invalid SPS cycle");}for _ in 0..count{r.se()?;}}
 r.ue()?;r.bit()?;let w=(r.ue()?+1)*16;let hm=r.ue()?+1;let frame=r.bit()?;if frame==0{r.bit()?;}r.bit()?;let(mut left,mut right,mut top,mut bottom)=(0,0,0,0);
 if r.bit()?==1{left=r.ue()?;right=r.ue()?;top=r.ue()?;bottom=r.ue()?;}
 let cx=if chroma==1||chroma==2{2}else{1};let cy=if chroma==1{2*(2-frame)}else{2-frame};
 let width=w.saturating_sub((left+right)*cx);let height=((2-frame)*hm*16).saturating_sub((top+bottom)*cy);
 if width==0||height==0||width>8192||height>8192{bail!("Invalid source dimensions");}Ok((width,height))
}
// 源时间戳倒退超过这么多就认为主机重新配置了编码器；网络乱序造成的倒退只有几毫秒
const SOURCE_REWIND_US:u64=1_000_000;
#[derive(Default)]
struct Clock{first:Option<(u64,u64)>,last:Option<(u64,u64)>}
impl Clock{
 // 把源时间戳换算成输出时间戳（毫秒）。主机重新配置编码器后源时间戳可能从头开始，
 // 这时重新对齐，让输出时间戳保持单调递增，画面和声音不会错位
 fn timestamp(&mut self,source:u64,elapsed:u64)->u64{
  let(src,out)=*self.first.get_or_insert((source,elapsed));
  let mut stamp=out.saturating_add(source.saturating_sub(src));
  if self.last.is_some_and(|(last_in,_)|source.saturating_add(SOURCE_REWIND_US)<last_in){
   stamp=self.last.map_or(stamp,|(_,last_out)|last_out+1000);
   self.first=Some((source,stamp));
  }
  self.last=Some((source,stamp));
  stamp/1000
 }
 // 把这条流时间轴的起点定在指定的位置：源时间戳 source 的输出时间戳是 out（微秒）。
 // 平时的起点是首包到达的时刻；按主机的同步报告对齐时，声音的起点由报告算出来
 fn anchor(&mut self,source:u64,out:u64){self.first=Some((source,out));}
}
// 新旧两份 SPS 各自的画面尺寸
fn sps_sizes(current:&[u8],incoming:&[u8])->Result<((u32,u32),(u32,u32))>{Ok((dimensions(current)?,dimensions(incoming)?))}
fn hex(bytes:&[u8])->String{bytes.iter().map(|b|format!("{b:02x}")).collect()}
pub struct MediaRelay{
 child:Child,pipe:Option<ChildStdin>,started:Instant,video_clock:Clock,audio_clock:Clock,sps:Vec<u8>,pps:Vec<u8>,ready:bool,await_key:bool,cluster:Option<u64>,queued_audio:VecDeque<(u64,Vec<u8>)>,pub video_frames:u64,pub audio_packets:u64,tape:Tape,
 sync:Aligner,pending:Vec<Pending>,pending_bytes:usize,hold_since:Option<u64>,reports_logged:[u32;2],limits:Limits,is_replaying:bool,
 // 测试用：实际写出去的每一帧（包）的源时间戳和输出时间戳
 #[cfg(test)] stamps:Vec<Stamp>
}
// Matroska 里视频轨和音频轨的编号（轨道从 1 数起）
const VIDEO_TRACK:u8=1;
const AUDIO_TRACK:u8=2;
// 每个会话开头等主机的同步报告，最多等这么久，从第一个包到达算起。真机上两种流都到齐要 0.8 到 4.1 秒
const SYNC_WAIT_US:u64=6_000_000;
// 等待期间攒下的数据最多这么多（27 Mbps 下 6 秒约 20 MB），超过了就不等了
const SYNC_HOLD_BYTES:usize=64*1024*1024;
// 同步报告算出的声音起点离「按到达时刻」差这么多以上，就认为报告不对、不采用。真机上挪动最多见过 3.7 秒
const SYNC_TRUST_US:i64=10_000_000;
// 每种流的同步报告最多记几份进日志
const SYNC_LOG_REPORTS:u32=4;
// 画面还没开始时声音先攒着，最多这么多包
const QUEUED_AUDIO_LIMIT:usize=200;
// 等主机的同步报告时用的限度。平时用默认值，测试里可以缩短
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub struct Limits{pub wait_us:u64,pub hold_bytes:usize}
impl Default for Limits{fn default()->Self{Self{wait_us:SYNC_WAIT_US,hold_bytes:SYNC_HOLD_BYTES}}}
// 等主机的同步报告期间先攒着的一帧画面或一个声音包。arrived 是它收齐的时刻（自己启动以来的微秒）
struct Pending{track:u8,time:u64,arrived:u64,is_contiguous:bool,is_keyframe:bool,data:Vec<u8>}
impl Pending{
 fn at(track:u8,sample:Sample<'_>,arrived:u64)->Self{Self{track,time:sample.time,arrived,is_contiguous:sample.is_contiguous,is_keyframe:sample.is_keyframe,data:sample.data.to_vec()}}
}
#[cfg(test)]
#[derive(Debug)]
struct Stamp{track:u8,time:u64,arrived_ms:u64,out_ms:u64}
// 等待是怎么结束的：对齐了，或者没等到的原因
#[derive(Debug,PartialEq)]
enum Outcome{Aligned,Unaligned(&'static str)}
fn first_of(pending:&[Pending],track:u8)->Option<&Pending>{pending.iter().find(|p|p.track==track)}
// 录像的分接口：分发给 ffmpeg 的数据从这里再抄一份给录像。录像要从视频关键帧开始录（解码得从关键帧起），
// 所以先等下一个关键帧；Matroska 的头、簇的开头要补在它前面，它拿到的才是一份完整的流
#[derive(Default)]
struct Tape{recording:Option<Recording>,header:Vec<u8>,header_sent:bool,started:bool,cluster_open:bool}
 // 抄过去的一段数据是什么：一个簇的开头，或者一块音视频
#[derive(Clone,Copy,PartialEq)]
enum Piece{Cluster,Block}
// 簇的开头：簇的编号、不写长度（一直往里写）、时间基准
fn cluster_header(base:u64)->Vec<u8>{join(&[id(0x1F43B675),vec![1,255,255,255,255,255,255,255],uint(0xE7,base)])}
impl Tape{
 // 录像还在进行，并且已经轮到它开始收：过了起始的那个关键帧，或者这一块就是起始的关键帧
 fn accepts(&self,piece:Piece,starts_now:bool)->bool{self.recording.as_ref().is_some_and(Recording::is_active)&&(self.started||piece==Piece::Block&&starts_now)}
 // 抄一份给录像。录像那边出错只是录像到此为止，分发照常进行
 fn copy(&mut self,bytes:&[u8],piece:Piece,starts_now:bool,cluster:Option<u64>){
  if !self.accepts(piece,starts_now){return;}
  let result=self.deliver(bytes,piece,cluster);
  if result==Err(FeedError::Overloaded){self.stop(StopReason::Overflow);}
  if result.is_ok(){if piece==Piece::Cluster{self.cluster_open=true;}else{self.started=true;}}
 }
 fn deliver(&mut self,bytes:&[u8],piece:Piece,cluster:Option<u64>)->Result<(),FeedError>{
  let header=&self.header;let Some(recording)=self.recording.as_mut()else{return Err(FeedError::Closed);};
  if !self.header_sent{recording.feed(header)?;self.header_sent=true;}
  // 录像是从一个簇的中间开始的：这个簇的开头没抄给它，按同一个时间基准先补上
  if piece==Piece::Block&&!self.cluster_open{recording.feed(&cluster_header(cluster.unwrap_or(0)))?;self.cluster_open=true;}
  recording.feed(bytes)
 }
 fn stop(&mut self,reason:StopReason)->bool{self.recording.as_mut().is_some_and(|recording|recording.stop(reason))}
}
 // 一帧视频要不要写进输出
 #[derive(Debug,PartialEq)]
 enum FrameDecision{Write,WaitForKey}
 // 帧不完整（中间丢了 UDP 包）就一律不写，关键帧也不例外：残缺的关键帧一旦写出去，
 // 后面依赖它的一整组帧都会解码报错，播放端表现为卡顿和花屏。丢过帧之后，等下一个完整的关键帧再继续
 fn frame_decision(is_contiguous:bool,is_key:bool,awaiting_key:bool)->FrameDecision{
  if !is_contiguous||awaiting_key&&!is_key{FrameDecision::WaitForKey}else{FrameDecision::Write}
 }
impl MediaRelay{
 pub fn new(url:&str)->Result<Self>{Self::with_limits(url,Limits::default())}
 pub fn with_limits(url:&str,limits:Limits)->Result<Self>{
  let mut child=Self::spawn_ffmpeg(url)?;let pipe=Some(child.stdin.take().expect("piped FFmpeg input"));
  Ok(Self{child,pipe,started:Instant::now(),video_clock:Clock::default(),audio_clock:Clock::default(),sps:vec![],pps:vec![],ready:false,await_key:true,cluster:None,queued_audio:VecDeque::new(),video_frames:0,audio_packets:0,tape:Tape::default(),sync:Aligner::default(),pending:vec![],pending_bytes:0,hold_since:None,reports_logged:[0;2],limits,is_replaying:false,#[cfg(test)] stamps:vec![]})
 }
 fn spawn_ffmpeg(url:&str)->Result<Child>{
  Ok(Command::new(crate::recorder::ffmpeg_path()).args(["-hide_banner","-nostdin","-loglevel","warning","-fflags","+genpts+discardcorrupt","-analyzeduration","1000000","-probesize","2000000","-f","matroska","-i","pipe:0","-map","0:v:0","-map","0:a:0","-c:v","copy","-c:a","aac","-ar","48000","-ac","2","-b:a","160k","-af","aresample=async=1:first_pts=0","-max_interleave_delta","1000000","-flvflags","no_duration_filesize","-f","flv","-rw_timeout","8000000"]).arg(url).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Self::ffmpeg_log()?).spawn()?)
 }
 // ffmpeg 的报错写进状态目录里的 ffmpeg.log，超过 2MB 先转存。分发和录像的 ffmpeg 共用这一份
 fn ffmpeg_log()->Result<Stdio>{
  let dir=PathBuf::from(std::env::var("STATE_DIR").unwrap_or_else(|_|"/state".into()));std::fs::create_dir_all(&dir)?;
  let log=dir.join("ffmpeg.log");if log.metadata().map(|m|m.len()>2*1024*1024).unwrap_or(false){let _=std::fs::rename(&log,dir.join("ffmpeg.previous.log"));}
  Ok(OpenOptions::new().create(true).append(true).mode(0o600).open(log)?.into())
 }
 fn pipe(&mut self)->&mut ChildStdin{self.pipe.as_mut().expect("ffmpeg input is open")}
 fn arrived(&self)->u64{self.started.elapsed().as_micros()as u64}
 // 还在等主机的同步报告
 fn is_holding(&self)->bool{self.sync.state()==State::Waiting}
 fn has_both_streams(&self)->bool{first_of(&self.pending,VIDEO_TRACK).is_some()&&first_of(&self.pending,AUDIO_TRACK).is_some()}
 fn has_waited_too_long(&self)->bool{self.hold_since.is_some_and(|since|self.arrived().saturating_sub(since)>=self.limits.wait_us)}
 // 主机在开播一两秒后会调整一次编码参数，运行中也可能再调（例如长时间没人操作时屏幕变暗），
 // 每次都会重新发一份 SPS。这里一律接着写：新 SPS 就在这一帧里，播放端会自己更新，串流不会断。
 // 新 SPS 解析不出来才重连
 fn check_sps_change(&self,incoming:&[u8])->Result<()>{
  if self.sps==*incoming{return Ok(());}
  let ((before_width,before_height),(after_width,after_height))=sps_sizes(&self.sps,incoming)?;
  crate::log!("VIDEO_SPS_CHANGED frames={} size={before_width}x{before_height}->{after_width}x{after_height} before={} after={}",self.video_frames,hex(&self.sps),hex(incoming));
  Ok(())
 }
 fn header(&mut self)->Result<()>{
  let(w,h)=dimensions(&self.sps)?;
  let ebml=element(0x1A45DFA3,&join(&[uint(0x4286,1),uint(0x42F7,1),uint(0x42F2,4),uint(0x42F3,8),text(0x4282,"matroska"),uint(0x4287,4),uint(0x4285,2)]));
  // 整份头留一份：录像开始时要先把它补给录像那一路
  let mut header=join(&[ebml,id(0x18538067),vec![1,255,255,255,255,255,255,255],element(0x1549A966,&join(&[uint(0x2AD7B1,1_000_000),text(0x4D80,"xsx-native"),text(0x5741,"xsx-native") ]))]);
  if self.sps.len()<4{bail!("H264 configuration too short");}
  let mut avcc=vec![1,self.sps[1],self.sps[2],self.sps[3],255,225];avcc.extend_from_slice(&(self.sps.len()as u16).to_be_bytes());avcc.extend_from_slice(&self.sps);avcc.push(1);avcc.extend_from_slice(&(self.pps.len()as u16).to_be_bytes());avcc.extend_from_slice(&self.pps);
  let video=element(0xAE,&join(&[uint(0xD7,1),uint(0x73C5,1),uint(0x83,1),uint(0x9C,0),text(0x86,"V_MPEG4/ISO/AVC"),element(0x63A2,&avcc),uint(0x23E383,16_683_333),element(0xE0,&join(&[uint(0xB0,w as u64),uint(0xBA,h as u64)]))]));
  let mut opus=b"OpusHead".to_vec();opus.extend_from_slice(&[1,2]);opus.extend_from_slice(&312u16.to_le_bytes());opus.extend_from_slice(&48000u32.to_le_bytes());opus.extend_from_slice(&[0,0,0]);
  let audio=element(0xAE,&join(&[uint(0xD7,2),uint(0x73C5,2),uint(0x83,2),uint(0x9C,0),text(0x86,"A_OPUS"),element(0x63A2,&opus),uint(0x56AA,6_500_000),uint(0x56BB,80_000_000),element(0xE1,&join(&[element(0xB5,&48000f64.to_be_bytes()),uint(0x9F,2)]))]));
  header.extend(element(0x1654AE6B,&join(&[video,audio])));self.pipe().write_all(&header)?;self.tape.header=header;self.ready=true;crate::log!("MUX_READY width={w} height={h} video_copy=true");Ok(())
 }
 fn block(&mut self,track:u8,pts:u64,key:bool,data:&[u8])->Result<()>{
  // 这一块视频关键帧是不是录像的起点
  let starts_now=track==VIDEO_TRACK&&key;
  if self.cluster.is_none_or(|t|pts.saturating_sub(t)>=1000||pts<t.saturating_sub(30000)){let base=pts/1000*1000;self.write(&cluster_header(base),Piece::Cluster,starts_now)?;self.cluster=Some(base);}
  let rel=pts as i64-self.cluster.unwrap()as i64;if !(-32768..=32767).contains(&rel){bail!("Media interleave out of range");}
  let mut b=Vec::with_capacity(4+data.len());b.push(0x80|track);b.extend_from_slice(&(rel as i16).to_be_bytes());b.push(if key{0x80}else{0});b.extend_from_slice(data);self.write(&element(0xA3,&b),Piece::Block,starts_now)?;Ok(())
 }
 // 写给分发的 ffmpeg，出错照旧让会话结束；在录像的话再抄一份给它
 fn write(&mut self,bytes:&[u8],piece:Piece,starts_now:bool)->Result<()>{
  self.pipe().write_all(bytes)?;self.tape.copy(bytes,piece,starts_now,self.cluster);Ok(())
 }
 pub fn video(&mut self,sample:Sample<'_>)->Result<()>{
  if self.is_holding(){return self.hold(VIDEO_TRACK,sample);}
  self.emit_video(Pending::at(VIDEO_TRACK,sample,self.arrived()))
 }
 pub fn audio(&mut self,sample:Sample<'_>)->Result<()>{
  if self.is_holding(){return self.hold(AUDIO_TRACK,sample);}
  self.emit_audio(Pending::at(AUDIO_TRACK,sample,self.arrived()))
 }
 // 主机发来一种流的同步报告。等待期间两种流的报告都到齐、画面和声音也都有了，就给声音定起点、把攒着的写出去
 pub fn sync_report(&mut self,stream:Stream,ntp:SystemTime,rtp:u64,ssrc:u32,packets:u32,octets:u32)->Result<()>{
  let report=Report::new(ntp,rtp,stream.clock_hz());self.log_report(stream,report,rtp,ssrc,packets,octets);
  if self.sync.report(stream,report)&&self.sync.is_complete()&&self.has_both_streams(){return self.release(Outcome::Aligned);}
  Ok(())
 }
 fn log_report(&mut self,stream:Stream,report:Report,rtp:u64,ssrc:u32,packets:u32,octets:u32){
  let index=self.reports_logged[stream.slot()];if index>=SYNC_LOG_REPORTS{return;}
  self.reports_logged[stream.slot()]=index+1;
  crate::log!("SYNC_REPORT kind={} index={} at_us={} ssrc={ssrc} ntp_us={} rtp={rtp} clock={} packets={packets} octets={octets}",stream.label(),index+1,self.arrived(),report.ntp_us,stream.clock_hz());
 }
 // 还在等主机的同步报告：先攒着，不写给 ffmpeg
 fn hold(&mut self,track:u8,sample:Sample<'_>)->Result<()>{
  let arrived=self.arrived();self.hold_since.get_or_insert(arrived);
  self.pending_bytes+=sample.data.len();self.pending.push(Pending::at(track,sample,arrived));
  if self.sync.is_complete()&&self.has_both_streams(){return self.release(Outcome::Aligned);}
  if self.pending_bytes>=self.limits.hold_bytes{return self.release(Outcome::Unaligned("overflow"));}
  if self.has_waited_too_long(){return self.release(Outcome::Unaligned("timeout"));}
  Ok(())
 }
 // 不再等了：定下两条流时间轴的起点，把攒着的写出去
 fn release(&mut self,outcome:Outcome)->Result<()>{
  let (outcome,shift_us)=self.anchor_streams(outcome);self.sync.finish(outcome==Outcome::Aligned);
  self.log_release(&outcome,shift_us);
  self.is_replaying=true;let result=self.replay();self.is_replaying=false;result
 }
 // 画面时间轴的起点和原来一样：第一帧收齐的时刻。声音的起点在按报告对齐时由报告算，算不出来或者离谱就不采用
 fn anchor_streams(&mut self,outcome:Outcome)->(Outcome,i64){
  let (video,audio)=(first_of(&self.pending,VIDEO_TRACK),first_of(&self.pending,AUDIO_TRACK));
  if let Some(video)=video{self.video_clock.anchor(video.time,video.arrived);}
  let Some(audio)=audio else{return (if outcome==Outcome::Aligned{Outcome::Unaligned("no_audio")}else{outcome},0);};
  let by_arrival=audio.arrived as i64;let (outcome,out)=self.audio_anchor(outcome,video,audio,by_arrival);
  self.audio_clock.anchor(audio.time,out as u64);(outcome,out-by_arrival)
 }
 fn audio_anchor(&self,outcome:Outcome,video:Option<&Pending>,audio:&Pending,by_arrival:i64)->(Outcome,i64){
  if outcome!=Outcome::Aligned{return (outcome,by_arrival);}
  let Some(video)=video else{return (Outcome::Unaligned("no_video"),by_arrival);};
  let anchor=Anchor{source_us:video.time,out_us:video.arrived as i64};
  let Some(start)=self.sync.audio_start(anchor,audio.time)else{return (Outcome::Unaligned("incomplete"),by_arrival);};
  // 报告算出的起点不能是负数，也不能离按到达时刻定的太远
  let is_plausible=start>=0&&(start-by_arrival).abs()<=SYNC_TRUST_US;
  if is_plausible{(Outcome::Aligned,start)}else{(Outcome::Unaligned("implausible"),by_arrival)}
 }
 fn log_release(&self,outcome:&Outcome,shift_us:i64){
  let frames=self.pending.len();let wait_us=self.hold_since.map_or(0,|since|self.arrived().saturating_sub(since));
  match outcome{
   Outcome::Aligned=>crate::log!("SYNC_ALIGNED wait_us={wait_us} shift_us={shift_us} held_frames={frames} held_bytes={}",self.pending_bytes),
   Outcome::Unaligned(reason)=>crate::log!("SYNC_FALLBACK reason={reason} shift_us={shift_us} wait_us={wait_us} held_frames={frames} held_bytes={}",self.pending_bytes),
  }
 }
 // 把攒着的按到达的先后依次写出。不按时间戳重排：主机重新配置编码器以后时间戳从头数，重排会把帧序打乱。
 // 画面开始之前到的声音由原来的排队逻辑接住，写在第一帧画面的前面
 fn replay(&mut self)->Result<()>{
  let pending=std::mem::take(&mut self.pending);self.pending_bytes=0;
  for p in pending{if p.track==VIDEO_TRACK{self.emit_video(p)?;}else{self.emit_audio(p)?;}}
  Ok(())
 }
 fn emit_video(&mut self,p:Pending)->Result<()>{
  let pts=self.video_clock.timestamp(p.time,p.arrived);let units=nals(&p.data);let key=p.is_keyframe||units.iter().any(|n|n[0]&31==5);
  for n in &units{match n[0]&31{7=>{if self.ready{self.check_sps_change(n)?;}self.sps=n.to_vec();},8=>self.pps=n.to_vec(),_=>{}}}
  if frame_decision(p.is_contiguous,key,self.await_key)==FrameDecision::WaitForKey{
   if !self.await_key{crate::log!("VIDEO_FRAME_DROPPED key={key} reason={}",if p.is_contiguous{"awaiting_key"}else{"incomplete"});}
   self.await_key=true;return Ok(());}
  if self.sps.is_empty()||self.pps.is_empty(){return Ok(());}
  if !self.ready{self.header()?;while let Some((t,b))=self.queued_audio.pop_front(){self.block(AUDIO_TRACK,t,true,&b)?;}}
  self.await_key=false;let mut frame=Vec::with_capacity(p.data.len());for nal in units{frame.extend_from_slice(&(nal.len()as u32).to_be_bytes());frame.extend_from_slice(nal);}
  self.block(VIDEO_TRACK,pts,key,&frame)?;self.video_frames+=1;#[cfg(test)] self.note(p.track,p.time,p.arrived,pts);Ok(())
 }
 fn emit_audio(&mut self,p:Pending)->Result<()>{
  let pts=self.audio_clock.timestamp(p.time,p.arrived);
  if self.ready{self.block(AUDIO_TRACK,pts,true,&p.data)?;}else{self.queue_audio(pts,&p.data);}
  self.audio_packets+=1;#[cfg(test)] self.note(p.track,p.time,p.arrived,pts);Ok(())
 }
 // 画面还没开始时声音先攒着。回放攒下的那一段时不丢：那正是要对齐的数据
 fn queue_audio(&mut self,pts:u64,data:&[u8]){
  if !self.is_replaying&&self.queued_audio.len()>=QUEUED_AUDIO_LIMIT{self.queued_audio.pop_front();}
  self.queued_audio.push_back((pts,data.to_vec()));
 }
 #[cfg(test)]
 fn note(&mut self,track:u8,time:u64,arrived:u64,pts:u64){self.stamps.push(Stamp{track,time,arrived_ms:arrived/1000,out_ms:pts});}
 // 开始录像：从下一个视频关键帧起，收到的画面另外存成 dir 里的一个文件。
 // 画面要已经开始；上一段还没存完时先不开新的
 pub fn start_recording(&mut self,dir:&Path)->Result<(),StartFailure>{
  if self.tape.recording.is_some(){return Err(StartFailure::Busy);}
  if !self.ready{return Err(StartFailure::NotReady);}
  let log=Self::ffmpeg_log().map_err(|error|StartFailure::Failed(error.to_string()))?;
  let recording=Recording::start(dir,log).map_err(|error|StartFailure::Failed(format!("{error:#}")))?;
  crate::log!("RECORDING_START file={}",recording.name());
  self.tape=Tape{recording:Some(recording),header:std::mem::take(&mut self.tape.header),..Default::default()};Ok(())
 }
 pub fn recording_name(&self)->Option<&str>{self.tape.recording.as_ref().map(Recording::name)}
 pub fn is_recording(&self)->bool{self.tape.recording.as_ref().is_some_and(Recording::is_active)}
 // 停止录像。返回之前是不是还在录
 pub fn stop_recording(&mut self,reason:StopReason)->bool{
  let stopped=self.tape.stop(reason);
  if stopped{crate::log!("RECORDING_STOP file={} reason={}",self.recording_name().unwrap_or("?"),reason.label());}
  stopped
 }
 // 录像存好（或者没存成）之后取一次结果，还没结束返回 None
 pub fn recording_event(&mut self)->Option<Finished>{self.tape.recording.as_mut()?.poll()}
 // 会话要结束了：录像也结束，等它把文件写完，最多等几秒
 fn finish_recording(&mut self){
  self.stop_recording(StopReason::SessionEnded);
  if let Some(recording)=self.tape.recording.as_mut(){recording.wait(SHUTDOWN_FINALIZE_WAIT);}
 }
 pub fn tick(&mut self)->Result<()>{
  if let Some(status)=self.child.try_wait()?{bail!("FFmpeg relay exited: {status}");}
  // 媒体停下来的时候也要能结束等待，不然攒着的一直写不出去
  if self.is_holding()&&self.has_waited_too_long(){self.release(Outcome::Unaligned("timeout"))?;}
  Ok(())
 }
 // 正常收尾：关掉输入，让 ffmpeg 把手里的数据写完再退出。测试用它拿到完整的输出文件
 #[cfg(test)]
 fn finish(&mut self){
  if self.is_holding(){let _=self.release(Outcome::Unaligned("finish"));}
  if let Some(pipe)=self.pipe.as_mut(){let _=pipe.flush();}self.pipe=None;let _=self.child.wait();
 }
}
impl Drop for MediaRelay{fn drop(&mut self){self.finish_recording();if let Some(pipe)=self.pipe.as_mut(){let _=pipe.flush();}let _=self.child.kill();let _=self.child.wait();}}

#[cfg(test)]
mod tests {
 use super::*;
 // 测试用的 SPS 生成器：按 Baseline 档逐位写一份最简 SPS，可带底边裁切和 VUI
 struct Bits{bytes:Vec<u8>,free:u8}
 impl Bits{
  fn put(&mut self,value:u32,width:usize){
   for shift in (0..width).rev(){
    if self.free==0{self.bytes.push(0);self.free=8;}
    let last=self.bytes.len()-1;self.bytes[last]|=(((value>>shift)&1)as u8)<<(self.free-1);self.free-=1;
   }
  }
  fn ue(&mut self,value:u32){let zeros=(32-(value+1).leading_zeros()-1)as usize;self.put(0,zeros);self.put(value+1,zeros+1);}
  fn finish(mut self)->Vec<u8>{self.put(1,1);while self.free>0&&self.free<8{self.put(0,1);}let mut out=vec![0x67];out.extend(self.bytes);out}
 }
 fn sps(width_mbs:u32,height_units:u32,crop_bottom:u32,vui:bool)->Vec<u8>{
  let mut b=Bits{bytes:vec![],free:0};
  b.put(66,8);b.put(0,8);b.put(30,8);b.ue(0);b.ue(0);b.ue(0);b.ue(0);b.ue(1);b.put(0,1);
  b.ue(width_mbs-1);b.ue(height_units-1);b.put(1,1);b.put(1,1);
  if crop_bottom>0{b.put(1,1);b.ue(0);b.ue(0);b.ue(0);b.ue(crop_bottom);}else{b.put(0,1);}
  if vui{b.put(1,1);b.put(1,1);b.put(1,32);b.put(60,32);b.put(1,1);b.put(0,1);b.put(0,1);b.put(0,1);b.put(0,1);b.put(0,1);b.put(0,1);}else{b.put(0,1);}
  b.finish()
 }
 #[test]
 fn parses_dimensions_from_sps(){
  assert_eq!(dimensions(&sps(160,90,0,false)).unwrap(),(2560,1440));
  assert_eq!(dimensions(&sps(120,68,4,false)).unwrap(),(1920,1080));
 }
 #[test]
 fn sps_sizes_report_both_sides(){
  let (current,incoming)=(sps(160,90,0,false),sps(120,68,4,true));
  assert_eq!(sps_sizes(&current,&incoming).unwrap(),((2560,1440),(1920,1080)));
 }
 #[test]
 fn broken_sps_is_reported_instead_of_accepted(){
  let mut short=sps(160,90,0,false);short.truncate(5);
  assert!(sps_sizes(&short,&sps(160,90,0,true)).is_err());
 }
 #[test]
 fn nals_are_split_at_three_and_four_byte_start_codes(){
  let stream=[0,0,0,1,0x67,1,2,0,0,1,0x68,3,0,0,0,1,0x65,4,5,6];
  assert_eq!(nals(&stream),vec![&stream[4..7] as &[u8],&stream[10..12],&stream[16..20]]);
 }
 #[test]
 fn clock_follows_source_and_reanchors_on_rewind(){
  let mut clock=Clock::default();
  assert_eq!(clock.timestamp(1_000_000,5_000_000),5000);
  assert_eq!(clock.timestamp(2_000_000,0),6000);
  // 网络乱序造成的几毫秒倒退：照常换算，不重新对齐
  assert_eq!(clock.timestamp(1_999_000,0),5999);
  // 主机重新配置编码器，源时间戳从头开始：接在上一帧之后，不回到过去
  assert_eq!(clock.timestamp(500_000,0),6000);
  assert_eq!(clock.timestamp(1_500_000,0),7000);
 }
 // 下面是端到端验证：把两段视频先后喂给真实的 ffmpeg，输出文件必须能完整解码。
 // 测试用的音频包：libopus 编出来的一个 20 毫秒双声道 440 赫兹音频帧（160 字节）。
 // 不用静音包，因为纯静音只有 3 个字节，ffmpeg 8 的解析器会把它判成非法
 const TONE_PACKET_HEX:&str=concat!(
  "bcb03243fc2d6222b45eee8e740bbc89002001fd4567dc6deedf7d3ab91ac3f2",
  "a9204f35c4cddb264f931fd04f0200a4ca84fa150ae802485d9758b8293e20a7",
  "0a71ca1fe8268e7c8614440db79d220e687f56d9dfd1a9016064b7140b778dfc",
  "6995b7a957d61c5baf0c98ab9ff4ff26972777b456f615ebcbfae837b52771d3",
  "728701ebce6c692b2a2cce9459fd2a63ff007616da0bea122ab19dc5291631ae",
 );
 fn hex_bytes(hex:&str)->Vec<u8>{
  (0..hex.len()/2).map(|i|u8::from_str_radix(&hex[i*2..i*2+2],16).expect("十六进制字节")).collect()
 }
 // 需要系统里有 ffmpeg（含 x264），默认跳过，在装了 ffmpeg 的容器里加 --ignored 运行
 static ENV_LOCK:std::sync::Mutex<()> = std::sync::Mutex::new(());
 const SWAP:usize=300;
 // 一共喂进去 900 个音频包，转成 AAC 后实测 ffmpeg 6.1、7.1、8.0 都是 1405 帧。低于 1000 帧说明音频丢了
 const AUDIO_MIN_FRAMES:usize=1000;
 // 用 x264 编一段每帧都带 AUD 的测试视频，加了噪点让码率不至于太低。
 // 带色彩描述时 SPS 里会多出 VUI，得到尺寸相同但内容不同的 SPS
 fn encode(size:&str,color:bool)->Vec<u8>{
  let mut cmd=Command::new(crate::recorder::ffmpeg_path());
  cmd.args(["-v","error","-f","lavfi","-i",&format!("testsrc=size={size}:rate=30"),"-frames:v","600","-vf","noise=alls=12:allf=t","-pix_fmt","yuv420p","-c:v","libx264","-profile:v","baseline","-x264-params","aud=1:keyint=30:scenecut=0:bframes=0","-f","h264"]);
  if color{cmd.args(["-color_primaries","bt709","-color_trc","bt709","-colorspace","bt709"]);}
  cmd.arg("-").stdout(Stdio::piped()).stderr(Stdio::null());
  let out=cmd.output().expect("运行 ffmpeg");assert!(out.status.success(),"ffmpeg 编码测试视频失败");out.stdout
 }
 // 按 AUD 把 AnnexB 码流切成帧
 fn frames(stream:&[u8])->Vec<Vec<u8>>{
  let mut frames:Vec<Vec<u8>>=vec![];
  for nal in nals(stream){
   if nal[0]&31==9||frames.is_empty(){frames.push(vec![]);}
   let last=frames.last_mut().unwrap();last.extend_from_slice(&[0,0,0,1]);last.extend_from_slice(nal);
  }
  frames
 }
 fn first_sps(frame:&[u8])->&[u8]{nals(frame).into_iter().find(|n|n[0]&31==7).expect("帧里应有 SPS")}
 fn has_idr(frame:&[u8])->bool{nals(frame).iter().any(|n|n[0]&31==5)}
 // 数一数输出文件里某一路流实际能解码出多少帧
 fn count_decoded(out:&std::path::Path,stream:&str)->usize{
  let probe=Command::new(crate::recorder::ffprobe_path()).args(["-v","error","-count_frames","-select_streams",stream,"-show_entries","stream=nb_read_frames","-of","csv=p=0"]).arg(out).output().expect("运行 ffprobe");
  String::from_utf8_lossy(&probe.stdout).trim().trim_matches('"').parse().unwrap_or(0)
 }
 // 跑一遍完整的分发链路，再数输出里能解码出多少帧。日志文本只带在结果里帮助排查，不拿它判断成败：
 // ffmpeg 8 在流结束、清空 Opus 解析器时会打一条多余的 Error parsing Opus packet header，实际音频是完整的
 fn run_pipeline(tag:&str,before:&[Vec<u8>],after:&[Vec<u8>])->Decoded{
  let _env=ENV_LOCK.lock().unwrap();
  let dir=std::env::temp_dir().join(format!("xsx-relay-{tag}-{}",std::process::id()));
  std::fs::create_dir_all(&dir).unwrap();
  unsafe{std::env::set_var("STATE_DIR",&dir);}
  let out=dir.join("out.flv");
  let mut relay=MediaRelay::new(out.to_str().unwrap()).unwrap();
  let tone=hex_bytes(TONE_PACKET_HEX);
  let mut time=0u64;
  for (index,frame) in before.iter().take(SWAP).chain(after.iter()).enumerate(){
   // 切换编码参数时源时间戳从头开始，模拟主机重新配置编码器
   if index==SWAP{time=0;}
   relay.audio(Sample{data:&tone,time,is_contiguous:true,is_keyframe:false}).unwrap();
   relay.video(Sample{data:frame,time,is_contiguous:true,is_keyframe:has_idr(frame)}).unwrap();
   relay.tick().expect("ffmpeg 不应退出");
   time+=33_333;
  }
  relay.finish();
  let written=relay.video_frames as usize;
  let video=count_decoded(&out,"v:0");
  let audio=count_decoded(&out,"a:0");
  let logs=std::fs::read_to_string(dir.join("ffmpeg.log")).unwrap_or_default();
  let _=std::fs::remove_dir_all(&dir);
  Decoded{video,audio,report:format!("{written} 帧写入；{logs}")}
 }
 struct Decoded{video:usize,audio:usize,report:String}
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn ffmpeg_survives_sps_change_with_same_size(){
  let (before,after)=(frames(&encode("320x180",false)),frames(&encode("320x180",true)));
  let (sps_before,sps_after)=(first_sps(&before[0]).to_vec(),first_sps(&after[0]).to_vec());
  assert_eq!(dimensions(&sps_before).unwrap(),dimensions(&sps_after).unwrap(),"两段视频的尺寸应当相同");
  assert_ne!(sps_before,sps_after,"两段视频的 SPS 应当不同");
  let decoded=run_pipeline("same-size",&before,&after);
  assert_eq!(decoded.video,SWAP+after.len(),"输出里解码出的视频帧数不对：{}",decoded.report);
  assert!(decoded.audio>=AUDIO_MIN_FRAMES,"输出里解码出的音频帧数太少：{}",decoded.report);
 }
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn ffmpeg_survives_resolution_change(){
  let (before,after)=(frames(&encode("320x180",false)),frames(&encode("256x144",false)));
  assert_eq!(sps_sizes(first_sps(&before[0]),first_sps(&after[0])).unwrap(),((320,180),(256,144)));
  let decoded=run_pipeline("new-size",&before,&after);
  assert_eq!(decoded.video,SWAP+after.len(),"输出里解码出的视频帧数不对：{}",decoded.report);
  assert!(decoded.audio>=AUDIO_MIN_FRAMES,"输出里解码出的音频帧数太少：{}",decoded.report);
 }
 // 帧不完整（丢了 UDP 包）时一律不写，关键帧也不例外：残缺的关键帧会让后面一整组帧解码报错。
 // 丢过帧后要等下一个完整的关键帧；完整的普通帧在正常时照常写
 #[test]
 fn incomplete_frames_are_never_written(){
  use FrameDecision::*;
  assert_eq!(frame_decision(false,true,false),WaitForKey,"残缺的关键帧不能写出去");
  assert_eq!(frame_decision(false,false,false),WaitForKey,"残缺的普通帧不能写出去");
  assert_eq!(frame_decision(true,false,true),WaitForKey,"丢过帧后，普通帧要等关键帧");
  assert_eq!(frame_decision(false,true,true),WaitForKey,"等待期间又来一个残缺的关键帧，继续等");
  assert_eq!(frame_decision(true,true,true),Write,"完整的关键帧到了才恢复");
  assert_eq!(frame_decision(true,false,false),Write,"正常时完整的关键帧和普通帧都写");
 }
 // 录像的分接口：没在录的时候什么都不抄，停也不算停
 #[test]
 fn an_idle_tape_copies_nothing(){
  let mut tape=Tape::default();
  tape.copy(b"x",Piece::Block,true,None);
  assert!(!tape.started&&!tape.header_sent&&!tape.cluster_open);
  assert!(!tape.stop(StopReason::User));
 }
 // 把一帧视频和一个音频包按时间戳喂给分发链路
 fn feed(relay:&mut MediaRelay,frame:&[u8],tone:&[u8],time:u64){
  relay.audio(Sample{data:tone,time,is_contiguous:true,is_keyframe:false}).unwrap();
  relay.video(Sample{data:frame,time,is_contiguous:true,is_keyframe:has_idr(frame)}).unwrap();
  relay.tick().expect("ffmpeg 不应退出");
 }
 // 等录像收尾并取回结果。正常不到一秒；超过一分钟就是卡住了
 fn recorded(relay:&mut MediaRelay)->Finished{
  let deadline=Instant::now()+std::time::Duration::from_secs(60);
  loop{
   if let Some(finished)=relay.recording_event(){return finished;}
   assert!(Instant::now()<deadline,"录像没有收尾");
   std::thread::sleep(std::time::Duration::from_millis(50));
  }
 }
 // 录像从下一个视频关键帧开始（那正是一个簇的中间，簇的开头要补给它），停止后是一份能完整解码的 MP4；
 // 录制中它叫 .part。分发那一路不受影响，帧数和没录像时一样
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn recording_starts_at_the_next_keyframe_and_is_saved_as_mp4(){
  let _env=ENV_LOCK.lock().unwrap();
  let dir=std::env::temp_dir().join(format!("xsx-relay-tape-{}",std::process::id()));
  let _=std::fs::remove_dir_all(&dir);let tapes=dir.join("recordings");std::fs::create_dir_all(&dir).unwrap();
  unsafe{std::env::set_var("STATE_DIR",&dir);}
  let out=dir.join("out.flv");
  // 不等主机的同步报告，画面一到就开始：这里测的是串流进行中录像
  let mut relay=MediaRelay::with_limits(out.to_str().unwrap(),Limits{wait_us:0,..Limits::default()}).unwrap();
  assert_eq!(relay.start_recording(&tapes),Err(StartFailure::NotReady),"画面还没开始时录不了");
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let mut time=0u64;
  for (index,frame) in video.iter().enumerate(){
   // 每 30 帧一个关键帧，第 300 帧正是关键帧：在这一帧之前点开始，录像从它起
   if index==300{
    relay.start_recording(&tapes).unwrap();assert!(relay.is_recording());
    assert_eq!(relay.start_recording(&tapes),Err(StartFailure::Busy),"已经在录时不重复开始");
   }
   feed(&mut relay,frame,&tone,time);time+=33_333;
  }
  let name=relay.recording_name().unwrap().to_owned();
  assert!(crate::recorder::is_recording_name(&name),"{name}");
  assert!(relay.stop_recording(StopReason::User));
  let finished=recorded(&mut relay);
  assert_eq!(finished.error,None);assert_eq!(finished.name,name);assert!(!relay.is_recording());
  let saved=tapes.join(&name);
  assert!(saved.exists(),"录像文件应该在 {saved:?}");assert!(!tapes.join(format!("{name}.part")).exists(),"存好以后不再叫 .part");
  assert_eq!(count_decoded(&saved,"v:0"),300,"录像里应当是第 300 帧起的 300 帧");
  assert!(count_decoded(&saved,"a:0")>=300,"录像里的音频太少");
  let written=relay.video_frames as usize;relay.finish();
  assert_eq!(count_decoded(&out,"v:0"),written,"分发那一路的帧数不该受录像影响");
  let _=std::fs::remove_dir_all(&dir);
 }
 // 会话结束时录像跟着结束，不用点停止：丢下分发链路时文件也要是完整的
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn ending_the_session_saves_an_active_recording(){
  let _env=ENV_LOCK.lock().unwrap();
  let dir=std::env::temp_dir().join(format!("xsx-relay-tape-end-{}",std::process::id()));
  let _=std::fs::remove_dir_all(&dir);let tapes=dir.join("recordings");std::fs::create_dir_all(&dir).unwrap();
  unsafe{std::env::set_var("STATE_DIR",&dir);}
  let out=dir.join("out.flv");
  let mut relay=MediaRelay::with_limits(out.to_str().unwrap(),Limits{wait_us:0,..Limits::default()}).unwrap();
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let mut time=0u64;
  for (index,frame) in video.iter().enumerate(){
   if index==300{relay.start_recording(&tapes).unwrap();}
   if index==400{break;}
   feed(&mut relay,frame,&tone,time);time+=33_333;
  }
  drop(relay);
  let saved=crate::recorder::list(&tapes);
  assert_eq!(saved.len(),1,"丢下分发链路时录像应该已经收尾：{saved:?}");
  assert_eq!(count_decoded(&tapes.join(&saved[0].name),"v:0"),100);
  let _=std::fs::remove_dir_all(&dir);
 }
 // 时间轴的起点可以由外部定：定了以后不再看到达时刻；没定时按到达时刻推算
 #[test]
 fn clock_starts_where_it_is_anchored(){
  let mut clock=Clock::default();clock.anchor(1_000_000,2_000_000);
  assert_eq!(clock.timestamp(1_000_000,9_000_000),2000,"到达时刻不再决定起点");
  assert_eq!(clock.timestamp(1_500_000,0),2500);
  assert_eq!(Limits::default(),Limits{wait_us:6_000_000,hold_bytes:64*1024*1024});
 }
 // ---- 按主机的同步报告对齐 ----
 // 睡到 start 之后 at_us 微秒。回放真机上记下的到达时刻用
 fn sleep_until(start:Instant,at_us:u64){
  let deadline=start+std::time::Duration::from_micros(at_us);let now=Instant::now();if deadline>now{std::thread::sleep(deadline-now);}
 }
 // 开一个等着同步报告的分发链路，数据目录和输出文件都在临时目录里
 fn waiting_relay(tag:&str,wait_us:u64,hold_bytes:usize)->(std::path::PathBuf,MediaRelay){
  let _env=ENV_LOCK.lock().unwrap();
  let dir=std::env::temp_dir().join(format!("xsx-relay-{tag}-{}",std::process::id()));let _=std::fs::remove_dir_all(&dir);std::fs::create_dir_all(&dir).unwrap();
  unsafe{std::env::set_var("STATE_DIR",&dir);}
  let out=dir.join("out.flv");
  let relay=MediaRelay::with_limits(out.to_str().unwrap(),Limits{wait_us,hold_bytes}).unwrap();(dir,relay)
 }
 // 一帧（一个包）的数据，源时间戳是 time
 fn packet<'a>(data:&'a [u8],time:u64,is_keyframe:bool)->Sample<'a>{Sample{data,time,is_contiguous:true,is_keyframe}}
 // 主机的同步报告：主机时钟走到 ntp_us 时，这种流的时间戳折合 rtp_us 微秒（里面换算成这种流的刻度）
 fn report(relay:&mut MediaRelay,stream:Stream,ntp_us:u64,rtp_us:u64){
  let ntp=SystemTime::UNIX_EPOCH+std::time::Duration::from_micros(ntp_us);
  relay.sync_report(stream,ntp,rtp_us*stream.clock_hz()/1_000_000,if stream==Stream::Video{11}else{22},1,1).unwrap();
 }
 // 输出文件里某一路流的第一个包的时间戳（秒）
 fn first_pts(out:&std::path::Path,stream:&str)->f64{
  let probe=Command::new(crate::recorder::ffprobe_path()).args(["-v","error","-select_streams",stream,"-show_entries","packet=pts_time","-of","csv=p=0"]).arg(out).output().expect("运行 ffprobe");
  // 音频的第一个包带着编码器的延迟，时间是负的（AAC 1024 个采样，约 21 毫秒），行尾还可能多一个逗号
  String::from_utf8_lossy(&probe.stdout).lines().next().and_then(|line|line.trim().trim_end_matches(',').parse().ok()).unwrap_or(f64::NAN)
 }
 // 某一路流写出去的包的输出时间戳（毫秒）
 fn outs(relay:&MediaRelay,track:u8)->Vec<u64>{relay.stamps.iter().filter(|s|s.track==track).map(|s|s.out_ms).collect()}
 // 某一路流写出去的第一个包：它的输出时间戳应当等于它到达的时刻（毫秒）
 fn starts_at_arrival(relay:&MediaRelay,track:u8){
  let first=relay.stamps.iter().find(|s|s.track==track).expect("这一路应该写出过东西");
  assert_eq!(first.out_ms,first.arrived_ms,"按到达的时刻定起点");
 }
 const MS:u64=1000;
 // 真机上记过的情形（会话 1）：画面先到 3 帧就停住，过一会儿画面和声音一起到；声音的首包和画面首帧其实是同一时刻的内容。
 // 老办法按到达时刻定起点，声音被放到 300 毫秒之后；两种流的同步报告到了以后，声音回到画面首帧那里
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn waits_for_both_reports_then_starts_with_audio_aligned(){
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let (key,plain)=(&video[0],&video[1]);
  let (dir,mut relay)=waiting_relay("sync-align",3*MS*MS,usize::MAX);let start=relay.started;
  // 两种流的时间戳各数各的：画面从 10 秒起，声音从 80 秒起
  for (index,frame) in [key.as_slice(),plain,plain].iter().enumerate(){
   sleep_until(start,index as u64*33_333);relay.video(packet(frame,10*MS*MS+index as u64*33_333,has_idr(frame))).unwrap();
  }
  assert_eq!(relay.video_frames,0,"等同步报告期间不写给 ffmpeg");
  assert_eq!(relay.start_recording(&dir.join("recordings")),Err(StartFailure::NotReady),"等待期间画面还没开始，录不了");
  sleep_until(start,300_000);
  relay.audio(packet(&tone,80*MS*MS,false)).unwrap();relay.video(packet(key,10_100_000,has_idr(key))).unwrap();
  assert_eq!(relay.video_frames,0,"报告还没到齐，继续等");
  // 两份报告都说：主机时钟走到 12 秒（相对某个基准）时，自己的时间戳是「开头 + 2 秒」
  report(&mut relay,Stream::Video,12*MS*MS,12*MS*MS);
  assert_eq!(relay.video_frames,0,"只有画面的报告还不够");
  report(&mut relay,Stream::Audio,12*MS*MS,82*MS*MS);
  assert_audio_starts_next_to_the_first_frame(&relay);
  keep_streaming(&mut relay,start,plain,&tone);
  relay.finish();
  let out=dir.join("out.flv");
  assert_eq!(count_decoded(&out,"v:0"),34,"输出里的视频帧数不对");
  assert!(count_decoded(&out,"a:0")>=30,"输出里的音频太少");
  let _=std::fs::remove_dir_all(&dir);
 }
 // 对齐以后：攒下的都写出去了，声音首包的时间戳挨着画面首帧，画面首帧的时间戳还是它到达的时刻
 fn assert_audio_starts_next_to_the_first_frame(relay:&MediaRelay){
  assert_eq!(relay.sync.state(),State::Aligned);
  assert_eq!(relay.video_frames,4,"攒下的 4 帧都写出去了");
  let (video_out,audio_out)=(outs(relay,VIDEO_TRACK),outs(relay,AUDIO_TRACK));
  assert!(video_out[0]<=5,"画面首帧的时间戳还是它到达的时刻：{video_out:?}");
  assert!(audio_out[0].abs_diff(video_out[0])<=1,"声音首包要放在画面首帧的旁边，不是 300 毫秒之后：{audio_out:?}  {:?}",relay.stamps.iter().find(|s|s.track==AUDIO_TRACK));
  assert_eq!(video_out[3],video_out[0]+100,"后来的那一帧按源时间戳排在首帧之后 100 毫秒");
 }
 // 对齐以后照常串流：声音每 20 毫秒一包（这里是每 40 毫秒），画面每 33 毫秒一帧，到达和内容一致
 fn keep_streaming(relay:&mut MediaRelay,start:Instant,plain:&[u8],tone:&[u8]){
  for step in 0..30u64{
   sleep_until(start,400_000+step*33_333);
   relay.audio(packet(tone,80_200_000+step*40_000,false)).unwrap();relay.video(packet(plain,10_200_000+step*33_333,false)).unwrap();relay.tick().unwrap();
  }
 }
 // 等不到报告：过了时限就按老办法出流，时间戳和原来一样是到达的时刻
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn gives_up_after_the_wait_and_starts_as_before(){
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let (key,plain)=(&video[0],&video[1]);
  let (dir,mut relay)=waiting_relay("sync-timeout",200*MS,usize::MAX);let start=relay.started;
  relay.video(packet(key,10*MS*MS,has_idr(key))).unwrap();assert_eq!(relay.video_frames,0);
  sleep_until(start,100_000);relay.audio(packet(&tone,80*MS*MS,false)).unwrap();
  sleep_until(start,250_000);relay.video(packet(plain,10_250_000,false)).unwrap();
  assert_eq!(relay.sync.state(),State::Unaligned);
  assert_eq!(relay.video_frames,2,"过了时限，攒下的要写出去");
  starts_at_arrival(&relay,AUDIO_TRACK);starts_at_arrival(&relay,VIDEO_TRACK);
  // 等待结束后再来的报告不再改变时间轴
  report(&mut relay,Stream::Video,12*MS*MS,12*MS*MS);report(&mut relay,Stream::Audio,12*MS*MS,82*MS*MS);
  assert_eq!(relay.sync.state(),State::Unaligned);
  relay.finish();
  assert_eq!(count_decoded(&dir.join("out.flv"),"v:0"),2);
  let _=std::fs::remove_dir_all(&dir);
 }
 // 等待期间媒体停住了：定时检查也要能结束等待，不然攒着的一直写不出去
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn a_pause_does_not_strand_the_held_data(){
  let video=frames(&encode("320x180",false));let key=&video[0];
  let (dir,mut relay)=waiting_relay("sync-pause",200*MS,usize::MAX);
  relay.video(packet(key,10*MS*MS,has_idr(key))).unwrap();assert_eq!(relay.video_frames,0);
  std::thread::sleep(std::time::Duration::from_millis(260));relay.tick().unwrap();
  assert_eq!(relay.video_frames,1,"没有新数据也要按时结束等待");
  relay.finish();let _=std::fs::remove_dir_all(&dir);
 }
 // 攒下的数据太多就不等了
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn stops_waiting_when_too_much_is_held(){
  let video=frames(&encode("320x180",false));let key=&video[0];
  let (dir,mut relay)=waiting_relay("sync-overflow",10*MS*MS,1_000);
  relay.video(packet(key,10*MS*MS,has_idr(key))).unwrap();
  assert_eq!((relay.sync.state(),relay.video_frames),(State::Unaligned,1));
  relay.finish();let _=std::fs::remove_dir_all(&dir);
 }
 // 报告算出的声音起点离谱（这里差了 30 秒）：不采用，按老办法
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn an_implausible_report_is_not_used(){
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let key=&video[0];
  let (dir,mut relay)=waiting_relay("sync-implausible",3*MS*MS,usize::MAX);let start=relay.started;
  relay.video(packet(key,10*MS*MS,has_idr(key))).unwrap();
  sleep_until(start,50_000);relay.audio(packet(&tone,80*MS*MS,false)).unwrap();
  // 同一主机时刻下，声音的时间戳比画面晚 30 秒
  report(&mut relay,Stream::Video,12*MS*MS,12*MS*MS);report(&mut relay,Stream::Audio,12*MS*MS,82*MS*MS-30*MS*MS);
  assert_eq!(relay.sync.state(),State::Unaligned);
  starts_at_arrival(&relay,AUDIO_TRACK);
  relay.finish();let _=std::fs::remove_dir_all(&dir);
 }
 // 对齐以后再录像：文件开头声音和画面在一起
 #[test] #[ignore="需要系统里有 ffmpeg"]
 fn a_recording_started_after_alignment_begins_in_sync(){
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let (key,plain)=(&video[0],&video[1]);
  let (dir,mut relay)=waiting_relay("sync-tape",3*MS*MS,usize::MAX);let tapes=dir.join("recordings");
  relay.video(packet(key,10*MS*MS,has_idr(key))).unwrap();relay.audio(packet(&tone,80*MS*MS,false)).unwrap();
  report(&mut relay,Stream::Video,12*MS*MS,12*MS*MS);report(&mut relay,Stream::Audio,12*MS*MS,82*MS*MS);
  assert_eq!(relay.sync.state(),State::Aligned);
  relay.start_recording(&tapes).unwrap();assert!(relay.is_recording(),"回放以后画面已经开始，可以录了");
  // 每 30 帧一个关键帧：第 30 帧之前点的开始，录像从那一帧起
  for step in 0..60u64{let frame=if step%30==0{key}else{plain};feed_time(&mut relay,frame,&tone,10*MS*MS+step*33_333,80*MS*MS+step*40_000);}
  let name=relay.recording_name().unwrap().to_owned();assert!(relay.stop_recording(StopReason::User));
  assert_eq!(recorded(&mut relay).error,None);
  let saved=tapes.join(&name);
  let (video_first,audio_first)=(first_pts(&saved,"v:0"),first_pts(&saved,"a:0"));
  assert!(video_first<=0.05,"录像开头不该有一段只有声音：画面 {video_first}，声音 {audio_first}");
  relay.finish();let _=std::fs::remove_dir_all(&dir);
 }
 // 喂一帧画面和一个声音包，各自的源时间戳分开给
 fn feed_time(relay:&mut MediaRelay,frame:&[u8],tone:&[u8],video_time:u64,audio_time:u64){
  relay.audio(packet(tone,audio_time,false)).unwrap();relay.video(packet(frame,video_time,has_idr(frame))).unwrap();relay.tick().expect("ffmpeg 不应退出");
 }
 // ---- 回放真机上记下来的会话 ----
 // 一帧（一个包）什么时候到、主机给它的时间戳是多少
 #[derive(Clone,Copy,Debug)]
 struct Arrival{done_us:u64,source_us:u64,is_keyframe:bool,is_contiguous:bool}
 // 诊断版在真机上记下的一个会话的开头：两种流每个包的到达时刻，加上主机的同步报告
 struct Recorded{video:Vec<Arrival>,audio:Vec<Arrival>,reports:Vec<(u64,Stream,i64,u64,u64,u64,u64)>,until_us:u64}
 // 解析只含 MEDIA_PROBE、SYNC_REPORT 行的日志，按会话分开
 fn recorded_sessions(text:&str)->Vec<Recorded>{
  let mut sessions:Vec<Recorded>=vec![];
  for line in text.lines(){
   let fields:std::collections::HashMap<&str,&str>=line.split(' ').skip(1).filter_map(|part|part.split_once('=')).collect();
   let number=|name:&str|fields.get(name).and_then(|value|value.parse().ok()).unwrap_or(0);
   let arrival=||Arrival{done_us:number("done_us"),source_us:number("source_us"),is_keyframe:fields.get("key")==Some(&"true"),is_contiguous:fields.get("complete")==Some(&"true")};
   match line.split(' ').next(){
    Some("MEDIA_PROBE") if fields["kind"]=="clock"=>sessions.push(Recorded{video:vec![],audio:vec![],reports:vec![],until_us:0}),
    Some("MEDIA_PROBE") if sessions.is_empty()=>{}
    Some("MEDIA_PROBE")=>{let arrival=arrival();if fields["kind"]=="video"{sessions.last_mut().unwrap().video.push(arrival);}else{sessions.last_mut().unwrap().audio.push(arrival);}},
    Some("SYNC_REPORT") if sessions.is_empty()=>{}
    Some("SYNC_REPORT")=>{let stream=if fields["kind"]=="video"{Stream::Video}else{Stream::Audio};
     sessions.last_mut().unwrap().reports.push((number("at_us"),stream,number("ntp_us") as i64,number("rtp"),number("ssrc"),number("packets"),number("octets")));},
    _=>{}
   }
  }
  // 回放到最后一份报告之后 1.5 秒为止，不超过等待的上限
  for session in &mut sessions{session.until_us=session.reports.iter().map(|report|report.0).max().unwrap_or(0).saturating_add(1_500_000).min(5_900_000);}
  sessions
 }
 // 按记下的到达时刻把一个会话重演一遍，画面用合成帧代替（只看得出是不是关键帧），声音用测试音频包
 fn reenact(relay:&mut MediaRelay,session:&Recorded,key:&[u8],plain:&[u8],tone:&[u8]){
  let start=Instant::now();
  let mut events:Vec<(u64,u8,usize)>=vec![];
  // 0 画面、1 声音、2 报告
  events.extend(session.video.iter().enumerate().filter(|(_,a)|a.done_us<=session.until_us).map(|(index,a)|(a.done_us,0,index)));
  events.extend(session.audio.iter().enumerate().filter(|(_,a)|a.done_us<=session.until_us).map(|(index,a)|(a.done_us,1,index)));
  events.extend(session.reports.iter().filter(|report|report.0<=session.until_us).enumerate().map(|(index,report)|(report.0,2,index)));
  events.sort();
  for (done_us,kind,index) in events{
   sleep_until(start,done_us);
   match kind{
    0=>{let a=session.video[index];let frame=if a.is_keyframe{key}else{plain};relay.video(Sample{data:frame,time:a.source_us,is_contiguous:a.is_contiguous,is_keyframe:a.is_keyframe}).unwrap();}
    1=>{let a=session.audio[index];relay.audio(Sample{data:tone,time:a.source_us,is_contiguous:a.is_contiguous,is_keyframe:false}).unwrap();}
    _=>{let (..,stream,ntp_us,rtp,ssrc,packets,octets)=session.reports[index];relay.sync_report(stream,SystemTime::UNIX_EPOCH+std::time::Duration::from_micros(ntp_us.max(0) as u64),rtp,ssrc as u32,packets as u32,octets as u32).unwrap();}
   }
   relay.tick().unwrap();
  }
 }
 // 写出去的时间戳和主机时钟对不对得上：两种流各算「输出时间戳 − 主机时钟」的中位数，再相减。
 // 正数表示声音比画面早（毫秒）。主机时钟按这个会话每种流的第一份报告换算
 fn skew_ms(relay:&MediaRelay,session:&Recorded)->f64{
  let median_out_minus_host=|stream:Stream|->Option<f64>{
   let report=session.reports.iter().find(|report|report.1==stream)?;let track=if stream==Stream::Video{VIDEO_TRACK}else{AUDIO_TRACK};
   let mut values:Vec<f64>=relay.stamps.iter().filter(|stamp|stamp.track==track).map(|stamp|{
    let host_us=report.2 as f64+(stamp.time as f64-report.3 as f64*1_000_000.0/stream.clock_hz() as f64);stamp.out_ms as f64*1000.0-host_us}).collect();
   values.sort_by(f64::total_cmp);values.get(values.len()/2).copied()
  };
  match (median_out_minus_host(Stream::Video),median_out_minus_host(Stream::Audio)){(Some(video),Some(audio))=>(video-audio)/1000.0,_=>f64::NAN}
 }
 // 真机上记下的每个会话开头都重演两遍。老办法（不等报告）要能复现当时量到的偏差，
 // 证明这个测试测得到问题；按报告对齐以后，两种流的时间戳都要落在主机时钟上
 #[test] #[ignore="需要系统里有 ffmpeg 和 XSX_SYNC_REPLAY 指向的记录"]
 fn recorded_sessions_start_in_sync(){
  let Ok(path)=std::env::var("XSX_SYNC_REPLAY")else{eprintln!("没有设置 XSX_SYNC_REPLAY，跳过");return;};
  let sessions=recorded_sessions(&std::fs::read_to_string(&path).expect("读记录"));
  assert!(sessions.len()>=2,"记录里至少要有两个会话：{path}");
  let video=frames(&encode("320x180",false));let tone=hex_bytes(TONE_PACKET_HEX);let (key,plain)=(&video[0],&video[1]);
  let mut before=vec![];let mut after=vec![];
  for (index,session) in sessions.iter().enumerate(){
   assert!(session.reports.iter().any(|report|report.1==Stream::Video)&&session.reports.iter().any(|report|report.1==Stream::Audio),"会话 {} 缺同步报告",index+1);
   let (old_dir,mut old)=waiting_relay(&format!("sync-old-{index}"),0,usize::MAX);reenact(&mut old,session,key,plain,&tone);old.finish();
   let (new_dir,mut new)=waiting_relay(&format!("sync-new-{index}"),Limits::default().wait_us,usize::MAX);reenact(&mut new,session,key,plain,&tone);
   assert_eq!(new.sync.state(),State::Aligned,"会话 {} 应该等到两种流的报告并按报告对齐",index+1);new.finish();
   before.push(skew_ms(&old,session));after.push(skew_ms(&new,session));
   let _=std::fs::remove_dir_all(&old_dir);let _=std::fs::remove_dir_all(&new_dir);
   eprintln!("会话 {}：老办法 {:+.1} 毫秒，按报告对齐 {:+.1} 毫秒（正数表示声音比画面早）",index+1,before[index],after[index]);
  }
  // 8 个会话里有 2 个开头停了几秒：老办法下声音晚了 3.4 秒和 3.7 秒
  let far_off=before.iter().filter(|skew|**skew< -3_000.0).count();
  assert!(far_off>=2,"老办法应该至少有两个会话声音晚上好几秒，实际 {before:?}");
  assert!(before.iter().any(|skew|*skew>15.0),"老办法应该能看到几十毫秒的偏差，实际 {before:?}");
  for (index,skew) in after.iter().enumerate(){assert!(skew.abs()<=25.0,"会话 {} 对齐以后声音和画面还差 {skew:+.1} 毫秒：{after:?}",index+1);}
 }
}
