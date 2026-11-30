// Headless LAN-only encoded-media receiver. Upstream references are pinned in UPSTREAM_COMMIT.
use anyhow::{anyhow,bail,Context,Result};
use chrono::{DateTime,TimeZone,Local};
use xsx_native::log;
use std::{collections::HashMap,net::{IpAddr,SocketAddr,UdpSocket as StdUdpSocket},os::unix::fs::DirBuilderExt,path::{Path,PathBuf},sync::Arc,time::{Duration,Instant}};
use str0m::{Rtc,Candidate,Event,Input,Output};
use str0m::channel::{ChannelId,ChannelConfig};
use str0m::change::SdpAnswer;
use str0m::media::{Direction,MediaKind};
use str0m::net::{Protocol,Receive};
use tokio::net::UdpSocket;
use xsx_native::relay::{MediaRelay,Sample};
use xsx_native::{auth::XboxAuth,xhome::XHomeClient,rtc::protocol::{self,InboundMsg}};
// 收包任务：只管从套接字收包、塞进队列，别的不做。这样它几乎不会被阻塞，内核的接收缓冲区
// 一直是空的，不会因为主循环处理慢而丢包。队列满了（主循环卡了很久）就丢掉新包并计数
fn spawn_udp_reader(udp:Arc<UdpSocket>)->(tokio::sync::mpsc::Receiver<(Vec<u8>,SocketAddr)>,Arc<std::sync::atomic::AtomicU64>){
 let (tx,rx)=tokio::sync::mpsc::channel::<(Vec<u8>,SocketAddr)>(UDP_QUEUE_CAPACITY);
 let dropped=Arc::new(std::sync::atomic::AtomicU64::new(0));
 let dropped_for_task=Arc::clone(&dropped);
 tokio::spawn(async move{
  let mut buf=vec![0u8;UDP_BUFFER_BYTES];
  loop{
   let Ok((n,src))=udp.recv_from(&mut buf).await else{break};
   if tx.try_send((buf[..n].to_vec(),src)).is_err(){dropped_for_task.fetch_add(1,std::sync::atomic::Ordering::Relaxed);}
  }
 });
 (rx,dropped)
}
// 取出一帧里分发用得上的部分
fn sample_of(data:&str0m::media::MediaData)->Sample<'_>{Sample{data:&data.data,time:data.time.as_micros(),is_contiguous:data.contiguous,is_keyframe:data.is_keyframe()}}
const CHANNELS:[(&str,&str);4]=[("chat","chatV1"),("control","controlV1"),("message","messageV1"),("input","1.0")];
fn uuid()->String{
 let mut b=[0u8;16];getrandom::fill(&mut b).expect("OS randomness");b[6]=(b[6]&15)|64;b[8]=(b[8]&63)|128;
 format!("{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",b[0],b[1],b[2],b[3],b[4],b[5],b[6],b[7],b[8],b[9],b[10],b[11],b[12],b[13],b[14],b[15])
}
fn write_dc(rtc:&mut Rtc,id:Option<ChannelId>,v:&impl serde::Serialize){
 if let Some(id)=id {if let Some(mut ch)=rtc.channel(id) {let _=ch.write(true,&serde_json::to_vec(v).expect("protocol serialization"));}}
}
fn send_gamepad(rtc:&mut Rtc,id:Option<ChannelId>,seq:&mut u32,frame:&xsx_native::rtc::input::GamepadFrame,elapsed:Duration){
 let bytes=xsx_native::rtc::input::encode_gamepad(frame,*seq,elapsed.as_secs_f64()*1000.0);*seq=seq.wrapping_add(1);
 if let Some(id)=id {if let Some(mut ch)=rtc.channel(id) {let _=ch.write(true,&bytes);}}
}
// 会话保活：主机在约 60 秒没收到输入报告时会用 KickForNoClientConnection 结束会话。
// 做法是「打个招呼」——注册手柄 0，发几帧中立输入，再把手柄松开；之后主机就会一直保留
// 这个安静的会话。松开后手柄槽位归还本机，不影响主机上的物理手柄。
fn release_pad(rtc:&mut Rtc,control:Option<ChannelId>){
 let mut removed=protocol::gamepad_changed();removed.was_added=false;write_dc(rtc,control,&removed);
}
// PadPulse 管「动一下虚拟手柄」的两件事：握手后的问候，以及空闲警告后的微脉冲。
// 每个动作都是 注册 → 等一个 tick → 发帧 → 松开，一步一个 tick，做完就把玩家位还给主机
const HELLO_FRAMES:u8=2;
// 空闲保活。主机约 10 分钟收不到任何手柄输入会发 WarningForBeingIdle，120 秒后以 KickForBeingIdle 结束会话。
// 中立输入（什么都没按）不能重置这个计时器；微软官方网页客户端的做法是把左摇杆推到 12.5%、几十毫秒后
// 回中，会话管理器把它算作用户活动。这里照做：收到警告时推一次，半分钟后再推一次作为保险，之后没有新警告就停。
// 所以它只发生在「10 分钟没人碰手柄」之后，主机上有人在玩时不会推摇杆。
// 官方客户端是之后一直每 30 秒重复；这里一轮只推两次，因为每推一次主机画面上会弹一次「正在远程游戏」
const IDLE_REPEAT:Duration=Duration::from_secs(30);
// 警告之后这么长时间之内允许重复推。窗口收得和重复间隔一样长，等于每轮警告只推一次
// （用户定的：提示弹多了烦）。主机给的倒计时是 120 秒，实测推一次就够挡住
const IDLE_WINDOW:Duration=Duration::from_secs(30);
// 挂机保活把虚拟手柄保持注册（整个挂机段只注册一次，不反复进出主机的设备列表）。
// 距上次微脉冲超过这么久还没来新的一轮警告，多半是有人回来玩了（本地输入同样会顶掉警告），
// 这时释放虚拟手柄。新警告的实际间隔约 10 分钟，这里留 3 分钟余量
const IDLE_ROUND_GAP:Duration=Duration::from_secs(780);
const RECENTER_DELAY:Duration=Duration::from_millis(40);
// 收包队列的上限：主循环每处理完一个包才取下一个，处理慢了包就积压在这里（用户态内存，
// 不受内核那 200KB 左右的 UDP 缓冲限制）。30 Mbps 约 250 包/秒，16 万个包够撑十来分钟
const UDP_QUEUE_CAPACITY:usize=160_000;
const UDP_BUFFER_BYTES:usize=65536;
// 收画面用的 UDP 套接字的接收缓冲区大小
const UDP_RECV_BUFFER_BYTES:usize=8*1024*1024;
// 串流进行时定期向微软查主机的电源状态。连续两次不是「开着」就结束会话
const POWER_POLL_SECS:u64=30;
const POWER_OFF_CONFIRM:u8=2;
// 记录主机发来的控制消息时，同一种消息只记前几次，之后每分钟记一次
const INBOUND_LOG_FULL_TIMES:u32=3;
const INBOUND_LOG_EVERY:u32=60;
const INBOUND_LOG_CHARS:usize=240;
#[derive(Clone,PartialEq,Debug)]
enum PadStep{None,Pulse}
#[derive(Default)]
struct PadPulse{settle:u8,neutral:u8,pulse:bool,release:bool,parked:bool,warned_at:Option<tokio::time::Instant>,last:Option<tokio::time::Instant>}
impl PadPulse{
 // 握手完成后打个招呼：发两帧中立输入再松开
 fn hello(&mut self){self.neutral=HELLO_FRAMES;self.release=true;}
 fn on_idle_warning(&mut self,rtc:&mut Rtc,control:Option<ChannelId>){
  // 一轮只按第一次警告计时：主机会在几秒内连发几次警告，每次都重置起点会把第二次微脉冲放进窗口
  if self.warned_at.is_none(){self.warned_at=Some(tokio::time::Instant::now());}
  // 距上一次微脉冲不满 30 秒就不再推：120 秒内有一次活动就够，
  // 而频繁推摇杆会干扰主机上正在玩的人。之后的重复交给 in_warning_window
  if self.last.is_some_and(|t|t.elapsed()<IDLE_REPEAT){return;}
  self.reengage(rtc,control);
 }
 // 发微脉冲。手柄没在保持注册时先重新注册并等一个 tick 让注册生效；挂机保活的脉冲推完
 // 不再释放：保持注册到挂机结束（见 IDLE_ROUND_GAP）。开场问候推完照旧立即释放
 fn reengage(&mut self,rtc:&mut Rtc,control:Option<ChannelId>){
  if self.parked{self.pulse=true;return;}
  if !self.release{write_dc(rtc,control,&protocol::gamepad_changed());self.settle=1;}
  self.pulse=true;
 }
 // 距最近一次警告还在倒计时之内、且距上次微脉冲满 30 秒，就再推一次。
 // 倒计时过去仍没有新警告，说明微脉冲起作用了，到此为止
 fn in_warning_window(&mut self)->bool{
  let Some(warned)=self.warned_at else{return false};
  if warned.elapsed()>=IDLE_WINDOW{self.warned_at=None;log!("PAD_IDLE_WINDOW_END");return false;}
  self.last.is_none_or(|t|t.elapsed()>=IDLE_REPEAT)
 }
 fn tick(&mut self,rtc:&mut Rtc,control:Option<ChannelId>,input:Option<ChannelId>,seq:&mut u32,elapsed:Duration)->PadStep{
  if self.settle>0{self.settle-=1;}
  else if self.neutral>0{
   send_gamepad(rtc,input,seq,&xsx_native::rtc::input::GamepadFrame::neutral(),elapsed);
   self.neutral-=1;log!("PAD_HELLO frames_left={}",self.neutral);
  }else if self.pulse{
   send_gamepad(rtc,input,seq,&xsx_native::rtc::input::GamepadFrame::idle_pulse(),elapsed);
   self.pulse=false;self.last=Some(tokio::time::Instant::now());
   if !self.release{self.parked=true;}
   log!("PAD_IDLE_PULSE");return PadStep::Pulse;
  }else if self.release{release_pad(rtc,control);self.release=false;self.parked=false;log!("PAD_RELEASED");}
  else if self.in_warning_window(){self.reengage(rtc,control);}
  else if self.parked&&self.last.is_some_and(|t|t.elapsed()>=IDLE_ROUND_GAP){self.release=true;}
  PadStep::None
 }
}
// 给主机发来的一条消息归类：通道、消息类型、目标路径
fn classify_inbound(label:&str,bytes:&[u8])->String{
 let value=serde_json::from_slice::<serde_json::Value>(bytes).ok();
 let field=|name:&str|value.as_ref().and_then(|v|v.get(name)).and_then(|v|v.as_str()).unwrap_or("-");
 format!("{label}/{}/{}",field("type"),field("target"))
}
fn should_log_inbound(count:u32)->bool{count<=INBOUND_LOG_FULL_TIMES||count%INBOUND_LOG_EVERY==0}
// 把主机发到控制通道和消息通道的内容记进日志，用来找「主机关机」这类状态变化。
// 周期性的消息只抽样记录，免得把日志撑满
fn log_inbound(seen:&mut HashMap<String,u32>,labels:&HashMap<ChannelId,&'static str>,id:ChannelId,bytes:&[u8]){
 let Some(label)=labels.get(&id) else{return};
 let count=seen.entry(classify_inbound(label,bytes)).or_default();*count+=1;
 if !should_log_inbound(*count){return;}
 let head=String::from_utf8_lossy(&bytes[..bytes.len().min(INBOUND_LOG_CHARS)]).replace(['\r','\n']," ");
 log!("DC_IN {} n={count} {head}",classify_inbound(label,bytes));
}
// 主机不在线（关机或待机）时结束会话的原因；这两种都转入每 60 秒查一次的「等待开机」
fn is_console_unavailable(reason:&str)->bool{reason=="CONSOLE_OFFLINE"||reason=="CONSOLE_POWER_OFF"}
// 主机开着、但按规则先不建会话的两种原因，同样转入每 60 秒查一次的等待
fn is_hold(reason:&str)->bool{reason==IDLE_REASON||reason==SELF_WAKE_REASON}
// 主机回这句话，说明它的串流服务没在运行，会话建不起来。真机上见过两次，都出现在主机半夜自己醒来之后：
// 主机报「开着」，但服务没起来，一直到主机被重启才恢复。单独认出来有两个用处：
// 管理页据此说明原因和处理办法；重试间隔按连续失败加长（见 retry_delay），不再每 10 秒建一次会话
const STREAM_SERVICE_DOWN_MARK:&str="Missing instance of Cloud Streaming Service";
// 写进状态文件 details.code 的值，管理页的文字表按它选说明
const STREAM_SERVICE_DOWN_CODE:&str="CONSOLE_STREAM_SERVICE_DOWN";
fn is_stream_service_down(reason:&str)->bool{reason.contains(STREAM_SERVICE_DOWN_MARK)}
// 两种「主机开着但先不建会话」的原因，都写进状态文件的 details.reason，管理页按它选说明
// 前台没有游戏或应用：主机自己醒来检查更新时就是这样，没人用就不串流
const IDLE_REASON:&str="CONSOLE_IDLE";
// 查不到主机的前台应用，只好按时间判断时的原因
const SELF_WAKE_REASON:&str="CONSOLE_SELF_WAKE";
// 兜底用的时间段：主机夜间会自己醒来检查更新（微软写的是凌晨 2 点到 6 点之间，真机上见过 04:48 到 05:38）
const SELF_WAKE_WINDOW_START:(u32,u32)=(2,0);
const SELF_WAKE_WINDOW_END:(u32,u32)=(6,0);
#[derive(Debug,PartialEq)]
enum StartDecision{Start,Hold(&'static str)}
// 这段开机是不是按时间判成了「主机自己醒的」，判定了就一直不启动，直到主机再关机或者你动了串流开关
#[derive(Clone, Copy)]
struct StartGate{
 is_manual:bool,
 is_held:bool,
 // 最后一次查到主机关机的时间；None 表示这段开机已经评估过
 off_seen_at:Option<DateTime<Local>>,
}
impl StartGate{
 fn at_startup()->Self{Self{is_manual:false,is_held:false,off_seen_at:Some(Local::now())}}
}
// 主机从关机变成开机的时刻落在 earliest 和 latest 之间（含两端）。问的是它有没有可能落在自醒时段里
fn wake_maybe_in_self_window<T:TimeZone>(earliest:DateTime<T>,latest:DateTime<T>)->bool{
 let (first,last)=(earliest.naive_local(),latest.naive_local());
 let mut day=first.date();
 loop{
  let at=|(hour,minute)|day.and_hms_opt(hour,minute,0).expect("固定的时刻一定合法");
  if last>=at(SELF_WAKE_WINDOW_START)&&first<at(SELF_WAKE_WINDOW_END){return true;}
  let Some(next)=day.succ_opt()else{return false;};
  if next>last.date(){return false;}
  day=next;
 }
}
// 主机开着的时候要不要自动建会话。你在管理页动过开关就是明确要现在开始；
// 查得到主机状态时只看前台有没有游戏或应用；查不到（没有管理令牌、接口出错）就退回按时间段判断
fn decide_start(gate:&StartGate,status:Option<&xsx_native::xccs::ConsoleStatus>,now:DateTime<Local>)->StartDecision{
 if gate.is_manual{return StartDecision::Start;}
 // 接口自己报了错的状况不可信，按查不到处理
 match status.filter(|status|status.is_trusted()){
  // 不在正常开机状态：待机、正在更新系统。主机夜里为更新醒来时多半就是这样
  Some(status) if !status.is_on()=>StartDecision::Hold(SELF_WAKE_REASON),
  Some(status) if status.is_in_use()=>StartDecision::Start,
  Some(_)=>StartDecision::Hold(IDLE_REASON),
  None if gate.is_held||gate.off_seen_at.is_some_and(|off|wake_maybe_in_self_window(off,now))=>StartDecision::Hold(SELF_WAKE_REASON),
  None=>StartDecision::Start,
 }
}
fn decision_label(decision:&StartDecision)->&str{
 match decision{StartDecision::Start=>"start",StartDecision::Hold(reason)=>reason}
}
// 查主机状态并决定现在建不建会话。查到的值和决定都记进日志，明早可以对照主机自己醒来和你开机各是什么样
async fn decide_with_console(gate:&StartGate,console_id:&str)->StartDecision{
 let status=async{let header=XboxAuth::new().get_management_header().await?;xsx_native::xccs::console_status(&header,console_id).await}.await;
 let decision=match &status{
  Ok(status)=>decide_start(gate,Some(status),Local::now()),
  Err(_)=>decide_start(gate,None,Local::now()),
 };
 match status{
  Ok(status)=>log!("CONSOLE_USAGE xccs=ok power_state={} focus={} login_state={:?} decision={}",status.power_state.as_deref().unwrap_or("-"),status.focus_app_aumid.as_deref().unwrap_or(""),status.login_state,decision_label(&decision)),
  Err(e)=>log!("CONSOLE_USAGE xccs=unavailable error={e} decision={}",decision_label(&decision)),
 }
 decision
}
// 主机发出 KickForServerShutdown 之后还要几分钟才真正关机，这期间它仍会接受新的串流会话，
// 一连上就又把它拉住。所以收到这条消息后不重连，直到微软那边报告它不是「开着」为止。
// 不设超时：主机没关完时接口会一直报「开着」，按时间放行等于又把它连上。
// 主机确实被重新打开了的话，用户可以在管理页点「重新连接」
const SHUTDOWN_REASON:&str="CONSOLE_SHUTTING_DOWN";
const SHUTDOWN_POLL:Duration=Duration::from_secs(15);
// 主机主动断开时，接收端以什么原因结束会话
fn describe_disconnect(reason:protocol::DisconnectReason)->String{
 match reason{
  protocol::DisconnectReason::Other(other) if other=="KickForServerShutdown"=>SHUTDOWN_REASON.to_owned(),
  other=>format!("Server disconnected: {other:?}"),
 }
}
// 按接收端的规则挑一台「开着」的主机：没找到就是 None
fn powered_on_console<'a>(consoles:&'a [xsx_native::xhome::XHomeConsole],configured:Option<&str>)->Option<&'a xsx_native::xhome::XHomeConsole>{
 consoles.iter().find(|c|c.power_state.eq_ignore_ascii_case("On")&&configured.is_none_or(|id|id==c.server_id))
}
// 名下主机整体的电源状态。没有一台开着时返回 None；查询失败时重新登录并返回原因，这一轮不算关机
async fn console_power_state(client:&mut XHomeClient,configured:Option<&str>)->Option<String>{
 match client.get_consoles().await{
  Ok(consoles) if powered_on_console(&consoles,configured).is_none()=>None,
  Ok(consoles)=>Some(consoles.first().map(|c|c.power_state.as_str()).unwrap_or("Missing").to_owned()),
  Err(e)=>{let _=client.login().await;Some(format!("probe_error={e}"))},
 }
}
// 等主机真正关机：定时查电源状态并写进状态文件，管理页据此显示「主机正在关机」。
// 查到主机不是「开着」、用户改了串流开关、或者服务退出时结束
async fn wait_for_console_off(revision:u64,mut shutdown:tokio::sync::watch::Receiver<bool>,mut control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>){
 let configured=std::env::var("XBOX_SERVER_ID").ok();
 let mut client=XHomeClient::new(XboxAuth::new());let started=Instant::now();let mut polls=tokio::time::interval(SHUTDOWN_POLL);
 loop{
  let should_leave=tokio::select!{
   _=polls.tick()=>false,
   _=shutdown.changed()=>true,
   _=control.changed()=>control.borrow().revision!=revision,
  };
  if should_leave{return;}
  let state=console_power_state(&mut client,configured.as_deref()).await;
  let seconds=started.elapsed().as_secs();
  log!("CONSOLE_SHUTDOWN power_state={} seconds={seconds} finished={}",state.as_deref().unwrap_or("Off"),state.is_none());
  let details=serde_json::json!({"control_revision":revision,"reason":SHUTDOWN_REASON,"power_state":state,"shutdown_seconds":seconds});
  if let Err(e)=xsx_native::health::update("waiting_console",details){log!("HEALTH_UPDATE failed={e}");}
  if state.is_none(){return;}
 }
}
// 等用户改了串流开关（修订号变化）。只改「开机自动串流」这类设置不算，不打断正在进行的连接或串流
async fn wait_for_revision_change(mut control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>,revision:u64){
 while control.changed().await.is_ok(){if control.borrow().revision!=revision{return;}}
}
// 主机自己关机了，不再重连。「开机自动串流」关着就停掉串流，下次开机不自动开始；
// 开着就等主机真正关机，再回到「等待开机」
async fn handle_console_shutdown(control_tx:tokio::sync::watch::Sender<xsx_native::control::ControlState>,control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>,revision:u64,shutdown:tokio::sync::watch::Receiver<bool>){
 if !control.borrow().auto_start{
  let stop=xsx_native::control::Command{action:xsx_native::control::Action::Stop,enabled:None};
  if let Err(e)=xsx_native::control::apply_action(&control_tx,&stop).await{log!("CONTROL_SAVE failed={e}");}
  log!("CONSOLE_SHUTDOWN auto_start=false stream_stopped=true");return;
 }
 wait_for_console_off(revision,shutdown,control).await;
}
// 串流进行时另起一个任务向微软查主机的电源状态，连续 POWER_OFF_CONFIRM 次不是「开着」就把返回的通道置为 true，
// 接收循环每转到一圈看一眼。不放进接收循环里，是因为这个请求最长要等 20 秒，在循环里等会让画面卡住
fn spawn_power_probe(client:XHomeClient,console_id:String)->(tokio::sync::watch::Receiver<bool>,tokio::task::JoinHandle<()>){
 let (off_tx,off_rx)=tokio::sync::watch::channel(false);
 let task=tokio::spawn(async move{
  let mut client=client;let mut misses=0u8;
  loop{
   tokio::time::sleep(Duration::from_secs(POWER_POLL_SECS)).await;
   match client.get_consoles().await{
    Ok(consoles)=>{
     let state=consoles.iter().find(|c|c.server_id==console_id).map(|c|c.power_state.as_str()).unwrap_or("Missing");
     log!("CONSOLE_POWER state={state}");
     misses=if state.eq_ignore_ascii_case("On"){0}else{misses.saturating_add(1)};
     if misses>=POWER_OFF_CONFIRM{let _=off_tx.send(true);return;}
    },
    // 查询失败多半是登录凭据过期，重新登录一次下轮再查；这一轮不计入「不是开着」
    Err(e)=>{log!("CONSOLE_POWER probe_error={e}");if client.login().await.is_err(){tokio::time::sleep(Duration::from_secs(20)).await;}}
   }
  }
 });
 (off_rx,task)
}
// 配置目录里的内容由程序自己准备：凭据目录，以及播放页的文件（设了 WWW_DIR 才写，分发服务从那里读页面）。
// 这样镜像装好、应用建好之后目录会自动生成，不用提前往里放文件。失败只记日志，不耽误启动
fn prepare_config(){
 let auth=std::env::var_os("XBOX_AUTH_FILE").map(PathBuf::from).unwrap_or_else(||PathBuf::from("/auth/session.json"));
 if let Some(dir)=auth.parent(){
  // 凭据目录只让属主进入
  let mut create=std::fs::DirBuilder::new();create.recursive(true);create.mode(0o700);
  if let Err(e)=create.create(dir){log!("AUTH_DIR failed={e}");}
 }
 if let Ok(dir)=std::env::var("WWW_DIR"){
  if let Err(e)=xsx_native::assets::install_www(Path::new(&dir)){log!("WWW_INSTALL failed={e}");}
 }
}
#[tokio::main]
async fn main()->Result<()> {
 tracing_subscriber::fmt().with_ansi(false).with_env_filter("warn").init();
 match std::env::args().nth(1).as_deref() {
  Some("--version")=>{println!("xsx-native {}",xsx_native::VERSION);return Ok(())},
  Some("--healthcheck")=>return xsx_native::health::check(),
  Some("--auth-check")=>{
   let _=XboxAuth::new().get_auth_header().await.context("Authorization check failed")?;
   log!("AUTH_CHECK valid=true");return Ok(());
  },
  Some(_)=>bail!("Unknown option"),None=>{}
 }
 // 日志同时写进状态目录里的 receiver.log
 xsx_native::logging::open(Path::new(&std::env::var("STATE_DIR").unwrap_or_else(|_| "/state".into())));
 // 第一行就写明版本，翻日志时先看这一行，才知道跑的是哪一版
 log!("VERSION version={}",xsx_native::VERSION);
 let (shutdown_tx,mut shutdown)=tokio::sync::watch::channel(false);
 tokio::spawn(async move {
  let mut term=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("SIGTERM handler");
  tokio::select!{_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
  let _=shutdown_tx.send(true);
 });
 prepare_config();
 let initial=xsx_native::control::ControlState::load().context("Control state")?;
 let (control_tx,mut control)=tokio::sync::watch::channel(initial);
 let mut failures:u32=0;
 // 主机这段开机的来历。刚启动时不知道主机之前的状态，先当作「刚刚才可能有变化」
 let mut gate=StartGate::at_startup();
 // 接收循环自己留一份发送端：主机关机且「开机自动串流」关着时，要由它来停掉串流
 xsx_native::dashboard::start(control_tx.clone()).await?;
 loop {
  if *shutdown.borrow(){break;}
  let desired=control.borrow_and_update().clone();
  if !desired.enabled {
   xsx_native::health::update("paused",serde_json::json!({"control_revision":desired.revision}))?;
   tokio::select!{
    _=tokio::time::sleep(Duration::from_secs(20))=>{},
    _=shutdown.changed()=>{},
    _=control.changed()=>{}
   }
   continue;
  }
  xsx_native::health::update("connecting",serde_json::json!({"control_revision":desired.revision}))?;
  let outcome=run_session(shutdown.clone(),control.clone(),desired.revision,&gate).await;
  if *shutdown.borrow(){break;}
  // 你动了串流开关就是明确要现在开始，这一段开机不再拦
  if control.borrow().revision!=desired.revision {failures=0;gate.is_manual=true;gate.is_held=false;gate.off_seen_at=None;continue;}
  // 失败原因写进状态文件，管理页据此区分「凭据失效」和「主机不在线」；截断以免异常页面撑大文件
  // 错误链要完整：anyhow 默认的 Display 只有最外层上下文（例如「session setup」），
  // 真正的 HTTP 状态码和响应体在里面一层，排查时全靠它
  let reason=outcome.as_ref().err().map(|e|format!("{e:#}")).unwrap_or_default();
  // 记下这段开机的来历：查到主机关机就记下时间，之后它开机时据此判断是不是自己醒的；
  // 按时间判成自己醒的就一直不启动，直到它再关机
  if is_console_unavailable(&reason){gate.off_seen_at=Some(Local::now());gate.is_held=false;gate.is_manual=false;}
  else if reason==SELF_WAKE_REASON{gate.is_held=true;gate.off_seen_at=None;}
  else{gate.off_seen_at=None;}
  if reason==SHUTDOWN_REASON{
   handle_console_shutdown(control_tx.clone(),control.clone(),desired.revision,shutdown.clone()).await;continue;
  }
  failures=schedule_retry(failures,&reason,desired.revision,shutdown.clone(),control.clone()).await?;
 }
 xsx_native::health::update("stopped",serde_json::json!({}))?;
 log!("STOPPED");Ok(())
}
// 建会话连续失败后的等待秒数：10、20、40、80，之后固定 120。
// 一直 10 秒重试的话，主机状态不对时会被连续敲几个小时（真机上见过 6 小时 1300 次）
fn retry_delay(consecutive_failures:u32,is_offline:bool)->u64{
 if is_offline{return 60;}
 let steps:[u64;5]=[10,20,40,80,120];
 steps[(consecutive_failures.saturating_sub(1).min(4)) as usize]
}
// 等待重试期间重写状态文件的最长间隔。状态文件超过 35 秒没更新，健康检查和管理页都按「接收端没反应」处理
const HEALTH_REFRESH_INTERVAL:Duration=Duration::from_secs(20);
// 一轮会话结束后：记下失败原因，算出等多久，写状态文件，等完。返回新的连续失败次数
async fn schedule_retry(failures_before:u32,reason:&str,revision:u64,shutdown:tokio::sync::watch::Receiver<bool>,control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>)->Result<u32>{
 let offline=is_console_unavailable(reason);
 // 主机开着但先不建会话的那两种等待，和「主机不在线」同样处理：每 60 秒查一次，不计入连续失败
 let waiting=offline||is_hold(reason);
 // 连续失败只数「建会话、串流」这一段的：主机不在线和会话正常结束都不算，从头再来
 let failures=if reason.is_empty()||waiting{0}else{failures_before+1};
 let delay=retry_delay(failures,waiting);
 if !reason.is_empty() {log!("SESSION_RETRY delay_seconds={delay} failures={failures} reason={reason}");}
 let code=if is_stream_service_down(reason){STREAM_SERVICE_DOWN_CODE}else{""};
 let state=if waiting{"waiting_console"}else{"retrying"};
 // 原因截断，免得异常页面撑大文件
 let details=serde_json::json!({"retry_seconds":delay,"code":code,"control_revision":revision,"reason":reason.chars().take(300).collect::<String>()});
 wait_before_retry(delay,state,details,shutdown,control).await?;
 Ok(failures)
}
// 等到下一次重试。等待可能比「状态过期」的时限长，所以每 20 秒把同样的状态重写一遍；
// 期间停止串流或开关变了就立即结束等待
async fn wait_before_retry(delay:u64,state:&str,details:serde_json::Value,mut shutdown:tokio::sync::watch::Receiver<bool>,mut control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>)->Result<()>{
 let deadline=tokio::time::Instant::now()+Duration::from_secs(delay);
 loop{
  xsx_native::health::update(state,details.clone())?;
  let remaining=deadline.saturating_duration_since(tokio::time::Instant::now());
  if remaining.is_zero(){return Ok(());}
  tokio::select!{
   _=tokio::time::sleep(remaining.min(HEALTH_REFRESH_INTERVAL))=>{},
   _=shutdown.changed()=>return Ok(()),
   _=control.changed()=>return Ok(())
  }
 }
}
// 接收端要连的主机地址和端口。XBOX_IP 设了就以它为准（端口用固定的 9002），现有安装的行为不变；
// 没设时不提前定地址：等微软把主机的连接候选推过来直接采用（真机实测 serverDetails 里是占位假地址，
// 真地址在候选里，见 ICE_REMOTE 日志）
fn console_address(configured:Option<&str>,cfg:&xsx_native::xhome::StreamConfig)->Result<Option<SocketAddr>>{
 let session_details=cfg.console_ipv4_endpoint().map(|(a,p)|format!("{a}:{p}")).unwrap_or_else(||"none".into());
 let Some(value)=configured.map(str::trim).filter(|value|!value.is_empty())else{
  log!("CONSOLE_ADDRESS source=ice_candidates session_details={session_details}");
  return Ok(None);
 };
 let address:IpAddr=value.parse().context("XBOX_IP 要写成一个 IP 地址")?;
 log!("CONSOLE_ADDRESS source=config configured={address}:9002 session_details={session_details}");
 Ok(Some(SocketAddr::new(address,9002)))
}
async fn run_session(mut shutdown:tokio::sync::watch::Receiver<bool>,control:tokio::sync::watch::Receiver<xsx_native::control::ControlState>,revision:u64,gate:&StartGate)->Result<()> {
 let setup=async {
  let auth=XboxAuth::new();if !auth.load_cached_tokens().await.context("Authorization unavailable")?{bail!("AUTH_REQUIRED");}
  let mut client=XHomeClient::new(auth);client.login().await.context("xHome login")?;
  let consoles=client.get_consoles().await.context("console discovery")?;
  let configured=std::env::var("XBOX_SERVER_ID").ok();
  let console=powered_on_console(&consoles,configured.as_deref()).ok_or_else(||anyhow!("CONSOLE_OFFLINE"))?;
  if let StartDecision::Hold(reason)=decide_with_console(gate,&console.server_id).await{bail!(reason);}
  log!("CONSOLE selected=true power_state={}",console.power_state);
  let (cfg,guard)=client.create_session(&console.server_id,Some(&console.play_path)).await.context("session setup")?;
  Ok::<_,anyhow::Error>((client,cfg,console.server_id.clone(),guard))
 };
 // setup 没走到这里就被丢掉（170 秒超时、停止串流、开关变化、中途报错）时，
 // 守卫随 future 一起 Drop，在后台把建了一半的会话删掉
 let (client,cfg,console_id,guard)=tokio::select! {
  value=tokio::time::timeout(Duration::from_secs(170),setup)=>value.context("Session setup timed out")??,
  _=shutdown.changed()=>return Ok(()),
  _=wait_for_revision_change(control.clone(),revision)=>return Ok(())
 };
 // 会话交给正常流程，之后由下面的收尾逻辑负责删
 guard.disarm();
 let pulse_client=client.clone();let pulse_path=cfg.session_path.clone();
 let pulse_seconds=(cfg.keep_alive_pulse_seconds.unwrap_or(30)as u64/2).clamp(10,20);
 let keep_task=tokio::spawn(async move {
  loop {
   tokio::time::sleep(Duration::from_secs(pulse_seconds)).await;
   match pulse_client.send_keepalive(&pulse_path).await {
    Ok(_)=>{},
    Err(e)=>{if e.to_string().contains("400"){log!("API_KEEPALIVE state=not_needed");break;}
     log!("API_KEEPALIVE state=retry");}
   }
  }
 });
 let (console_off,power_task)=spawn_power_probe(client.clone(),console_id);
 let address=console_address(std::env::var("XBOX_IP").ok().as_deref(),&cfg);
 let result=match address{
  Ok(console)=>tokio::select! {
   value=receive(&client,&cfg.session_path,revision,console_off,console.clone())=>value,
   _=shutdown.changed()=>{log!("STOP_REQUESTED");Ok(())},
   _=wait_for_revision_change(control.clone(),revision)=>{log!("CONTROL_SESSION_END");Ok(())}
  },
  Err(error)=>Err(error),
 };
 keep_task.abort();let _=keep_task.await;power_task.abort();let _=power_task.await;
 match tokio::time::timeout(Duration::from_secs(8),client.delete_session(&cfg.session_path)).await{
  Ok(Ok(status))=>log!("SESSION_CLOSED http={status}"),_=>log!("SESSION_CLOSE pending_expiry=true")
 }
 result
}
async fn receive(client:&XHomeClient,path:&str,revision:u64,power_off:tokio::sync::watch::Receiver<bool>,console:Option<SocketAddr>)->Result<()>{
 // 选网卡用的探测：对 UDP 调 connect 不会真发包，只是让系统按路由选一张网卡。
// 自动模式（没配 XBOX_IP）不知道主机地址，用公网地址选默认路由的那张；配置了就直接对主机选
 let probe_target=console.unwrap_or_else(||"8.8.8.8:80".parse().expect("常量地址"));
 let probe=StdUdpSocket::bind("0.0.0.0:0")?;probe.connect(probe_target)?;let local_ip=probe.local_addr()?.ip();drop(probe);
 // 主机的地址：配置了就有；自动模式从收到的第一条主机候选里学到
 let mut peer_ip:Option<IpAddr>=console.map(|console|console.ip());
 // 尽量把内核的接收缓冲区调大（第二道保险；第一道是下面的收包任务 + 队列）。
 // 系统默认只有 200KB 左右，30 Mbps 的流只够撑 50 毫秒，瞬间涌入的包一多内核就丢。
 // 能调到多大由系统的 net.core.rmem_max 决定：多数 NAS 出厂是 208KB，这时等于没调；
 // 调大过的机器上这里会真的生效。下面那行日志如实报出实际大小，排查时看它
 let std_udp=StdUdpSocket::bind(SocketAddr::new(local_ip,0))?;
 std_udp.set_nonblocking(true)?;
 // set_recv_buffer_size 在标准库里还没稳定，用 socket2（只操作已有的套接字，不另开）
 let sock=socket2::SockRef::from(&std_udp);
 if let Err(error)=sock.set_recv_buffer_size(UDP_RECV_BUFFER_BYTES){log!("UDP_RECV_BUFFER set_failed=true error={error}");}
 log!("UDP_RECV_BUFFER size={}",sock.recv_buffer_size().unwrap_or(0));
 let udp=Arc::new(UdpSocket::from_std(std_udp)?);let local=udp.local_addr()?;
 let (mut packets,queue_dropped)=spawn_udp_reader(Arc::clone(&udp));
 let mut rtc=Rtc::new(Instant::now());rtc.add_local_candidate(Candidate::host(local,"udp").map_err(|e|anyhow!("{e}"))?);
 let mut control=None;let mut message=None;let mut input=None;
 let (video_mid,offer,pending)={
  let mut change=rtc.sdp_api();
  for(label,proto)in CHANNELS{
   let id=change.add_channel_with_config(ChannelConfig{label:label.into(),ordered:true,protocol:proto.into(),negotiated:None,..Default::default()});
   if label=="control"{control=Some(id)}if label=="message"{message=Some(id)}if label=="input"{input=Some(id)}
  }
  let mid=change.add_media(MediaKind::Video,Direction::RecvOnly,None,None,None);
  change.add_media(MediaKind::Audio,Direction::SendRecv,None,None,None);
  let(offer,p)=change.apply().ok_or_else(||anyhow!("No SDP offer"))?;(mid,offer.to_sdp_string(),p)
 };
 // 记录主机发来的控制消息时，用来标明是哪个通道
 let mut labels:HashMap<ChannelId,&'static str>=HashMap::new();
 for(id,label)in[(control,"control"),(message,"message")]{if let Some(id)=id{labels.insert(id,label);}}
 let answer=client.exchange_sdp_offer(path,&offer).await.context("SDP exchange")?;
 log!("SDP dtls={} sdes={}",answer.contains("a=fingerprint:"),answer.contains("a=crypto:"));
 let filtered=answer.lines().filter(|l|!l.starts_with("a=candidate:")).collect::<Vec<_>>().join("\r\n")+"\r\n";
 rtc.sdp_api().accept_answer(pending,SdpAnswer::from_sdp_string(&filtered).map_err(|e|anyhow!("{e}"))?).map_err(|e|anyhow!("{e}"))?;
 // 配置了 XBOX_IP 时手动补一条主机候选；自动模式不补，等微软推来真地址
 let direct=console.map(|console|format!("candidate:1 1 UDP 2130706431 {} {} typ host",console.ip(),console.port()));
 if let Some(direct)=&direct{rtc.add_remote_candidate(Candidate::from_sdp_string(direct).map_err(|e|anyhow!("{e}"))?);}
 for c in offer.lines().filter_map(|l|l.strip_prefix("a=")).filter(|l|l.starts_with("candidate:")){let _=client.send_ice_candidate(path,c).await;}
 log!("LAN_ONLY peer={} local={}",direct.as_ref().map(|d|d.split_whitespace().nth(4).unwrap_or("?").to_owned()).unwrap_or_else(||"ice_candidates".into()),local.ip());
 let mut relay=match std::env::var("OUTPUT_RTMP"){Ok(url)=>Some(MediaRelay::new(&url)?),Err(_)=>None};
 let mut last_video=Instant::now();let mut input_seq=0u32;let mut last_keyframe=Instant::now();
 let idle_keepalive_enabled=std::env::var("IDLE_KEEPALIVE").map(|v|v.trim()!="0").unwrap_or(true);
 let mut pad=PadPulse::default();let mut recenter_at:Option<Instant>=None;let mut seen:HashMap<String,u32>=HashMap::new();
 let started=Instant::now();let mut vf=0u64;let mut af=0u64;let mut vb=0u64;let mut ab=0u64;let mut keyframes=0u64;
 let mut connected=false;let mut handshake=false;let mut last_queue_dropped=0u64;
 // 循环偶尔被卡住时，错过的 tick 不补发，否则手柄动作的每一步会被挤在一起
 let mut tick=tokio::time::interval(Duration::from_millis(500));tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
 let mut last_print=Instant::now();
 loop{
  let deadline=loop{
   match rtc.poll_output().map_err(|e|anyhow!("{e}"))?{
    Output::Timeout(t)=>break t,
    Output::Transmit(t)=>{if peer_ip.is_none_or(|peer|t.destination.ip()==peer){let _=udp.send_to(&t.contents,t.destination).await;}}
    Output::Event(ev)=>match ev{
     Event::Connected=>{connected=true;log!("WEBRTC_CONNECTED seconds={:.2}",started.elapsed().as_secs_f64());}
     Event::IceConnectionStateChange(s)=>log!("ICE {:?}",s),
     Event::ChannelOpen(id,label)=>{log!("CHANNEL {}",label);if label=="message"{write_dc(&mut rtc,Some(id),&protocol::Handshake::new());}}
     Event::ChannelData(data)=>{
      log_inbound(&mut seen,&labels,data.id,&data.data);
      match protocol::parse_message(&data.data){
      InboundMsg::HandshakeAck if !handshake=>{handshake=true;log!("XBOX_HANDSHAKE_ACK");write_dc(&mut rtc,control,&protocol::control_authorization());write_dc(&mut rtc,control,&protocol::gamepad_changed());
       let bytes=xsx_native::rtc::input::encode_client_metadata(input_seq,started.elapsed().as_secs_f64()*1000.0);input_seq=input_seq.wrapping_add(1);if let Some(id)=input {if let Some(mut ch)=rtc.channel(id){let _=ch.write(true,&bytes);}}log!("CLIENT_METADATA_SENT_AFTER_AUTH");
       for m in protocol::config_messages(uuid){write_dc(&mut rtc,message,&m);}write_dc(&mut rtc,control,&protocol::keyframe_request());
       pad.hello();}
      InboundMsg::ServerDisconnect(protocol::DisconnectReason::WarningForBeingIdle{seconds_until_kick})=>{
       log!("IDLE_WARNING seconds_until_kick={seconds_until_kick} keepalive={idle_keepalive_enabled}");
       if idle_keepalive_enabled{pad.on_idle_warning(&mut rtc,control);}
      }
      InboundMsg::ServerDisconnect(reason)=>bail!("{}",describe_disconnect(reason)),_=>{}
     }},
     Event::MediaData(data)=>{
      if data.mid==video_mid{
       if vf==0{log!("VIDEO_CODEC {:?}",data.params.spec().codec);}
       vf+=1;vb+=data.data.len()as u64;if data.is_keyframe(){keyframes+=1;}
       last_video=Instant::now();
       if let Some(out)=relay.as_mut(){out.video(sample_of(&data))?;}
      }else{if af==0{log!("AUDIO_CODEC {:?}",data.params.spec().codec);}af+=1;ab+=data.data.len()as u64;if let Some(out)=relay.as_mut(){out.audio(sample_of(&data))?;}}
     },_=>{}
    }
   }
  };
  if last_print.elapsed()>Duration::from_secs(5){
   // 队列丢包数是判断「主循环是否处理不过来」的直接证据：一直是 0 才正常
 let queue_dropped=queue_dropped.load(std::sync::atomic::Ordering::Relaxed);
 log!("MEDIA video_frames={} audio_packets={} video_bytes={} audio_bytes={} keyframes={} queue_dropped={}",vf,af,vb,ab,keyframes,queue_dropped);
 if queue_dropped>last_queue_dropped{log!("UDP_QUEUE_DROPPED total={queue_dropped}");last_queue_dropped=queue_dropped;}
   xsx_native::health::update(if vf>0&&af>0{"streaming"}else{"connecting"},serde_json::json!({"control_revision":revision,"video_frames":vf,"audio_packets":af,"video_bytes":vb,"audio_bytes":ab,"keyframes":keyframes,"elapsed_seconds":started.elapsed().as_secs(),"lan_peer":peer_ip.map(|peer|peer.to_string()).unwrap_or_else(||"pending".into())}))?;
   last_print=Instant::now();
  }
  if *power_off.borrow(){bail!("CONSOLE_POWER_OFF");}
  if !rtc.is_alive(){bail!("WebRTC connection closed");}
  if !connected&&started.elapsed()>Duration::from_secs(25){bail!("LAN connection timed out");}
  if connected&&last_video.elapsed()>Duration::from_secs(20){bail!("Video receive watchdog timed out");}
  tokio::select!{
   p=packets.recv()=>{let Some((data,src))=p else{bail!("UDP reader stopped");};if peer_ip.is_none_or(|peer|src.ip()==peer){let input=Receive::new(Protocol::Udp,src,local,&data).map_err(|e|anyhow!("{e}"))?;rtc.handle_input(Input::Receive(Instant::now(),input)).map_err(|e|anyhow!("{e}"))?;}}
   // 微脉冲只保持一小会儿就回中，不等下一个 tick
   _=tokio::time::sleep(recenter_at.unwrap_or_else(Instant::now).saturating_duration_since(Instant::now())),if recenter_at.is_some()=>{
    send_gamepad(&mut rtc,input,&mut input_seq,&xsx_native::rtc::input::GamepadFrame::neutral(),started.elapsed());
    recenter_at=None;log!("PAD_RECENTER");
   }
   _=tokio::time::sleep(deadline.saturating_duration_since(Instant::now()))=>{rtc.handle_input(Input::Timeout(Instant::now())).map_err(|e|anyhow!("{e}"))?;}
   _=tick.tick()=>{
    if let Some(out)=relay.as_mut(){out.tick()?;}
    if !connected{if let Ok(candidates)=client.poll_ice_candidates(path).await{for c in candidates{let parts=c.candidate.split_whitespace().collect::<Vec<_>>();
     // 配置了 XBOX_IP：只认和它一致的候选。自动模式：认「主机型 + 私有 IPv4 + 不是本机自己」的候选
     let wanted=match console{Some(console)=>parts.get(4).is_some_and(|v|*v==console.ip().to_string()),
      None=>parts.get(7)==Some(&"host")&&parts.get(4).and_then(|v|v.parse::<std::net::Ipv4Addr>().ok()).is_some_and(|a|a.is_private()&&a.to_string()!=local_ip.to_string())};
     if wanted{let sample:String=c.candidate.chars().take(120).collect();let key=format!("ice_add_{}",parts.get(4).unwrap_or(&"?"));if!seen.contains_key(&key){seen.insert(key,1);log!("ICE_REMOTE accepted={sample}");}if let Some(addr)=parts.get(4).and_then(|v|v.parse::<IpAddr>().ok()){peer_ip=Some(addr);}if let Ok(parsed)=Candidate::from_sdp_string(&c.candidate){rtc.add_remote_candidate(parsed);}}
     else if !seen.contains_key("ice_remote"){seen.insert("ice_remote".into(),1);let sample:String=c.candidate.chars().take(120).collect();log!("ICE_REMOTE skipped={sample}");}}}}
    if handshake&&recenter_at.is_none(){
     if last_keyframe.elapsed()>Duration::from_secs(2){write_dc(&mut rtc,control,&protocol::keyframe_request());last_keyframe=Instant::now();}
     if pad.tick(&mut rtc,control,input,&mut input_seq,started.elapsed())==PadStep::Pulse{recenter_at=Some(Instant::now()+RECENTER_DELAY);}
    }
   }
  }
 }
}
#[cfg(test)]
mod tests {
 use super::*;
 // 一次「注册 → 等待 → 发帧 → 松开」占用的 tick 数
 const ACTION_TICKS:usize=4;
 fn advance(pad:&mut PadPulse,ticks:usize)->Vec<PadStep>{
  let mut rtc=Rtc::new(Instant::now());let mut seq=0u32;
  (0..ticks).map(|_|pad.tick(&mut rtc,None,None,&mut seq,Duration::ZERO)).collect()
 }
 #[test]
 fn both_console_offline_markers_poll_slowly(){
  assert!(is_console_unavailable("CONSOLE_OFFLINE"));
  assert!(is_console_unavailable("CONSOLE_POWER_OFF"));
  assert!(!is_console_unavailable("Server disconnected: KickForBeingIdle"));
  assert!(!is_console_unavailable(""));
 }
 #[test]
 fn retry_waits_longer_after_each_failure_and_stops_growing(){
  // 主机在线时：10、20、40、80，之后固定 120
  assert_eq!((1..=8).map(|n|retry_delay(n,false)).collect::<Vec<_>>(),[10,20,40,80,120,120,120,120]);
  assert_eq!(retry_delay(0,false),10,"没有连续失败时和以前一样等 10 秒");
  assert_eq!(retry_delay(0,true),60);
  assert_eq!(retry_delay(50,true),60,"主机不在线时固定每 60 秒查一次，和失败多少次无关");
 }
 #[test]
 fn missing_streaming_service_is_told_apart_from_other_failures(){
  // 真机上见到的原文（已截短）
  let real="session setup: Streaming error: Session failed to provision: Failed - Some(ErrorDetails { code: Some(\"AgentCommandError\"), message: Some(\"Agent : -2147019873 : Missing instance of Cloud Streaming Service at xbox\\\\streaming\\\\managementservice\\\\xboxstreaminghelper.cpp:1349\"";
  assert!(is_stream_service_down(real));
  assert!(!is_stream_service_down("session setup: Streaming error: Timeout waiting for session to be ready"));
  assert!(!is_stream_service_down("CONSOLE_OFFLINE"));
  assert!(!is_console_unavailable(real),"主机报的是开着，不能当成不在线");
 }
 // 构造一个本地时间；测试里两个时间都用同一个时区构造，和机器所在的时区无关
 fn local_at(year:i32,month:u32,day:u32,hour:u32,minute:u32)->DateTime<Local>{
  use chrono::TimeZone;
  Local.with_ymd_and_hms(year,month,day,hour,minute,0).single().expect("固定的本地时间一定唯一")
 }
 fn console(power_state:&str,focus_app_aumid:&str)->xsx_native::xccs::ConsoleStatus{
  serde_json::from_value(serde_json::json!({"powerState":power_state,"focusAppAumid":focus_app_aumid})).unwrap()
 }
 #[test]
 fn only_wakes_inside_the_nightly_window_count_as_self_wake(){
  let at=|hour,minute|local_at(2026,11,30,hour,minute);
  // 兜底的时段是 02:00（含）到 06:00（不含）
  assert!(wake_maybe_in_self_window(at(5,30),at(5,31)));
  assert!(wake_maybe_in_self_window(at(1,59),at(2,0)),"跨过起点，可能落在时段里");
  assert!(wake_maybe_in_self_window(at(5,59),at(6,0)),"跨过终点，可能落在时段里");
  assert!(!wake_maybe_in_self_window(at(6,0),at(6,1)));
  assert!(!wake_maybe_in_self_window(at(1,58),at(1,59)));
  assert!(!wake_maybe_in_self_window(at(23,59),local_at(2026,12,1,0,0)),"跨过午夜也不在时段里");
  assert!(wake_maybe_in_self_window(local_at(2026,11,29,5,0),local_at(2026,11,30,1,0)),"间隔很长时要逐天看");
 }
 #[test]
 fn streaming_starts_only_while_a_game_or_app_is_in_the_foreground(){
  let fresh=||StartGate{is_manual:false,is_held:false,off_seen_at:None};
  let now=local_at(2026,11,30,14,0);
  // 主机开着，前台有游戏或应用：开始
  assert_eq!(decide_start(&fresh(),Some(&console("On","game!App")),now),StartDecision::Start);
  // 主机开着，停在主界面：主机自己醒来检查更新时就是这样，不开始
  assert_eq!(decide_start(&fresh(),Some(&console("On","")),now),StartDecision::Hold(IDLE_REASON));
  assert_eq!(decide_start(&fresh(),Some(&console("On"," ")),now),StartDecision::Hold(IDLE_REASON));
  // 主机不在正常开机状态（待机、正在更新系统）：不开始
  assert_eq!(decide_start(&fresh(),Some(&console("SystemUpdate","game!App")),now),StartDecision::Hold(SELF_WAKE_REASON));
  assert_eq!(decide_start(&fresh(),Some(&console("ConnectedStandby","")),now),StartDecision::Hold(SELF_WAKE_REASON));
  // 你在管理页动过开关：明确要现在开始，不看前台
  let manual=StartGate{is_manual:true,..fresh()};
  assert_eq!(decide_start(&manual,Some(&console("On","")),now),StartDecision::Start);
 }
 #[test]
 fn without_console_status_it_falls_back_to_the_time_of_day(){
  let at=|hour,minute|local_at(2026,11,30,hour,minute);
  let gate=|off:Option<DateTime<Local>>,is_held|StartGate{is_manual:false,is_held,off_seen_at:off};
  // 凌晨自醒时段里从关机变成开机：不开始，并且之后即使过了时段也不开始
  assert_eq!(decide_start(&gate(Some(at(5,37)),false),None,at(5,38)),StartDecision::Hold(SELF_WAKE_REASON));
  assert_eq!(decide_start(&gate(None,true),None,at(9,0)),StartDecision::Hold(SELF_WAKE_REASON));
  // 你按手柄开机（时段外从关机变成开机）：照常开始
  assert_eq!(decide_start(&gate(Some(at(13,59)),false),None,at(14,0)),StartDecision::Start);
  // 同一段开机里重连（没有关过机）：不受时段影响
  assert_eq!(decide_start(&gate(None,false),None,at(5,50)),StartDecision::Start);
  // 接口自己报了错的状况不可信，同样按查不到处理：白天照常开始，凌晨不开始
  let failed:xsx_native::xccs::ConsoleStatus=serde_json::from_value(serde_json::json!({"status":{"errorCode":"CurrentConsoleNotFound"},"powerState":"On","focusAppAumid":""})).unwrap();
  assert_eq!(decide_start(&gate(Some(at(13,59)),false),Some(&failed),at(14,0)),StartDecision::Start);
  assert_eq!(decide_start(&gate(Some(at(5,37)),false),Some(&failed),at(5,38)),StartDecision::Hold(SELF_WAKE_REASON));
 }
 #[test]
 fn both_kinds_of_hold_wait_like_an_offline_console(){
  assert!(is_hold(IDLE_REASON)&&is_hold(SELF_WAKE_REASON));
  assert!(!is_hold("CONSOLE_OFFLINE")&&!is_hold(""));
 }
 #[test]
 fn server_shutdown_ends_the_session_with_its_own_marker(){
  use protocol::DisconnectReason::{KickForBeingIdle,Other};
  assert_eq!(describe_disconnect(Other("KickForServerShutdown".to_owned())),SHUTDOWN_REASON);
  assert_eq!(describe_disconnect(Other("KickForBeingIdle".to_owned())),"Server disconnected: Other(\"KickForBeingIdle\")");
  assert_eq!(describe_disconnect(KickForBeingIdle),"Server disconnected: KickForBeingIdle");
 }
 #[tokio::test]
 async fn only_a_revision_change_ends_the_wait(){
  use xsx_native::control::{Action,ControlState};
  let (tx,rx)=tokio::sync::watch::channel(ControlState::default());
  let waiter=tokio::spawn(wait_for_revision_change(rx,0));
  tx.send_replace(ControlState::default().with_auto_start(false));
  assert!(!waiter.is_finished(),"只改设置不应该结束等待");
  tx.send_replace(ControlState::default().apply(Action::Stop));
  tokio::time::timeout(Duration::from_secs(2),waiter).await.expect("改了开关应该结束等待").unwrap();
 }
 #[test]
 fn only_a_powered_on_console_is_selected(){
  let console=|id:&str,power:&str|xsx_native::xhome::XHomeConsole{server_id:id.to_owned(),device_name:String::new(),console_type:String::new(),power_state:power.to_owned(),is_dev_kit:false,play_path:String::new()};
  let consoles=vec![console("a","Off"),console("b","On")];
  assert_eq!(powered_on_console(&consoles,None).map(|c|c.server_id.as_str()),Some("b"));
  assert!(powered_on_console(&consoles,Some("a")).is_none(),"指定了主机的 ID 时只认那一台");
  assert!(powered_on_console(&[console("a","Off")],None).is_none(),"都关着时就是 None");
 }
 #[test]
 fn pulse_frame_deflects_only_the_left_stick(){
  let frame=xsx_native::rtc::input::GamepadFrame::idle_pulse();
  assert_eq!(frame.left_thumb_x,xsx_native::rtc::input::IDLE_PULSE_LEFT_THUMB_X);
  assert_eq!(frame.left_thumb_y,0);assert_eq!(frame.right_thumb_x,0);assert_eq!(frame.right_thumb_y,0);
  assert_eq!(frame.buttons,0);assert_eq!(frame.left_trigger,0);assert_eq!(frame.right_trigger,0);
 }
 #[test]
 fn hello_sends_two_frames_then_gives_the_pad_back(){
  let mut pad=PadPulse::default();pad.hello();
  assert_eq!(advance(&mut pad,2),vec![PadStep::None,PadStep::None]);
  assert!(pad.release,"发完两帧中立输入后手柄还占着");
  advance(&mut pad,1);
  assert!(!pad.release,"第三个 tick 应该松开手柄");
 }
 #[test]
 fn idle_warning_pulses_once_then_gives_the_pad_back(){
  let mut pad=PadPulse::default();let mut rtc=Rtc::new(Instant::now());
  pad.on_idle_warning(&mut rtc,None);
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::None,PadStep::Pulse,PadStep::None,PadStep::None]);
  assert!(!pad.release,"微脉冲发完后手柄应该已经松开");
 }
 #[tokio::test(start_paused=true)]
 async fn pulses_once_per_warning_round(){
  let mut pad=PadPulse::default();let mut rtc=Rtc::new(Instant::now());
  // 主机会在几秒内连发几次警告，一轮里只有第一次才立计时起点
  pad.on_idle_warning(&mut rtc,None);
  tokio::time::advance(Duration::from_secs(1)).await;
  pad.on_idle_warning(&mut rtc,None);
  tokio::time::advance(Duration::from_secs(1)).await;
  pad.on_idle_warning(&mut rtc,None);
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::None,PadStep::Pulse,PadStep::None,PadStep::None]);
  assert!(!pad.release);
  assert!(pad.parked,"挂机期间保持注册，不反复进出设备列表");
  // 过了重复间隔也不再有第二次：窗口按第一次警告算，已经结束
  tokio::time::advance(Duration::from_secs(31)).await;
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::None;ACTION_TICKS]);
  assert_eq!(pad.warned_at,None,"窗口已结束");
  // 之后哪怕再过很久也不动，手柄仍保持注册
  tokio::time::advance(Duration::from_secs(600)).await;
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::None;ACTION_TICKS]);
  assert!(pad.parked);
 }
 #[tokio::test(start_paused=true)]
 async fn a_new_warning_starts_a_new_round(){
  let mut pad=PadPulse::default();let mut rtc=Rtc::new(Instant::now());
  pad.on_idle_warning(&mut rtc,None);advance(&mut pad,ACTION_TICKS);
  tokio::time::advance(IDLE_WINDOW).await;advance(&mut pad,ACTION_TICKS);
  pad.on_idle_warning(&mut rtc,None);
  assert!(pad.parked,"挂机中，新一轮不用重新注册");
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::Pulse,PadStep::None,PadStep::None,PadStep::None],"保持注册，直接推");
 }

 #[tokio::test(start_paused=true)]
 async fn releases_the_parked_pad_when_rounds_stop_coming(){
  let mut pad=PadPulse::default();let mut rtc=Rtc::new(Instant::now());
  pad.on_idle_warning(&mut rtc,None);advance(&mut pad,ACTION_TICKS);
  assert!(pad.parked);
  // 超过一轮的间隔没有新警告（多半是有人回来玩了）：释放，把设备位还回去
  tokio::time::advance(IDLE_ROUND_GAP+Duration::from_secs(1)).await;
  assert_eq!(advance(&mut pad,2),vec![PadStep::None,PadStep::None]);
  assert!(!pad.parked&&!pad.release,"已释放");
 }
 #[tokio::test(start_paused=true)]
 async fn warnings_in_quick_succession_pulse_only_once(){
  let mut pad=PadPulse::default();let mut rtc=Rtc::new(Instant::now());
  pad.on_idle_warning(&mut rtc,None);advance(&mut pad,ACTION_TICKS);
  // 主机几秒内又发了两次警告：不重复推
  tokio::time::advance(Duration::from_secs(2)).await;
  pad.on_idle_warning(&mut rtc,None);pad.on_idle_warning(&mut rtc,None);
  assert_eq!(advance(&mut pad,3),vec![PadStep::None,PadStep::None,PadStep::None]);
  // 满 30 秒后这一轮已经结束：每轮只推一次，不再推
  tokio::time::advance(Duration::from_secs(29)).await;
  assert_eq!(advance(&mut pad,ACTION_TICKS),vec![PadStep::None;ACTION_TICKS]);
  assert_eq!(pad.warned_at,None);
 }
 #[test]
 fn inbound_messages_are_grouped_by_type_and_target(){
  let msg=br#"{"type":"Message","target":"/a/serverInitiatedDisconnect/x","content":"{}"}"#;
  assert_eq!(classify_inbound("control",msg),"control/Message//a/serverInitiatedDisconnect/x");
  assert_eq!(classify_inbound("message",br#"{"type":"HandshakeAck"}"#),"message/HandshakeAck/-");
  assert_eq!(classify_inbound("message",b"\x00\x01\xff"),"message/-/-");
 }
 #[test]
 fn periodic_inbound_messages_are_sampled(){
  assert!(should_log_inbound(1));assert!(should_log_inbound(INBOUND_LOG_FULL_TIMES));
  assert!(!should_log_inbound(INBOUND_LOG_FULL_TIMES+1));
  assert!(should_log_inbound(INBOUND_LOG_EVERY));
 }

    fn session_with_console(ipv4:Option<&str>,port:Option<u16>)->xsx_native::xhome::StreamConfig{
        let details=xsx_native::xhome::ServerDetails{ip_address:None,ipv4_address:ipv4.map(str::to_owned),ipv4_port:port,ipv6_address:None,ipv6_port:None,port:None,tcp_port:None,udp_port:None,sdp:None};
        xsx_native::xhome::StreamConfig{session_id:String::new(),session_path:String::new(),exchange_response:String::new(),gs_token:String::new(),keep_alive_pulse_seconds:None,server_details:Some(details)}
    }
    // XBOX_IP 设了就以它为准（端口固定 9002），不受会话回应影响：现有安装的行为不变
    #[test]
    fn configured_console_address_wins(){
        let session=session_with_console(Some("192.168.1.10"),Some(9004));
        let expected:SocketAddr="192.168.1.180:9002".parse().unwrap();
        assert_eq!(console_address(Some("192.168.1.180"),&session).unwrap(),Some(expected));
        assert!(console_address(Some("not-an-ip"),&session).unwrap_err().to_string().contains("XBOX_IP"));
        assert_eq!(console_address(Some("  "),&session).unwrap(),None,"只有空白等同于没设，走自动模式");
    }
    // 没设 XBOX_IP 时不提前定地址（返回 None），建连接时听微软推来的候选；serverDetails 只当诊断参考
    #[test]
    fn auto_mode_defers_to_ice_candidates(){
        for details in [Some(("192.168.1.10",Some(9004))),Some(("10.0.0.1",Some(0))),None]{
            let (ipv4,port)=details.map(|(a,p)|(Some(a),p)).unwrap_or((None,None));
            assert_eq!(console_address(None,&session_with_console(ipv4,port)).unwrap(),None);
        }
    }
    // serverDetails 里端口为 0 的是占位假地址，不算数
    #[test]
    fn placeholder_session_details_are_ignored(){
        assert_eq!(session_with_console(Some("10.0.0.1"),Some(0)).console_ipv4_endpoint(),None);
        assert_eq!(session_with_console(Some("192.168.1.10"),Some(9004)).console_ipv4_endpoint(),Some(("192.168.1.10".parse().unwrap(),9004)));
        assert_eq!(session_with_console(Some("203.0.113.5"),Some(9002)).console_ipv4_endpoint(),None,"公网地址不算");
    }

    // 真实节奏下验证收包任务 + 队列：按 30 Mbps 均匀发包（每秒约 3100 个 1200 字节的包），共 3 秒，
    // 消费者每个包故意慢处理 2 毫秒（比正常慢得多，模拟 NAS 忙）。
    // 期望：包一个不丢，全部积压在用户态队列里等消费者慢慢处理。
    // 对照（不限速的洪水）：内核那 200KB 缓冲无论用户态多快都扛不住，所以这个测试必须按真实节奏发
    #[tokio::test(flavor="multi_thread",worker_threads=4)]
    async fn udp_queue_absorbs_a_paced_stream(){
        const SECONDS:u64=3;const PACKET_BYTES:usize=1200;const BITRATE:u64=30_000_000;
        const PACKETS:u64=BITRATE/8*SECONDS/PACKET_BYTES as u64;   // 约 9375
        let queued=tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target=queued.local_addr().unwrap();
        let (mut rx,dropped)=spawn_udp_reader(Arc::new(queued));
        let sender=tokio::spawn(async move{
            let sender=tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let payload=vec![0u8;PACKET_BYTES];
            let interval=Duration::from_micros(SECONDS*1_000_000/PACKETS);
            let mut pace=tokio::time::interval(interval);
            for _ in 0..PACKETS{pace.tick().await;sender.send_to(&payload,target).await.unwrap();}
        });
        let mut received=0u64;
        // 消费者每包 2ms，9375 个包要 18.75 秒才处理完；给 40 秒
        let ok=tokio::time::timeout(Duration::from_secs(40),async{while received<PACKETS{if rx.recv().await.is_none(){break;}received+=1;tokio::time::sleep(Duration::from_millis(2)).await;}}).await.is_ok();
        sender.abort();
        let dropped_count=dropped.load(std::sync::atomic::Ordering::Relaxed);
        assert!(ok&&received==PACKETS,"应当一个不丢：收到 {received}/{PACKETS}，队列满丢弃 {dropped_count}");
    }
}
